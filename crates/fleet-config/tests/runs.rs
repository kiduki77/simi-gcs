//! Runs over HTTP: profile fan-out to the vehicles at a site, one at a time, stopping at the
//! first failure (spec FLT-20, appendix B `ProfileFanOut`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_config::{
    AgentAnswer, Companion, Companions, OutgoingJob, Profiles, RunState, Runs, SendFailure, Timing,
    Unreachable, VehicleConfigs,
};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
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

fn document(sysid: u8) -> Value {
    json!({
        "schema_version": 1,
        "revision": 1,
        "digest": "edb839e32bbea3691237e00aad8eed36c0061ea48207836a19664bdb6fea6692",
        "vehicle": { "sysid": sysid, "name": format!("SIM-{sysid}"), "autopilot": "px4" },
        "fc": { "device": null, "baud": 921600 },
        "network": { "kind": "lan", "interface": null },
        "gcs": { "mode": "manual", "host": "127.0.0.1", "link_port": 14550, "discovery_port": 14549 },
        "video": { "enabled": false, "camera": "none", "camera_host": null, "rtsp_ingest_base": null },
        "rtk": { "enabled": false, "ntrip": null, "profile_name": null },
        "agent": { "port": 8765, "bind": "127.0.0.1" },
        "setup": { "mode": "simple", "completed_steps": [], "completed_at": null }
    })
}

fn digest_of(document: &Value) -> String {
    ConfigDigest::of(&DesiredConfig::from_json(document).unwrap())
        .unwrap()
        .to_string()
}

fn answer(status: u16, body: &Value) -> AgentAnswer {
    AgentAnswer {
        status,
        body: body.to_string().into_bytes(),
    }
}

fn job_status(status: &str) -> Value {
    json!({ "job_id": "agent-job", "status": status, "result": null, "error": null })
}

/// One companion: its document, the jobs it took, and whether it refuses pushes.
struct Agent {
    document: Value,
    jobs: BTreeMap<String, Value>,
    received: usize,
    refuse: bool,
}

/// Paired companions by sysid, each applying pushes as the drone does.
#[derive(Default)]
struct Agents(Mutex<BTreeMap<u8, Agent>>);

impl Agents {
    fn pair(&self, sysid: u8) {
        self.0.lock().unwrap().insert(
            sysid,
            Agent {
                document: document(sysid),
                jobs: BTreeMap::new(),
                received: 0,
                refuse: false,
            },
        );
    }

    fn refuse(&self, sysid: u8) {
        self.0.lock().unwrap().get_mut(&sysid).unwrap().refuse = true;
    }

    fn received(&self, sysid: u8) -> usize {
        self.0.lock().unwrap()[&sysid].received
    }

    fn name(&self, sysid: u8) -> String {
        self.0.lock().unwrap()[&sysid].document["vehicle"]["name"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

impl Companions for Agents {
    fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>> {
        let found = self
            .0
            .lock()
            .unwrap()
            .contains_key(&sysid.get())
            .then(|| Companion {
                device_id: format!("dev-{}", sysid.get()),
                keys: "pk/ek/1".to_owned(),
                name: format!("drone-{}", sysid.get()),
            });
        Box::pin(async move { found })
    }

    fn get(&self, sysid: Sysid, path: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>> {
        let agents = self.0.lock().unwrap();
        let agent = &agents[&sysid.get()];
        let answered = if path == "/api/v1/config" {
            Ok(answer(
                200,
                &json!({
                    "digest": digest_of(&agent.document),
                    "document": agent.document,
                    "document_error": null,
                    "secrets_meta": {},
                    "push_enabled": true,
                    "runtime": null,
                }),
            ))
        } else {
            let request = path.strip_prefix("/api/v1/config/requests/").unwrap();
            Ok(match agent.jobs.get(request) {
                Some(status) => answer(200, status),
                None => answer(404, &json!({ "detail": { "code": "job_not_found" } })),
            })
        };
        Box::pin(async move { answered })
    }

    fn create_job(
        &self,
        sysid: Sysid,
        job: OutgoingJob,
    ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>> {
        let mut agents = self.0.lock().unwrap();
        let agent = agents.get_mut(&sysid.get()).unwrap();
        agent.received += 1;
        let answered = if agent.refuse {
            Ok(answer(409, &json!({ "detail": { "code": "not_allowed" } })))
        } else {
            agent.document = job.document.clone();
            let succeeded = job_status("succeeded");
            agent.jobs.insert(job.request_id.clone(), succeeded.clone());
            Ok(answer(202, &succeeded))
        };
        Box::pin(async move { answered })
    }

    fn secret_digest(&self, reference: &str, value: &Secret) -> String {
        format!("sha:{reference}:{}", value.expose().len())
    }
}

/// The fleet as appendix B reads it.
struct Vehicles(watch::Sender<FleetSnapshot>);

impl Vehicles {
    fn set(&self, id: u8, armed: Armed) {
        let now = Stamp::now();
        let sysid = Sysid::new(id).unwrap();
        let vehicle = VehicleSnapshot {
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
        };
        self.0.send_modify(|fleet| {
            let mut next: BTreeMap<_, _> = (**fleet).clone();
            next.insert(sysid, Arc::new(vehicle));
            *fleet = Arc::new(next);
        });
    }

    fn forget(&self, id: u8) {
        self.0.send_modify(|fleet| {
            let mut next: BTreeMap<_, _> = (**fleet).clone();
            next.remove(&Sysid::new(id).unwrap());
            *fleet = Arc::new(next);
        });
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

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
    runs: Runs,
    agents: Arc<Agents>,
    vehicles: Arc<Vehicles>,
    dir: TempDir,
}

impl Gcs {
    async fn open(dir: TempDir, agents: Arc<Agents>, vehicles: Arc<Vehicles>) -> Gcs {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, fleet_config::MIGRATIONS])
            .await
            .unwrap();
        let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let profiles = Profiles::open(store.clone(), secrets).await.unwrap();
        let guard = ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock));
        let configs =
            VehicleConfigs::open(store.clone(), profiles.clone(), agents.clone(), guard, FAST)
                .await
                .unwrap();
        let runs = Runs::open(store.clone(), configs.clone(), profiles.clone())
            .await
            .unwrap();
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, profiles.routes())
            .nest(PREFIX, configs.routes())
            .nest(PREFIX, runs.routes())
            .into_parts();
        Gcs {
            router,
            store,
            runs,
            agents,
            vehicles,
            dir,
        }
    }

    /// The same GCS after a restart.
    async fn restart(self) -> Gcs {
        self.store.clone().close().await.unwrap();
        let Gcs {
            router,
            store,
            runs,
            agents,
            vehicles,
            dir,
        } = self;
        drop((router, store, runs));
        Gcs::open(dir, agents, vehicles).await
    }

    /// Vehicles 1, 2 and 3 paired at one site, disarmed and fresh. Returns the site id.
    async fn with_site() -> (Gcs, Value) {
        let agents = Arc::new(Agents::default());
        let vehicles = Arc::new(Vehicles(watch::channel(FleetSnapshot::default()).0));
        for sysid in [1, 2, 3] {
            agents.pair(sysid);
            vehicles.set(sysid, Armed::Disarmed);
        }
        let gcs = Gcs::open(TempDir::new().unwrap(), agents, vehicles).await;
        let (status, site) = gcs
            .call(
                ADMIN,
                "POST",
                "/site-profiles",
                Some(json!({ "name": "Field", "video_enabled": false })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        for sysid in [1, 2, 3] {
            let (status, body) = gcs
                .call(
                    ADMIN,
                    "PUT",
                    &format!("/vehicles/{sysid}/site-profile"),
                    Some(json!({ "site_profile": site["id"] })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        (gcs, site["id"].clone())
    }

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

    async fn preview(&self, site: &Value) -> Value {
        let (status, preview) = self
            .call(
                OPERATOR,
                "POST",
                "/runs/preview",
                Some(json!({ "kind": "site_profile_push", "site_profile": site })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    async fn start(&self, plan: &Value) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            "/runs",
            Some(json!({ "plan_id": plan["plan_id"] })),
        )
        .await
    }

    /// The run once it ends, as `GET /runs/{id}` shows it.
    async fn ended(&self, run: &Value) -> Value {
        let mut latest = self.runs.subscribe();
        let id = run["run_id"].as_str().unwrap().to_owned();
        tokio::time::timeout(
            Duration::from_secs(10),
            latest.wait_for(|run| {
                run.as_ref()
                    .is_some_and(|run| run.run_id == id && run.state != RunState::Running)
            }),
        )
        .await
        .expect("the run ends")
        .unwrap();
        let (status, run) = self
            .call(OPERATOR, "GET", &format!("/runs/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        run
    }

    async fn audit_params(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT params_json FROM audit_events WHERE kind = ?1")?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .map(|text| serde_json::from_str(&text.unwrap()).unwrap())
                    .collect();
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

fn verdicts(preview: &Value) -> Vec<(u64, String)> {
    preview["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| {
            let verdict = match target["verdict"].as_str().unwrap() {
                "included" => "included".to_owned(),
                _ => target["reason"].as_str().unwrap().to_owned(),
            };
            (target["sysid"].as_u64().unwrap(), verdict)
        })
        .collect()
}

fn outcomes(run: &Value) -> Vec<(u64, String)> {
    run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            let outcome = step["outcome"].as_str().unwrap();
            let shown = match step["code"].as_str() {
                Some(code) => format!("{outcome}:{code}"),
                None => outcome.to_owned(),
            };
            (step["sysid"].as_u64().unwrap(), shown)
        })
        .collect()
}

/// Appendix B `ProfileFanOut`: a vehicle that is armed, or whose armed state the GCS does not
/// know, is left out of the preview and never pushed. One that stops being clear after the
/// preview fails its step before anything is sent.
#[tokio::test]
async fn b_site_profile_fan_out() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.vehicles.set(2, Armed::Armed);
    gcs.vehicles.forget(3);
    let preview = gcs.preview(&site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "armed".to_owned()),
            (3, "armed_unknown".to_owned())
        ],
        "unknown blocks, as armed does: {preview}"
    );
    assert_eq!(preview["targets"][0]["changed"], json!(["vehicle.name"]));
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = gcs.ended(&run).await;
    assert_eq!(run["state"], "succeeded", "{run}");
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())]);
    assert_eq!(gcs.agents.name(1), "drone-1", "the push landed");
    assert_eq!((gcs.agents.received(2), gcs.agents.received(3)), (0, 0));

    for sysid in [1, 2, 3] {
        gcs.agents.pair(sysid);
        gcs.vehicles.set(sysid, Armed::Disarmed);
    }
    let preview = gcs.preview(&site).await;
    assert_eq!(verdicts(&preview).len(), 3);
    gcs.vehicles.forget(1);
    let (status, refused) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "plan_stale");
    assert_eq!(refused["params"]["removed"], json!([1]));

    gcs.vehicles.set(1, Armed::Disarmed);
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the plan survives a stale start: {run}"
    );
    gcs.vehicles.set(2, Armed::Armed);
    let run = gcs.ended(&run).await;
    let steps = outcomes(&run);
    assert_eq!(steps[0], (1, "succeeded".to_owned()), "{run}");
    assert_eq!(steps[1], (2, "failed:vehicle_armed".to_owned()), "{run}");
    assert_eq!(
        gcs.agents.received(2),
        0,
        "re-checked right before the push"
    );
    let rows = gcs.audit_params("fleet.run.start").await;
    assert_eq!(rows.len(), 2, "one row per started run");
    for row in rows {
        assert!(
            row["sysids"].is_array(),
            "the run's audit row names its vehicles: {row}"
        );
    }
}

/// A run goes one vehicle at a time and stops at the first step that fails. The vehicles after
/// it are never pushed, and the run with every step stays in `gcs.db` across a restart.
#[tokio::test]
async fn run_stops_on_first_failure() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.refuse(2);
    let preview = gcs.preview(&site).await;
    assert_eq!(
        verdicts(&preview),
        [1, 2, 3].map(|sysid| (sysid, "included".to_owned()))
    );
    let (status, refused) = gcs
        .call(
            OPERATOR,
            "POST",
            "/runs",
            Some(json!({ "plan_id": preview["plan_id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "admins apply: {refused}");
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let (status, again) = gcs.start(&preview).await;
    assert_eq!(
        (status, again["code"].as_str()),
        (StatusCode::CONFLICT, Some("plan_expired")),
        "a plan starts once"
    );
    let ended = gcs.ended(&run).await;
    assert_eq!(ended["state"], "failed");
    assert_eq!(
        outcomes(&ended),
        [
            (1, "succeeded".to_owned()),
            (2, "failed:agent_refused".to_owned()),
            (3, "not_started".to_owned())
        ]
    );
    assert_eq!(
        gcs.agents.received(3),
        0,
        "nothing after the failure is sent"
    );
    assert!(
        ended["steps"][1]["job_id"].is_string(),
        "the step names its config job"
    );
    let (status, stop) = gcs
        .call(
            ADMIN,
            "POST",
            &format!("/runs/{}/stop", run["run_id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(
        (status, stop["code"].as_str()),
        (StatusCode::CONFLICT, Some("run_finished"))
    );

    let reopened = gcs.restart().await;
    let (status, list) = reopened.call(OPERATOR, "GET", "/runs", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["runs"][0], ended, "the run is kept as it ended");
}

/// A run the GCS stopped in the middle of is `interrupted` after a restart, and the step under
/// way is `unknown`. Nothing is pushed again.
#[tokio::test]
async fn an_interrupted_run_is_not_resumed() {
    let (gcs, site) = Gcs::with_site().await;
    let kind = json!({ "kind": "site_profile_push", "site_profile": site }).to_string();
    gcs.store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO runs (run_id, kind_json, by_user, started_at, updated_at, state) \
                 VALUES ('cut', ?1, 'admin', 1, 1, 'running')",
                [kind],
            )?;
            for (seq, sysid, outcome) in [(0, 1, "succeeded"), (1, 2, "running"), (2, 3, "pending")]
            {
                tx.execute(
                    "INSERT INTO run_steps (run_id, seq, sysid, outcome_json, updated_at) \
                     VALUES ('cut', ?1, ?2, ?3, 1)",
                    simi_store::rusqlite::params![
                        seq,
                        sysid,
                        json!({ "outcome": outcome }).to_string()
                    ],
                )?;
            }
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
    let reopened = gcs.restart().await;
    let (status, run) = reopened.call(OPERATOR, "GET", "/runs/cut", None).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["state"], "interrupted");
    assert_eq!(
        outcomes(&run),
        [
            (1, "succeeded".to_owned()),
            (2, "unknown:interrupted".to_owned()),
            (3, "not_started".to_owned())
        ]
    );
    assert_eq!(
        [1, 2, 3].map(|sysid| reopened.agents.received(sysid)),
        [0, 0, 0]
    );
}
