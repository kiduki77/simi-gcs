//! Shared by the G5-22 model lifecycle tests: an HTTP server over a real store with fake
//! ports, a test Studio signer, and builders for record payloads and capability reports.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ed25519_dalek::{Signer as _, SigningKey};
use fleet_models::{
    Asked, CertificateFingerprint, Config, FleetModels, ModelDeployments, Observed, OpenJob,
    PortUnavailable, Ports, RecordSigners, Refreshed, SignerTrust, VehicleAi, VehicleFacts,
    VehicleKind,
};
use record_api::model_validation::{
    Condition, CriteriaRef, FidelityAxis, ModelSubject, ModelValidation, RecordStatus, StudioRun,
    ValidationEntry,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;

pub const PREFIX: &str = "/api/fleet/v1";
pub const ADMIN: &str = "admin";
pub const OPERATOR: &str = "operator";
const BOUNDARY: &str = "simi-test-boundary";

pub mod g523;

/// `x-test-actor: admin` is an admin; any other name is an operator.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// The order port calls happened in, across all fake ports.
#[derive(Default)]
pub struct CallLog(Mutex<Vec<&'static str>>);

impl CallLog {
    fn push(&self, call: &'static str) {
        self.0.lock().unwrap().push(call);
    }

    pub fn calls(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

/// Blocks the next call of a port until the test releases it. `entered` fires once the call
/// is waiting.
#[derive(Clone, Default)]
pub struct Pause {
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

impl Pause {
    async fn hold(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

/// A change a test makes to the known vehicles when a refresh starts.
pub type KnownChange = Box<dyn FnOnce(&mut Vec<VehicleAi>) + Send>;

/// Vehicle facts as the test sets them. `refresh` answers `refreshed` when set, else `known`
/// with `asked: Reached` for every vehicle with a companion.
#[derive(Default)]
pub struct FakeFacts {
    pub known: Mutex<Vec<VehicleAi>>,
    pub refreshed: Mutex<Option<Refreshed>>,
    pub fail: AtomicBool,
    pub known_calls: AtomicUsize,
    pub refresh_calls: AtomicUsize,
    pub pause_refresh: Mutex<Option<Pause>>,
    /// Applied to `known` when a refresh starts, before it answers. Lets a test change what the
    /// vehicles hold between two steps of a delete.
    pub on_refresh: Mutex<Option<KnownChange>>,
    log: Arc<CallLog>,
}

impl FakeFacts {
    pub fn set(&self, vehicles: Vec<VehicleAi>) {
        *self.known.lock().unwrap() = vehicles;
    }

    pub fn set_refreshed(&self, rows: Refreshed) {
        *self.refreshed.lock().unwrap() = Some(rows);
    }

    pub fn refreshes(&self) -> usize {
        self.refresh_calls.load(Ordering::SeqCst)
    }

    /// Every call that reaches a vehicle. `known` reaches none.
    pub fn agent_calls(&self) -> usize {
        self.refreshes()
    }
}

impl VehicleFacts for FakeFacts {
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
        self.known_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push("facts.known");
        let answer = if self.fail.load(Ordering::SeqCst) {
            Err(PortUnavailable)
        } else {
            Ok(self.known.lock().unwrap().clone())
        };
        Box::pin(async move { answer })
    }

    fn refresh(
        &self,
        _per_vehicle: Duration,
        _overall: Duration,
    ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        self.log.push("facts.refresh");
        let pause = self.pause_refresh.lock().unwrap().take();
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.hold().await;
            }
            if let Some(change) = self.on_refresh.lock().unwrap().take() {
                change(&mut self.known.lock().unwrap());
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(PortUnavailable);
            }
            if let Some(rows) = self.refreshed.lock().unwrap().clone() {
                return Ok(rows);
            }
            Ok(self
                .known
                .lock()
                .unwrap()
                .iter()
                .map(|vehicle| {
                    let asked = match vehicle.observed {
                        Observed::NoCompanion => None,
                        _ => Some(Asked::Reached),
                    };
                    (vehicle.clone(), asked)
                })
                .collect())
        })
    }
}

/// Signer trust keyed by certificate fingerprint hex. Unknown fingerprints are untrusted.
#[derive(Default)]
pub struct FakeSigners {
    pub trusted: Mutex<HashMap<String, String>>,
    pub fail: AtomicBool,
    pub calls: AtomicUsize,
    pub pause_next: Mutex<Option<Pause>>,
    log: Arc<CallLog>,
}

impl FakeSigners {
    pub fn trust(&self, key: &StudioKey, name: &str) {
        self.trusted
            .lock()
            .unwrap()
            .insert(key.fingerprint.clone(), name.to_owned());
    }

    pub fn untrust(&self, key: &StudioKey) {
        self.trusted.lock().unwrap().remove(&key.fingerprint);
    }

    /// The next trust lookup waits until `release` is notified.
    pub fn pause_next(&self) -> Pause {
        let pause = Pause::default();
        *self.pause_next.lock().unwrap() = Some(pause.clone());
        pause
    }
}

impl RecordSigners for FakeSigners {
    fn trust(
        &self,
        fingerprint: CertificateFingerprint,
    ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.log.push("signers.trust");
        let pause = self.pause_next.lock().unwrap().take();
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.hold().await;
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(PortUnavailable);
            }
            Ok(
                match self.trusted.lock().unwrap().get(&fingerprint.to_string()) {
                    Some(name) => SignerTrust::Trusted { name: name.clone() },
                    None => SignerTrust::Untrusted,
                },
            )
        })
    }
}

/// Open deploy jobs per model sha256.
#[derive(Default)]
pub struct FakeDeployments {
    pub jobs: Mutex<Vec<(String, OpenJob)>>,
    pub fail: AtomicBool,
    pub calls: AtomicUsize,
    log: Arc<CallLog>,
}

impl FakeDeployments {
    pub fn add(&self, sha256: &str, job_id: &str, rollout_id: &str, sysid: u8) {
        self.jobs.lock().unwrap().push((
            sha256.to_owned(),
            OpenJob {
                job_id: job_id.to_owned(),
                rollout_id: rollout_id.to_owned(),
                sysid,
            },
        ));
    }

    pub fn clear(&self) {
        self.jobs.lock().unwrap().clear();
    }
}

impl ModelDeployments for FakeDeployments {
    fn open_jobs(&self, sha256: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.log.push("deployments.open_jobs");
        let answer = if self.fail.load(Ordering::SeqCst) {
            Err(PortUnavailable)
        } else {
            Ok(self
                .jobs
                .lock()
                .unwrap()
                .iter()
                .filter(|(sha, _)| *sha == sha256)
                .map(|(_, job)| job.clone())
                .collect())
        };
        Box::pin(async move { answer })
    }
}

pub struct Server {
    pub router: Router,
    pub store: Store,
    pub models: FleetModels,
    pub facts: Arc<FakeFacts>,
    pub signers: Arc<FakeSigners>,
    pub deployments: Arc<FakeDeployments>,
    pub log: Arc<CallLog>,
    pub dir: TempDir,
}

pub const MAX_UPLOAD_BYTES: u64 = 16 * 1024 * 1024;

pub async fn server() -> Server {
    open(TempDir::new().unwrap(), None).await
}

struct Fakes {
    facts: Arc<FakeFacts>,
    signers: Arc<FakeSigners>,
    deployments: Arc<FakeDeployments>,
    log: Arc<CallLog>,
}

async fn open(dir: TempDir, fakes: Option<Fakes>) -> Server {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_models::MIGRATIONS])
        .await
        .unwrap();
    let Fakes {
        facts,
        signers,
        deployments,
        log,
    } = fakes.unwrap_or_else(|| {
        let log = Arc::new(CallLog::default());
        Fakes {
            facts: Arc::new(FakeFacts {
                log: Arc::clone(&log),
                ..FakeFacts::default()
            }),
            signers: Arc::new(FakeSigners {
                log: Arc::clone(&log),
                ..FakeSigners::default()
            }),
            deployments: Arc::new(FakeDeployments {
                log: Arc::clone(&log),
                ..FakeDeployments::default()
            }),
            log,
        }
    });
    let ports = Ports {
        facts: facts.clone(),
        signers: signers.clone(),
        deployments: deployments.clone(),
    };
    let config = Config {
        artifacts: dir.path().join("model-artifacts"),
        max_upload_bytes: MAX_UPLOAD_BYTES,
    };
    let models = FleetModels::open(store.clone(), config, ports)
        .await
        .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, models.routes())
        .into_parts();
    Server {
        router,
        store,
        models,
        facts,
        signers,
        deployments,
        log,
        dir,
    }
}

impl Server {
    /// Stops this server and opens a new one on the same database and artifact directory, as a
    /// process restart would. The fake ports carry over.
    pub async fn restart(self) -> Server {
        let Server {
            router,
            store,
            models,
            facts,
            signers,
            deployments,
            log,
            dir,
        } = self;
        drop(router);
        drop(models);
        store.close().await.unwrap();
        open(
            dir,
            Some(Fakes {
                facts,
                signers,
                deployments,
                log,
            }),
        )
        .await
    }

    pub fn artifacts(&self) -> PathBuf {
        self.dir.path().join("model-artifacts")
    }

    pub fn blob(&self, sha256: &str) -> PathBuf {
        self.artifacts().join("blobs").join(sha256)
    }

    /// File names under `model-artifacts/<sub>`, sorted.
    pub fn files(&self, sub: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.artifacts().join(sub))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    pub async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    pub async fn get(&self, path: &str, actor: &str) -> (StatusCode, Value) {
        self.send(
            request(Method::GET, path, actor)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn post(&self, path: &str, actor: &str) -> (StatusCode, Value) {
        self.send(
            request(Method::POST, path, actor)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn post_json(&self, path: &str, actor: &str, body: &Value) -> (StatusCode, Value) {
        self.send(
            request(Method::POST, path, actor)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn post_bytes(&self, path: &str, actor: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
        self.send(
            request(Method::POST, path, actor)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
    }

    pub async fn delete(&self, path: &str, actor: &str) -> (StatusCode, Value) {
        self.send(
            request(Method::DELETE, path, actor)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Uploads `data` as `filename` and answers its sha256 and size.
    pub async fn upload(&self, filename: &str, data: &[u8]) -> (String, u64) {
        let (status, body) = self.upload_raw(filename, data).await;
        assert!(status.is_success(), "upload {filename}: {status} {body}");
        (
            body["sha256"].as_str().unwrap().to_owned(),
            data.len() as u64,
        )
    }

    pub async fn upload_raw(&self, filename: &str, data: &[u8]) -> (StatusCode, Value) {
        self.send(
            request(Method::POST, "/models", ADMIN)
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from(multipart(filename, data)))
                .unwrap(),
        )
        .await
    }

    /// An uploaded ONNX model, distinct per `n`.
    pub async fn onnx(&self, n: u32) -> (String, u64) {
        self.upload(&format!("det-{n}.onnx"), &onnx_model(n)).await
    }

    pub async fn import(&self, sha256: &str, file: Vec<u8>) -> (StatusCode, Value) {
        self.post_bytes(&format!("/models/{sha256}/validation-records"), ADMIN, file)
            .await
    }

    pub async fn bench(&self, sha256: &str, passed: bool, summary: &str) -> (StatusCode, Value) {
        self.post_json(
            &format!("/models/{sha256}/bench-records"),
            ADMIN,
            &json!({ "kind": "bench", "passed": passed, "summary": summary, "metrics": [] }),
        )
        .await
    }

    pub async fn view(&self, sha256: &str) -> (StatusCode, Value) {
        self.get(&format!("/models/{sha256}/approval"), OPERATOR)
            .await
    }

    /// The current view's token.
    pub async fn token(&self, sha256: &str) -> String {
        let (status, view) = self.view(sha256).await;
        assert_eq!(status, StatusCode::OK, "{view}");
        view["approval_token"].as_str().unwrap().to_owned()
    }

    pub async fn approve(&self, sha256: &str, token: &str, reason: &str) -> (StatusCode, Value) {
        self.post_json(
            &format!("/models/{sha256}/approve"),
            ADMIN,
            &json!({ "basis": "standard", "approval_token": token, "reason": reason }),
        )
        .await
    }

    pub async fn approve_exception(
        &self,
        sha256: &str,
        token: &str,
        reason: &str,
        acknowledge: bool,
    ) -> (StatusCode, Value) {
        self.post_json(
            &format!("/models/{sha256}/approve"),
            ADMIN,
            &json!({
                "basis": "exception",
                "approval_token": token,
                "reason": reason,
                "acknowledge_failed_evidence": acknowledge,
            }),
        )
        .await
    }

    pub async fn revoke(&self, sha256: &str, reason: &str) -> (StatusCode, Value) {
        self.post_json(
            &format!("/models/{sha256}/revoke"),
            ADMIN,
            &json!({ "reason": reason }),
        )
        .await
    }

    pub async fn archive(&self, sha256: &str) -> (StatusCode, Value) {
        self.post(&format!("/models/{sha256}/archive"), ADMIN).await
    }

    pub async fn delete_model(&self, sha256: &str) -> (StatusCode, Value) {
        self.delete(&format!("/models/{sha256}"), ADMIN).await
    }

    /// A model approved on one passing bench record.
    pub async fn approved(&self, n: u32) -> (String, u64) {
        let (sha256, size) = self.onnx(n).await;
        let (status, body) = self.bench(&sha256, true, "bench pass").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let token = self.token(&sha256).await;
        let (status, body) = self.approve(&sha256, &token, "bench passed").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (sha256, size)
    }

    /// Audit rows of `kind`, oldest first: `(result, params.outcome)`.
    pub async fn audit(&self, kind: &str) -> Vec<(String, Value)> {
        // The audit result is written after the response leaves; the writer runs jobs in
        // order, so an empty write queued now commits after it.
        self.store
            .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
            .await
            .unwrap();
        let kind = kind.to_owned();
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT result, params_json FROM audit_events WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([kind], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(result, params)| {
                let params: Value = serde_json::from_str(&params).unwrap();
                (result, params["outcome"].clone())
            })
            .collect()
    }

    /// A single integer from `sql`.
    pub async fn count(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(&sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }
}

pub fn request(method: Method, path: &str, actor: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "localhost")
        .header("x-test-actor", actor)
}

fn multipart(filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
    body
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn len_field(number: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint((number << 3) | 2, &mut out);
    varint(data.len() as u64, &mut out);
    out.extend_from_slice(data);
    out
}

/// A minimal ONNX `ModelProto` (ir 8) whose producer names `n`, so each `n` is other bytes.
pub fn onnx_model(n: u32) -> Vec<u8> {
    let mut out = Vec::new();
    varint(1 << 3, &mut out);
    varint(8, &mut out);
    out.extend(len_field(2, format!("producer-{n}").as_bytes()));
    out
}

/// A `.pt` file the drone cannot run.
pub fn pytorch_model(n: u32) -> Vec<u8> {
    [
        b"PK\x03\x04".as_slice(),
        format!("pytorch-{n}").as_bytes(),
        &[0x5a; 32],
    ]
    .concat()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A Studio key as tests hold it: the signing key, its `simi-identity` certificate, and the
/// certificate's fingerprint. `simi-identity` exposes no detached sign, so the seed is read
/// back from the key file `load_or_create` wrote.
pub struct StudioKey {
    pub signing: SigningKey,
    pub certificate: Vec<u8>,
    pub fingerprint: String,
    _dir: TempDir,
}

impl StudioKey {
    pub fn new() -> StudioKey {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("studio.key");
        let (identity, _) = simi_identity::GcsIdentity::load_or_create(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let seed = simi_wire::signing::b64url_decode::<32>(text.trim_end()).unwrap();
        let certificate = identity.tls_certificate().as_ref().to_vec();
        StudioKey {
            signing: SigningKey::from_bytes(&seed),
            fingerprint: sha256_hex(&certificate),
            certificate,
            _dir: dir,
        }
    }

    /// A signed `.simivalidation` file for `payload`.
    pub fn sign(&self, payload: &ModelValidation) -> Vec<u8> {
        record_api::model_validation::sign(payload, &self.certificate, |message| {
            self.signing.sign(message).to_bytes()
        })
    }

    /// A file that carries this key's certificate but is signed by `other`.
    pub fn sign_as(&self, other: &StudioKey, payload: &ModelValidation) -> Vec<u8> {
        record_api::model_validation::sign(payload, &self.certificate, |message| {
            other.signing.sign(message).to_bytes()
        })
    }
}

/// A payload for `sha256`/`size` with one record per status.
pub fn payload(sha256: &str, size: u64, statuses: &[RecordStatus]) -> ModelValidation {
    ModelValidation {
        version: 1,
        model: ModelSubject {
            sha256: sha256.to_owned(),
            size,
        },
        studio: StudioRun {
            instance_id: "studio-instance-1".to_owned(),
            name: "Claimed Studio".to_owned(),
            software_version: "0.9.0".to_owned(),
        },
        produced_at_ms: 1_765_000_000_000,
        fidelity: vec![FidelityAxis {
            axis: "sensor".to_owned(),
            level: "rendered".to_owned(),
        }],
        records: statuses
            .iter()
            .enumerate()
            .map(|(i, status)| ValidationEntry {
                id: format!("rec-{i}"),
                metric: "precision".to_owned(),
                value: Some(0.9),
                unit: None,
                criteria: CriteriaRef {
                    id: "det-precision".to_owned(),
                    version: 1,
                },
                status: *status,
                conditions: vec![Condition {
                    name: "weather".to_owned(),
                    value: "clear".to_owned(),
                }],
                limitations: Vec::new(),
            })
            .collect(),
    }
}

/// A passing file: one `pass` record. `run` varies the payload, so each value is another
/// signed record.
pub fn passing(sha256: &str, size: u64, run: u32) -> ModelValidation {
    let mut payload = payload(sha256, size, &[RecordStatus::Pass]);
    payload.studio.instance_id = format!("studio-instance-{run}");
    payload
}

/// A capability report from its JSON, as an agent would send it.
pub fn report(body: Value) -> simi_wire::ai::CapabilityReport {
    serde_json::from_value(body).unwrap()
}

/// A report whose `default` workload holds `sha256` in `slot` (`active`, `previous` or
/// `staging`), with ONNX Runtime and plenty of storage.
pub fn report_with_slot(sha256: &str, slot: &str) -> simi_wire::ai::CapabilityReport {
    report(json!({
        "ai": {
            "schema_version": 1,
            "backends": ["onnxruntime"],
            "storage": { "free_mb": 100_000 },
            "workloads": {
                "default": {
                    "slots": { slot: { "release_digest": "r1", "blob_sha256": sha256 } }
                }
            }
        }
    }))
}

/// A report with ONNX Runtime, plenty of storage, and no slot holding any model.
pub fn report_empty() -> simi_wire::ai::CapabilityReport {
    report(json!({
        "ai": { "schema_version": 1, "backends": ["onnxruntime"], "storage": { "free_mb": 100_000 } }
    }))
}

pub fn vehicle(sysid: u8, observed: Observed) -> VehicleAi {
    VehicleAi {
        sysid,
        name: Some(format!("vehicle-{sysid}")),
        origin: VehicleKind::Real,
        observed,
    }
}

pub fn seen(report: simi_wire::ai::CapabilityReport, age_s: u64) -> Observed {
    Observed::Seen {
        report,
        at_ms: 1_765_000_000_000,
        age: Duration::from_secs(age_s),
    }
}

/// Ports for tests that never reach them.
pub fn idle_ports() -> Ports {
    let log = Arc::new(CallLog::default());
    Ports {
        facts: Arc::new(FakeFacts {
            log: Arc::clone(&log),
            ..FakeFacts::default()
        }),
        signers: Arc::new(FakeSigners {
            log: Arc::clone(&log),
            ..FakeSigners::default()
        }),
        deployments: Arc::new(FakeDeployments {
            log,
            ..FakeDeployments::default()
        }),
    }
}
