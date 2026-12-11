//! Parameter writes, batches with revert, and ESC calibration over HTTP (spec FLT-30, FLT-33).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_setup::params::{ParamWrites, Params, SafetyRow, SafetyWanted, SafetyWrite};
use ops_api::link::CommandAnswer;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    IdentityState, LinkAdminError, LinkControl, LinkEpoch, LinkId, LinkSpec, LinkState, LinkStatus,
    MavlinkFrame, ParamError, ParamName, ParamReading, Priority, RouteSummary, Stamp, Sysid,
    SystemClock, TargetComponent, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{AUTOPILOT_VERSION_DATA, MavMessage};
use simi_mavlink::{Firmware, IntType, MavCommand, ParamType, ParamValue, Profile};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Notify, broadcast, watch};
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";
const WAIT: Duration = Duration::from_secs(5);
const U8: ParamType = ParamType::Int(IntType::U8);
const I8: ParamType = ParamType::Int(IntType::I8);
const I32: ParamType = ParamType::Int(IntType::I32);
const REAL: ParamType = ParamType::Real32;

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

/// Takes one from `name`'s count, if any is left.
fn take_one(counts: &mut BTreeMap<String, usize>, name: &str) -> bool {
    match counts.get_mut(name) {
        Some(left) if *left > 0 => {
            *left -= 1;
            true
        }
        _ => false,
    }
}

fn value_of(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

/// A flight controller's parameters, as the fake link reads and writes them.
#[derive(Default)]
struct Vehicle {
    values: BTreeMap<String, (ParamValue, ParamType)>,
    /// Parameters the vehicle stores as this value whatever is written.
    clamps: BTreeMap<String, ParamValue>,
    /// Parameters the vehicle never answers a read of.
    unreadable: BTreeSet<String>,
    /// Every write, as `NAME=value`.
    writes: Vec<String>,
    reads: Vec<String>,
    /// The next this many writes of a name land, and their PARAM_VALUE echo is lost.
    lose_echo: BTreeMap<String, usize>,
    /// The next this many PARAM_SETs of a name never arrive.
    lose_set: BTreeMap<String, usize>,
}

type Hook = Box<dyn FnOnce() + Send>;

struct FakeLink {
    vehicle: Arc<StdMutex<Vehicle>>,
    /// Runs inside the next write, after the vehicle stored the value.
    on_write: StdMutex<Option<Hook>>,
    /// While set, fetches wait for it.
    hold_fetch: StdMutex<Option<Arc<Notify>>>,
    /// While set, writes wait for it before they answer.
    hold_write: StdMutex<Option<Arc<Notify>>>,
}

impl FakeLink {
    fn reading(vehicle: &Vehicle, name: &ParamName) -> Option<ParamReading> {
        let index = vehicle.values.keys().position(|n| n == name.as_str())?;
        let (value, ty) = vehicle.values[name.as_str()];
        Some(ParamReading {
            name: name.clone(),
            value,
            ty,
            index: index as u16,
            count: vehicle.values.len() as u16,
        })
    }
}

impl LinkControl for FakeLink {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unreachable!("not used by params")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unreachable!("not used by params")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn queue_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
        _: ops_api::QueuedBy,
        _: ops_api::EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        unreachable!("params never send commands")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        unreachable!("params never send commands")
    }

    fn read_param(
        &self,
        _: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let mut vehicle = self.vehicle.lock().unwrap();
        vehicle.reads.push(name.as_str().to_owned());
        let reading = Self::reading(&vehicle, &name)
            .filter(|_| !vehicle.unreadable.contains(name.as_str()))
            .ok_or(ParamError::NoResponse);
        Box::pin(async move { reading })
    }

    fn write_param(
        &self,
        _: Sysid,
        name: ParamName,
        value: f64,
        ty: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let result = {
            let mut vehicle = self.vehicle.lock().unwrap();
            vehicle.writes.push(format!("{}={value}", name.as_str()));
            if take_one(&mut vehicle.lose_set, name.as_str()) {
                drop(vehicle);
                if let Some(hook) = self.on_write.lock().unwrap().take() {
                    hook();
                }
                return Box::pin(async { Err(ParamError::NoResponse) });
            }
            let echo_lost = take_one(&mut vehicle.lose_echo, name.as_str());
            let clamp = vehicle.clamps.get(name.as_str()).copied();
            let stored = clamp.unwrap_or(value_of(value, ty));
            vehicle
                .values
                .insert(name.as_str().to_owned(), (stored, ty));
            let reading = Self::reading(&vehicle, &name).unwrap();
            match clamp {
                _ if echo_lost => Err(ParamError::NoResponse),
                Some(echoed) => Err(ParamError::Rejected { echoed }),
                None => Ok(reading),
            }
        };
        if let Some(hook) = self.on_write.lock().unwrap().take() {
            hook();
        }
        let hold = self.hold_write.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            result
        })
    }

    fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        let hold = self.hold_fetch.lock().unwrap().clone();
        let vehicle = Arc::clone(&self.vehicle);
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            let vehicle = vehicle.lock().unwrap();
            Ok(vehicle
                .values
                .keys()
                .map(|name| Self::reading(&vehicle, &ParamName::new(name).unwrap()).unwrap())
                .collect())
        })
    }
}

struct FakeFleet {
    fleet: watch::Sender<FleetSnapshot>,
}

impl VehicleStates for FakeFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

#[derive(Clone, Copy)]
struct Shape {
    firmware: Firmware,
    alive: bool,
    trusted: bool,
    armed: Option<Armed>,
    epoch: LinkEpoch,
}

impl Shape {
    fn ready(firmware: Firmware) -> Shape {
        Shape {
            firmware,
            alive: true,
            trusted: true,
            armed: Some(Armed::Disarmed),
            epoch: LinkEpoch::fresh(),
        }
    }
}

fn snapshot(sysid: Sysid, shape: Shape) -> VehicleSnapshot {
    let route = RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(0),
        signed: false,
    };
    let link = if shape.alive {
        LinkState::Alive {
            route,
            last_heartbeat: Stamp::now(),
        }
    } else {
        LinkState::Lost {
            since: Stamp::now(),
            last_route: route,
        }
    };
    let identity = if shape.trusted {
        IdentityState::Ok
    } else {
        IdentityState::Conflict {
            links: vec![LinkId::new(1), LinkId::new(2)],
        }
    };
    let mut snapshot = VehicleSnapshot::unobserved(
        sysid,
        VehicleOrigin::Real,
        link,
        identity,
        Availabilities::from_fn(|_| Availability::Allowed),
        Stamp::now(),
    );
    snapshot.link_epoch = shape.epoch;
    snapshot.profile = Profile::Resolved {
        firmware: shape.firmware,
    };
    snapshot.armed = match shape.armed {
        Some(armed) => Fresh::observed((armed, ArmedBasis::Telemetry), Stamp::now()),
        None => Fresh::unknown(),
    };
    snapshot
}

struct Server {
    router: Router,
    store: Store,
    param_writes: ParamWrites,
    link: Arc<FakeLink>,
    vehicle: Arc<StdMutex<Vehicle>>,
    fleet: watch::Sender<FleetSnapshot>,
    frames: broadcast::Sender<MavlinkFrame>,
    _dir: TempDir,
}

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

const S1: u8 = 1;

impl Server {
    async fn new(params: &[(&str, f64, ParamType)]) -> Server {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        let (frames, frames_rx) = broadcast::channel(1024);
        let vehicle = Arc::new(StdMutex::new(Vehicle {
            values: params
                .iter()
                .map(|(name, value, ty)| ((*name).to_owned(), (value_of(*value, *ty), *ty)))
                .collect(),
            ..Vehicle::default()
        }));
        let link = Arc::new(FakeLink {
            vehicle: Arc::clone(&vehicle),
            on_write: StdMutex::new(None),
            hold_fetch: StdMutex::new(None),
            hold_write: StdMutex::new(None),
        });
        let states: Arc<dyn VehicleStates> = Arc::new(FakeFleet {
            fleet: fleet.clone(),
        });
        let params = Params::spawn(link.clone(), Arc::clone(&states), frames_rx);
        let guard = ArmedGuard::new(states, Arc::new(SystemClock));
        let writes = ParamWrites::new(params.clone(), guard, store.clone());
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, params.routes())
            .nest(PREFIX, writes.routes())
            .into_parts();
        Server {
            router,
            store,
            param_writes: writes,
            link,
            vehicle,
            fleet,
            frames,
            _dir: dir,
        }
    }

    fn put(&self, shape: Shape) {
        self.fleet.send_modify(|fleet| {
            let mut vehicles = BTreeMap::clone(fleet);
            vehicles.insert(sysid(S1), Arc::new(snapshot(sysid(S1), shape)));
            *fleet = Arc::new(vehicles);
        });
    }

    fn version(&self, major: u8, minor: u8, patch: u8) {
        let flight_sw_version = u32::from_be_bytes([major, minor, patch, 0xFF]);
        let _ = self.frames.send(MavlinkFrame {
            link: LinkId::new(1),
            header: MavHeader {
                system_id: u32::from(S1),
                component_id: 1,
                sequence: 0,
            },
            message: MavMessage::AUTOPILOT_VERSION(AUTOPILOT_VERSION_DATA {
                flight_sw_version,
                ..AUTOPILOT_VERSION_DATA::default()
            }),
            signed: false,
            received: Stamp::now(),
        });
    }

    async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-test-actor", actor)
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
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

    async fn list(&self) -> Value {
        let (status, body) = self
            .call(
                OPERATOR,
                "GET",
                &format!("/vehicles/{S1}/params"),
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn until(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let (status, body) = self
                .call(
                    OPERATOR,
                    "GET",
                    &format!("/vehicles/{S1}/params"),
                    Value::Null,
                )
                .await;
            if status == StatusCode::OK && done(&body) {
                return body;
            }
            assert!(Instant::now() < deadline, "{what}: last {body}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Connects the vehicle as `shape` and waits for a new list that knows the firmware
    /// `version`.
    async fn ready(&self, shape: Shape, version: Option<(u8, u8, u8)>) -> Value {
        let (_, before) = self
            .call(
                OPERATOR,
                "GET",
                &format!("/vehicles/{S1}/params"),
                Value::Null,
            )
            .await;
        let old = before["list"]["revision"].clone();
        self.put(shape);
        let fresh = move |body: &Value| {
            body["fetch"]["state"] == "fetched"
                && body["list"].is_object()
                && body["list"]["revision"] != old
        };
        let Some((major, minor, patch)) = version else {
            return self.until("list fetched", fresh).await["list"].clone();
        };
        let want = format!("{major}.{minor}.{patch}");
        let deadline = Instant::now() + WAIT;
        loop {
            self.version(major, minor, patch);
            let body = self.until("list fetched", &fresh).await;
            if body["list"]["firmware_version"] == want.as_str() {
                return body["list"].clone();
            }
            assert!(Instant::now() < deadline, "no list with {want}: {body}");
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = self
                .call(
                    ADMIN,
                    "POST",
                    &format!("/vehicles/{S1}/params/fetch"),
                    Value::Null,
                )
                .await;
        }
    }

    async fn write(
        &self,
        list: &Value,
        name: &str,
        value: f64,
        confirm: bool,
    ) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "PUT",
            &format!("/vehicles/{S1}/params"),
            json!({
                "name": name,
                "value": value,
                "list_revision": list["revision"],
                "confirm_out_of_range": confirm,
            }),
        )
        .await
    }

    async fn batch(&self, body: Value) -> (StatusCode, Value) {
        self.call(ADMIN, "POST", &format!("/vehicles/{S1}/params/batch"), body)
            .await
    }

    async fn revert(&self, id: &Value) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            &format!("/vehicles/{S1}/params/batch/{id}/revert"),
            Value::Null,
        )
        .await
    }

    async fn esc(&self, props_removed: bool) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            &format!("/vehicles/{S1}/esc-calibration"),
            json!({ "props_removed": props_removed }),
        )
        .await
    }

    fn writes(&self) -> Vec<String> {
        self.vehicle.lock().unwrap().writes.clone()
    }

    fn held(&self, name: &str) -> ParamValue {
        self.vehicle.lock().unwrap().values[name].0
    }

    async fn audits(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut statement = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")
                    .map_err(StoreError::from)?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))
                    .map_err(StoreError::from)?
                    .map(|row| row.map_err(StoreError::from))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect()
    }
}

fn row<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} in {list}"))
}

fn copter() -> Vec<(&'static str, f64, ParamType)> {
    vec![
        ("WPNAV_SPEED", 1000.0, REAL),
        ("PILOT_SPEED_UP", 250.0, REAL),
        ("RTL_ALT", 1500.0, REAL),
        ("FENCE_ACTION", 1.0, I8),
        ("SYSID_THISMAV", 1.0, U8),
        ("ESC_CALIBRATION", 0.0, I8),
        ("TA_GSP_AIRBRAKE", 0.0, REAL),
    ]
}

const AP_45: Option<(u8, u8, u8)> = Some((4, 5, 7));

#[tokio::test]
async fn b_site_param_write() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    let list = gcs.ready(shape, AP_45).await;

    let blocked = [
        (
            Shape {
                armed: Some(Armed::Armed),
                ..shape
            },
            "armed",
        ),
        (
            Shape {
                armed: None,
                ..shape
            },
            "armed_unknown",
        ),
        (
            Shape {
                alive: false,
                ..shape
            },
            "link_lost",
        ),
        (
            Shape {
                trusted: false,
                ..shape
            },
            "armed_unknown",
        ),
    ];
    for (blocked, reason) in blocked {
        gcs.put(blocked);
        let (status, body) = gcs.write(&list, "WPNAV_SPEED", 500.0, false).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {body}");
        assert_eq!(body["code"], "vehicle_armed", "{body}");
        assert_eq!(body["params"]["reason"], reason, "{body}");
    }
    assert!(gcs.writes().is_empty(), "nothing reached the vehicle");

    gcs.put(shape);
    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(gcs.writes(), ["WPNAV_SPEED=500"]);

    let (status, body) = gcs
        .call(
            OPERATOR,
            "PUT",
            &format!("/vehicles/{S1}/params"),
            json!({ "name": "WPNAV_SPEED", "value": 600, "list_revision": list["revision"] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_write_is_read_back_and_changes_only_that_item() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;

    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 750.5, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "WPNAV_SPEED");
    assert_eq!(body["previous"], 1000.0);
    assert_eq!(body["value"], 750.5);
    assert_eq!(
        gcs.vehicle.lock().unwrap().reads,
        ["WPNAV_SPEED"],
        "read back once"
    );

    let after = gcs.list().await["list"].clone();
    assert_eq!(after["revision"], list["revision"], "no refetch");
    assert_eq!(row(&after, "WPNAV_SPEED")["value"], 750.5);
    for name in ["PILOT_SPEED_UP", "RTL_ALT", "FENCE_ACTION", "SYSID_THISMAV"] {
        assert_eq!(row(&after, name), row(&list, name), "{name}");
    }

    let audits = gcs.audits("fleet.params.write").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    let audit = &audits[0];
    assert_eq!(audit["sysid"], S1);
    assert_eq!(audit["name"], "WPNAV_SPEED");
    assert_eq!(audit["previous"], 1000.0);
    assert_eq!(audit["value"], 750.5);
    assert_eq!(audit["read_back"], 750.5);
    assert_eq!(audit["outcome"], "written");
    assert_eq!(audit["out_of_range_confirmed"], false);
}

#[tokio::test]
async fn a_value_the_vehicle_kept_otherwise_is_a_rejection_and_the_list_shows_it() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .clamps
        .insert("RTL_ALT".to_owned(), ParamValue::Real(3000.0));

    let (status, body) = gcs.write(&list, "RTL_ALT", 4000.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_rejected");
    assert_eq!(body["params"]["value"], 3000.0);
    assert_eq!(row(&gcs.list().await["list"], "RTL_ALT")["value"], 3000.0);
    assert_eq!(
        gcs.audits("fleet.params.write").await[0]["outcome"],
        "rejected"
    );
}

#[tokio::test]
async fn values_are_encoded_with_the_list_type() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;

    for (name, value, reason) in [
        ("SYSID_THISMAV", 300.0, "out_of_type_range"),
        ("FENCE_ACTION", 1.5, "not_integer"),
    ] {
        let (status, body) = gcs.write(&list, name, value, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "param_value_invalid");
        assert_eq!(body["params"]["reason"], reason, "{name}");
    }
    let (status, body) = gcs.write(&list, "NOT_A_PARAM", 1.0, true).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "param_unknown");
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.write(&list, "FENCE_ACTION", 2.0, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], 2, "an integer stays an integer");
}

#[tokio::test]
async fn an_integer_ardupilot_cannot_store_exactly_is_refused() {
    let gcs = Server::new(&[("LOG_BITMASK", 176126.0, I32)]).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;

    let (status, body) = gcs.write(&list, "LOG_BITMASK", 16777217.0, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "param_value_invalid");
    assert_eq!(body["params"]["reason"], "not_representable");
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.write(&list, "LOG_BITMASK", 16777216.0, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], 16777216);
}

#[tokio::test]
async fn a_real_beyond_float32_is_refused_even_when_confirmed() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;

    let (status, body) = gcs.write(&list, "RTL_ALT", 1e300, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "param_value_invalid");
    assert_eq!(body["params"]["reason"], "not_finite");
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn out_of_range_needs_its_own_confirmation() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;

    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 5000.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_out_of_range");
    assert_eq!(body["params"]["min"], 20.0);
    assert_eq!(body["params"]["max"], 2000.0);
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 5000.0, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let audit = &gcs.audits("fleet.params.write").await[0];
    assert_eq!(audit["out_of_range_confirmed"], true);
    assert_eq!(audit["range"]["state"], "outside");
}

/// `ardupilot-4.7` gives TA_GSP_AIRBRAKE a minimum of -1 above its maximum of -10.
#[tokio::test]
async fn an_inverted_range_never_passes_unconfirmed() {
    let gcs = Server::new(&copter()).await;
    let list = gcs
        .ready(Shape::ready(Firmware::ArduPilot), Some((4, 7, 0)))
        .await;
    assert_eq!(list["metadata"]["set"], "ardupilot-4.7");

    for value in [-5.0, -1.0, -10.0, 0.0] {
        let (status, body) = gcs.write(&list, "TA_GSP_AIRBRAKE", value, false).await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}: {body}");
        assert_eq!(body["code"], "param_range_unjudgeable", "{body}");
    }
    assert!(gcs.writes().is_empty());
    let (status, body) = gcs.write(&list, "TA_GSP_AIRBRAKE", -5.0, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_write_names_the_list_it_was_chosen_from() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    let old = gcs.ready(shape, AP_45).await;

    let reconnected = Shape {
        epoch: LinkEpoch::fresh(),
        ..shape
    };
    let new = gcs.ready(reconnected, AP_45).await;
    assert_ne!(new["revision"], old["revision"]);
    let (status, body) = gcs.write(&old, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_list_changed");
    assert!(gcs.writes().is_empty());

    let hold = Arc::new(Notify::new());
    *gcs.link.hold_fetch.lock().unwrap() = Some(Arc::clone(&hold));
    gcs.put(Shape {
        epoch: LinkEpoch::fresh(),
        ..shape
    });
    gcs.until("the new epoch has no list yet", |body| {
        body["list"].is_null()
    })
    .await;
    let (status, body) = gcs.write(&new, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["code"], "param_list_busy",
        "the new epoch is still fetching"
    );
    assert!(gcs.writes().is_empty());
    hold.notify_waiters();
}

#[tokio::test]
async fn a_write_across_an_epoch_change_is_unconfirmed_and_touches_no_list() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    let list = gcs.ready(shape, AP_45).await;

    let fleet = gcs.fleet.clone();
    *gcs.link.on_write.lock().unwrap() = Some(Box::new(move || {
        fleet.send_modify(|vehicles| {
            let mut next = BTreeMap::clone(vehicles);
            let reconnected = Shape {
                epoch: LinkEpoch::fresh(),
                ..shape
            };
            next.insert(sysid(S1), Arc::new(snapshot(sysid(S1), reconnected)));
            *vehicles = Arc::new(next);
        });
    }));
    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["code"], "param_write_unconfirmed");
    let audit = &gcs.audits("fleet.params.write").await[0];
    assert_eq!(audit["outcome"], "unknown");
}

fn changes(rows: &[(&str, f64)]) -> Value {
    rows.iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

#[tokio::test]
async fn batch_revert_restores() {
    let gcs = Server::new(&copter()).await;
    gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    let wanted = changes(&[
        ("WPNAV_SPEED", 800.0),
        ("PILOT_SPEED_UP", 300.0),
        ("RTL_ALT", 1500.0),
    ]);

    let (status, plan) = gcs.batch(json!({ "changes": wanted })).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["state"], "planned");
    assert_eq!(plan["unchanged"], json!(["RTL_ALT"]));
    let planned: Vec<&str> = plan["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(planned, ["PILOT_SPEED_UP", "WPNAV_SPEED"]);
    assert_eq!(plan["rows"][0]["previous"], 250.0);
    assert!(gcs.writes().is_empty(), "a plan writes nothing");

    let (status, applied) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["state"], "applied");
    assert!(
        applied["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["outcome"]["state"] == "written"),
        "{applied}"
    );
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(800.0));
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Real(300.0));

    let (status, reverted) = gcs.revert(&applied["id"]).await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(reverted["complete"], true, "{reverted}");
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(1000.0));
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Real(250.0));
    let list = gcs.list().await["list"].clone();
    assert_eq!(row(&list, "WPNAV_SPEED")["value"], 1000.0);
    assert_eq!(row(&list, "PILOT_SPEED_UP")["value"], 250.0);

    let (status, again) = gcs.revert(&applied["id"]).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        gcs.writes().len(),
        4,
        "a second revert has nothing to write"
    );

    let batch = &gcs.audits("fleet.params.batch").await[0];
    assert_eq!(batch["sysid"], S1);
    assert_eq!(batch["plan_digest"], plan["plan_digest"]);
    assert_eq!(batch["rows"].as_array().unwrap().len(), 2);
    let revert = &gcs.audits("fleet.params.batch_revert").await[0];
    assert_eq!(revert["sysid"], S1);
    assert_eq!(revert["batch_id"], applied["id"]);
}

#[tokio::test]
async fn a_stopped_batch_shows_what_it_wrote_and_reverts_it() {
    let gcs = Server::new(&copter()).await;
    gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .clamps
        .insert("RTL_ALT".to_owned(), ParamValue::Real(2500.0));
    let wanted = changes(&[
        ("PILOT_SPEED_UP", 300.0),
        ("RTL_ALT", 4000.0),
        ("WPNAV_SPEED", 800.0),
    ]);
    let (_, plan) = gcs.batch(json!({ "changes": wanted })).await;
    let (status, stopped) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["state"], "stopped");
    let outcomes: Vec<&Value> = stopped["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| &row["outcome"]["state"])
        .collect();
    assert_eq!(outcomes, ["written", "rejected", "not_attempted"]);
    assert_eq!(stopped["rows"][1]["outcome"]["read"], 2500.0);
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(1000.0));

    gcs.vehicle.lock().unwrap().clamps.clear();
    let (status, reverted) = gcs.revert(&stopped["id"]).await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Real(250.0));
    assert_eq!(gcs.held("RTL_ALT"), ParamValue::Real(1500.0));
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(1000.0));
}

#[tokio::test]
async fn a_revert_rewrites_a_row_whose_write_went_unconfirmed() {
    let gcs = Server::new(&copter()).await;
    gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .unreadable
        .insert("PILOT_SPEED_UP".to_owned());
    let wanted = changes(&[("PILOT_SPEED_UP", 300.0), ("WPNAV_SPEED", 800.0)]);
    let (_, plan) = gcs.batch(json!({ "changes": wanted })).await;
    let (_, stopped) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert_eq!(stopped["rows"][0]["outcome"]["state"], "unknown");
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Real(300.0));
    assert_eq!(
        row(&gcs.list().await["list"], "PILOT_SPEED_UP")["value"],
        250.0,
        "an unread value never reaches the list"
    );

    gcs.vehicle.lock().unwrap().unreadable.clear();
    let (status, reverted) = gcs.revert(&stopped["id"]).await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(reverted["complete"], true, "{reverted}");
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Real(250.0));
}

#[tokio::test]
async fn a_batch_applies_only_the_plan_that_was_confirmed() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    let wanted = changes(&[("WPNAV_SPEED", 800.0), ("RTL_ALT", 400000.0)]);
    let (_, plan) = gcs.batch(json!({ "changes": wanted })).await;
    assert_eq!(plan["rows"][0]["range"]["state"], "outside", "{plan}");

    let (status, body) = gcs
        .batch(json!({ "changes": changes(&[("WPNAV_SPEED", 900.0), ("RTL_ALT", 400000.0)]), "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "plan_digest_mismatch");

    let (status, body) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_out_of_range");
    assert!(gcs.writes().is_empty());

    gcs.ready(
        Shape {
            epoch: LinkEpoch::fresh(),
            ..shape
        },
        AP_45,
    )
    .await;
    let (status, body) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"], "confirm_out_of_range": true }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["code"], "plan_digest_mismatch",
        "a new list needs a new plan"
    );
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn batches_write_only_on_a_verified_firmware_series() {
    for version in [Some((4, 8, 1)), None] {
        let gcs = Server::new(&copter()).await;
        gcs.ready(Shape::ready(Firmware::ArduPilot), version).await;
        let (status, body) = gcs
            .batch(json!({ "changes": changes(&[("WPNAV_SPEED", 800.0)]) }))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{version:?}: {body}");
        assert_eq!(body["code"], "metadata_unverified");
    }
}

#[tokio::test]
async fn a_revert_stays_in_the_batch_epoch() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    let wanted = changes(&[("WPNAV_SPEED", 800.0)]);
    let (_, plan) = gcs.batch(json!({ "changes": wanted })).await;
    let (_, applied) = gcs
        .batch(json!({ "changes": wanted, "plan_digest": plan["plan_digest"] }))
        .await;
    assert_eq!(applied["state"], "applied", "{applied}");

    gcs.ready(
        Shape {
            epoch: LinkEpoch::fresh(),
            ..shape
        },
        AP_45,
    )
    .await;
    let (status, body) = gcs.revert(&applied["id"]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "link_epoch_changed");
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(800.0));

    let (status, body) = gcs.revert(&json!(999_999)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "batch_not_found");
}

#[tokio::test]
async fn b_site_esc_calibration() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;

    let (status, body) = gcs.esc(false).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "props_not_removed");

    for (blocked, reason) in [
        (
            Shape {
                armed: Some(Armed::Armed),
                ..shape
            },
            "armed",
        ),
        (
            Shape {
                armed: None,
                ..shape
            },
            "armed_unknown",
        ),
    ] {
        gcs.put(blocked);
        let (status, body) = gcs.esc(true).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "vehicle_armed");
        assert_eq!(body["params"]["reason"], reason);
    }
    assert!(gcs.writes().is_empty());

    gcs.put(shape);
    let (status, body) = gcs.esc(true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["previous"], 0);
    assert_eq!(body["value"], 3);
    assert_eq!(gcs.writes(), ["ESC_CALIBRATION=3"]);
    assert_eq!(
        row(&gcs.list().await["list"], "ESC_CALIBRATION")["value"],
        3
    );
    let audit = &gcs.audits("fleet.esc_calibration").await[0];
    assert_eq!(audit["sysid"], S1);
    assert_eq!(audit["props_removed"], true);
    assert_eq!(audit["outcome"], "written");
}

#[tokio::test]
async fn esc_calibration_says_why_a_vehicle_cannot_do_it() {
    let gcs = Server::new(&[("MPC_XY_CRUISE", 5.0, REAL), ("SYS_AUTOSTART", 4001.0, I32)]).await;
    gcs.ready(Shape::ready(Firmware::Px4), None).await;
    let (status, body) = gcs.esc(true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "esc_calibration_unsupported");
    assert_eq!(body["params"]["reason"], "firmware");

    let gcs = Server::new(&[("WPNAV_SPEED", 1000.0, REAL)]).await;
    gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (status, body) = gcs.esc(true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["params"]["reason"], "parameter_missing");
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn writes_wait_for_a_running_fetch() {
    let gcs = Server::new(&copter()).await;
    let list = gcs.ready(Shape::ready(Firmware::ArduPilot), AP_45).await;
    let hold = Arc::new(Notify::new());
    *gcs.link.hold_fetch.lock().unwrap() = Some(Arc::clone(&hold));
    let (status, body) = gcs
        .call(
            ADMIN,
            "POST",
            &format!("/vehicles/{S1}/params/fetch"),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_list_busy");
    hold.notify_waiters();
}

fn safety_write(name: &str, value: f64) -> SafetyWrite {
    SafetyWrite {
        name: ParamName::new(name).unwrap(),
        wanted: SafetyWanted::Value(value),
    }
}

/// G4-22 P31.
#[tokio::test]
async fn safety_write_settles_lost_echo_by_read() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .lose_echo
        .insert("RTL_ALT".to_owned(), 1);
    let rows = gcs
        .param_writes
        .write_mission_safety(
            sysid(S1),
            shape.epoch,
            vec![safety_write("RTL_ALT", 4000.0)],
        )
        .await
        .expect("the write call runs");
    assert_eq!(
        rows,
        vec![SafetyRow::Written {
            previous: ParamValue::Real(1500.0),
            read: ParamValue::Real(4000.0),
            sends: 1
        }]
    );
    assert_eq!(
        gcs.writes(),
        vec!["RTL_ALT=4000".to_owned()],
        "sent once, settled by a read"
    );
}

/// G4-22 P32.
#[tokio::test]
async fn safety_write_resends_lost_param_set() {
    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .lose_set
        .insert("RTL_ALT".to_owned(), 2);
    let rows = gcs
        .param_writes
        .write_mission_safety(
            sysid(S1),
            shape.epoch,
            vec![safety_write("RTL_ALT", 4000.0)],
        )
        .await
        .expect("the write call runs");
    assert_eq!(
        rows,
        vec![SafetyRow::Written {
            previous: ParamValue::Real(1500.0),
            read: ParamValue::Real(4000.0),
            sends: 3
        }]
    );
    assert_eq!(gcs.writes().len(), 3);

    let gcs = Server::new(&copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .lose_set
        .insert("RTL_ALT".to_owned(), 3);
    let rows = gcs
        .param_writes
        .write_mission_safety(
            sysid(S1),
            shape.epoch,
            vec![
                safety_write("RTL_ALT", 4000.0),
                safety_write("FENCE_ACTION", 2.0),
            ],
        )
        .await
        .expect("the write call runs");
    assert_eq!(
        rows,
        vec![
            SafetyRow::Rejected {
                previous: ParamValue::Real(1500.0),
                read: ParamValue::Real(1500.0)
            },
            SafetyRow::NotAttempted
        ],
        "three sends at most, then the rest stops"
    );
    assert_eq!(gcs.writes().len(), 3);

    // Every send passes the guard again: armed after the first lost send, the second is refused.
    let gcs = Arc::new(Server::new(&copter()).await);
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(shape, AP_45).await;
    gcs.vehicle
        .lock()
        .unwrap()
        .lose_set
        .insert("RTL_ALT".to_owned(), 1);
    let armed = Arc::clone(&gcs);
    *gcs.link.on_write.lock().unwrap() = Some(Box::new(move || {
        armed.put(Shape {
            armed: Some(Armed::Armed),
            ..shape
        });
    }));
    let rows = gcs
        .param_writes
        .write_mission_safety(
            sysid(S1),
            shape.epoch,
            vec![safety_write("RTL_ALT", 4000.0)],
        )
        .await
        .expect("the write call runs");
    assert!(matches!(rows[0], SafetyRow::Refused(_)), "{rows:?}");
    assert_eq!(gcs.writes().len(), 1);
}

/// G4-22 P18.
#[tokio::test]
async fn param_write_waits_for_safety_turn() {
    let gcs = Arc::new(Server::new(&copter()).await);
    let shape = Shape::ready(Firmware::ArduPilot);
    let list = gcs.ready(shape, AP_45).await;
    let hold = Arc::new(Notify::new());
    *gcs.link.hold_write.lock().unwrap() = Some(Arc::clone(&hold));
    let safety = tokio::spawn({
        let gcs = Arc::clone(&gcs);
        async move {
            gcs.param_writes
                .write_mission_safety(
                    sysid(S1),
                    shape.epoch,
                    vec![safety_write("RTL_ALT", 4000.0)],
                )
                .await
        }
    });
    let deadline = Instant::now() + WAIT;
    while gcs.writes().is_empty() {
        assert!(Instant::now() < deadline, "the safety write began");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    *gcs.link.hold_write.lock().unwrap() = None;
    let (status, body) = gcs.write(&list, "WPNAV_SPEED", 500.0, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "param_write_busy");
    hold.notify_waiters();
    let rows = safety.await.unwrap().expect("the safety write ends");
    assert!(matches!(rows[0], SafetyRow::Written { .. }), "{rows:?}");
    assert_eq!(gcs.writes(), vec!["RTL_ALT=4000".to_owned()]);
}
