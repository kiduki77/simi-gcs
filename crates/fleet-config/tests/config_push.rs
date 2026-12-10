//! Vehicle config preview, approval, and push over HTTP, against a fake agent that applies and
//! hashes documents as the drone does (spec FLT-21, FLT-22, appendix B `ConfigPush`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_config::{
    AgentAnswer, Companion, Companions, OutgoingJob, Profiles, SendFailure, Timing, Unreachable,
    VehicleConfigs, config_push_guard,
};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    GuardDecision, IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid,
    SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use simi_wire::config_digest::{ConfigDigest, DesiredConfig};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";
const PASSWORD: &str = "Caster-Pa55-7f3a9c";

/// The document `dxsky_setup.sitl_config --sysid 1 --autopilot px4` writes, as the agent reports it.
fn sitl_document() -> Value {
    json!({
        "schema_version": 1,
        "revision": 1,
        "digest": "edb839e32bbea3691237e00aad8eed36c0061ea48207836a19664bdb6fea6692",
        "vehicle": { "sysid": 1, "name": "SIM-1", "autopilot": "px4" },
        "fc": { "device": null, "baud": 921600 },
        "network": { "kind": "lan", "interface": null },
        "gcs": { "mode": "manual", "host": "127.0.0.1", "link_port": 14550, "discovery_port": 14549 },
        "video": { "enabled": false, "camera": "none", "camera_host": null, "rtsp_ingest_base": null },
        "rtk": { "enabled": false, "ntrip": null, "profile_name": null },
        "agent": { "port": 8765, "bind": "127.0.0.1" },
        "setup": {
            "mode": "simple",
            "completed_steps": ["fc", "vehicle", "network", "gcs", "video", "rtk", "policy", "preview", "apply"],
            "completed_at": null
        }
    })
}

fn digest_of(document: &Value) -> String {
    ConfigDigest::of(&DesiredConfig::from_json(document).unwrap())
        .unwrap()
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behavior {
    /// Applies the push and answers `succeeded`.
    Apply,
    /// Answers 409 with this code and keeps no job.
    Refuse(&'static str),
    /// Applies the push and the answer is lost.
    ApplyThenLose,
    /// Never receives the push.
    LoseBeforeReceiving,
    /// Takes the push and stays `running`.
    RunForever,
    /// Says `succeeded` and keeps its old document.
    SucceedWithoutApplying,
    /// Takes the push and stops answering.
    TakeThenVanish,
    /// Applies the push, loses the answer, and keeps no record of the request.
    ApplyThenForget,
    /// Applies the push and puts off the restart because it cannot tell the vehicle is landed.
    ApplyRestartDeferred,
    /// Takes the push and fails with this code, its document unchanged.
    Fail(&'static str),
    /// Takes the push, writes the document, and fails with this code.
    FailAfterWriting(&'static str),
}

struct AgentState {
    document: Value,
    /// What the agent says its document hashes to.
    digest: String,
    push_enabled: bool,
    runtime: Option<Value>,
    installed: BTreeMap<String, (u64, String)>,
    jobs: BTreeMap<String, Value>,
    behavior: Behavior,
    online: bool,
    received: Vec<Received>,
    /// `GET /api/v1/config` never answers.
    hang_reports: bool,
    /// The vehicle is paired again with new keys right after it next reports its config.
    repair_after_report: bool,
}

#[derive(Debug, Clone)]
struct Received {
    document: Value,
    secrets: Vec<(String, String, u64)>,
    restart: bool,
    dry_run: bool,
}

struct FakeAgent {
    name: Mutex<String>,
    keys: Mutex<String>,
    paired: Mutex<bool>,
    state: Mutex<AgentState>,
}

impl FakeAgent {
    fn new() -> Arc<FakeAgent> {
        let document = sitl_document();
        Arc::new(FakeAgent {
            name: Mutex::new("SIM-1".to_owned()),
            keys: Mutex::new("pk-1/ek-1/1".to_owned()),
            paired: Mutex::new(true),
            state: Mutex::new(AgentState {
                digest: digest_of(&document),
                document,
                push_enabled: true,
                runtime: None,
                installed: BTreeMap::new(),
                jobs: BTreeMap::new(),
                behavior: Behavior::Apply,
                online: true,
                received: Vec::new(),
                hang_reports: false,
                repair_after_report: false,
            }),
        })
    }

    fn rename(&self, name: &str) {
        *self.name.lock().unwrap() = name.to_owned();
    }

    fn with<T>(&self, f: impl FnOnce(&mut AgentState) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    fn apply(state: &mut AgentState, job: &OutgoingJob) {
        if job.dry_run {
            return;
        }
        state.document = job.document.clone();
        state.digest = job.digest.to_string();
        for (reference, value, version) in &job.secrets {
            state.installed.insert(
                reference.clone(),
                (*version, drone_digest(reference, value)),
            );
        }
    }
}

fn drone_digest(reference: &str, value: &Secret) -> String {
    format!("sha:{reference}:{}", value.expose().len())
}

fn answer(status: u16, body: &Value) -> AgentAnswer {
    AgentAnswer {
        status,
        body: body.to_string().into_bytes(),
    }
}

fn job_status(status: &str, error: Option<&str>) -> Value {
    json!({
        "job_id": "agent-job",
        "status": status,
        "result": null,
        "error": error.map(|code| json!({ "code": code, "message": "" })),
        "started_at": "2026-12-09T00:00:00+00:00",
        "finished_at": null,
    })
}

impl Companions for FakeAgent {
    fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>> {
        let found = (sysid.get() == 1 && *self.paired.lock().unwrap()).then(|| Companion {
            device_id: "dev-1".to_owned(),
            keys: self.keys.lock().unwrap().clone(),
            name: self.name.lock().unwrap().clone(),
        });
        Box::pin(async move { found })
    }

    fn registered(&self, sysid: Sysid) -> bool {
        sysid.get() == 1
    }

    fn get(&self, _: Sysid, path: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>> {
        if path == "/api/v1/config" && self.with(|state| state.hang_reports) {
            return Box::pin(std::future::pending());
        }
        if path == "/api/v1/config"
            && self.with(|state| std::mem::take(&mut state.repair_after_report))
        {
            *self.keys.lock().unwrap() = "pk-2/ek-2/2".to_owned();
        }
        let answered = self.with(|state| {
            if !state.online {
                return Err(Unreachable);
            }
            if path == "/api/v1/config" {
                let secrets: BTreeMap<_, _> = state
                    .installed
                    .iter()
                    .map(|(reference, (version, digest))| {
                        (reference.clone(), json!({ "version": version, "installed_digest": digest, "installed_at": "" }))
                    })
                    .collect();
                return Ok(answer(
                    200,
                    &json!({
                        "schema_version": 1,
                        "revision": 1,
                        "digest": state.digest,
                        "applied": null,
                        "document": state.document,
                        "document_error": null,
                        "secrets_meta": secrets,
                        "local_drift": { "ok": true, "reasons": [] },
                        "push_enabled": state.push_enabled,
                        "runtime": state.runtime,
                    }),
                ));
            }
            let request = path.strip_prefix("/api/v1/config/requests/").unwrap();
            Ok(match state.jobs.get(request) {
                Some(status) => answer(200, status),
                None => answer(404, &json!({ "detail": { "code": "job_not_found" } })),
            })
        });
        Box::pin(async move { answered })
    }

    fn create_job(
        &self,
        _: Sysid,
        job: OutgoingJob,
    ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>> {
        let answered = self.with(|state| {
            state.received.push(Received {
                document: job.document.clone(),
                secrets: job
                    .secrets
                    .iter()
                    .map(|(reference, value, version)| {
                        (reference.clone(), value.expose().to_owned(), *version)
                    })
                    .collect(),
                restart: job.restart,
                dry_run: job.dry_run,
            });
            let succeeded = job_status("succeeded", None);
            match state.behavior {
                Behavior::Apply => {
                    FakeAgent::apply(state, &job);
                    state.jobs.insert(job.request_id.clone(), succeeded.clone());
                    Ok(answer(202, &succeeded))
                }
                Behavior::Refuse(code) => Ok(answer(409, &json!({ "detail": { "code": code } }))),
                Behavior::ApplyThenLose => {
                    FakeAgent::apply(state, &job);
                    state.jobs.insert(job.request_id.clone(), succeeded);
                    Err(SendFailure::Lost)
                }
                Behavior::LoseBeforeReceiving => {
                    state.received.pop();
                    Err(SendFailure::Lost)
                }
                Behavior::RunForever => {
                    let running = job_status("running", None);
                    state.jobs.insert(job.request_id.clone(), running.clone());
                    Ok(answer(202, &running))
                }
                Behavior::SucceedWithoutApplying => {
                    state.jobs.insert(job.request_id.clone(), succeeded.clone());
                    Ok(answer(202, &succeeded))
                }
                Behavior::ApplyThenForget => {
                    FakeAgent::apply(state, &job);
                    Err(SendFailure::Lost)
                }
                Behavior::ApplyRestartDeferred => {
                    FakeAgent::apply(state, &job);
                    let mut deferred = succeeded;
                    deferred["result"] = json!({ "ok": true, "restart": "flight_unsafe" });
                    state.jobs.insert(job.request_id.clone(), deferred.clone());
                    Ok(answer(202, &deferred))
                }
                Behavior::Fail(code) => {
                    let failed = job_status("failed", Some(code));
                    state.jobs.insert(job.request_id.clone(), failed.clone());
                    Ok(answer(202, &failed))
                }
                Behavior::FailAfterWriting(code) => {
                    FakeAgent::apply(state, &job);
                    let failed = job_status("failed", Some(code));
                    state.jobs.insert(job.request_id.clone(), failed.clone());
                    Ok(answer(202, &failed))
                }
                Behavior::TakeThenVanish => {
                    let restarting = job_status("restarting", None);
                    state
                        .jobs
                        .insert(job.request_id.clone(), restarting.clone());
                    state.online = false;
                    Ok(answer(202, &restarting))
                }
            }
        });
        Box::pin(async move { answered })
    }

    fn secret_digest(&self, reference: &str, value: &Secret) -> String {
        drone_digest(reference, value)
    }
}

/// The fleet as appendix B reads it. Every vehicle heartbeats twice a second, as over a live
/// link, so its armed sample stays fresh however slow the machine running the test is.
struct Vehicles {
    fleet: watch::Sender<FleetSnapshot>,
    armed: Mutex<BTreeMap<u8, Armed>>,
}

impl Vehicles {
    fn new() -> Arc<Vehicles> {
        let vehicles = Arc::new(Vehicles {
            fleet: watch::channel(FleetSnapshot::default()).0,
            armed: Mutex::new(BTreeMap::new()),
        });
        let heartbeat = Arc::downgrade(&vehicles);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(vehicles) = heartbeat.upgrade() else {
                    return;
                };
                vehicles.publish();
            }
        });
        vehicles
    }

    fn set(&self, id: u8, armed: Armed) {
        self.armed.lock().unwrap().insert(id, armed);
        self.publish();
    }

    fn remove(&self, id: u8) {
        self.armed.lock().unwrap().remove(&id);
        self.publish();
    }

    fn publish(&self) {
        let now = Stamp::now();
        let fleet = self
            .armed
            .lock()
            .unwrap()
            .iter()
            .map(|(&id, &armed)| {
                let sysid = Sysid::new(id).unwrap();
                (sysid, Arc::new(vehicle(sysid, armed, now)))
            })
            .collect();
        self.fleet.send_replace(Arc::new(fleet));
    }
}

fn vehicle(sysid: Sysid, armed: Armed, now: Stamp) -> VehicleSnapshot {
    VehicleSnapshot {
        armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
        ..VehicleSnapshot::unobserved(
            sysid,
            VehicleOrigin::Real,
            LinkState::Alive {
                route: RouteSummary {
                    link: LinkId::new(1),
                    autopilot_component: 1,
                    priority: Priority(10),
                    signed: false,
                },
                last_heartbeat: now,
            },
            IdentityState::Ok,
            Availabilities::from_fn(|_| Availability::Allowed),
            now,
        )
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

/// `x-test-actor: admin` or `operator` is a logged-in user of that role.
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

const FAST: Timing = Timing {
    follow_for: Duration::from_millis(600),
    poll_every: Duration::from_millis(20),
    received_within: Duration::from_millis(100),
};

struct Gcs {
    router: Router,
    store: Store,
    configs: VehicleConfigs,
    agent: Arc<FakeAgent>,
    vehicles: Arc<Vehicles>,
    _dir: TempDir,
}

impl Gcs {
    async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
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

    async fn preview(&self, actor: &str) -> Value {
        let (status, preview) = self
            .call(actor, "POST", "/vehicles/1/config/preview", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    async fn push(&self, actor: &str, token: &Value) -> (StatusCode, Value) {
        self.call(
            actor,
            "POST",
            "/vehicles/1/config/push",
            Some(json!({ "token": token })),
        )
        .await
    }

    /// The vehicle's job once it stops moving.
    async fn settled_job(&self) -> Value {
        let mut jobs = self.configs.subscribe_jobs();
        let job = jobs
            .wait_for(|jobs| {
                jobs.get(&1).is_some_and(|job| {
                    !matches!(
                        job.state,
                        fleet_config::JobState::Sending | fleet_config::JobState::Applying
                    )
                })
            })
            .await
            .unwrap()
            .get(&1)
            .cloned()
            .unwrap();
        serde_json::to_value(job).unwrap()
    }

    /// Every stored row of the config and audit tables as text.
    async fn stored_text(&self) -> String {
        self.store
            .read(|conn| {
                let mut text = String::new();
                for table in ["config_jobs", "config_approvals", "audit_events"] {
                    let mut statement = conn.prepare(&format!("SELECT * FROM {table}"))?;
                    let columns = statement.column_count();
                    let mut rows = statement.query([])?;
                    while let Some(row) = rows.next()? {
                        for column in 0..columns {
                            let value: simi_store::rusqlite::types::Value = row.get(column)?;
                            text.push_str(&format!("{value:?}|"));
                        }
                        text.push('\n');
                    }
                }
                Ok::<_, simi_store::StoreError>(text)
            })
            .await
            .unwrap()
    }
}

async fn open_with(
    dir: TempDir,
    agent: Arc<FakeAgent>,
    vehicles: Arc<Vehicles>,
    timing: Timing,
) -> Gcs {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_config::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let profiles = Profiles::open(store.clone(), secrets).await.unwrap();
    let guard = ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock));
    let configs = VehicleConfigs::open(
        store.clone(),
        profiles.clone(),
        agent.clone(),
        guard,
        timing,
    )
    .await
    .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, profiles.routes())
        .nest(PREFIX, configs.routes())
        .into_parts();
    Gcs {
        router,
        store,
        configs,
        agent,
        vehicles,
        _dir: dir,
    }
}

/// A GCS whose vehicle 1 is paired, disarmed, and fresh.
async fn gcs() -> Gcs {
    let vehicles = Vehicles::new();
    vehicles.set(1, Armed::Disarmed);
    open_with(TempDir::new().unwrap(), FakeAgent::new(), vehicles, FAST).await
}

#[tokio::test]
async fn the_gcs_hashes_the_agents_document_to_the_agents_digest() {
    let gcs = gcs().await;
    let preview = gcs.preview(ADMIN).await;
    assert_eq!(preview["state"], "in_sync", "{preview}");
    assert_eq!(
        preview["actual"]["digest"],
        "edb839e32bbea3691237e00aad8eed36c0061ea48207836a19664bdb6fea6692",
        "the GCS computes the digest the drone wrote into config.json"
    );
    assert_eq!(preview["desired"]["digest"], preview["actual"]["digest"]);
    assert_eq!(preview["changes"], json!([]));

    let (status, refused) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::CONFLICT, Some("config_in_sync"))
    );

    gcs.agent.with(|state| state.digest = "0".repeat(64));
    let preview = gcs.preview(ADMIN).await;
    assert_eq!(preview["state"], "digest_mismatch", "{preview}");
    assert_eq!(preview["computed"], preview["actual"]["digest"]);
    assert!(
        preview["token"].is_null(),
        "nothing is pushed over a broken contract"
    );
}

#[tokio::test]
async fn a_push_is_applied_only_once_the_agent_reports_its_digest() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    let preview = gcs.preview(ADMIN).await;
    assert_eq!(preview["state"], "never_pushed", "{preview}");
    assert_eq!(
        preview["changes"],
        json!([{ "path": "vehicle.name", "actual": "SIM-1", "desired": "Survey-7" }])
    );
    assert_eq!(preview["live_only"], false);
    assert_eq!(preview["restart_units"][0], "dxsky-link");
    assert_eq!(preview["guard"], json!({ "allowed": true, "reason": null }));
    assert_eq!(
        preview["approval"]["required"], false,
        "admins push without approval"
    );

    let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(job["digest"], preview["desired"]["digest"]);
    assert_eq!(job["changed"], json!(["vehicle.name"]));

    let job = gcs.settled_job().await;
    assert_eq!(job["state"], "applied", "{job}");
    let received = gcs.agent.with(|state| state.received.clone());
    assert_eq!(received.len(), 1);
    assert!(received[0].restart && !received[0].dry_run);
    assert_eq!(received[0].document["vehicle"]["name"], "Survey-7");
    assert_eq!(
        gcs.agent.with(|state| state.digest.clone()),
        preview["desired"]["digest"].as_str().unwrap()
    );

    let after = gcs.preview(ADMIN).await;
    assert_eq!(after["state"], "in_sync", "{after}");
    assert_eq!(after["last_job"]["state"], "applied");
    let (status, status_view) = gcs.call(OPERATOR, "GET", "/vehicles/1/config", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(status_view["last_job"]["job_id"], job["job_id"]);
}

#[tokio::test]
async fn b_site_config_push() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    for (armed, reason) in [(Some(Armed::Armed), "armed"), (None, "armed_unknown")] {
        match armed {
            Some(armed) => gcs.vehicles.set(1, armed),
            None => gcs.vehicles.remove(1),
        }
        let preview = gcs.preview(ADMIN).await;
        assert_eq!(
            preview["guard"],
            json!({ "allowed": false, "reason": reason })
        );
        let (status, refused) = gcs.push(ADMIN, &preview["token"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "vehicle_armed");
        assert_eq!(refused["params"]["reason"], reason);
    }
    assert!(
        gcs.agent.with(|state| state.received.is_empty()),
        "nothing reached the vehicle"
    );

    gcs.vehicles.set(1, Armed::Disarmed);
    let preview = gcs.preview(ADMIN).await;
    let (status, _) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(gcs.settled_job().await["state"], "applied");
}

#[tokio::test]
async fn b_site_config_push_dry_run() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    gcs.vehicles.set(1, Armed::Armed);
    let preview = gcs.preview(ADMIN).await;
    let (status, refused) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/push",
            Some(json!({ "token": preview["token"], "dry_run": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "vehicle_armed");
    assert!(
        gcs.agent.with(|state| state.received.is_empty()),
        "a dry run reaches no armed vehicle"
    );

    gcs.vehicles.set(1, Armed::Disarmed);
    let preview = gcs.preview(ADMIN).await;
    let (status, _) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/push",
            Some(json!({ "token": preview["token"], "dry_run": true })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(gcs.settled_job().await["state"], "rehearsed");
}

#[tokio::test]
async fn b_airborne_keys_exception() {
    let vehicles = Vehicles::new();
    vehicles.set(1, Armed::Armed);
    let guard = ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock));
    let one = Sysid::new(1).unwrap();
    let paths = |list: &[&str]| list.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    for live in [
        &["ai.task_profile.revision"][..],
        &["payload.camera.hfov_deg", "ai.task_profile.body.top_k"],
    ] {
        assert_eq!(
            config_push_guard(&guard, one, &paths(live)),
            GuardDecision::Clear,
            "{live:?}"
        );
    }
    for blocked in [
        &[][..],
        &["vehicle.name"],
        &["ai.task_profile.revision", "vehicle.name"],
        &["payload.calibration"],
        &["rtk.ntrip.credential_ref"],
        &["ai"],
    ] {
        assert!(
            matches!(
                config_push_guard(&guard, one, &paths(blocked)),
                GuardDecision::Blocked(_)
            ),
            "{blocked:?}"
        );
    }
    vehicles.remove(1);
    assert_eq!(
        config_push_guard(&guard, one, &paths(&["ai.task_profile.revision"])),
        GuardDecision::Clear,
        "a live-only push passes even for a vehicle nobody hears"
    );

    let mut actual = DesiredConfig::from_json(&sitl_document()).unwrap();
    let mut with_ai = actual.clone();
    with_ai.ai = serde_json::from_value(json!({ "task_profile": {
        "profile_id": "0192f5a4-1111-7abc-8def-0123456789ab", "revision": 7,
        "body": { "classes": ["person"], "score_threshold": 0.35, "top_k": 100, "nms_iou": 0.45,
                  "max_hz": 5.0, "roi": null, "outputs": { "overlay": true, "record": true, "tracking": false } }
    }}))
    .unwrap();
    let added: Vec<String> = fleet_config::desired::changes(&actual, &with_ai)
        .into_iter()
        .map(|change| change.path)
        .collect();
    assert!(!added.is_empty());
    assert!(
        fleet_config::desired::live_only(&added),
        "adding an AI section is live: {added:?}"
    );
    assert_eq!(config_push_guard(&guard, one, &added), GuardDecision::Clear);
    actual.vehicle.name = "Other".to_owned();
    let mixed: Vec<String> = fleet_config::desired::changes(&actual, &with_ai)
        .into_iter()
        .map(|change| change.path)
        .collect();
    assert!(!fleet_config::desired::live_only(&mixed));
}

#[tokio::test]
async fn an_operators_push_needs_an_admins_approval_of_this_document() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    let preview = gcs.preview(OPERATOR).await;
    assert_eq!(
        preview["approval"],
        json!({ "required": true, "approved": false, "approved_by": null, "approved_at": null })
    );
    let (status, refused) = gcs.push(OPERATOR, &preview["token"]).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("config_approval_required"))
    );

    let (status, _) = gcs
        .call(
            OPERATOR,
            "POST",
            "/vehicles/1/config/approve",
            Some(json!({ "token": preview["token"] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only admins approve");
    let (status, approved) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/approve",
            Some(json!({ "token": preview["token"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["approved_by"], ADMIN);

    gcs.agent.rename("Survey-8");
    let changed = gcs.preview(OPERATOR).await;
    assert_ne!(changed["token"], preview["token"]);
    assert_eq!(
        changed["approval"]["approved"], false,
        "an approval is for one document"
    );
    let (status, stale) = gcs.push(OPERATOR, &preview["token"]).await;
    assert_eq!(
        (status, stale["code"].as_str()),
        (StatusCode::CONFLICT, Some("preview_stale"))
    );
    let (status, stale) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/approve",
            Some(json!({ "token": preview["token"] })),
        )
        .await;
    assert_eq!(
        (status, stale["code"].as_str()),
        (StatusCode::CONFLICT, Some("approval_stale"))
    );

    gcs.agent.rename("Survey-7");
    let again = gcs.preview(OPERATOR).await;
    assert_eq!(again["approval"]["approved"], true);
    let (status, job) = gcs.push(OPERATOR, &again["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(job["by"], OPERATOR);
    assert_eq!(gcs.settled_job().await["state"], "applied");

    let audit = gcs.stored_text().await;
    assert!(audit.contains("fleet.config.approve"), "{audit}");
    assert!(audit.contains("fleet.config.push"), "{audit}");
    assert!(
        audit.contains(preview["desired"]["digest"].as_str().unwrap()),
        "the approval names its digest"
    );
}

#[tokio::test]
async fn an_interrupted_push_ends_applied_not_applied_or_unknown() {
    let cases = [
        (
            Behavior::ApplyThenLose,
            json!({ "state": "applied", "restart_deferred": false }),
        ),
        (
            Behavior::LoseBeforeReceiving,
            json!({ "state": "not_applied", "reason": { "kind": "not_received" } }),
        ),
        (
            Behavior::Refuse("push_disabled"),
            json!({ "state": "not_applied", "reason": { "kind": "refused", "code": "push_disabled" } }),
        ),
        (
            Behavior::SucceedWithoutApplying,
            json!({ "state": "unknown", "reason": "digest_disagrees" }),
        ),
        (
            Behavior::RunForever,
            json!({ "state": "unknown", "reason": "timeout" }),
        ),
        (
            Behavior::TakeThenVanish,
            json!({ "state": "unknown", "reason": "agent_unreachable" }),
        ),
        (
            Behavior::ApplyThenForget,
            json!({ "state": "applied", "restart_deferred": false }),
        ),
        (
            Behavior::ApplyRestartDeferred,
            json!({ "state": "applied", "restart_deferred": true }),
        ),
        (
            Behavior::Fail("apply_rejected"),
            json!({ "state": "not_applied", "reason": { "kind": "failed", "code": "apply_rejected" } }),
        ),
        (
            Behavior::Fail("apply_failed"),
            json!({ "state": "not_applied", "reason": { "kind": "failed", "code": "apply_failed" } }),
        ),
        (
            Behavior::FailAfterWriting("apply_interrupted"),
            json!({ "state": "unknown", "reason": "changed_after_failure" }),
        ),
        (
            Behavior::Refuse("Bad code; DROP TABLE"),
            json!({ "state": "not_applied", "reason": { "kind": "refused", "code": "unrecognized" } }),
        ),
        (
            Behavior::Fail(
                "a_code_far_longer_than_any_code_the_drone_sends_and_still_only_word_characters_0123456789",
            ),
            json!({ "state": "not_applied", "reason": { "kind": "failed", "code": "unrecognized" } }),
        ),
    ];
    for (behavior, expected) in cases {
        let gcs = gcs().await;
        gcs.agent.rename("Survey-7");
        gcs.agent.with(|state| state.behavior = behavior);
        let preview = gcs.preview(ADMIN).await;
        let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{behavior:?}: {job}");
        let job = gcs.settled_job().await;
        let mut ended = json!({ "state": job["state"] });
        if let Some(reason) = job.get("reason") {
            ended["reason"] = reason.clone();
        }
        if expected.get("restart_deferred").is_some() {
            ended["restart_deferred"] = job["restart_deferred"].clone();
        }
        assert_eq!(ended, expected, "{behavior:?}: {job}");
    }
}

#[tokio::test]
async fn one_push_at_a_time_per_vehicle() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    gcs.agent
        .with(|state| state.behavior = Behavior::RunForever);
    let preview = gcs.preview(ADMIN).await;
    let (status, _) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, busy) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(
        (status, busy["code"].as_str()),
        (StatusCode::CONFLICT, Some("push_in_flight"))
    );
    assert_eq!(gcs.preview(ADMIN).await["state"], "pending");
    gcs.settled_job().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vehicle_is_free_once_its_job_shows_ended() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    gcs.agent
        .with(|state| state.behavior = Behavior::Refuse("push_disabled"));
    let preview = gcs.preview(ADMIN).await;
    for round in 0..20 {
        let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
        assert_eq!(status, StatusCode::ACCEPTED, "round {round}: {job}");
        assert_eq!(gcs.settled_job().await["state"], "not_applied");
    }
}

#[tokio::test]
async fn a_cancelled_push_frees_its_vehicle() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    let preview = gcs.preview(ADMIN).await;
    gcs.agent.with(|state| state.hang_reports = true);
    let cancelled = tokio::time::timeout(
        Duration::from_millis(100),
        gcs.push(ADMIN, &preview["token"]),
    )
    .await;
    assert!(cancelled.is_err(), "the push waits on the agent");
    gcs.agent.with(|state| state.hang_reports = false);
    let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(gcs.settled_job().await["state"], "applied");
}

#[tokio::test]
async fn a_push_is_not_sent_to_a_device_paired_after_the_preview() {
    let gcs = gcs().await;
    gcs.agent.rename("Survey-7");
    let preview = gcs.preview(ADMIN).await;
    gcs.agent.with(|state| state.repair_after_report = true);
    let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let job = gcs.settled_job().await;
    assert_eq!(job["state"], "not_applied", "{job}");
    assert_eq!(job["reason"]["kind"], "not_sent");
    assert!(gcs.agent.with(|state| state.received.is_empty()));
}

#[tokio::test]
async fn a_restarted_gcs_asks_the_agent_how_its_unfinished_jobs_ended() {
    let mut pushed = sitl_document();
    pushed["vehicle"]["name"] = json!("Survey-7");
    let cases = [
        ("applying", true, true, json!({ "state": "applied" })),
        ("applying", false, true, json!({ "state": "applied" })),
        (
            "applying",
            false,
            false,
            json!({ "state": "unknown", "reason": "record_lost" }),
        ),
        (
            "sending",
            false,
            false,
            json!({ "state": "not_applied", "reason": { "kind": "not_received" } }),
        ),
    ];
    for (saved, recorded, landed, expected) in cases {
        let dir = TempDir::new().unwrap();
        let agent = FakeAgent::new();
        let vehicles = Vehicles::new();
        vehicles.set(1, Armed::Disarmed);
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, fleet_config::MIGRATIONS])
            .await
            .unwrap();
        let digest = digest_of(&pushed);
        let from = digest_of(&sitl_document());
        let state = json!({ "state": saved }).to_string();
        store
            .write(simi_store::Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO config_jobs (job_id, sysid, request_id, digest, from_digest, \
                     dry_run, restart, changed_json, by_user, started_at, updated_at, state_json) \
                     VALUES ('job-1', 1, 'simi-req-1', ?1, ?2, 0, 1, '[\"vehicle.name\"]', \
                     'admin', 1, 1, ?3)",
                    simi_store::rusqlite::params![digest, from, state],
                )?;
                Ok::<_, simi_store::StoreError>(())
            })
            .await
            .unwrap();
        store.close().await.unwrap();
        agent.with(|state| {
            if landed {
                state.digest = digest_of(&pushed);
                state.document = pushed.clone();
            }
            if recorded {
                state
                    .jobs
                    .insert("simi-req-1".to_owned(), job_status("succeeded", None));
            }
        });

        let gcs = open_with(dir, agent, vehicles, FAST).await;
        let job = gcs.settled_job().await;
        assert_eq!(job["job_id"], "job-1");
        let mut ended = json!({ "state": job["state"] });
        if let Some(reason) = job.get("reason") {
            ended["reason"] = reason.clone();
        }
        assert_eq!(
            ended, expected,
            "{saved} recorded={recorded} landed={landed}: {job}"
        );
    }
}

#[tokio::test]
async fn only_secrets_the_gcs_composed_are_delivered() {
    let gcs = gcs().await;
    let (status, rtk) = gcs
        .call(
            ADMIN,
            "POST",
            "/rtk-profiles",
            Some(json!({ "name": "Other", "caster": "rtk.example.net", "mountpoint": "RTCM32",
                         "username": "surveyor", "password": { "action": "set", "value": PASSWORD } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rtk}");
    let (status, site) = gcs
        .call(
            ADMIN,
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Field", "rtk_required": true, "video_enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    gcs.call(
        ADMIN,
        "PUT",
        "/vehicles/1/site-profile",
        Some(json!({ "site_profile": site["id"] })),
    )
    .await;
    let stolen = format!("secret://rtk/{}", rtk["id"].as_str().unwrap());
    for named in [stolen.as_str(), "secret://rtk/nobody-holds-this"] {
        gcs.agent.with(|state| {
            state.document["rtk"] = json!({ "enabled": false, "profile_name": null, "ntrip": {
                "host": "own.caster", "port": 2101, "mount": "OWN", "user": "me", "credential_ref": named } });
            state.digest = digest_of(&state.document);
        });
        let preview = gcs.preview(ADMIN).await;
        assert_eq!(preview["state"], "never_pushed", "{named}: {preview}");
        assert_eq!(
            preview["secrets"],
            json!([]),
            "the vehicle's own reference is not the GCS's to fill"
        );
        assert_eq!(
            preview["desired"]["document"]["rtk"]["ntrip"]["credential_ref"],
            named
        );
    }
    gcs.agent.with(|state| {
        state.document["rtk"]["ntrip"]["credential_ref"] = json!(stolen);
        state.digest = digest_of(&state.document);
    });
    let preview = gcs.preview(ADMIN).await;
    let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(gcs.settled_job().await["state"], "applied");
    let received = gcs.agent.with(|state| state.received.clone());
    assert_eq!(received.len(), 1);
    assert!(
        received[0].secrets.is_empty(),
        "another profile's password never leaves the GCS: {:?}",
        received[0].secrets
    );
}

#[tokio::test]
async fn no_secret_reaches_a_response_the_database_or_the_audit() {
    let gcs = gcs().await;
    let (status, rtk) = gcs
        .call(
            ADMIN,
            "POST",
            "/rtk-profiles",
            Some(json!({ "name": "Base", "caster": "rtk.example.net", "mountpoint": "RTCM32",
                         "username": "surveyor", "password": { "action": "set", "value": PASSWORD } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rtk}");
    let (status, site) = gcs
        .call(
            ADMIN,
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Pier", "rtk_required": true, "rtk_profile": rtk["id"], "video_enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{site}");
    let (status, _) = gcs
        .call(
            ADMIN,
            "PUT",
            "/vehicles/1/site-profile",
            Some(json!({ "site_profile": site["id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let preview = gcs.preview(ADMIN).await;
    let reference = format!("secret://rtk/{}", rtk["id"].as_str().unwrap());
    assert_eq!(preview["state"], "never_pushed", "{preview}");
    assert_eq!(
        preview["desired"]["document"]["rtk"]["ntrip"]["credential_ref"],
        reference
    );
    assert_eq!(preview["desired"]["document"]["rtk"]["enabled"], true);
    assert_eq!(
        preview["secrets"],
        json!([{ "reference": reference, "desired_version": 1, "installed_version": null, "in_sync": false }])
    );
    let (status, job) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let settled = gcs.settled_job().await;
    assert_eq!(settled["state"], "applied", "{settled}");
    assert!(
        settled["changed"]
            .as_array()
            .unwrap()
            .contains(&json!("rtk.ntrip.credential_ref"))
    );

    let received = gcs.agent.with(|state| state.received.clone());
    assert_eq!(
        received[0].secrets,
        vec![(reference.clone(), PASSWORD.to_owned(), 1)],
        "the password goes beside the document"
    );
    let after = gcs.preview(ADMIN).await;
    assert_eq!(after["state"], "in_sync", "{after}");
    assert_eq!(after["secrets"][0]["in_sync"], true);

    let shown = [
        preview.to_string(),
        job.to_string(),
        settled.to_string(),
        after.to_string(),
        received[0].document.to_string(),
    ];
    for text in shown.iter().chain([&gcs.stored_text().await]) {
        assert!(!text.contains(PASSWORD), "{text}");
    }
}

#[tokio::test]
async fn a_container_takes_only_its_mutable_paths() {
    let gcs = gcs().await;
    gcs.agent.with(|state| {
        state.runtime = Some(json!({ "kind": "container", "mutable_paths": ["vehicle.name"] }));
    });
    gcs.agent.rename("Survey-7");
    let preview = gcs.preview(ADMIN).await;
    assert_eq!(preview["state"], "never_pushed", "{preview}");
    assert_eq!(
        preview["restart_units"],
        json!(["dxsky-agent", "dxsky-record"])
    );

    let (_, site) = gcs
        .call(
            ADMIN,
            "POST",
            "/site-profiles",
            Some(json!({ "name": "Pier", "rtk_required": false, "video_enabled": false })),
        )
        .await;
    gcs.agent.with(|state| {
        state.document["rtk"] = json!({ "enabled": true, "profile_name": null, "ntrip": {
            "host": "caster.local", "port": 2101, "mount": "RTCM3", "user": "", "credential_ref": null } });
    });
    gcs.agent
        .with(|state| state.digest = digest_of(&state.document));
    gcs.call(
        ADMIN,
        "PUT",
        "/vehicles/1/site-profile",
        Some(json!({ "site_profile": site["id"] })),
    )
    .await;
    let preview = gcs.preview(ADMIN).await;
    assert_eq!(preview["state"], "no_desired", "{preview}");
    assert_eq!(preview["reason"], "container_unsupported");
    assert_eq!(preview["paths"], json!(["rtk.enabled"]));
}

#[tokio::test]
async fn an_unpaired_or_silent_vehicle_has_no_preview() {
    let gcs = gcs().await;
    gcs.agent.with(|state| state.online = false);
    let (status, error) = gcs
        .call(ADMIN, "POST", "/vehicles/1/config/preview", None)
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("agent_unreachable"))
    );
    *gcs.agent.paired.lock().unwrap() = false;
    let (status, error) = gcs
        .call(ADMIN, "POST", "/vehicles/1/config/preview", None)
        .await;
    assert_eq!(
        (status, error["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("device_not_paired"))
    );
}

/// The connection wizard's link fields are the vehicle's own: a preview that names them shows
/// them as changes, the push that confirms it must name them too, and once applied the vehicle
/// keeps them without the GCS sending them again. This is the plan's end condition for G5-14:
/// the wizard preview, pushed, changes the link.
#[tokio::test]
async fn wizard_link_fields_reach_the_vehicle_through_the_push() {
    let gcs = gcs().await;
    let link = json!({ "network_kind": "vpn", "gcs_mode": "manual", "gcs_host": "10.8.0.1" });
    let (status, preview) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/preview",
            Some(json!({ "link": link })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["state"], "never_pushed", "{preview}");
    assert_eq!(
        preview["changes"],
        json!([
            { "path": "gcs.host", "actual": "127.0.0.1", "desired": "10.8.0.1" },
            { "path": "network.kind", "actual": "lan", "desired": "vpn" }
        ])
    );

    let (status, refused) = gcs.push(ADMIN, &preview["token"]).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a push without the link is another document: {refused}"
    );
    assert!(gcs.agent.with(|state| state.received.is_empty()));
    let (status, job) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/push",
            Some(json!({ "token": preview["token"], "link": link, "confirm_link_change": true })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(gcs.settled_job().await["state"], "applied");
    let received = gcs.agent.with(|state| state.received.clone());
    assert_eq!(received[0].document["gcs"]["host"], "10.8.0.1");
    assert_eq!(received[0].document["network"]["kind"], "vpn");

    let after = gcs.preview(ADMIN).await;
    assert_eq!(
        after["state"], "in_sync",
        "the vehicle keeps its link: {after}"
    );
}

#[tokio::test]
async fn a_link_the_vehicle_config_rejects_has_no_desired_document() {
    let gcs = gcs().await;
    let (status, preview) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/preview",
            Some(json!({ "link": { "gcs_host": "bad host!" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["state"], "no_desired", "{preview}");
    assert!(preview["token"].is_null());

    let (status, _) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/preview",
            Some(json!({ "link": { "gcs_port": 1 } })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A wrong `gcs.*` or `network.kind` cuts the GCS off, and appendix B then refuses every push
/// that could undo it. The preview says so, and the push must confirm it in so many words.
#[tokio::test]
async fn link_change_requires_reconfirm() {
    let gcs = gcs().await;
    let link = json!({ "network_kind": "vpn", "gcs_mode": "manual", "gcs_host": "10.8.0.1" });
    let (status, preview) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/preview",
            Some(json!({ "link": link })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(
        preview["warnings"],
        json!(["link_change_may_disconnect"]),
        "{preview}"
    );

    for confirm in [None, Some(false)] {
        let mut body = json!({ "token": preview["token"], "link": link });
        if let Some(confirm) = confirm {
            body["confirm_link_change"] = json!(confirm);
        }
        let (status, refused) = gcs
            .call(ADMIN, "POST", "/vehicles/1/config/push", Some(body))
            .await;
        assert_eq!(
            (status, refused["code"].as_str()),
            (StatusCode::CONFLICT, Some("link_change_unconfirmed")),
            "{refused}"
        );
    }
    assert!(gcs.agent.with(|state| state.received.is_empty()));

    let (status, job) = gcs
        .call(
            ADMIN,
            "POST",
            "/vehicles/1/config/push",
            Some(json!({ "token": preview["token"], "link": link, "confirm_link_change": true })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(gcs.settled_job().await["state"], "applied");

    let after = gcs.preview(ADMIN).await;
    assert_eq!(
        after["warnings"],
        json!([]),
        "nothing of the link changes now"
    );
}

/// The config preview takes `link` from any caller, not only the wizard, so it refuses an
/// address that is the vehicle itself.
#[tokio::test]
async fn loopback_gcs_host_refused() {
    let gcs = gcs().await;
    for host in [
        "127.0.0.1",
        "127.0.0.1.",
        "localhost",
        "LOCALHOST.",
        "drone.localhost",
        "localhost.localdomain",
        "ip6-localhost",
        "ip6-loopback",
        "::1",
        "[::1]",
        "::ffff:127.0.0.1",
        "0.0.0.0",
        "::",
        // The resolver on the vehicle reads these as 127.0.0.1 or 0.0.0.0.
        "2130706433",
        "0x7f000001",
        "127.1",
        "017700000001",
        "127.0.0.01",
        "0",
        "localhost6",
        // The vehicle dials IPv4 only, to one host, from a config line it renders.
        "fe80::1",
        "[2001:db8::1]",
        "255.255.255.255",
        "224.0.0.1",
        "0.1.2.3",
        "",
        ".",
        "gcs 1",
        "gcs\0",
        "\u{ff11}\u{ff10}.8.0.1",
        "fe80::1%eth0",
    ] {
        let (status, preview) = gcs
            .call(
                ADMIN,
                "POST",
                "/vehicles/1/config/preview",
                Some(json!({ "link": { "gcs_mode": "manual", "gcs_host": host } })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["state"], "no_desired", "{host}: {preview}");
        assert_eq!(preview["field"], "gcs.host", "{host}: {preview}");
        assert!(preview["token"].is_null());
    }
}

/// The vehicle gets the address in the form the GCS checked, not as it was typed.
#[tokio::test]
async fn the_gcs_host_reaches_the_vehicle_in_canonical_form() {
    let gcs = gcs().await;
    for (host, canonical) in [
        ("10.8.0.1.", "10.8.0.1"),
        ("[::ffff:10.8.0.1]", "10.8.0.1"),
        (" GCS-1.vpn. ", "gcs-1.vpn"),
    ] {
        let (status, preview) = gcs
            .call(
                ADMIN,
                "POST",
                "/vehicles/1/config/preview",
                Some(json!({ "link": { "gcs_mode": "manual", "gcs_host": host } })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(
            preview["changes"][0],
            json!({ "path": "gcs.host", "actual": "127.0.0.1", "desired": canonical }),
            "{host:?}: {preview}"
        );
    }
}
