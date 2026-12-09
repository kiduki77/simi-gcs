//! Unpairing a device and deleting a vehicle over HTTP, behind appendix B's guard, against a
//! fake fleet state and fake drone agents.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use catalog_api::{
    CatalogFuture, CatalogRead, CatalogUnavailable, PartDetail, PartKind, PartRef, PartSpec,
    PartSummary,
};
use fleet_registry::{AgentNotice, Device, DeviceUnpairing, Payloads, Registry, Removal};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, FleetSnapshot, Fresh, IdentityState, LinkId, LinkState,
    RouteSummary, Stamp, Sysid, SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::{self, OptionalExtension};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";
const DEVICE: &str = "dx-ALPHA0000000000001";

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

/// `cam` revision 1 is a payload.
struct FakeCatalog;

impl CatalogRead for FakeCatalog {
    fn parts(
        &self,
        _: Option<PartKind>,
    ) -> CatalogFuture<'_, Result<Vec<PartSummary>, CatalogUnavailable>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn resolve(
        &self,
        part: PartRef,
    ) -> CatalogFuture<'_, Result<Option<PartDetail>, CatalogUnavailable>> {
        let detail = (part.id.as_str() == "cam" && part.revision == 1).then(|| PartDetail {
            summary: PartSummary {
                part,
                vendor: "Simi Test".into(),
                model_name: "Test".into(),
                spec: PartSpec::MiscPayload,
                has_photo: false,
                shipped_update_available: false,
            },
            source_urls: Vec::new(),
            note: None,
            items: serde_json::Map::new(),
        });
        Box::pin(async move { Ok(detail) })
    }
}

/// The fleet as the guard reads it. A sysid with no snapshot is one the core does not know.
struct Vehicles(watch::Sender<FleetSnapshot>);

impl Vehicles {
    /// Live, and seen as `armed` just now.
    fn set(&self, id: u8, armed: Armed) {
        self.observe(id, armed, Duration::ZERO, true);
    }

    /// Live, but last seen disarmed longer ago than the guard trusts.
    fn stale(&self, id: u8) {
        self.observe(id, Armed::Disarmed, Duration::from_secs(10), true);
    }

    /// Last seen disarmed when its link went down: powered off, or out of range.
    fn lost(&self, id: u8) {
        self.observe(id, Armed::Disarmed, Duration::from_secs(10), false);
    }

    fn observe(&self, id: u8, armed: Armed, ago: Duration, alive: bool) {
        let now = Stamp::now();
        let seen = Stamp {
            wall: now.wall - ago,
            mono: now.mono - ago,
        };
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: ops_api::Priority(10),
            signed: false,
        };
        let link = if alive {
            LinkState::Alive {
                route,
                last_heartbeat: now,
            }
        } else {
            LinkState::Lost {
                since: seen,
                last_route: route,
            }
        };
        let sysid = Sysid::new(id).unwrap();
        let vehicle = VehicleSnapshot {
            armed: Fresh::observed((armed, ArmedBasis::Telemetry), seen),
            ..VehicleSnapshot::unobserved(
                sysid,
                VehicleOrigin::Real,
                link,
                IdentityState::Ok,
                ops_api::Availabilities::from_fn(|_| ops_api::Availability::Allowed),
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

/// Drone agents that answer an unpair with `answer`, and the device ids they were asked for.
struct Agents {
    answer: Mutex<AgentNotice>,
    told: Mutex<Vec<String>>,
}

impl DeviceUnpairing for Agents {
    fn unpair<'a>(&'a self, device: &'a Device) -> BoxFuture<'a, AgentNotice> {
        self.told.lock().unwrap().push(device.device_id.clone());
        let answer = *self.answer.lock().unwrap();
        Box::pin(async move { answer })
    }
}

struct Server {
    router: Router,
    registry: Registry,
    store: Store,
    vehicles: Arc<Vehicles>,
    agents: Arc<Agents>,
    /// The site release fails after its own write, to break a delete midway.
    break_site_release: Arc<AtomicBool>,
    _dir: TempDir,
}

/// A database where `DEVICE` is paired as sysid 3, and a `test_sites` table standing in for
/// another domain's per-vehicle rows.
async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TABLE test_sites (sysid INTEGER PRIMARY KEY, site TEXT NOT NULL);
                 INSERT INTO devices (device_id, public_key, address, sysid, encryption_key,
                     encryption_key_epoch, paired_at)
                 VALUES ('dx-ALPHA0000000000001', 'pub-a', '10.0.0.3:8443', 3, 'enc-a', 1, 1);",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let vehicles = Arc::new(Vehicles(watch::channel(FleetSnapshot::default()).0));
    let agents = Arc::new(Agents {
        answer: Mutex::new(AgentNotice::Forgotten),
        told: Mutex::new(Vec::new()),
    });
    let break_site_release = Arc::new(AtomicBool::new(false));
    let broken = Arc::clone(&break_site_release);
    let removal = Removal {
        guard: ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock)),
        agents: agents.clone(),
        release_site: Arc::new(move |tx, sysid| {
            let site: Option<String> = tx
                .query_row(
                    "DELETE FROM test_sites WHERE sysid = ?1 RETURNING site",
                    [sysid.get()],
                    |row| row.get(0),
                )
                .optional()?;
            if broken.load(Ordering::SeqCst) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(site)
        }),
    };
    let registry = Registry::open(store.clone()).await.unwrap();
    let payloads = Payloads::new(registry.clone(), Arc::new(FakeCatalog));
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, registry.routes())
        .nest(PREFIX, payloads.routes())
        .nest(PREFIX, registry.removal_routes(removal))
        .into_parts();
    Server {
        router,
        registry,
        store,
        vehicles,
        agents,
        break_site_release,
        _dir: dir,
    }
}

impl Server {
    async fn call(
        &self,
        method: &str,
        path: &str,
        actor: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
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

    async fn admin(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call(method, path, ADMIN, body).await
    }

    /// Registers sysid 3 with a camera on its primary station, a site, and a team.
    async fn equipped(&self) -> String {
        let (status, _) = self
            .admin("PATCH", "/vehicles/3", Some(json!({ "name": "Alpha" })))
            .await;
        assert_eq!(status, StatusCode::OK);
        let (status, unit) = self
            .admin(
                "POST",
                "/payload-units",
                Some(json!({ "part": { "id": "cam", "revision": 1 } })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{unit}");
        let (status, mounted) = self
            .admin(
                "POST",
                "/vehicles/3/mounts",
                Some(json!({ "station": "primary", "unit": unit["id"] })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{mounted}");
        let (status, team) = self
            .admin(
                "POST",
                "/teams",
                Some(json!({ "name": "Pier crew", "color": "red", "members": [3] })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{team}");
        // Audit times have millisecond steps; a later delete must not share the mount's.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        self.store
            .write(Durability::Normal, |tx| {
                tx.execute("INSERT INTO test_sites VALUES (3, 'pier')", [])?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        mounted["mount"]["id"].as_str().unwrap().to_owned()
    }

    /// Expects 409 `maintenance_blocked` naming sysid 3 for `reason`.
    async fn blocked(&self, path: &str, reason: &str) {
        let (status, error) = self.admin("DELETE", path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {error}");
        assert_eq!(error["code"], "maintenance_blocked", "{path}: {error}");
        assert_eq!(
            error["params"]["blockers"],
            json!([{ "sysid": 3, "reason": reason }]),
            "{path}"
        );
    }

    /// Expects 409 `confirm_required` asking for `name` because of `reason`.
    async fn asks(&self, path: &str, name: &str, reason: &str) {
        let (status, error) = self.admin("DELETE", path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {error}");
        assert_eq!(error["code"], "confirm_required", "{path}: {error}");
        assert_eq!(
            error["params"],
            json!({ "vehicle_name": name, "reason": reason }),
            "{path}"
        );
    }

    fn paired_sysid(&self) -> Option<u8> {
        self.registry
            .devices()
            .get(DEVICE)
            .filter(|device| device.released_at.is_none())
            .map(|device| device.sysid.get())
    }

    fn told(&self) -> Vec<String> {
        self.agents.told.lock().unwrap().clone()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| {
                conn.query_row(sql, [], |row| row.get(0))
                    .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    async fn audited(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut statement = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .map(|text| Ok(serde_json::from_str(&text?).unwrap()))
                    .collect::<rusqlite::Result<Vec<Value>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    /// Everything a refused or failed delete must leave as it was.
    async fn assert_untouched(&self, mount: &str) {
        assert_eq!(self.registry.vehicles().len(), 1, "the vehicle is listed");
        let reopened = Registry::open(self.store.clone()).await.unwrap();
        assert_eq!(reopened.vehicles().len(), 1, "the vehicle row stays");
        assert_eq!(self.paired_sysid(), Some(3), "the device stays paired");
        assert_eq!(
            reopened
                .paired_device(Sysid::new(3).unwrap())
                .map(|d| d.device_id),
            Some(DEVICE.to_owned())
        );
        let (_, mounts) = self.call("GET", "/vehicles/3/mounts", OPERATOR, None).await;
        assert_eq!(mounts["mounts"][0]["id"], mount, "the mount stays open");
        assert_eq!(
            self.count("SELECT count(*) FROM test_sites").await,
            1,
            "the other domain's row stays"
        );
        assert_eq!(team_members(&reopened), [3], "it stays in its team");
        assert_eq!(team_members(&self.registry), [3]);
        assert!(self.audited("fleet.registry.delete").await.is_empty());
        assert!(self.told().is_empty(), "the drone was not told");
    }
}

/// The members of the only team.
fn team_members(registry: &Registry) -> Vec<u8> {
    let teams = registry.teams();
    let team = teams.values().next().expect("a team");
    team.members.iter().map(|sysid| sysid.get()).collect()
}

#[tokio::test]
async fn b_site_unpair() {
    let server = server().await;
    server
        .admin("PATCH", "/vehicles/3", Some(json!({ "name": "Alpha" })))
        .await;
    let path = format!("/devices/{DEVICE}/pairing");
    let confirmed = format!("{path}?confirm=Alpha");

    server.vehicles.set(3, Armed::Armed);
    server.blocked(&path, "armed").await;
    server.blocked(&confirmed, "armed").await;
    server.vehicles.stale(3);
    server.blocked(&confirmed, "stale").await;

    server.vehicles.lost(3);
    server.asks(&path, "Alpha", "link_lost").await;
    server
        .asks(&format!("{path}?confirm=alpha"), "Alpha", "link_lost")
        .await;
    server.vehicles.set(3, Armed::Armed);
    server.blocked(&confirmed, "armed").await;
    assert_eq!(server.paired_sysid(), Some(3), "still paired");
    assert!(server.audited("fleet.device.unpair").await.is_empty());
    assert!(
        server.told().is_empty(),
        "a refused unpair reaches no drone"
    );

    server.vehicles.lost(3);
    let (status, _) = server.call("DELETE", &confirmed, OPERATOR, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    *server.agents.answer.lock().unwrap() = AgentNotice::Unreachable;
    let (status, unpaired) = server.admin("DELETE", &confirmed, None).await;
    assert_eq!(status, StatusCode::OK, "{unpaired}");
    assert_eq!(
        unpaired["agent"], "unreachable",
        "unpaired here, and says the powered-off drone was not told"
    );
    assert_eq!(unpaired["released_now"], true);
    assert!(unpaired["device"]["released_at"].is_i64());
    assert_eq!(server.paired_sysid(), None);
    assert_eq!(
        server.registry.vehicles().len(),
        1,
        "the vehicle stays registered"
    );

    server.vehicles.forget(3);
    server.asks(&path, "Alpha", "armed_unknown").await;
    *server.agents.answer.lock().unwrap() = AgentNotice::Forgotten;
    let (status, again) = server.admin("DELETE", &confirmed, None).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["released_now"], false);
    assert_eq!(again["agent"], "forgotten", "sent again, the drone is told");

    server.vehicles.set(3, Armed::Disarmed);
    let (status, clear) = server.admin("DELETE", &path, None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a disarmed vehicle needs no name: {clear}"
    );
    assert_eq!(server.told(), [DEVICE, DEVICE, DEVICE]);
    let row = |reason: &str| {
        json!({
            "device_id": DEVICE,
            "sysid": 3,
            "released_now": reason == "link_lost",
            "confirmed": true,
            "guard_site": "unpair",
            "vehicle_name": "Alpha",
            "reason": reason,
        })
    };
    assert_eq!(
        server.audited("fleet.device.unpair").await,
        [
            row("link_lost"),
            row("armed_unknown"),
            json!({ "device_id": DEVICE, "sysid": 3, "released_now": false, "confirmed": false }),
        ]
    );

    let (status, error) = server
        .admin("DELETE", "/devices/dx-NOBODY000000000000/pairing", None)
        .await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::NOT_FOUND, &json!("device_not_found"))
    );
}

#[tokio::test]
async fn b_site_registry_delete() {
    let server = server().await;
    let mount = server.equipped().await;
    let team = server.registry.teams().keys().next().unwrap().clone();

    server.vehicles.set(3, Armed::Armed);
    server.blocked("/vehicles/3", "armed").await;
    server.blocked("/vehicles/3?confirm=Alpha", "armed").await;
    server.vehicles.stale(3);
    server.blocked("/vehicles/3?confirm=Alpha", "stale").await;
    server.vehicles.forget(3);
    server.asks("/vehicles/3", "Alpha", "armed_unknown").await;
    server
        .asks("/vehicles/3?confirm=Bravo", "Alpha", "armed_unknown")
        .await;
    server.assert_untouched(&mount).await;

    server.vehicles.set(3, Armed::Disarmed);
    let (status, deleted) = server.admin("DELETE", "/vehicles/3", None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["vehicle"]["name"], "Alpha");
    assert_eq!(deleted["device"]["device_id"], DEVICE);
    assert_eq!(deleted["agent"], "forgotten");
    assert_eq!(deleted["site_profile"], "pier");
    assert_eq!(deleted["team"], team.as_str());
    let closed = &deleted["closed_mounts"][0];
    assert_eq!(closed["id"], mount.as_str());
    let audit = server.audited("fleet.registry.delete").await;
    assert_eq!(
        audit,
        [json!({
            "sysid": 3,
            "name": "Alpha",
            "device_id": DEVICE,
            "mounts": [mount],
            "site_profile": "pier",
            "team": team.as_str(),
            "confirmed": false,
        })]
    );
    let deleted_at: String = server
        .store
        .read(|conn| {
            conn.query_row(
                "SELECT at FROM audit_events WHERE kind = 'fleet.registry.delete'",
                [],
                |row| row.get(0),
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(
        closed["unmounted"]["at"],
        deleted_at.as_str(),
        "closed at the delete's time"
    );

    assert!(server.registry.vehicles().is_empty());
    let (_, list) = server.call("GET", "/vehicles", OPERATOR, None).await;
    assert_eq!(list["vehicles"], json!([]));
    assert_eq!(server.paired_sysid(), None, "the device is released");
    assert_eq!(
        server.count("SELECT count(*) FROM devices").await,
        1,
        "its row stays"
    );
    assert_eq!(server.count("SELECT count(*) FROM test_sites").await, 0);
    assert_eq!(server.told(), [DEVICE]);
    let reopened = Registry::open(server.store.clone()).await.unwrap();
    assert!(
        reopened.vehicles().is_empty(),
        "nothing comes back on restart"
    );
    assert_eq!(reopened.paired_device(Sysid::new(3).unwrap()), None);
    assert!(
        team_members(&reopened).is_empty() && team_members(&server.registry).is_empty(),
        "it left its team, which stays"
    );

    let (_, now) = server
        .call("GET", "/vehicles/3/mounts", OPERATOR, None)
        .await;
    assert_eq!(now["mounts"], json!([]));
    let before = closed["mounted_at"].as_str().unwrap();
    let (_, then) = server
        .call(
            "GET",
            &format!("/vehicles/3/mounts?at={before}"),
            OPERATOR,
            None,
        )
        .await;
    assert_eq!(
        then["mounts"][0]["id"],
        mount.as_str(),
        "history reads as it was"
    );

    let (status, error) = server.admin("DELETE", "/vehicles/3", None).await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::NOT_FOUND, &json!("vehicle_not_registered"))
    );

    server
        .admin("PATCH", "/vehicles/3", Some(json!({ "name": "Bravo" })))
        .await;
    server.vehicles.lost(3);
    server.asks("/vehicles/3", "Bravo", "link_lost").await;
    server.vehicles.set(3, Armed::Armed);
    server.blocked("/vehicles/3?confirm=Bravo", "armed").await;
    assert_eq!(
        server.registry.vehicles().len(),
        1,
        "armed in between, kept"
    );
    server.vehicles.lost(3);
    let (status, deleted) = server
        .admin("DELETE", "/vehicles/3?confirm=Bravo", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["agent"], Value::Null, "no device, no drone to tell");
    assert_eq!(deleted["closed_mounts"], json!([]));

    server
        .admin("PATCH", "/vehicles/3", Some(json!({ "name": "Charlie" })))
        .await;
    server.vehicles.forget(3);
    server.asks("/vehicles/3", "Charlie", "armed_unknown").await;
    let (status, deleted) = server
        .admin("DELETE", "/vehicles/3?confirm=Charlie", None)
        .await;
    assert_eq!(status, StatusCode::OK, "never seen, named: {deleted}");
    assert!(server.registry.vehicles().is_empty());
    assert_eq!(server.told(), [DEVICE]);
    let confirmed: Vec<Value> = server
        .audited("fleet.registry.delete")
        .await
        .into_iter()
        .skip(1)
        .map(|row| json!([row["guard_site"], row["vehicle_name"], row["reason"]]))
        .collect();
    assert_eq!(
        confirmed,
        [
            json!(["registry_delete", "Bravo", "link_lost"]),
            json!(["registry_delete", "Charlie", "armed_unknown"]),
        ]
    );
}

#[tokio::test]
async fn delete_is_atomic() {
    let server = server().await;
    let mount = server.equipped().await;
    server.vehicles.set(3, Armed::Disarmed);
    server.break_site_release.store(true, Ordering::SeqCst);

    let (status, error) = server.admin("DELETE", "/vehicles/3", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error}");
    server.assert_untouched(&mount).await;

    server.break_site_release.store(false, Ordering::SeqCst);
    let (status, deleted) = server.admin("DELETE", "/vehicles/3", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the same delete goes through once nothing breaks: {deleted}"
    );
}

const SIM_DEVICE: &str = "dx-SIM00000000000000001";

/// A sim companion that takes any claim.
struct SimCompanion;

impl fleet_registry::DevicePairing for SimCompanion {
    fn code_digest(&self, _: &str) -> Option<[u8; 32]> {
        Some([7; 32])
    }

    fn pair<'a>(
        &'a self,
        _: std::net::SocketAddr,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<fleet_registry::ClaimedDevice, fleet_registry::RegistryError>> {
        Box::pin(async {
            Ok(fleet_registry::ClaimedDevice {
                public_key: "pub-sim".to_owned(),
                encryption_key: "enc-sim".to_owned(),
                encryption_key_epoch: 1,
                declared_sysid: None,
            })
        })
    }

    fn paired_with_us<'a>(&'a self, _: std::net::SocketAddr, _: &'a Device) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

#[tokio::test]
async fn a_sim_vehicle_leaves_only_by_detach() {
    let server = server().await;
    let request = fleet_registry::EnrollRequest {
        device_id: SIM_DEVICE.to_owned(),
        address: "127.0.0.1:47101".to_owned(),
        pairing_code: "ABCDE-FGHJK".to_owned(),
        sysid: Some(250),
        name: Some("sim 250".to_owned()),
        hardware: None,
    };
    let studio = Actor::Service {
        name: "lab studio".to_owned(),
        scope: simi_http::Scope::SimAttach,
    };
    server
        .registry
        .enroll_sim(
            request,
            "lab studio".to_owned(),
            "run-1".to_owned(),
            &SimCompanion,
            studio,
        )
        .await
        .unwrap();
    server.vehicles.set(250, Armed::Disarmed);

    for path in [
        format!("/devices/{SIM_DEVICE}/pairing?confirm=sim%20250"),
        "/vehicles/250?confirm=sim%20250".to_owned(),
    ] {
        let (status, error) = server.admin("DELETE", &path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {error}");
        assert_eq!(error["code"], "sim_vehicle_use_detach", "{path}: {error}");
    }
    let sim = Sysid::new(250).unwrap();
    assert!(server.registry.vehicles().contains_key(&sim), "row kept");
    let device = &server.registry.devices()[SIM_DEVICE];
    assert_eq!(device.released_at, None, "device still paired");
    assert!(server.told().is_empty(), "no agent told");
    assert!(server.audited("fleet.device.unpair").await.is_empty());
    assert!(server.audited("fleet.registry.delete").await.is_empty());
}
