//! A GCS with the `software` kind (G5-29): a fake drone agent per vehicle that answers as
//! `dxsky_agent/routes/software_deploy.py` does, fake registry facts, signed release bundles, and
//! seams that hold the library at named points or fail its file steps.
//!
//! As in `ai_support`, steps are ordered by what the fakes were asked, never by elapsed time.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read as _};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer as _, SigningKey};
use fleet_deploy::kinds::ai_model::{AiRolloutParts, AiRollouts};
use fleet_deploy::kinds::ai_rollback::AiRollbacks;
use fleet_deploy::kinds::software::{
    AgentReply, FsEvent, FsSeam, NoAnswer, Point, PointSeam, SoftwareAgent, SoftwareFacts,
    SoftwareKind, SoftwareObserved, SoftwareParts, SoftwarePayload, SoftwareReport,
    SoftwareUpdates, SoftwareVehicle,
};
use fleet_deploy::{
    Artifact, BoxFuture, Job, JobState, NewRollout, RolloutId, RolloutPolicy, Strategy, Target,
    TransferRoute, TransferTarget,
};
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::{Api, ApiContext};
use simi_store::StoreError;
use simi_wire::contract::{Contract, ReportedContracts};
use tokio::sync::{Notify, oneshot};
use tower::ServiceExt;

use crate::ai_support::{
    ADMIN, FakeAgent, FakeAuth, FakeFacts, FakeGate, Fleet, POLL, PREFIX, World, sha256_hex, sysid,
    yield_once,
};

pub const OPERATOR: &str = "operator";
pub const MIB: u64 = 1024 * 1024;
/// What an upload must leave free on the volume beyond its own length (design §6).
pub const RESERVE: u64 = 512 * MIB;

// --- The fake drone agent ----------------------------------------------------------------------

/// One request a vehicle's software agent received, in arrival order across all vehicles.
#[derive(Debug, Clone)]
pub enum DroneCall {
    Submit { sysid: u8, body: Vec<u8> },
    Jobs { sysid: u8 },
    Cancel { sysid: u8, job_id: String },
}

impl DroneCall {
    pub fn sysid(&self) -> u8 {
        match self {
            DroneCall::Submit { sysid, .. }
            | DroneCall::Jobs { sysid }
            | DroneCall::Cancel { sysid, .. } => *sysid,
        }
    }

    pub fn is_submit(&self) -> bool {
        matches!(self, DroneCall::Submit { .. })
    }

    pub fn is_jobs(&self) -> bool {
        matches!(self, DroneCall::Jobs { .. })
    }
}

/// How the agent answers a submit whose request id it does not hold. A request id it holds is
/// answered from that job, as the drone's `_replay` does.
#[derive(Debug, Clone)]
pub enum Submit {
    /// Takes the job, which is then in this state: 202 with the job.
    Accept(&'static str),
    /// Refuses with the agent's envelope `{"detail": {"code", "error", "detail"}}`.
    Refuse(u16, &'static str, &'static str),
    /// Answers this status and body as they are, and does not take the job.
    Raw(u16, String),
    /// Takes the job in `accepted`, then answers this status and body: a proxy or a crash after
    /// the agent wrote the job.
    TakeThenRaw(u16, String),
    /// The request never arrived.
    Lost,
    /// Takes the job in this state, and the answer is lost.
    LoseReply(&'static str),
}

/// The states in which the drone's agent takes a cancel (`CANCELABLE_STATES`).
const CANCELABLE: &[&str] = &["accepted", "preflight", "downloading", "waiting_ground"];

#[derive(Debug, Clone)]
struct DroneJob {
    job_id: String,
    request_id: String,
    version: String,
    build_sha: Option<String>,
    state: String,
    reason: Option<String>,
    detail: String,
}

struct DroneVehicle {
    /// Oldest first, as the agent lists them.
    jobs: Vec<DroneJob>,
    submit_once: VecDeque<Submit>,
    submit: Submit,
    /// `jobs` and `cancel` get no answer.
    unreachable: bool,
}

impl Default for DroneVehicle {
    fn default() -> Self {
        DroneVehicle {
            jobs: Vec::new(),
            submit_once: VecDeque::new(),
            submit: Submit::Accept("accepted"),
            unreachable: false,
        }
    }
}

type Hook = Arc<dyn Fn(&DroneCall) + Send + Sync>;

#[derive(Default)]
pub struct FakeDrone {
    vehicles: Mutex<HashMap<u8, DroneVehicle>>,
    calls: Mutex<Vec<DroneCall>>,
    changed: Notify,
    hook: Mutex<Option<Hook>>,
    next_job: Mutex<u32>,
}

fn stage(state: &str) -> &'static str {
    match state {
        "downloading" | "waiting_ground" => "download",
        "verifying" => "verify",
        "installing" | "committed" | "failed" => "install",
        "probation" => "probation",
        "reverting" | "revert_pending" | "reverted" => "revert",
        _ => "preflight",
    }
}

fn status_json(job: &DroneJob) -> Value {
    json!({
        "job_id": job.job_id,
        "request_id": job.request_id,
        "kind": "software_deploy",
        "version": job.version,
        "build_sha": job.build_sha,
        "previous_version": "0.9.0",
        "state": job.state,
        "stage": stage(&job.state),
        "reason": job.reason,
        "detail": job.detail,
        "created_at": "2026-12-20T00:00:00Z",
        "updated_at": "2026-12-20T00:00:00Z",
        "download": { "bytes_total": 0, "bytes_done": 0, "skipped": false,
                      "resumed_from": 0, "attempts": 0, "rate_kbps": 0 },
        "safety": null,
        "install": null,
        "history": [],
    })
}

fn reply(status: u16, body: &Value) -> Result<AgentReply, NoAnswer> {
    Ok(AgentReply {
        status,
        body: body.to_string().into_bytes(),
    })
}

/// The agent's refusal envelope (`DeployRefusal.detail()` under FastAPI's `detail`).
pub fn envelope(code: &str, detail: &str) -> String {
    json!({ "detail": { "code": code, "error": code, "detail": detail } }).to_string()
}

impl FakeDrone {
    pub fn new() -> Arc<FakeDrone> {
        Arc::new(FakeDrone::default())
    }

    fn with<T>(&self, id: u8, f: impl FnOnce(&mut DroneVehicle) -> T) -> T {
        f(self.vehicles.lock().unwrap().entry(id).or_default())
    }

    /// How every later new submit to `id` is answered.
    pub fn on_submit(&self, id: u8, answer: Submit) {
        self.with(id, |vehicle| vehicle.submit = answer);
    }

    /// How the next new submit to `id` is answered, before [`Self::on_submit`]'s answer.
    pub fn once_submit(&self, id: u8, answer: Submit) {
        self.with(id, |vehicle| vehicle.submit_once.push_back(answer));
    }

    /// `id`'s `jobs` and `cancel` requests get no answer while set.
    pub fn set_unreachable(&self, id: u8, unreachable: bool) {
        self.with(id, |vehicle| vehicle.unreachable = unreachable);
    }

    /// Moves `id`'s newest job to `state`.
    pub fn set_state(&self, id: u8, state: &str) {
        self.end(id, state, None, "");
    }

    pub fn end(&self, id: u8, state: &str, reason: Option<&str>, detail: &str) {
        self.with(id, |vehicle| {
            let job = vehicle.jobs.last_mut().expect("the vehicle holds a job");
            job.state = state.to_owned();
            job.reason = reason.map(str::to_owned);
            job.detail = detail.to_owned();
        });
    }

    /// The agent's own id for `id`'s newest job.
    pub fn job_id(&self, id: u8) -> String {
        self.with(id, |vehicle| {
            vehicle
                .jobs
                .last()
                .expect("the vehicle holds a job")
                .job_id
                .clone()
        })
    }

    pub fn state(&self, id: u8) -> Option<String> {
        self.with(id, |vehicle| {
            vehicle.jobs.last().map(|job| job.state.clone())
        })
    }

    /// Lists a job of another request first, as an agent with history does.
    pub fn add_other_job(&self, id: u8, request_id: &str, state: &str) {
        let job_id = self.fresh_job_id(id);
        self.with(id, |vehicle| {
            vehicle.jobs.insert(
                0,
                DroneJob {
                    job_id,
                    request_id: request_id.to_owned(),
                    version: "0.8.0".to_owned(),
                    build_sha: None,
                    state: state.to_owned(),
                    reason: None,
                    detail: String::new(),
                },
            );
        });
    }

    /// Drops every job of `id`, so the agent no longer lists them.
    pub fn forget(&self, id: u8) {
        self.with(id, |vehicle| vehicle.jobs.clear());
    }

    /// Runs `hook` at the start of every request, before the agent answers it.
    pub fn hook(&self, hook: impl Fn(&DroneCall) + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }

    pub fn calls(&self) -> Vec<DroneCall> {
        self.calls.lock().unwrap().clone()
    }

    pub fn calls_to(&self, id: u8) -> Vec<DroneCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.sysid() == id)
            .collect()
    }

    /// The JSON bodies of every submit to `id`, oldest first.
    pub fn submits(&self, id: u8) -> Vec<Value> {
        self.calls_to(id)
            .into_iter()
            .filter_map(|call| match call {
                DroneCall::Submit { body, .. } => {
                    Some(serde_json::from_slice(&body).expect("a submit body is JSON"))
                }
                _ => None,
            })
            .collect()
    }

    pub fn reads(&self, id: u8) -> usize {
        self.calls_to(id)
            .iter()
            .filter(|call| call.is_jobs())
            .count()
    }

    pub fn cancels(&self, id: u8) -> Vec<String> {
        self.calls_to(id)
            .into_iter()
            .filter_map(|call| match call {
                DroneCall::Cancel { job_id, .. } => Some(job_id),
                _ => None,
            })
            .collect()
    }

    /// Waits until the calls so far satisfy `done`.
    pub async fn until(&self, done: impl Fn(&[DroneCall]) -> bool) {
        loop {
            let changed = self.changed.notified();
            if done(&self.calls.lock().unwrap()) {
                return;
            }
            tokio::select! {
                () = changed => {}
                () = yield_once() => {}
            }
        }
    }

    /// Waits until `id` has been read `count` times in all.
    pub async fn until_reads(&self, id: u8, count: usize) {
        self.until(|calls| {
            calls
                .iter()
                .filter(|call| call.sysid() == id && call.is_jobs())
                .count()
                >= count
        })
        .await;
    }

    fn record(&self, call: DroneCall) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(&call);
        }
        self.calls.lock().unwrap().push(call);
        self.changed.notify_waiters();
    }

    fn fresh_job_id(&self, id: u8) -> String {
        let mut next = self.next_job.lock().unwrap();
        *next += 1;
        format!("sw-{id}-{next}")
    }

    fn answer_submit(&self, id: u8, body: &[u8]) -> Result<AgentReply, NoAnswer> {
        let request: Value = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(_) => {
                return reply(
                    422,
                    &json!({ "detail": { "code": "invalid_deploy_request" } }),
                );
            }
        };
        let request_id = request["request_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let fresh_id = self.fresh_job_id(id);
        self.with(id, |vehicle| {
            if let Some(job) = vehicle.jobs.iter().find(|job| job.request_id == request_id) {
                return reply(
                    200,
                    &json!({ "job_id": job.job_id, "request_id": job.request_id,
                             "state": job.state,
                             "status_url": format!("/api/v1/software/deploy/jobs/{}", job.job_id) }),
                );
            }
            let answer = vehicle
                .submit_once
                .pop_front()
                .unwrap_or_else(|| vehicle.submit.clone());
            let mut take = |state: &str| {
                vehicle.jobs.push(DroneJob {
                    job_id: fresh_id.clone(),
                    request_id: request_id.clone(),
                    version: request["version"].as_str().unwrap_or_default().to_owned(),
                    build_sha: request["build_sha"].as_str().map(str::to_owned),
                    state: state.to_owned(),
                    reason: None,
                    detail: String::new(),
                });
            };
            match answer {
                Submit::Accept(state) => {
                    take(state);
                    reply(
                        202,
                        &json!({ "job_id": fresh_id, "request_id": request_id, "state": state,
                                 "status_url": format!("/api/v1/software/deploy/jobs/{fresh_id}") }),
                    )
                }
                Submit::Refuse(status, code, detail) => Ok(AgentReply {
                    status,
                    body: envelope(code, detail).into_bytes(),
                }),
                Submit::Raw(status, body) => Ok(AgentReply {
                    status,
                    body: body.into_bytes(),
                }),
                Submit::TakeThenRaw(status, body) => {
                    take("accepted");
                    Ok(AgentReply {
                        status,
                        body: body.into_bytes(),
                    })
                }
                Submit::Lost => Err(NoAnswer),
                Submit::LoseReply(state) => {
                    take(state);
                    Err(NoAnswer)
                }
            }
        })
    }

    fn answer_jobs(&self, id: u8) -> Result<AgentReply, NoAnswer> {
        self.with(id, |vehicle| {
            if vehicle.unreachable {
                return Err(NoAnswer);
            }
            let jobs: Vec<Value> = vehicle.jobs.iter().map(status_json).collect();
            reply(200, &json!({ "jobs": jobs }))
        })
    }

    fn answer_cancel(&self, id: u8, job_id: &str) -> Result<AgentReply, NoAnswer> {
        self.with(id, |vehicle| {
            if vehicle.unreachable {
                return Err(NoAnswer);
            }
            let Some(job) = vehicle.jobs.iter_mut().find(|job| job.job_id == job_id) else {
                return reply(
                    404,
                    &json!({ "detail": { "code": "job_not_found", "error": "job_not_found" } }),
                );
            };
            if job.state == "failed" || job.state == "canceled" {
                return reply(200, &status_json(job));
            }
            if !CANCELABLE.contains(&job.state.as_str()) {
                return reply(
                    409,
                    &json!({ "detail": { "code": "already_switched", "error": "already_switched" } }),
                );
            }
            job.state = "canceled".to_owned();
            job.reason = Some("canceled".to_owned());
            job.detail = "canceled by request".to_owned();
            reply(200, &status_json(job))
        })
    }
}

impl SoftwareAgent for FakeDrone {
    fn submit(&self, sysid: Sysid, body: Vec<u8>) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        let id = sysid.get();
        self.record(DroneCall::Submit {
            sysid: id,
            body: body.clone(),
        });
        let answer = self.answer_submit(id, &body);
        Box::pin(async move { answer })
    }

    fn jobs(&self, sysid: Sysid) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        let id = sysid.get();
        self.record(DroneCall::Jobs { sysid: id });
        let answer = self.answer_jobs(id);
        Box::pin(async move { answer })
    }

    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        let id = sysid.get();
        self.record(DroneCall::Cancel {
            sysid: id,
            job_id: job_id.clone(),
        });
        let answer = self.answer_cancel(id, &job_id);
        Box::pin(async move { answer })
    }
}

// --- Registry facts ----------------------------------------------------------------------------

/// Every rule at the version this GCS writes.
pub fn current_contracts() -> Value {
    Value::Object(
        Contract::ALL
            .iter()
            .map(|contract| {
                (
                    contract.name().to_owned(),
                    json!(contract.version().current),
                )
            })
            .collect(),
    )
}

fn reported(contracts: &Value) -> ReportedContracts {
    contracts
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, version)| (name.clone(), version.as_i64().unwrap()))
        .collect()
}

/// A report from an agent that deploys software, at `version`, speaking every rule.
pub fn report(version: Option<&str>) -> SoftwareReport {
    SoftwareReport {
        software_version: version.map(str::to_owned),
        build_sha: Some("abc1234".to_owned()),
        contracts: Some(reported(&current_contracts())),
        capabilities: vec!["ai_deploy".to_owned(), "software_deploy".to_owned()],
    }
}

/// `report(version)` with these rule versions instead.
pub fn report_with(version: Option<&str>, contracts: &Value) -> SoftwareReport {
    SoftwareReport {
        contracts: Some(reported(contracts)),
        ..report(version)
    }
}

/// A paired real vehicle whose agent answered with `report`.
pub fn seen_with(id: u8, report: SoftwareReport) -> SoftwareVehicle {
    SoftwareVehicle {
        sysid: sysid(id),
        name: Some(format!("Survey-{id}")),
        transfer: TransferTarget::Real,
        paired: true,
        observed: SoftwareObserved::Seen {
            report,
            at_ms: 1_766_000_000_000,
        },
    }
}

/// A paired real vehicle at `version` that deploys software.
pub fn seen(id: u8, version: &str) -> SoftwareVehicle {
    seen_with(id, report(Some(version)))
}

#[derive(Default)]
pub struct FakeSoftwareFacts {
    vehicles: Mutex<Vec<SoftwareVehicle>>,
    /// `cached` answers `FactsUnavailable`.
    cached_fails: AtomicBool,
    /// Vehicles that do not answer a fresh ask.
    silent: Mutex<HashSet<u8>>,
    asks: Mutex<Vec<Vec<u8>>>,
    changed: Mutex<Vec<u8>>,
    notify: Notify,
}

impl FakeSoftwareFacts {
    pub fn new() -> Arc<FakeSoftwareFacts> {
        Arc::new(FakeSoftwareFacts::default())
    }

    /// Adds `vehicle`, or replaces the one with its sysid.
    pub fn put(&self, vehicle: SoftwareVehicle) {
        let mut vehicles = self.vehicles.lock().unwrap();
        vehicles.retain(|known| known.sysid != vehicle.sysid);
        vehicles.push(vehicle);
        vehicles.sort_by_key(|known| known.sysid);
    }

    pub fn put_all(&self, vehicles: impl IntoIterator<Item = SoftwareVehicle>) {
        for vehicle in vehicles {
            self.put(vehicle);
        }
    }

    /// Whether `cached` answers `FactsUnavailable` from now on.
    pub fn fail_cached(&self, fails: bool) {
        self.cached_fails.store(fails, Ordering::SeqCst);
    }

    /// `id` does not answer fresh asks; its cached report stays.
    pub fn silence(&self, id: u8) {
        self.silent.lock().unwrap().insert(id);
    }

    /// The sysids of every fresh ask, in order.
    pub fn asks(&self) -> Vec<Vec<u8>> {
        self.asks.lock().unwrap().clone()
    }

    /// Every sysid `changed` was called with, in order.
    pub fn changed_calls(&self) -> Vec<u8> {
        self.changed.lock().unwrap().clone()
    }

    pub async fn until_changed(&self, id: u8) {
        loop {
            let notified = self.notify.notified();
            if self.changed_calls().contains(&id) {
                return;
            }
            tokio::select! {
                () = notified => {}
                () = yield_once() => {}
            }
        }
    }
}

impl SoftwareFacts for FakeSoftwareFacts {
    fn cached(
        &self,
    ) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, fleet_deploy::kinds::ai_model::FactsUnavailable>>
    {
        let vehicles = self.vehicles.lock().unwrap().clone();
        if self.cached_fails.load(Ordering::SeqCst) {
            return Box::pin(async { Err(fleet_deploy::kinds::ai_model::FactsUnavailable) });
        }
        Box::pin(async move { Ok(vehicles) })
    }

    fn ask(
        &self,
        sysids: Vec<Sysid>,
    ) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, fleet_deploy::kinds::ai_model::FactsUnavailable>>
    {
        let asked: Vec<u8> = sysids.iter().map(|sysid| sysid.get()).collect();
        self.asks.lock().unwrap().push(asked.clone());
        let silent = self.silent.lock().unwrap().clone();
        let vehicles = self
            .vehicles
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|mut vehicle| {
                let id = vehicle.sysid.get();
                if asked.contains(&id) && silent.contains(&id) {
                    vehicle.observed = SoftwareObserved::Unanswered;
                }
                vehicle
            })
            .collect();
        Box::pin(async move { Ok(vehicles) })
    }

    fn changed(&self, sysid: Sysid) {
        self.changed.lock().unwrap().push(sysid.get());
        self.notify.notify_waiters();
    }
}

// --- Signed bundles ----------------------------------------------------------------------------

/// The signing context of `dxsky_setup/release.py`.
const CONTEXT: &[u8] = b"dx-sky-drone release manifest v1\n";

/// A release signing key, as `dev/build_release_bundle.py` holds one.
pub struct Signer {
    key: SigningKey,
    pub key_id: String,
}

impl Signer {
    pub fn new(seed: u8, key_id: &str) -> Signer {
        Signer {
            key: SigningKey::from_bytes(&[seed; 32]),
            key_id: key_id.to_owned(),
        }
    }

    pub fn public_raw(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// The raw 32-byte key in base64, as the drone's trust store keeps it.
    pub fn public_base64(&self) -> String {
        STANDARD.encode(self.public_raw())
    }

    /// The SubjectPublicKeyInfo PEM `openssl pkey -pubout` writes for the key.
    pub fn public_pem(&self) -> String {
        let mut der = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        der.extend_from_slice(&self.public_raw());
        format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            STANDARD.encode(der)
        )
    }

    /// `manifest.sig` over `manifest` (`sign_manifest`).
    pub fn sign(&self, manifest: &[u8]) -> Vec<u8> {
        let mut message = CONTEXT.to_vec();
        message.extend_from_slice(manifest);
        let sig = self.key.sign(&message);
        json!({ "key_id": self.key_id, "alg": "ed25519", "sig": STANDARD.encode(sig.to_bytes()) })
            .to_string()
            .into_bytes()
    }

    /// The `POST /software/trusted-keys` body, with the key as raw base64.
    pub fn key_body(&self) -> Value {
        json!({ "key_id": self.key_id, "public_key": self.public_base64() })
    }
}

/// A release manifest the drone's `release.py` accepts.
pub fn manifest(version: &str, contracts: &Value) -> Vec<u8> {
    manifest_value(&json!({
        "kind": "dx-sky-drone-release",
        "schema": 1,
        "version": version,
        "build_sha": null,
        "contracts": contracts,
    }))
}

pub fn manifest_value(value: &Value) -> Vec<u8> {
    (serde_json::to_string_pretty(value).unwrap() + "\n").into_bytes()
}

/// A `.tar.xz` with these members in this order.
pub fn tar_xz(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, *data)
            .expect("tar member");
    }
    let mut xz = Vec::new();
    liblzma::read::XzEncoder::new(tar.into_inner().expect("tar").as_slice(), 6)
        .read_to_end(&mut xz)
        .expect("xz");
    xz
}

/// A bundle of `manifest`, signed by `signer`, with `payload` as its one payload file.
pub fn bundle_of(signer: &Signer, manifest: &[u8], payload: &[u8]) -> Vec<u8> {
    tar_xz(&[
        ("manifest.json", manifest),
        ("manifest.sig", &signer.sign(manifest)),
        ("payload/app.bin", payload),
    ])
}

/// A signed bundle of `version` that speaks every rule this GCS reads.
pub fn bundle(signer: &Signer, version: &str) -> Vec<u8> {
    bundle_of(
        signer,
        &manifest(version, &current_contracts()),
        version.as_bytes(),
    )
}

// --- Library seams -----------------------------------------------------------------------------

struct Hold {
    point: Point,
    entered: Arc<Notify>,
    release: oneshot::Receiver<()>,
}

/// A library moment held until the test lets it go.
pub struct Held {
    entered: Arc<Notify>,
    reached: Arc<Mutex<bool>>,
    release: Option<oneshot::Sender<()>>,
}

impl Held {
    /// Waits until the held moment is reached.
    pub async fn arrived(&self) {
        loop {
            let notified = self.entered.notified();
            if *self.reached.lock().unwrap() {
                return;
            }
            tokio::select! {
                () = notified => {}
                () = yield_once() => {}
            }
        }
    }

    pub fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[derive(Default)]
pub struct Hooks {
    free: Mutex<Option<u64>>,
    refuse_remove: Mutex<HashSet<PathBuf>>,
    removes: Mutex<Vec<PathBuf>>,
    holds: Mutex<Vec<(Hold, Arc<Mutex<bool>>)>>,
    points: Mutex<Vec<Point>>,
    notify: Notify,
}

impl Hooks {
    pub fn new() -> Arc<Hooks> {
        Arc::new(Hooks::default())
    }

    /// The free bytes the library volume reports from now on. `None` leaves the real value.
    pub fn set_free(&self, free: Option<u64>) {
        *self.free.lock().unwrap() = free;
    }

    /// Removing the file at `path` fails, as on Windows while the listener has it open.
    pub fn refuse_remove(&self, path: &Path) {
        self.refuse_remove.lock().unwrap().insert(path.to_owned());
    }

    pub fn allow_remove(&self) {
        self.refuse_remove.lock().unwrap().clear();
    }

    /// Every remove the library asked for, in order.
    pub fn removes(&self) -> Vec<PathBuf> {
        self.removes.lock().unwrap().clone()
    }

    /// Holds the next arrival at `point`.
    pub fn hold(&self, point: Point) -> Held {
        let entered = Arc::new(Notify::new());
        let reached = Arc::new(Mutex::new(false));
        let (release, receiver) = oneshot::channel();
        self.holds.lock().unwrap().push((
            Hold {
                point,
                entered: entered.clone(),
                release: receiver,
            },
            reached.clone(),
        ));
        Held {
            entered,
            reached,
            release: Some(release),
        }
    }

    /// Waits until the library has passed `point`, held or not.
    pub async fn until_point(&self, point: &Point) {
        loop {
            let notified = self.notify.notified();
            if self.points.lock().unwrap().contains(point) {
                return;
            }
            tokio::select! {
                () = notified => {}
                () = yield_once() => {}
            }
        }
    }

    pub fn seams(self: &Arc<Self>) -> fleet_deploy::kinds::software::Seams {
        let points = self.clone();
        let fs = self.clone();
        let point: PointSeam = Arc::new(move |point: Point| -> BoxFuture<'static, ()> {
            points.points.lock().unwrap().push(point.clone());
            points.notify.notify_waiters();
            let held = {
                let mut holds = points.holds.lock().unwrap();
                holds
                    .iter()
                    .position(|(hold, _)| hold.point == point)
                    .map(|at| holds.remove(at))
            };
            Box::pin(async move {
                if let Some((hold, reached)) = held {
                    *reached.lock().unwrap() = true;
                    hold.entered.notify_waiters();
                    let _ = hold.release.await;
                }
            })
        });
        let fs: FsSeam = Arc::new(move |event: FsEvent<'_>| -> io::Result<()> {
            match event {
                FsEvent::FreeSpace { free } => {
                    if let Some(set) = *fs.free.lock().unwrap() {
                        *free = Some(set);
                    }
                }
                FsEvent::Remove { path } => {
                    fs.removes.lock().unwrap().push(path.to_owned());
                    if fs.refuse_remove.lock().unwrap().contains(path) {
                        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                    }
                }
                _ => {}
            }
            Ok(())
        });
        fleet_deploy::kinds::software::Seams {
            point: Some(point),
            fs: Some(fs),
        }
    }
}

// --- The GCS ----------------------------------------------------------------------------------

/// A bundle file the engine can hand out, outside the library, for rollouts started straight on
/// the engine.
pub struct Release {
    pub payload: SoftwarePayload,
    pub artifact: Artifact,
}

pub fn release_file(dir: &Path, version: &str, build_sha: Option<&str>) -> Release {
    let bytes = format!("bundle of {version}").into_bytes();
    let sha256 = sha256_hex(&bytes);
    let folder = dir.join("bundles");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("{sha256}.tar.xz"));
    std::fs::write(&path, &bytes).unwrap();
    Release {
        payload: SoftwarePayload {
            version: version.to_owned(),
            build_sha: build_sha.map(str::to_owned),
            bundle_sha256: sha256.clone(),
            bundle_size: bytes.len() as u64,
        },
        artifact: Artifact {
            route: TransferRoute::SoftwareBundle,
            name: sha256.clone(),
            sha256,
            size: bytes.len() as u64,
            path,
        },
    }
}

/// All at once, as many at a time as the tests send, tolerating every failure.
pub fn all_at_once() -> RolloutPolicy {
    RolloutPolicy {
        strategy: Strategy::AllAtOnce,
        max_concurrent: NonZeroU32::new(64).unwrap(),
        max_failures: 255,
        scheduled_at: None,
    }
}

pub fn one_by_one() -> RolloutPolicy {
    RolloutPolicy {
        strategy: Strategy::OneByOne,
        max_concurrent: NonZeroU32::new(1).unwrap(),
        max_failures: 0,
        scheduled_at: None,
    }
}

pub struct Sw {
    pub world: World,
    pub drone: Arc<FakeDrone>,
    pub facts: Arc<FakeSoftwareFacts>,
    pub hooks: Arc<Hooks>,
    pub ai_facts: Arc<FakeFacts>,
    pub updates: SoftwareUpdates,
    /// `var/drone-releases`.
    pub releases: PathBuf,
    pub router: Router,
}

impl Sw {
    pub async fn new(dir: &Path) -> Sw {
        Sw::open(
            dir,
            Fleet::new(),
            FakeDrone::new(),
            FakeSoftwareFacts::new(),
            Hooks::new(),
        )
        .await
    }

    /// A GCS on `dir`, opening the store and the library found there.
    pub async fn open(
        dir: &Path,
        fleet: Arc<Fleet>,
        drone: Arc<FakeDrone>,
        facts: Arc<FakeSoftwareFacts>,
        hooks: Arc<Hooks>,
    ) -> Sw {
        let kind = SoftwareKind::new(drone.clone(), facts.clone(), POLL);
        let world = World::open_with(
            dir,
            fleet,
            FakeAgent::new(),
            FakeGate::new(),
            vec![Arc::new(kind)],
        )
        .await;
        let releases = dir.join("drone-releases");
        let updates = SoftwareUpdates::open(SoftwareParts {
            store: world.store.clone(),
            engine: world.engine.clone(),
            guard: world.fleet.guard(),
            transfer: world.transfer.clone(),
            facts: facts.clone(),
            dir: releases.clone(),
            seams: hooks.seams(),
        })
        .await
        .unwrap();
        let ai_facts = Arc::new(FakeFacts::default());
        let rollouts = AiRollouts::new(AiRolloutParts {
            store: world.store.clone(),
            engine: world.engine.clone(),
            guard: world.fleet.guard(),
            transfer: world.transfer.clone(),
            facts: ai_facts.clone(),
            models: world.gate.clone(),
            releases: dir.join("deploy-releases"),
        })
        .with_software(updates.clone());
        let rollbacks = AiRollbacks::new(
            world.engine.clone(),
            world.vehicles.clone(),
            world.fleet.guard(),
        )
        .with_software(updates.clone());
        let (router, _) = Api::new(ApiContext::new(world.store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, rollouts.routes())
            .nest(PREFIX, updates.routes())
            .nest(PREFIX, rollbacks.routes())
            .into_parts();
        Sw {
            world,
            drone,
            facts,
            hooks,
            ai_facts,
            updates,
            releases,
            router,
        }
    }

    pub async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        crate::ai_support::call(self.router.clone(), actor, method, path, body).await
    }

    /// Sends `request` as it is, with the test actor and host added.
    pub async fn send(&self, actor: &str, request: Request<Body>) -> (StatusCode, Value) {
        let (mut parts, body) = request.into_parts();
        parts
            .headers
            .insert(header::HOST, "localhost".parse().unwrap());
        parts.headers.insert("x-test-actor", actor.parse().unwrap());
        let response = self
            .router
            .clone()
            .oneshot(Request::from_parts(parts, body))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `POST /software` with `bytes` and a matching `Content-Length`.
    pub async fn upload(&self, bytes: &[u8]) -> (StatusCode, Value) {
        self.send(
            ADMIN,
            upload_request(Some(bytes.len() as u64), Body::from(bytes.to_vec())),
        )
        .await
    }

    pub async fn add_key(&self, signer: &Signer) {
        let (status, body) = self
            .call(
                ADMIN,
                "POST",
                "/software/trusted-keys",
                Some(signer.key_body()),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// Adds `signer`'s key and uploads a bundle of each version it signs, oldest first.
    pub async fn stock(&self, signer: &Signer, versions: &[&str]) {
        self.add_key(signer).await;
        for version in versions {
            let (status, body) = self.upload(&bundle(signer, version)).await;
            assert_eq!(status, StatusCode::CREATED, "{version}: {body}");
        }
    }

    /// `POST /rollouts` of `version` to `targets`, everything else defaulted.
    pub async fn start(&self, version: &str, targets: &[u8]) -> (StatusCode, Value) {
        self.start_body(json!({ "kind": "software", "version": version, "targets": targets }))
            .await
    }

    pub async fn start_body(&self, body: Value) -> (StatusCode, Value) {
        self.call(ADMIN, "POST", "/rollouts", Some(body)).await
    }

    /// `GET /software` as an operator.
    pub async fn library(&self) -> Value {
        let (status, body) = self.call(OPERATOR, "GET", "/software", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// The library entry of `version`, if listed.
    pub async fn entry(&self, version: &str) -> Option<Value> {
        self.library().await["releases"]
            .as_array()
            .unwrap_or_else(|| panic!("no releases listed"))
            .iter()
            .find(|release| release["version"] == version)
            .cloned()
    }

    pub async fn versions(&self) -> Vec<String> {
        let mut versions: Vec<String> = self.library().await["releases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|release| release["version"].as_str().unwrap().to_owned())
            .collect();
        versions.sort();
        versions
    }

    /// `GET /software/compat` as an operator.
    pub async fn compat(&self) -> Value {
        let (status, body) = self.call(OPERATOR, "GET", "/software/compat", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    pub async fn release_rows(&self) -> i64 {
        self.count("SELECT count(*) FROM drone_releases").await
    }

    pub async fn rollouts(&self) -> i64 {
        self.count("SELECT count(*) FROM rollouts").await
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.world
            .store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    /// The path a stored bundle of these bytes has.
    pub fn bundle_path(&self, bytes: &[u8]) -> PathBuf {
        self.releases.join(format!("{}.tar.xz", sha256_hex(bytes)))
    }

    /// Every file under the library folder, relative to it, sorted.
    pub fn files(&self) -> Vec<String> {
        let mut found = Vec::new();
        walk(&self.releases, &self.releases, &mut found);
        found.sort();
        found
    }

    /// Files under the library folder that are not a stored bundle: temp files and partials.
    pub fn leftovers(&self) -> Vec<String> {
        self.files()
            .into_iter()
            .filter(|name| !is_bundle_name(name))
            .collect()
    }

    /// Starts a `software` rollout straight on the engine, one job per target, all for `release`.
    pub async fn start_direct(
        &self,
        policy: RolloutPolicy,
        targets: &[u8],
        release: &Release,
    ) -> RolloutId {
        self.world
            .engine
            .start(NewRollout {
                kind: fleet_deploy::kinds::software::KIND.to_owned(),
                policy,
                targets: targets
                    .iter()
                    .map(|&id| Target {
                        sysid: sysid(id),
                        transfer: TransferTarget::Real,
                        payload: serde_json::to_value(&release.payload).unwrap(),
                        artifacts: vec![release.artifact.clone()],
                    })
                    .collect(),
                created_by: "user:admin".into(),
            })
            .await
            .unwrap()
    }

    /// Waits until the job of `id` in `rollout` satisfies `done`.
    pub async fn until_job(&self, rollout: &RolloutId, id: u8, done: impl Fn(&Job) -> bool) -> Job {
        loop {
            let job = self.world.job_of(rollout, id).await;
            if done(&job) {
                return job;
            }
            yield_once().await;
        }
    }

    /// Waits until the job of `id` ends, or the guard holds it in the queue.
    pub async fn until_ended(&self, rollout: &RolloutId, id: u8) -> Job {
        self.until_job(rollout, id, |job| {
            job.state.is_terminal() || job.hold.is_some()
        })
        .await
    }

    /// Waits until the job of `id` has been read by the GCS `polls` more times, then answers it.
    pub async fn after_reads(&self, rollout: &RolloutId, id: u8, polls: usize) -> Job {
        let reads = self.drone.reads(id) + polls;
        self.drone.until_reads(id, reads).await;
        // The read answered; let the engine write what it learned.
        self.drone.until_reads(id, reads + 1).await;
        self.world.job_of(rollout, id).await
    }
}

fn is_bundle_name(name: &str) -> bool {
    name.len() == 64 + ".tar.xz".len()
        && name.ends_with(".tar.xz")
        && name[..64]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(root, &path, found);
        } else {
            found.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
}

/// `POST /software` with an octet-stream body and, when given, this `Content-Length`.
pub fn upload_request(length: Option<u64>, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/software"))
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if let Some(length) = length {
        request = request.header(header::CONTENT_LENGTH, length);
    }
    request.body(body).unwrap()
}

/// A body that hands out `first`, then waits for the test before the rest.
pub struct HeldBody {
    pub body: Body,
    polled: Arc<Mutex<bool>>,
    waiting: Arc<Mutex<bool>>,
    changed: Arc<Notify>,
    rest: Option<oneshot::Sender<Result<Vec<u8>, ()>>>,
}

struct Feed {
    first: Option<Vec<u8>>,
    rest: Option<oneshot::Receiver<Result<Vec<u8>, ()>>>,
    polled: Arc<Mutex<bool>>,
    waiting: Arc<Mutex<bool>>,
    changed: Arc<Notify>,
}

impl HeldBody {
    pub fn new(first: Vec<u8>) -> HeldBody {
        let polled = Arc::new(Mutex::new(false));
        let waiting = Arc::new(Mutex::new(false));
        let changed = Arc::new(Notify::new());
        let (rest, receiver) = oneshot::channel::<Result<Vec<u8>, ()>>();
        let feed = Feed {
            first: Some(first),
            rest: Some(receiver),
            polled: polled.clone(),
            waiting: waiting.clone(),
            changed: changed.clone(),
        };
        let stream = futures_util::stream::unfold(feed, |mut feed| async move {
            *feed.polled.lock().unwrap() = true;
            feed.changed.notify_waiters();
            if let Some(first) = feed.first.take() {
                return Some((Ok::<_, io::Error>(Bytes::from(first)), feed));
            }
            let receiver = feed.rest.take()?;
            *feed.waiting.lock().unwrap() = true;
            feed.changed.notify_waiters();
            match receiver.await {
                Ok(Ok(rest)) => Some((Ok(Bytes::from(rest)), feed)),
                _ => Some((Err(io::Error::from(io::ErrorKind::ConnectionReset)), feed)),
            }
        });
        HeldBody {
            body: Body::from_stream(stream),
            polled,
            waiting,
            changed,
            rest: Some(rest),
        }
    }

    /// Anything asked the body for a byte.
    pub fn polled(&self) -> bool {
        *self.polled.lock().unwrap()
    }

    /// Waits until the reader took the first chunk and asked for more.
    pub async fn until_waiting(&self) {
        loop {
            let notified = self.changed.notified();
            if *self.waiting.lock().unwrap() {
                return;
            }
            tokio::select! {
                () = notified => {}
                () = yield_once() => {}
            }
        }
    }

    /// Hands out the rest and ends the body.
    pub fn finish(&mut self, rest: Vec<u8>) {
        if let Some(sender) = self.rest.take() {
            let _ = sender.send(Ok(rest));
        }
    }

    /// Ends the body with an error, as a connection cut midway does.
    pub fn cut(&mut self) {
        if let Some(sender) = self.rest.take() {
            let _ = sender.send(Err(()));
        }
    }

    /// Takes the body out to send it.
    pub fn take_body(&mut self) -> Body {
        std::mem::replace(&mut self.body, Body::empty())
    }
}

/// The job states a test may still see while a job waits for its vehicle.
pub fn open(state: JobState) -> bool {
    !state.is_terminal()
}
