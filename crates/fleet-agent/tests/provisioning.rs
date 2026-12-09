//! The companion provisioning preview over HTTP (spec FLT-26, appendix B
//! `CompanionProvisioning`).

mod support;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_agent::provisioning::{
    self as provisioning, CAPABILITIES_PATH, JOBS_PATH, PREVIEW_PATH, ProvisioningError,
    ProvisioningRequest,
};
use fleet_agent::{FleetAgent, PairedAgent, PairedAgents, PairedDevice, RegistryUnavailable};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::Store;
use support::{Keys, Reply, serve};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt as _;

const SYSID: u8 = 7;

struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers.get("x-test-actor").map(|_| Actor::User {
            id: 1,
            username: "operator".to_owned(),
            role: Role::Operator,
        });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Registry(HashMap<u8, PairedAgent>);

impl PairedAgents for Registry {
    fn paired_device(&self, sysid: Sysid) -> BoxFuture<'_, Option<PairedDevice>> {
        let found = self.0.get(&sysid.get()).map(|agent| PairedDevice {
            agent: agent.clone(),
            key_change: None,
        });
        Box::pin(async move { found })
    }

    fn acknowledge_key_change(
        &self,
        _: Sysid,
        _: String,
    ) -> BoxFuture<'_, Result<bool, RegistryUnavailable>> {
        Box::pin(async move { Ok(false) })
    }
}

/// The fleet as appendix B reads it, heartbeating so an armed sample stays fresh.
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

    fn set(&self, id: u8, armed: Option<Armed>) {
        match armed {
            Some(armed) => self.armed.lock().unwrap().insert(id, armed),
            None => self.armed.lock().unwrap().remove(&id),
        };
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
                let alive = LinkState::Alive {
                    route: RouteSummary {
                        link: LinkId::new(1),
                        autopilot_component: 1,
                        priority: Priority(10),
                        signed: false,
                    },
                    last_heartbeat: now,
                };
                let vehicle = VehicleSnapshot {
                    armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
                    ..VehicleSnapshot::unobserved(
                        sysid,
                        VehicleOrigin::Real,
                        alive,
                        IdentityState::Ok,
                        Availabilities::from_fn(|_| Availability::Allowed),
                        now,
                    )
                };
                (sysid, Arc::new(vehicle))
            })
            .collect();
        self.fleet.send_replace(Arc::new(fleet));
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

struct Server {
    router: Router,
    vehicles: Arc<Vehicles>,
    _dir: TempDir,
}

async fn open(paired: HashMap<u8, PairedAgent>) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let agent = FleetAgent::open(
        &dir.path().join("gcs-identity.key"),
        Arc::new(Registry(paired)),
    )
    .unwrap();
    let vehicles = Vehicles::new();
    vehicles.set(SYSID, Some(Armed::Disarmed));
    let guard = ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock));
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(FakeAuth)))
        .nest("/api/fleet/v1", agent.provisioning_routes(guard))
        .into_parts();
    Server {
        router,
        vehicles,
        _dir: dir,
    }
}

async fn preview(router: &Router, request: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/fleet/v1/vehicles/{SYSID}/provisioning/preview"
            ))
            .header(header::HOST, "localhost")
            .header("x-test-actor", "operator")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(request.to_string()))
            .unwrap(),
        )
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

fn capabilities() -> Value {
    json!({
        "agent_version": "2026.12.1",
        "capabilities": ["wifi_profile", "link", "ntrip", "ai_deploy"],
        "profile_refs": { "wifi_profile": ["field-wifi"] },
        "services": ["link", "ntrip"],
        "vehicle": { "sysid": 7, "autopilot": "px4", "camera_lens": "stub" }
    })
}

fn planned() -> Value {
    json!({
        "ready": true,
        "changes": [
            { "kind": "network", "capability": "wifi_profile", "reference": "field-wifi", "summary": "bring up field-wifi" },
            { "kind": "service", "capability": "link", "reference": "link", "summary": "restart dxsky-link" }
        ],
        "errors": [],
        "reboot_required": false
    })
}

/// A drone agent that answers capabilities and the dry run, signed, or refuses the dry run.
async fn drone(seed: u8, preview_reply: (u16, Value)) -> (support::FakeAgent, Keys) {
    let keys = Keys::new(seed);
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        let (status, body) = if request.target == CAPABILITIES_PATH {
            (200, capabilities())
        } else {
            preview_reply.clone()
        };
        Reply::json(status, &body).signed(&key, &device_id, request)
    })
    .await;
    (agent, keys)
}

fn wifi_and_link() -> Value {
    json!({ "profile_refs": { "wifi_profile": "field-wifi" }, "services": ["link"] })
}

#[tokio::test]
async fn the_preview_shows_what_the_agent_offers_and_plans() {
    let (agent, keys) = drone(1, (200, planned())).await;
    let server = open(HashMap::from([(SYSID, agent.paired(&keys))])).await;

    let (status, body) = preview(&server.router, wifi_and_link()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["offered"],
        json!({
            "agent_version": "2026.12.1",
            "profile_refs": { "wifi_profile": ["field-wifi"] },
            "services": ["link", "ntrip"]
        }),
        "the service list is the agent's own"
    );
    assert_eq!(body["ready"], true);
    assert_eq!(body["changes"], planned()["changes"]);
    let received = agent.received();
    assert_eq!(received.len(), 2);
    let asked = received.iter().find(|r| r.target == PREVIEW_PATH).unwrap();
    let sent: Value = serde_json::from_slice(&asked.body).unwrap();
    assert_eq!(sent["vehicle_id"], SYSID);
    assert_eq!(sent["services"], json!(["link"]));
    assert_eq!(
        sent["profile_refs"],
        json!({ "wifi_profile": "field-wifi" })
    );
}

#[tokio::test]
async fn what_the_agent_does_not_offer_is_refused_before_asking() {
    let (agent, keys) = drone(1, (200, planned())).await;
    let server = open(HashMap::from([(SYSID, agent.paired(&keys))])).await;
    for (request, capability) in [
        (json!({ "services": ["mavros"] }), "mavros"),
        (
            json!({ "profile_refs": { "wifi_profile": "other" } }),
            "wifi_profile",
        ),
        (json!({ "profile_refs": { "vpn": "office" } }), "vpn"),
    ] {
        let (status, body) = preview(&server.router, request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "capability_missing");
        assert_eq!(body["params"]["capability"], capability);
    }
    assert!(
        agent
            .received()
            .iter()
            .all(|r| r.target == CAPABILITIES_PATH)
    );
}

#[tokio::test]
async fn the_preview_is_refused_unless_the_vehicle_is_seen_disarmed() {
    let (agent, keys) = drone(1, (200, planned())).await;
    let server = open(HashMap::from([(SYSID, agent.paired(&keys))])).await;
    for (armed, code, reason) in [
        (Some(Armed::Armed), "vehicle_armed", "armed"),
        (None, "telemetry_stale", "armed_unknown"),
    ] {
        server.vehicles.set(SYSID, armed);
        let (status, body) = preview(&server.router, wifi_and_link()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["params"]["reason"], reason);
    }
    assert!(agent.received().is_empty(), "the agent was not asked");
}

#[tokio::test]
async fn failures_name_their_kind() {
    let (agent, keys) = drone(1, (422, json!({ "detail": "unknown_profile" }))).await;
    let server = open(HashMap::from([(SYSID, agent.paired(&keys))])).await;
    let (status, body) = preview(&server.router, wifi_and_link()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "companion_refused");
    assert_eq!(
        body["params"],
        json!({ "status": 422, "agent_code": "unknown_profile" })
    );

    let (other, _) = drone(2, (200, planned())).await;
    let server = open(HashMap::from([(SYSID, other.paired(&keys))])).await;
    let (status, body) = preview(&server.router, wifi_and_link()).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_GATEWAY, Some("companion_unverified")),
        "another device's key is a forgery: {body}"
    );

    let server = open(HashMap::new()).await;
    let (status, body) = preview(&server.router, wifi_and_link()).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("device_not_paired"))
    );
}

/// The agent took the job and its answer carries another key's signature. The answer is
/// `CompanionUnverified`, and the request has reached the agent, so the caller cannot treat it
/// as never sent.
#[tokio::test]
async fn a_forged_job_answer_comes_after_the_request_reached_the_agent() {
    let keys = Keys::new(1);
    let forger = Keys::new(9);
    let (key, forged) = (keys.signing.clone(), forger.signing.clone());
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        if request.target == CAPABILITIES_PATH {
            Reply::json(200, &capabilities()).signed(&key, &device_id, request)
        } else {
            let job = json!({ "job_id": "abc123", "status": "running" });
            Reply::json(202, &job).signed(&forged, &device_id, request)
        }
    })
    .await;
    let dir = TempDir::new().unwrap();
    let fleet = FleetAgent::open(
        &dir.path().join("gcs-identity.key"),
        Arc::new(Registry(HashMap::new())),
    )
    .unwrap();
    let client = fleet.client(agent.paired(&keys));
    let request = ProvisioningRequest {
        profile_refs: BTreeMap::from([("wifi_profile".to_owned(), "field-wifi".to_owned())]),
        services: vec!["link".to_owned()],
    };

    let started = provisioning::start(&client, SYSID, "simi-1", &request).await;
    assert_eq!(started, Err(ProvisioningError::CompanionUnverified));
    assert!(
        agent.received().iter().any(|r| r.target == JOBS_PATH),
        "the job request went out before the forged answer came back"
    );

    let polled = provisioning::job(&client, "abc123").await;
    assert_eq!(polled, Err(ProvisioningError::CompanionUnverified));
}

/// An answer over the size limit is never read, so it never proves the paired key. It has its own
/// code, which the GCS treats like a forgery.
#[tokio::test]
async fn an_oversized_job_answer_is_its_own_failure() {
    let keys = Keys::new(1);
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        let job = json!({ "job_id": "abc123", "status": "running", "pad": "x".repeat(5 << 20) });
        Reply::json(200, &job).signed(&key, &device_id, request)
    })
    .await;
    let dir = TempDir::new().unwrap();
    let fleet = FleetAgent::open(
        &dir.path().join("gcs-identity.key"),
        Arc::new(Registry(HashMap::new())),
    )
    .unwrap();
    let client = fleet.client(agent.paired(&keys));

    let polled = provisioning::job(&client, "abc123").await;
    assert_eq!(polled, Err(ProvisioningError::CompanionAnswerTooLarge));
}
