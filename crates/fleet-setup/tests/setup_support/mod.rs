//! A GCS with one vehicle behind a fake link, for the setup wizard, baseline and design proposal
//! tests. Time is a fixed clock and every interleaving is driven by fake-link hooks, so nothing
//! here depends on how fast the machine is.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use design_api::{ParamBaseline, VehicleDesignRef};
use fleet_setup::params::{FetchState, ParamWrites, Params};
use fleet_setup::{DesignUnavailable, LinkedDesigns, Setup};
use ops_api::link::CommandAnswer;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Battery, Clock, FixType,
    FleetSnapshot, Fresh, GpsFix, IdentityState, LinkAdminError, LinkControl, LinkEpoch, LinkId,
    LinkSpec, LinkState, LinkStatus, MavlinkFrame, ParamError, ParamName, ParamReading, Priority,
    RouteSummary, SensorHealth, SensorState, Stamp, Sysid, TargetComponent, VehicleOrigin,
    VehicleSnapshot, VehicleStates,
};
use serde_json::{Map, Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{AUTOPILOT_VERSION_DATA, MavMessage};
use simi_mavlink::{Firmware, IntType, MavCommand, ParamType, ParamValue, Profile};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Notify, broadcast, watch};
use tower::ServiceExt;

pub const PREFIX: &str = "/api/fleet/v1";
pub const ADMIN: &str = "admin";
pub const OPERATOR: &str = "operator";
pub const S1: u8 = 1;
pub const U8: ParamType = ParamType::Int(IntType::U8);
pub const I8: ParamType = ParamType::Int(IntType::I8);
pub const I16: ParamType = ParamType::Int(IntType::I16);
pub const I32: ParamType = ParamType::Int(IntType::I32);
pub const REAL: ParamType = ParamType::Real32;
pub const AP_45: Option<(u8, u8, u8)> = Some((4, 5, 7));
pub const AP_46: Option<(u8, u8, u8)> = Some((4, 6, 0));
pub const AP_48: Option<(u8, u8, u8)> = Some((4, 8, 1));
pub const PX4_117: Option<(u8, u8, u8)> = Some((1, 17, 0));
pub const AP_BASELINE: &str = "ardupilot-quad-plus-survey-sitl";
pub const DESIGN_HASH: &str = "4f2c9a1e0b7d3c5a6e8f9b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e";
pub const OTHER_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000001";

pub type Params3 = Vec<(&'static str, f64, ParamType)>;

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

/// Always the same moment, so a fresh observation never ages and a stale one is stale by
/// construction.
struct FixedClock(Stamp);

impl Clock for FixedClock {
    fn now(&self) -> Stamp {
        self.0
    }
}

pub fn value_of(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

/// A flight controller's parameters, as the fake link reads and writes them.
#[derive(Default)]
pub struct Vehicle {
    pub values: BTreeMap<String, (ParamValue, ParamType)>,
    /// Parameters the vehicle stores as this value whatever is written.
    pub clamps: BTreeMap<String, ParamValue>,
    /// Parameters the vehicle never answers a read of.
    pub unreadable: std::collections::BTreeSet<String>,
    /// Every write, as `NAME=value`.
    pub writes: Vec<String>,
}

type Hook = Box<dyn FnOnce() + Send>;

/// Holds the next write inside the link until released.
pub struct HeldWrite {
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

pub struct FakeLink {
    vehicle: Arc<StdMutex<Vehicle>>,
    /// Each runs inside the write of its parameter, after the vehicle stored the value.
    on_write: StdMutex<Vec<(String, Hook)>>,
    hold_fetch: StdMutex<Option<Arc<Notify>>>,
    hold_write: StdMutex<Option<HeldWrite>>,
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
        unreachable!("setup never sends commands")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        unreachable!("setup never sends commands")
    }

    fn read_param(
        &self,
        _: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let vehicle = self.vehicle.lock().unwrap();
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
            let clamp = vehicle.clamps.get(name.as_str()).copied();
            let stored = clamp.unwrap_or(value_of(value, ty));
            vehicle
                .values
                .insert(name.as_str().to_owned(), (stored, ty));
            let reading = Self::reading(&vehicle, &name).unwrap();
            match clamp {
                Some(echoed) => Err(ParamError::Rejected { echoed }),
                None => Ok(reading),
            }
        };
        let hook = {
            let mut hooks = self.on_write.lock().unwrap();
            hooks
                .iter()
                .position(|(hooked, _)| hooked == name.as_str())
                .map(|index| hooks.remove(index).1)
        };
        if let Some(hook) = hook {
            hook();
        }
        let held = self.hold_write.lock().unwrap().take();
        Box::pin(async move {
            if let Some(held) = held {
                held.entered.notify_one();
                held.release.notified().await;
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

/// What the registry answers for the vehicle's linked design.
pub type Linked = Result<Option<(VehicleDesignRef, ParamBaseline)>, DesignUnavailable>;

pub struct FakeDesigns {
    pub linked: StdMutex<Linked>,
}

impl LinkedDesigns for FakeDesigns {
    fn linked(&self, sysid: Sysid) -> BoxFuture<'_, Linked> {
        let answer = if sysid.get() == S1 {
            self.linked.lock().unwrap().clone()
        } else {
            Ok(None)
        };
        Box::pin(async move { answer })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArmedSeen {
    Disarmed,
    Armed,
    Unknown,
    /// Disarmed, observed long before the clock's now.
    StaleDisarmed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub battery_voltage: Option<f64>,
    pub rc: Option<SensorState>,
    pub gps_sensor: Option<SensorState>,
    pub gps_fix: Option<FixType>,
}

impl Telemetry {
    pub fn full() -> Telemetry {
        Telemetry {
            battery_voltage: Some(16.4),
            rc: Some(SensorState::Ok),
            gps_sensor: Some(SensorState::Ok),
            gps_fix: Some(FixType::Fix3d),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Shape {
    pub firmware: Firmware,
    pub origin: VehicleOrigin,
    pub alive: bool,
    pub trusted: bool,
    pub armed: ArmedSeen,
    pub epoch: LinkEpoch,
    pub telemetry: Telemetry,
}

impl Shape {
    pub fn ready(firmware: Firmware) -> Shape {
        Shape {
            firmware,
            origin: VehicleOrigin::Real,
            alive: true,
            trusted: true,
            armed: ArmedSeen::Disarmed,
            epoch: LinkEpoch::fresh(),
            telemetry: Telemetry::full(),
        }
    }

    pub fn sim(firmware: Firmware) -> Shape {
        Shape {
            origin: sim_origin(),
            ..Shape::ready(firmware)
        }
    }

    pub fn armed(&self, armed: ArmedSeen) -> Shape {
        Shape {
            armed,
            ..self.clone()
        }
    }

    pub fn reconnected(&self) -> Shape {
        Shape {
            epoch: LinkEpoch::fresh(),
            ..self.clone()
        }
    }

    /// Every way the vehicle's state blocks a parameter write, with the reason each gives.
    pub fn blocked(&self) -> Vec<(Shape, &'static str)> {
        vec![
            (self.armed(ArmedSeen::Armed), "armed"),
            (self.armed(ArmedSeen::Unknown), "armed_unknown"),
            (self.armed(ArmedSeen::StaleDisarmed), "stale"),
            (
                Shape {
                    alive: false,
                    ..self.clone()
                },
                "link_lost",
            ),
            (
                Shape {
                    trusted: false,
                    ..self.clone()
                },
                "armed_unknown",
            ),
        ]
    }
}

pub fn sim_origin() -> VehicleOrigin {
    VehicleOrigin::Sim {
        studio: "studio-test".to_owned(),
        run_id: "run-1".to_owned(),
    }
}

fn sensor_health(telemetry: &Telemetry) -> Option<SensorHealth> {
    if telemetry.rc.is_none() && telemetry.gps_sensor.is_none() {
        return None;
    }
    Some(SensorHealth {
        gyro: SensorState::Absent,
        accel: SensorState::Absent,
        mag: SensorState::Absent,
        baro: SensorState::Absent,
        gps: telemetry.gps_sensor.unwrap_or(SensorState::Absent),
        ekf: SensorState::Absent,
        rc: telemetry.rc.unwrap_or(SensorState::Absent),
        prearm_check: SensorState::Absent,
    })
}

fn snapshot(sysid: Sysid, shape: &Shape, now: Stamp) -> VehicleSnapshot {
    let route = RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(0),
        signed: false,
    };
    let link = if shape.alive {
        LinkState::Alive {
            route,
            last_heartbeat: now,
        }
    } else {
        LinkState::Lost {
            since: now,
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
        shape.origin.clone(),
        link,
        identity,
        Availabilities::from_fn(|_| Availability::Allowed),
        now,
    );
    snapshot.link_epoch = shape.epoch;
    snapshot.profile = Profile::Resolved {
        firmware: shape.firmware,
    };
    let long_ago = Stamp {
        wall: now.wall - Duration::from_secs(60),
        mono: now.mono.checked_sub(Duration::from_secs(60)).unwrap(),
    };
    snapshot.armed = match shape.armed {
        ArmedSeen::Disarmed => Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), now),
        ArmedSeen::Armed => Fresh::observed((Armed::Armed, ArmedBasis::Telemetry), now),
        ArmedSeen::Unknown => Fresh::unknown(),
        ArmedSeen::StaleDisarmed => {
            Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), long_ago)
        }
    };
    let telemetry = &shape.telemetry;
    snapshot.battery = match telemetry.battery_voltage {
        Some(voltage) => Fresh::observed(
            Battery {
                voltage_v: Some(voltage),
                remaining_pct: Some(80.0),
                current_a: Some(1.2),
            },
            now,
        ),
        None => Fresh::unknown(),
    };
    snapshot.sensors = match sensor_health(telemetry) {
        Some(health) => Fresh::observed(health, now),
        None => Fresh::unknown(),
    };
    snapshot.gps = match telemetry.gps_fix {
        Some(fix) => Fresh::observed(
            GpsFix {
                fix,
                satellites: Some(12),
                hdop: None,
            },
            now,
        ),
        None => Fresh::unknown(),
    };
    snapshot
}

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

pub struct Server {
    pub router: Router,
    pub store: Store,
    pub link: Arc<FakeLink>,
    pub vehicle: Arc<StdMutex<Vehicle>>,
    pub fleet: watch::Sender<FleetSnapshot>,
    pub frames: broadcast::Sender<MavlinkFrame>,
    pub params: Params,
    pub designs: Arc<FakeDesigns>,
    pub now: Stamp,
    _dir: TempDir,
}

impl Server {
    pub async fn new(params: &[(&str, f64, ParamType)]) -> Server {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
        let now = Stamp::now();
        let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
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
            on_write: StdMutex::new(Vec::new()),
            hold_fetch: StdMutex::new(None),
            hold_write: StdMutex::new(None),
        });
        let states: Arc<dyn VehicleStates> = Arc::new(FakeFleet {
            fleet: fleet.clone(),
        });
        let params = Params::spawn(link.clone(), Arc::clone(&states), frames_rx);
        let guard = ArmedGuard::new(states, Arc::clone(&clock));
        let writes = ParamWrites::new(params.clone(), guard, store.clone());
        let designs = Arc::new(FakeDesigns {
            linked: StdMutex::new(Ok(None)),
        });
        let setup = Setup::new(
            writes.clone(),
            Arc::clone(&designs) as Arc<dyn LinkedDesigns>,
            clock,
        );
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, params.routes())
            .nest(PREFIX, writes.routes())
            .nest(PREFIX, setup.routes())
            .into_parts();
        Server {
            router,
            store,
            link,
            vehicle,
            fleet,
            frames,
            params,
            designs,
            now,
            _dir: dir,
        }
    }

    pub fn put(&self, shape: &Shape) {
        let snapshot = Arc::new(snapshot(sysid(S1), shape, self.now));
        self.fleet.send_modify(|fleet| {
            let mut vehicles = BTreeMap::clone(fleet);
            vehicles.insert(sysid(S1), snapshot);
            *fleet = Arc::new(vehicles);
        });
    }

    /// A hook that puts the vehicle in `shape` from inside the write of `name`.
    pub fn when_written(&self, name: &str, shape: &Shape) {
        let fleet = self.fleet.clone();
        let snapshot = Arc::new(snapshot(sysid(S1), shape, self.now));
        self.link.on_write.lock().unwrap().push((
            name.to_owned(),
            Box::new(move || {
                fleet.send_modify(|vehicles| {
                    let mut next = BTreeMap::clone(vehicles);
                    next.insert(sysid(S1), snapshot);
                    *vehicles = Arc::new(next);
                });
            }),
        ));
    }

    /// Holds the next write inside the link. Await `entered`, then `release` it.
    pub fn hold_next_write(&self) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.link.hold_write.lock().unwrap() = Some(HeldWrite {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (entered, release)
    }

    fn send_version(&self, (major, minor, patch): (u8, u8, u8)) {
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

    fn revision(&self) -> Option<u64> {
        self.params
            .book()
            .vehicles
            .get(&sysid(S1))
            .and_then(|vehicle| vehicle.list.as_ref())
            .map(|list| list.revision)
    }

    /// Waits until the vehicle has a fetched list other than `old`.
    pub async fn next_list(&self, old: Option<u64>) {
        let mut book = self.params.subscribe();
        book.wait_for(|book| {
            book.vehicles.get(&sysid(S1)).is_some_and(|vehicle| {
                matches!(vehicle.fetch, FetchState::Fetched { .. })
                    && vehicle.list.as_ref().map(|list| list.revision) != old
                    && vehicle.list.is_some()
            })
        })
        .await
        .unwrap();
    }

    /// Connects the vehicle as `shape`, in an epoch it has no list for yet, and waits for the
    /// list fetched in that epoch with the firmware `version` known before the fetch ends.
    pub async fn ready(&self, shape: &Shape, version: Option<(u8, u8, u8)>) -> Value {
        let old = self.revision();
        let hold = Arc::new(Notify::new());
        *self.link.hold_fetch.lock().unwrap() = Some(Arc::clone(&hold));
        let mut book = self.params.subscribe();
        self.put(shape);
        book.wait_for(|book| {
            book.vehicles
                .get(&sysid(S1))
                .is_some_and(|vehicle| matches!(vehicle.fetch, FetchState::Fetching { .. }))
        })
        .await
        .unwrap();
        if let Some(version) = version {
            book.borrow_and_update();
            self.send_version(version);
            book.changed().await.unwrap();
        }
        hold.notify_one();
        self.next_list(old).await;
        *self.link.hold_fetch.lock().unwrap() = None;
        let list = self.list().await;
        if let Some((major, minor, patch)) = version {
            assert_eq!(
                list["firmware_version"],
                format!("{major}.{minor}.{patch}"),
                "{list}"
            );
        }
        list
    }

    /// Fetches the list again in the same epoch and waits for it.
    pub async fn refetch(&self) {
        let old = self.revision();
        let (status, body) = self
            .call(
                ADMIN,
                "POST",
                &format!("/vehicles/{S1}/params/fetch"),
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        self.next_list(old).await;
    }

    pub async fn call(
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

    /// `call` on its own task, for a request that is held inside the link while another runs.
    pub fn spawn_call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: &Value,
    ) -> tokio::task::JoinHandle<(StatusCode, Value)> {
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
        let router = self.router.clone();
        tokio::spawn(async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        })
    }

    pub async fn list(&self) -> Value {
        let (status, body) = self
            .call(
                OPERATOR,
                "GET",
                &format!("/vehicles/{S1}/params"),
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["list"].clone()
    }

    pub async fn preview_as(
        &self,
        actor: &str,
        answers: &Map<String, Value>,
    ) -> (StatusCode, Value) {
        self.call(
            actor,
            "POST",
            &format!("/vehicles/{S1}/setup-wizard/preview"),
            json!({ "answers": answers }),
        )
        .await
    }

    pub async fn preview(&self, answers: &Map<String, Value>) -> Value {
        let (status, body) = self.preview_as(OPERATOR, answers).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    pub async fn apply_as(
        &self,
        actor: &str,
        answers: &Map<String, Value>,
        digest: &Value,
    ) -> (StatusCode, Value) {
        self.call(
            actor,
            "POST",
            &format!("/vehicles/{S1}/setup-wizard/apply"),
            json!({ "answers": answers, "plan_digest": digest }),
        )
        .await
    }

    pub async fn apply(&self, answers: &Map<String, Value>, digest: &Value) -> (StatusCode, Value) {
        self.apply_as(ADMIN, answers, digest).await
    }

    pub async fn baseline_apply_as(
        &self,
        actor: &str,
        id: &str,
        digest: &Value,
    ) -> (StatusCode, Value) {
        self.call(
            actor,
            "POST",
            &format!("/vehicles/{S1}/baseline/apply"),
            json!({ "baseline_id": id, "plan_digest": digest }),
        )
        .await
    }

    pub async fn baseline_apply(&self, id: &str, digest: &Value) -> (StatusCode, Value) {
        self.baseline_apply_as(ADMIN, id, digest).await
    }

    pub async fn compare(&self) -> (StatusCode, Value) {
        self.call(
            OPERATOR,
            "GET",
            &format!("/vehicles/{S1}/param-compare"),
            Value::Null,
        )
        .await
    }

    pub async fn proposal_preview(
        &self,
        proposal: &Value,
        selected: Option<&[&str]>,
    ) -> (StatusCode, Value) {
        let mut body = json!({ "proposal": proposal });
        if let Some(selected) = selected {
            body["selected"] = json!(selected);
        }
        self.call(
            OPERATOR,
            "POST",
            &format!("/vehicles/{S1}/param-proposal/preview"),
            body,
        )
        .await
    }

    pub async fn proposal_apply_as(
        &self,
        actor: &str,
        proposal: &Value,
        selected: &[&str],
        digest: &Value,
    ) -> (StatusCode, Value) {
        self.call(
            actor,
            "POST",
            &format!("/vehicles/{S1}/param-proposal/apply"),
            json!({ "proposal": proposal, "selected": selected, "plan_digest": digest }),
        )
        .await
    }

    pub async fn proposal_apply(
        &self,
        proposal: &Value,
        selected: &[&str],
        digest: &Value,
    ) -> (StatusCode, Value) {
        self.proposal_apply_as(ADMIN, proposal, selected, digest)
            .await
    }

    /// A G5-16 single write against the current list.
    pub async fn single_write(&self, name: &str, value: f64) {
        let list = self.list().await;
        let (status, body) = self
            .call(
                ADMIN,
                "PUT",
                &format!("/vehicles/{S1}/params"),
                json!({
                    "name": name,
                    "value": value,
                    "list_revision": list["revision"],
                    "confirm_out_of_range": true,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    pub async fn revert(&self, id: &Value) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            &format!("/vehicles/{S1}/params/batch/{id}/revert"),
            Value::Null,
        )
        .await
    }

    pub fn writes(&self) -> Vec<String> {
        self.vehicle.lock().unwrap().writes.clone()
    }

    pub fn held(&self, name: &str) -> ParamValue {
        self.vehicle.lock().unwrap().values[name].0
    }

    pub fn clamp(&self, name: &str, value: ParamValue) {
        self.vehicle
            .lock()
            .unwrap()
            .clamps
            .insert(name.to_owned(), value);
    }

    pub fn unreadable(&self, name: &str) {
        self.vehicle
            .lock()
            .unwrap()
            .unreadable
            .insert(name.to_owned());
    }

    pub fn link_design(&self, linked: Linked) {
        *self.designs.linked.lock().unwrap() = linked;
    }

    /// The params of every audit row of `kind`, oldest first.
    pub async fn audits(&self, kind: &'static str) -> Vec<Value> {
        self.audit_rows(kind)
            .await
            .into_iter()
            .map(|(_, params)| params)
            .collect()
    }

    /// The target and params of every audit row of `kind`, oldest first.
    pub async fn audit_rows(&self, kind: &'static str) -> Vec<(String, Value)> {
        self.store
            .read(move |conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT target, params_json FROM audit_events WHERE kind = ?1 ORDER BY id",
                    )
                    .map_err(StoreError::from)?;
                let rows = statement
                    .query_map([kind], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(StoreError::from)?
                    .map(|row| row.map_err(StoreError::from))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(target, text)| (target, serde_json::from_str(&text).unwrap()))
            .collect()
    }

    /// `base` with every question the preview still lists as unanswered answered: by the value
    /// the vehicle holds when the question names one, otherwise `unknown`. With `pin_prefills`,
    /// answers the vehicle or a baseline filled in are sent explicitly too, so the answers no
    /// longer depend on live telemetry. Returns the answers and their complete preview.
    pub async fn answer_everything(
        &self,
        base: &[(&str, &str)],
        pin_prefills: bool,
    ) -> (Map<String, Value>, Value) {
        let mut answers: Map<String, Value> = base
            .iter()
            .map(|(key, answer)| ((*key).to_owned(), json!(answer)))
            .collect();
        loop {
            let preview = self.preview(&answers).await;
            let unanswered = preview["unanswered"].as_array().unwrap().clone();
            if unanswered.is_empty() {
                if pin_prefills {
                    for question in preview["questions"].as_array().unwrap() {
                        let key = question["key"].as_str().unwrap();
                        if question["answer"].is_string() && !answers.contains_key(key) {
                            answers.insert(key.to_owned(), question["answer"].clone());
                        }
                    }
                }
                let preview = self.preview(&answers).await;
                assert_eq!(preview["complete"], true, "{preview}");
                assert_eq!(preview["invalid_answers"], json!([]), "{preview}");
                return (answers, preview);
            }
            for key in &unanswered {
                let key = key.as_str().unwrap();
                let question = question(&preview, key);
                let answer = match &question["current_answer"] {
                    Value::String(current) => current.clone(),
                    _ => "unknown".to_owned(),
                };
                let fresh = answers.insert(key.to_owned(), json!(answer)).is_none();
                assert!(
                    fresh,
                    "{key} stays unanswered after answering it: {preview}"
                );
            }
        }
    }
}

pub fn question<'a>(preview: &'a Value, key: &str) -> &'a Value {
    preview["questions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|question| question["key"] == key)
        .unwrap_or_else(|| panic!("question {key} in {preview}"))
}

pub fn answers(pairs: &[(&str, &str)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, answer)| ((*key).to_owned(), json!(answer)))
        .collect()
}

/// The names of `rows`, in their order.
pub fn names(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_owned())
        .collect()
}

/// Each row's outcome state, in order.
pub fn outcomes(rows: &Value) -> Vec<String> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row["outcome"]["state"].as_str().unwrap().to_owned())
        .collect()
}

pub fn baseline<'a>(preview: &'a Value, id: &str) -> &'a Value {
    preview["baselines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|baseline| baseline["id"] == id)
        .unwrap_or_else(|| panic!("baseline {id} in {preview}"))
}

pub fn baseline_ids(preview: &Value) -> Vec<String> {
    preview["baselines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|baseline| baseline["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The ArduPilot 4.5 copter the parity fixture also uses: quad X, failsafes mostly off.
pub fn ap_copter() -> Params3 {
    vec![
        ("BATT_CAPACITY", 3300.0, I32),
        ("BATT_FS_CRT_ACT", 0.0, I8),
        ("BATT_FS_LOW_ACT", 0.0, I8),
        ("EK3_SRC1_POSXY", 3.0, I8),
        ("ESC_CALIBRATION", 0.0, I8),
        ("FENCE_ACTION", 1.0, I8),
        ("FLOW_TYPE", 0.0, I8),
        ("FRAME_CLASS", 1.0, I8),
        ("FRAME_TYPE", 1.0, I8),
        ("FS_EKF_ACTION", 1.0, I8),
        ("FS_GCS_ENABLE", 0.0, I8),
        ("FS_THR_ENABLE", 1.0, I8),
        ("GPS_TYPE", 1.0, I8),
        ("GPS_TYPE2", 0.0, I8),
        ("LAND_SPEED", 50.0, I16),
        ("MOT_PWM_TYPE", 0.0, I8),
        ("PILOT_SPEED_UP", 250.0, I16),
        ("RTL_ALT", 1500.0, I32),
        ("SYSID_THISMAV", 1.0, U8),
        ("WPNAV_SPEED", 1000.0, REAL),
        ("WPNAV_SPEED_UP", 250.0, REAL),
    ]
}

pub fn edited(params: Params3, changes: &[(&str, Option<f64>)]) -> Params3 {
    params
        .into_iter()
        .filter_map(
            |(name, value, ty)| match changes.iter().find(|(n, _)| *n == name) {
                Some((_, Some(changed))) => Some((name, *changed, ty)),
                Some((_, None)) => None,
                None => Some((name, value, ty)),
            },
        )
        .collect()
}

/// The quad-plus copter `ardupilot-quad-plus-survey-sitl` matches, holding the baseline's safety
/// values already, so `baseline/apply` writes `LAND_SPEED`, `WPNAV_SPEED` and `WPNAV_SPEED_UP`.
pub fn ap_baseline_ready() -> Params3 {
    edited(
        ap_copter(),
        &[
            ("FRAME_TYPE", Some(0.0)),
            ("RTL_ALT", Some(3000.0)),
            ("FS_GCS_ENABLE", Some(1.0)),
            ("FENCE_ACTION", Some(1.0)),
            ("LAND_SPEED", Some(60.0)),
            ("WPNAV_SPEED_UP", Some(200.0)),
        ],
    )
}

/// Wizard answers on `ap_copter` that change three failsafes: `BATT_FS_LOW_ACT` 0 to 2,
/// `FENCE_ACTION` 1 to 2 and `FS_GCS_ENABLE` 0 to 1, written in that (name) order.
pub const AP_WIZARD: &[(&str, &str)] = &[
    ("setup_mode", "review"),
    ("low_battery_action", "return"),
    ("fence_action", "land"),
    ("gcs_loss_action", "return"),
];

pub fn design_ref(hash: &str) -> VehicleDesignRef {
    serde_json::from_value(json!({ "id": "x500-survey", "revision": 3, "content_hash": hash }))
        .unwrap()
}

pub fn design_baseline(ardupilot: &[(&str, f64)], px4: &[(&str, f64)]) -> ParamBaseline {
    let map = |values: &[(&str, f64)]| -> Value {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), json!(value)))
            .collect::<Map<_, _>>()
            .into()
    };
    serde_json::from_value(json!({ "ardupilot": map(ardupilot), "px4": map(px4) })).unwrap()
}

pub fn proposal(hash: &str, firmware: &str, items: &[(&str, f64)]) -> Value {
    json!({
        "format": "simi-param-proposal",
        "version": 1,
        "design": { "id": "x500-survey", "revision": 3, "content_hash": hash },
        "firmware": firmware,
        "items": items.iter().map(|(name, value)| json!({
            "name": name,
            "value": value,
            "reason": "from the design's tuning",
            "source": "simi-studio test",
        })).collect::<Vec<_>>(),
    })
}
