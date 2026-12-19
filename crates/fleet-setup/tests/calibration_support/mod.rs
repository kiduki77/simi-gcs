//! The vehicle side of the calibration and reboot tests (G5-17). A fake link records every command
//! and answers it as each test scripts, a fake fleet and a test clock move only when a test moves
//! them, and the test writes the vehicle's frames to the frame feed. Nothing here waits on the
//! wall clock: waits end on what the GCS publishes, and time passes only on tokio's paused clock.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_setup::calibration::{CalibrationViews, Calibrations};
use fleet_setup::params::{ParamWrites, Params};
use ops_api::link::CommandAnswer;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, EarlierCopies,
    FleetSnapshot, Fresh, IdentityState, LinkAdminError, LinkControl, LinkEpoch, LinkId, LinkSpec,
    LinkState, LinkStatus, MavlinkFrame, ParamError, ParamName, ParamReading, Priority, QueuedBy,
    RouteSummary, SendError, Stamp, Sysid, TargetComponent, VehicleOrigin, VehicleResult,
    VehicleSnapshot, VehicleStates,
};
use serde_json::Value;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    ATTITUDE_DATA, COMMAND_ACK_DATA, HEARTBEAT_DATA, MAG_CAL_PROGRESS_DATA, MAG_CAL_REPORT_DATA,
    MagCalStatus, MavCmd, MavMessage, MavResult, MavSeverity, RC_CHANNELS_DATA, STATUSTEXT_DATA,
    SYSTEM_TIME_DATA,
};
use simi_mavlink::{Firmware, IntType, MavCommand, ParamType, ParamValue, Profile};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tower::ServiceExt;

pub const PREFIX: &str = "/api/fleet/v1";
pub const ADMIN: &str = "admin";
pub const OPERATOR: &str = "operator";
pub const S1: u8 = 1;
/// A sysid the fleet does not hold.
pub const STRANGER: u8 = 9;

pub const PREFLIGHT_CALIBRATION: u32 = 241;
pub const REBOOT_SHUTDOWN: u32 = 246;
pub const START_MAG_CAL: u32 = 42424;
pub const CANCEL_MAG_CAL: u32 = 42426;
/// ArduPilot reboots an armed vehicle only with this in param 6.
pub const FORCE_REBOOT: f32 = 20_190_226.0;

pub const I8: ParamType = ParamType::Int(IntType::I8);
pub const I16: ParamType = ParamType::Int(IntType::I16);
pub const I32: ParamType = ParamType::Int(IntType::I32);
pub const REAL: ParamType = ParamType::Real32;

/// Session deadlines from the design, plus one second.
pub const PAST_GYRO_DEADLINE: Duration = Duration::from_secs(121);
pub const PAST_COMPASS_DEADLINE: Duration = Duration::from_secs(901);
pub const PAST_RC_DEADLINE: Duration = Duration::from_secs(1201);
/// The reboot's turn hold gives up 120 s after the answer.
pub const PAST_REBOOT_GIVE_UP: Duration = Duration::from_secs(121);

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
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

/// A clock that moves only when the test moves it. The guard and the frame stamps read it, so a
/// slow machine never makes an observation stale.
pub struct TestClock {
    now: Mutex<Stamp>,
}

impl TestClock {
    fn new() -> TestClock {
        TestClock {
            now: Mutex::new(Stamp::now()),
        }
    }

    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap();
        now.mono += by;
        now.wall += by;
    }

    /// A moment `by` before now.
    pub fn ago(&self, by: Duration) -> Stamp {
        let now = self.now();
        Stamp {
            mono: now
                .mono
                .checked_sub(by)
                .expect("the machine has been up for a while"),
            wall: now.wall - by,
        }
    }
}

impl Clock for TestClock {
    fn now(&self) -> Stamp {
        *self.now.lock().unwrap()
    }
}

/// One command the GCS queued.
#[derive(Debug, Clone)]
pub struct Sent {
    pub sysid: Sysid,
    pub component: TargetComponent,
    pub command: MavCommand,
    pub by: QueuedBy,
    pub earlier: EarlierCopies,
}

impl Sent {
    pub fn id(&self) -> u32 {
        self.command.command() as u32
    }

    /// Every command of this unit is a COMMAND_LONG.
    pub fn params(&self) -> [f32; 7] {
        match &self.command {
            MavCommand::Long(long) => long.params(),
            MavCommand::Int(_) => panic!("{self:?} went as COMMAND_INT"),
        }
    }

    /// The all-zero MAV_CMD_PREFLIGHT_CALIBRATION: PX4's cancel, and the RC restore on both.
    pub fn is_calibration_stop(&self) -> bool {
        self.id() == PREFLIGHT_CALIBRATION && self.params() == [0.0; 7]
    }

    pub fn is_start(&self) -> bool {
        self.id() == START_MAG_CAL
            || (self.id() == PREFLIGHT_CALIBRATION && self.params() != [0.0; 7])
    }

    pub fn is_rc_start(&self) -> bool {
        self.id() == PREFLIGHT_CALIBRATION && self.params()[3] == 1.0
    }
}

/// How the fake link answers one queued command.
pub enum Reply {
    Now(Result<(), SendError>),
    /// The answer comes when the test sends it.
    Later(oneshot::Receiver<Result<(), SendError>>),
}

impl Reply {
    pub fn accepted() -> Reply {
        Reply::Now(Ok(()))
    }

    pub fn refused(result: VehicleResult) -> Reply {
        Reply::Now(Err(SendError::VehicleRejected(result)))
    }

    pub fn no_ack() -> Reply {
        Reply::Now(Err(SendError::NoAck))
    }

    pub fn ambiguous() -> Reply {
        Reply::Now(Err(SendError::AckAmbiguous))
    }

    pub fn later() -> (Reply, oneshot::Sender<Result<(), SendError>>) {
        let (answer, reply) = oneshot::channel();
        (Reply::Later(reply), answer)
    }
}

pub type Script = Box<dyn FnMut(&Sent) -> Reply + Send>;
/// One way the vehicle answers, for tables of cases.
pub type Answer = fn() -> Reply;
/// One way the fleet stops trusting the vehicle.
pub type Block = fn(Shape) -> Shape;
type Hook = Box<dyn FnOnce() + Send>;

/// A flight controller's parameters as the fake link reads and writes them.
#[derive(Default)]
pub struct Vehicle {
    pub values: BTreeMap<String, (ParamValue, ParamType)>,
    /// Parameters the vehicle stores as this value whatever is written.
    pub clamps: BTreeMap<String, ParamValue>,
    /// Parameters the vehicle never answers a read of.
    pub unreadable: BTreeSet<String>,
    /// Every write, as `NAME=value`.
    pub writes: Vec<String>,
}

fn value_of(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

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

pub struct FakeLink {
    pub vehicle: Arc<Mutex<Vehicle>>,
    sent: Mutex<Vec<Sent>>,
    sent_count: watch::Sender<usize>,
    script: Mutex<Script>,
    /// Runs inside the next parameter write, after the vehicle stored the value.
    pub on_write: Mutex<Option<Hook>>,
    /// While set, parameter writes wait for it after the vehicle stored the value.
    pub hold_write: Mutex<Option<Arc<Notify>>>,
    writes_count: watch::Sender<usize>,
    /// While set, fetches wait for it.
    pub hold_fetch: Mutex<Option<Arc<Notify>>>,
    /// While set, every fetch fails without an answer.
    pub fail_fetches: AtomicBool,
    /// Set by a test once it has sent the vehicle's evidence of a reboot.
    pub evidence_sent: AtomicBool,
    /// One entry per fetch: whether the reboot evidence had been sent when it started.
    fetches: Mutex<Vec<bool>>,
    fetch_count: watch::Sender<usize>,
}

impl LinkControl for FakeLink {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unreachable!("not used by calibration")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unreachable!("not used by calibration")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        let sent = Sent {
            sysid,
            component,
            command,
            by,
            earlier,
        };
        self.sent.lock().unwrap().push(sent.clone());
        let reply = (self.script.lock().unwrap())(&sent);
        self.sent_count.send_modify(|count| *count += 1);
        let answer: CommandAnswer = match reply {
            Reply::Now(result) => Box::pin(async move { result }),
            Reply::Later(answer) => {
                Box::pin(async move { answer.await.unwrap_or(Err(SendError::NoAck)) })
            }
        };
        Box::pin(std::future::ready(answer))
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn read_param(
        &self,
        _: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let vehicle = self.vehicle.lock().unwrap();
        let read = reading(&vehicle, &name)
            .filter(|_| !vehicle.unreadable.contains(name.as_str()))
            .ok_or(ParamError::NoResponse);
        Box::pin(async move { read })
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
            let read = reading(&vehicle, &name).unwrap();
            match clamp {
                Some(echoed) => Err(ParamError::Rejected { echoed }),
                None => Ok(read),
            }
        };
        self.writes_count.send_modify(|count| *count += 1);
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
        self.fetches
            .lock()
            .unwrap()
            .push(self.evidence_sent.load(Ordering::SeqCst));
        self.fetch_count.send_modify(|count| *count += 1);
        let hold = self.hold_fetch.lock().unwrap().clone();
        let fail = self.fail_fetches.load(Ordering::SeqCst);
        let vehicle = Arc::clone(&self.vehicle);
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            if fail {
                return Err(ParamError::NoResponse);
            }
            let vehicle = vehicle.lock().unwrap();
            Ok(vehicle
                .values
                .keys()
                .map(|name| reading(&vehicle, &ParamName::new(name).unwrap()).unwrap())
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

/// What the fleet shows of the vehicle.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub alive: bool,
    pub trusted: bool,
    pub armed: Option<Armed>,
    /// The armed observation is older than the guard trusts.
    pub stale: bool,
    pub epoch: LinkEpoch,
}

impl Shape {
    pub fn armed(self) -> Shape {
        Shape {
            armed: Some(Armed::Armed),
            ..self
        }
    }

    pub fn armed_unknown(self) -> Shape {
        Shape {
            armed: None,
            ..self
        }
    }

    pub fn stale(self) -> Shape {
        Shape {
            stale: true,
            ..self
        }
    }

    pub fn link_lost(self) -> Shape {
        Shape {
            alive: false,
            ..self
        }
    }

    pub fn identity_conflict(self) -> Shape {
        Shape {
            trusted: false,
            ..self
        }
    }

    pub fn reconnected(self) -> Shape {
        Shape {
            epoch: LinkEpoch::fresh(),
            ..self
        }
    }

    /// Every way the guard refuses, with the reason it gives.
    pub fn blocks() -> [(Block, &'static str); 5] {
        [
            (Shape::armed, "armed"),
            (Shape::armed_unknown, "armed_unknown"),
            (Shape::stale, "stale"),
            (Shape::link_lost, "link_lost"),
            (Shape::identity_conflict, "armed_unknown"),
        ]
    }

    pub fn blocked(self) -> [(Shape, &'static str); 5] {
        Shape::blocks().map(|(block, reason)| (block(self), reason))
    }
}

/// The vehicle's frames as its autopilot sends them. Each frame is stamped strictly after
/// everything before it and strictly before everything after it on the test clock.
#[derive(Clone)]
pub struct Feed {
    frames: broadcast::Sender<MavlinkFrame>,
    clock: Arc<TestClock>,
}

impl Feed {
    pub fn by_component(&self, component: u8, message: MavMessage) {
        self.clock.advance(Duration::from_millis(1));
        let received = self.clock.now();
        self.clock.advance(Duration::from_millis(1));
        let _ = self.frames.send(MavlinkFrame {
            link: LinkId::new(1),
            header: MavHeader {
                system_id: u32::from(S1),
                component_id: component,
                sequence: 0,
            },
            message,
            signed: false,
            received,
        });
    }

    pub fn frame(&self, message: MavMessage) {
        self.by_component(1, message);
    }

    /// A COMMAND_ACK from the autopilot to `target` (system, component).
    pub fn ack_to(&self, command: u32, result: MavResult, target: (u8, u8)) {
        self.frame(ack_message(command, result, target));
    }

    /// A COMMAND_ACK from the autopilot to this GCS, 255/0.
    pub fn ack(&self, command: u32, result: MavResult) {
        self.ack_to(command, result, (255, 0));
    }

    pub fn statustext(&self, text: &str) {
        self.frame(MavMessage::STATUSTEXT(STATUSTEXT_DATA {
            severity: MavSeverity::MAV_SEVERITY_INFO,
            text: text.into(),
            id: 0,
            chunk_seq: 0,
        }));
    }

    /// One RC_CHANNELS sample. Channels past `values` are unused.
    pub fn rc(&self, values: &[u16]) {
        let mut raw = [u16::MAX; 18];
        raw[..values.len()].copy_from_slice(values);
        self.frame(MavMessage::RC_CHANNELS(RC_CHANNELS_DATA {
            time_boot_ms: 0,
            chan1_raw: raw[0],
            chan2_raw: raw[1],
            chan3_raw: raw[2],
            chan4_raw: raw[3],
            chan5_raw: raw[4],
            chan6_raw: raw[5],
            chan7_raw: raw[6],
            chan8_raw: raw[7],
            chan9_raw: raw[8],
            chan10_raw: raw[9],
            chan11_raw: raw[10],
            chan12_raw: raw[11],
            chan13_raw: raw[12],
            chan14_raw: raw[13],
            chan15_raw: raw[14],
            chan16_raw: raw[15],
            chan17_raw: raw[16],
            chan18_raw: raw[17],
            chancount: values.len() as u8,
            rssi: u8::MAX,
        }));
    }

    pub fn mag_progress(&self, compass: u8, cal_mask: u8, completion_pct: u8) {
        self.frame(MavMessage::MAG_CAL_PROGRESS(MAG_CAL_PROGRESS_DATA {
            compass_id: compass,
            cal_mask,
            cal_status: MagCalStatus::MAG_CAL_RUNNING_STEP_ONE,
            attempt: 1,
            completion_pct,
            ..MAG_CAL_PROGRESS_DATA::DEFAULT
        }));
    }

    pub fn mag_report(&self, compass: u8, cal_mask: u8, status: MagCalStatus, fitness: f32) {
        self.frame(MavMessage::MAG_CAL_REPORT(MAG_CAL_REPORT_DATA {
            compass_id: compass,
            cal_mask,
            cal_status: status,
            fitness,
            autosaved: 1,
            ..MAG_CAL_REPORT_DATA::DEFAULT
        }));
    }

    pub fn system_time(&self, time_boot_ms: u32) {
        self.frame(MavMessage::SYSTEM_TIME(SYSTEM_TIME_DATA {
            time_unix_usec: 0,
            time_boot_ms,
        }));
    }

    pub fn attitude(&self, time_boot_ms: u32) {
        self.frame(MavMessage::ATTITUDE(ATTITUDE_DATA {
            time_boot_ms,
            ..ATTITUDE_DATA::DEFAULT
        }));
    }

    pub fn heartbeat(&self) {
        self.frame(MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
    }

    /// Boot time going back: the autopilot restarted.
    pub fn rebooted(&self) {
        self.system_time(1_000);
        self.attitude(1_000);
    }
}

pub fn ack_message(command: u32, result: MavResult, target: (u8, u8)) -> MavMessage {
    let command = num_command(command);
    MavMessage::COMMAND_ACK(COMMAND_ACK_DATA {
        command,
        result,
        target_system: target.0,
        target_component: target.1,
        ..COMMAND_ACK_DATA::DEFAULT
    })
}

fn num_command(command: u32) -> MavCmd {
    match command {
        PREFLIGHT_CALIBRATION => MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION,
        REBOOT_SHUTDOWN => MavCmd::MAV_CMD_PREFLIGHT_REBOOT_SHUTDOWN,
        START_MAG_CAL => MavCmd::MAV_CMD_DO_START_MAG_CAL,
        CANCEL_MAG_CAL => MavCmd::MAV_CMD_DO_CANCEL_MAG_CAL,
        400 => MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        other => panic!("no MavCmd {other} in these tests"),
    }
}

/// ArduCopter's parameters for these tests: RC ranges for channels 1 to 8 that differ from any
/// range a test measures, the throttle failsafe, and two ordinary parameters.
pub fn copter() -> Vec<(String, f64, ParamType)> {
    let mut params = rc_params(8);
    params.extend([
        ("FS_THR_ENABLE".to_owned(), 1.0, I8),
        ("FS_THR_VALUE".to_owned(), 975.0, I16),
        ("RCMAP_THROTTLE".to_owned(), 3.0, I8),
        ("WPNAV_SPEED".to_owned(), 1000.0, REAL),
        ("ESC_CALIBRATION".to_owned(), 0.0, I8),
    ]);
    params
}

/// PX4's parameters for these tests, the RC loss threshold off.
pub fn px4() -> Vec<(String, f64, ParamType)> {
    let mut params = rc_params(8);
    params.extend([
        ("RC_FAILS_THR".to_owned(), 0.0, I32),
        ("RC_MAP_FAILSAFE".to_owned(), 0.0, I32),
        ("RC_MAP_THROTTLE".to_owned(), 3.0, I32),
        ("MPC_XY_CRUISE".to_owned(), 5.0, REAL),
    ]);
    params
}

fn rc_params(channels: u8) -> Vec<(String, f64, ParamType)> {
    (1..=channels)
        .flat_map(|channel| {
            [
                (format!("RC{channel}_MIN"), 1101.0, I16),
                (format!("RC{channel}_MAX"), 1901.0, I16),
                (format!("RC{channel}_TRIM"), 1501.0, I16),
            ]
        })
        .collect()
}

pub fn with(
    mut params: Vec<(String, f64, ParamType)>,
    name: &str,
    value: f64,
) -> Vec<(String, f64, ParamType)> {
    let ty = params
        .iter()
        .find(|(n, _, _)| n == name)
        .map_or(I32, |(_, _, ty)| *ty);
    params.retain(|(n, _, _)| n != name);
    params.push((name.to_owned(), value, ty));
    params
}

pub fn without(
    mut params: Vec<(String, f64, ParamType)>,
    names: &[&str],
) -> Vec<(String, f64, ParamType)> {
    params.retain(|(n, _, _)| !names.contains(&n.as_str()));
    params
}

fn snapshot(sysid: Sysid, firmware: Firmware, shape: Shape, clock: &TestClock) -> VehicleSnapshot {
    let now = clock.now();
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
        VehicleOrigin::Real,
        link,
        identity,
        Availabilities::from_fn(|_| Availability::Allowed),
        now,
    );
    snapshot.link_epoch = shape.epoch;
    snapshot.profile = Profile::Resolved { firmware };
    let observed = if shape.stale {
        clock.ago(Duration::from_secs(10))
    } else {
        now
    };
    snapshot.armed = match shape.armed {
        Some(armed) => Fresh::observed((armed, ArmedBasis::Telemetry), observed),
        None => Fresh::unknown(),
    };
    snapshot
}

/// Calls the API as `actor`. Clones share the router, so a call can run in its own task.
#[derive(Clone)]
pub struct Caller {
    router: Router,
}

impl Caller {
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
}

/// The GCS side under test, with one vehicle, sysid 1, connected and its list fetched.
pub struct Gcs {
    pub firmware: Firmware,
    pub caller: Caller,
    pub store: Store,
    pub link: Arc<FakeLink>,
    pub clock: Arc<TestClock>,
    pub feed: Feed,
    pub params: Params,
    pub calibrations: Calibrations,
    fleet: watch::Sender<FleetSnapshot>,
    shape: Mutex<Shape>,
    _dir: TempDir,
}

impl Gcs {
    pub async fn ardupilot() -> Gcs {
        Gcs::new(Firmware::ArduPilot, copter()).await
    }

    pub async fn px4() -> Gcs {
        Gcs::new(Firmware::Px4, px4()).await
    }

    pub async fn new(firmware: Firmware, params: Vec<(String, f64, ParamType)>) -> Gcs {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
        let clock = Arc::new(TestClock::new());
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        let (frames, frames_rx) = broadcast::channel(4096);
        let vehicle = Arc::new(Mutex::new(Vehicle {
            values: params
                .iter()
                .map(|(name, value, ty)| (name.clone(), (value_of(*value, *ty), *ty)))
                .collect(),
            ..Vehicle::default()
        }));
        let link = Arc::new(FakeLink {
            vehicle,
            sent: Mutex::default(),
            sent_count: watch::Sender::new(0),
            script: Mutex::new(Box::new(|_| Reply::accepted())),
            on_write: Mutex::default(),
            hold_write: Mutex::default(),
            writes_count: watch::Sender::new(0),
            hold_fetch: Mutex::default(),
            fail_fetches: AtomicBool::new(false),
            evidence_sent: AtomicBool::new(false),
            fetches: Mutex::default(),
            fetch_count: watch::Sender::new(0),
        });
        let states: Arc<dyn VehicleStates> = Arc::new(FakeFleet {
            fleet: fleet.clone(),
        });
        let params = Params::spawn(link.clone(), Arc::clone(&states), frames_rx);
        let guard = ArmedGuard::new(states, clock.clone());
        let writes = ParamWrites::new(params.clone(), guard.clone(), store.clone());
        let calibrations =
            Calibrations::new(writes.clone(), guard, clock.clone(), frames.subscribe());
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, params.routes())
            .nest(PREFIX, writes.routes())
            .nest(PREFIX, calibrations.routes())
            .into_parts();
        let shape = Shape {
            alive: true,
            trusted: true,
            armed: Some(Armed::Disarmed),
            stale: false,
            epoch: LinkEpoch::fresh(),
        };
        let gcs = Gcs {
            firmware,
            caller: Caller { router },
            store,
            link,
            feed: Feed {
                frames,
                clock: clock.clone(),
            },
            clock,
            params,
            calibrations,
            fleet,
            shape: Mutex::new(shape),
            _dir: dir,
        };
        gcs.put(shape);
        gcs.until_list().await;
        gcs
    }

    /// The vehicle as connected, disarmed and trusted, in its current epoch.
    pub fn ready(&self) -> Shape {
        let shape = *self.shape.lock().unwrap();
        Shape {
            alive: true,
            trusted: true,
            armed: Some(Armed::Disarmed),
            stale: false,
            ..shape
        }
    }

    /// Shows the vehicle as `shape`, observed now on the test clock.
    pub fn put(&self, shape: Shape) {
        *self.shape.lock().unwrap() = shape;
        let vehicle = snapshot(sysid(S1), self.firmware, shape, &self.clock);
        self.fleet.send_modify(|fleet| {
            let mut vehicles = BTreeMap::clone(fleet);
            vehicles.insert(sysid(S1), Arc::new(vehicle));
            *fleet = Arc::new(vehicles);
        });
    }

    /// Shows the vehicle as a shape from anywhere, such as inside a fake link call.
    pub fn putter(&self) -> impl Fn(Shape) + Send + 'static {
        let fleet = self.fleet.clone();
        let clock = Arc::clone(&self.clock);
        let firmware = self.firmware;
        move |shape| {
            let vehicle = snapshot(sysid(S1), firmware, shape, &clock);
            fleet.send_modify(|fleet| {
                let mut vehicles = BTreeMap::clone(fleet);
                vehicles.insert(sysid(S1), Arc::new(vehicle));
                *fleet = Arc::new(vehicles);
            });
        }
    }

    /// Waits until the vehicle's list is loaded in the epoch the fleet shows.
    pub async fn until_list(&self) {
        let mut book = self.params.subscribe();
        book.wait_for(|book| {
            book.vehicles
                .get(&sysid(S1))
                .is_some_and(|vehicle| vehicle.list.is_some())
        })
        .await
        .unwrap();
    }

    /// Scripts how the link answers every command queued from now on.
    pub fn answer(&self, script: impl FnMut(&Sent) -> Reply + Send + 'static) {
        *self.link.script.lock().unwrap() = Box::new(script);
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.link.sent.lock().unwrap().clone()
    }

    pub async fn until_sent(&self, count: usize) {
        let mut sent = self.link.sent_count.subscribe();
        sent.wait_for(|sent| *sent >= count).await.unwrap();
    }

    pub fn param_writes(&self) -> Vec<String> {
        self.link.vehicle.lock().unwrap().writes.clone()
    }

    pub async fn until_param_writes(&self, count: usize) {
        let mut writes = self.link.writes_count.subscribe();
        writes.wait_for(|writes| *writes >= count).await.unwrap();
    }

    pub fn held(&self, name: &str) -> ParamValue {
        self.link.vehicle.lock().unwrap().values[name].0
    }

    /// Whether each fetch so far started after the test sent the reboot evidence.
    pub fn fetches(&self) -> Vec<bool> {
        self.link.fetches.lock().unwrap().clone()
    }

    pub async fn until_fetches(&self, count: usize) {
        let mut fetches = self.link.fetch_count.subscribe();
        fetches.wait_for(|fetches| *fetches >= count).await.unwrap();
    }

    pub async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.caller.call(ADMIN, method, path, body).await
    }

    pub async fn start(&self, kind: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/vehicles/{S1}/calibrations"),
            serde_json::json!({ "kind": kind }),
        )
        .await
    }

    pub fn spawn_start(&self, kind: &str) -> JoinHandle<(StatusCode, Value)> {
        let caller = self.caller.clone();
        let body = serde_json::json!({ "kind": kind });
        tokio::spawn(async move {
            caller
                .call(ADMIN, "POST", &format!("/vehicles/{S1}/calibrations"), body)
                .await
        })
    }

    pub async fn cancel(&self, id: &Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/vehicles/{S1}/calibrations/{id}/cancel"),
            Value::Null,
        )
        .await
    }

    pub async fn apply(&self, session: &Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/vehicles/{S1}/rc-calibration/apply"),
            serde_json::json!({ "session_id": session }),
        )
        .await
    }

    pub async fn reboot(&self) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/vehicles/{S1}/reboot"),
            serde_json::json!({ "link_drop_acknowledged": true }),
        )
        .await
    }

    pub fn spawn_reboot(&self) -> JoinHandle<(StatusCode, Value)> {
        let caller = self.caller.clone();
        tokio::spawn(async move {
            caller
                .call(
                    ADMIN,
                    "POST",
                    &format!("/vehicles/{S1}/reboot"),
                    serde_json::json!({ "link_drop_acknowledged": true }),
                )
                .await
        })
    }

    /// The vehicle's parameter list as the API shows it, `null` when there is none.
    pub async fn list(&self) -> Value {
        let (status, body) = self
            .call("GET", &format!("/vehicles/{S1}/params"), Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["list"].clone()
    }

    /// A G5-16 write to the vehicle's current list, or to no list when it has none.
    pub async fn write(&self, name: &str, value: f64) -> (StatusCode, Value) {
        let list = self.list().await;
        let revision = list["revision"].as_u64().unwrap_or(0);
        self.call(
            "PUT",
            &format!("/vehicles/{S1}/params"),
            serde_json::json!({ "name": name, "value": value, "list_revision": revision }),
        )
        .await
    }

    pub fn spawn_write(
        &self,
        name: &str,
        value: f64,
        revision: &Value,
    ) -> JoinHandle<(StatusCode, Value)> {
        let caller = self.caller.clone();
        let body = serde_json::json!({ "name": name, "value": value, "list_revision": revision });
        tokio::spawn(async move {
            caller
                .call(ADMIN, "PUT", &format!("/vehicles/{S1}/params"), body)
                .await
        })
    }

    /// The vehicle's newest session as the app stream carries it.
    pub fn view(&self) -> Option<Value> {
        self.calibrations
            .subscribe()
            .borrow()
            .get(&sysid(S1))
            .map(|view| serde_json::to_value(view).unwrap())
    }

    /// Waits until the vehicle's newest session satisfies `done`.
    pub async fn view_until(&self, done: impl Fn(&Value) -> bool) -> Value {
        let mut views = self.calibrations.subscribe();
        let views = views
            .wait_for(|views: &CalibrationViews| {
                views
                    .get(&sysid(S1))
                    .is_some_and(|view| done(&serde_json::to_value(view).unwrap()))
            })
            .await
            .unwrap();
        serde_json::to_value(&views[&sysid(S1)]).unwrap()
    }

    /// Waits until session `id` is in `state`.
    pub async fn until_state(&self, id: &Value, state: &str) -> Value {
        let id = id.clone();
        let state = state.to_owned();
        self.view_until(move |view| view["id"] == id && view["state"] == state)
            .await
    }

    /// Waits until session `id` has ended, whichever way.
    pub async fn until_ended(&self, id: &Value) -> Value {
        let id = id.clone();
        self.view_until(move |view| view["id"] == id && view["state"] != "running")
            .await
    }

    pub async fn audits(&self, kind: &'static str) -> Vec<Value> {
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

    /// Waits until `count` audit rows of `kind` exist. The handler or the session writes them
    /// after it answers, so a test waits for them rather than reading once.
    pub async fn until_audits(&self, kind: &'static str, count: usize) -> Vec<Value> {
        loop {
            let audits = self.audits(kind).await;
            if audits.len() >= count {
                return audits;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Waits for `wait` while `call` runs. A call that ends first fails the test with its panic or
/// its answer, so a test never waits for a command a failed call will never send.
pub async fn before<T: std::fmt::Debug>(
    call: &mut JoinHandle<T>,
    wait: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        biased;
        () = wait => {}
        ended = call => match ended {
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            other => panic!("the call ended before the wait: {other:?}"),
        },
    }
}

/// The answer's error code, for a readable assertion.
pub fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or("<none>")
}

pub fn unix_ms_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
