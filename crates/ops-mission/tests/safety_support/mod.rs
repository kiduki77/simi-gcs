//! A fake vehicle behind `ops-mission`'s safety ports, the real `ArmedGuard` over a fake fleet,
//! and a real store.
//!
//! The fake keeps a parameter table, answers reads by name (an unknown name gets no answer, as
//! ArduPilot does), and writes as `fleet-setup`'s safety write does: each row read fresh, bits
//! outside the mask kept, an equal value not sent, the guard checked before every send, a lost
//! write sent again up to three times, the first row that does not land stopping the rest.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FenceName, FleetSnapshot, Fresh,
    GuardDecision, GuardScope, GuardSite, IdentityState, LinkEpoch, LinkId, LinkState,
    MissionError, ParamError, ParamName, ParamReading, Priority, RouteSummary, Stamp, Sysid,
    SysidSet, SystemClock, UnverifiedCause, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_mission::plan::{
    BatteryReserve, FenceAction, MissionItem, PlanPoint, RallyPoint, ReserveAction, SafetyProfile,
};
use ops_mission::safety::{
    AckWarning, ConfirmLinkLoss, FenceFault, FenceHash, FenceSet, FenceShape, IndexRefusal,
    LinkLossChoice, OperatorChoice, ParamIndex, ParamWrite, PassCache, PortError, RallyFault,
    Reuse, RowOutcome, SafetyPlan, SafetyPushed, SafetyReader, SafetyVehicle, VehicleIdentity,
    VehicleTurns, Wanted, prepare_safety, push_safety, require_link_loss, verify_safety,
};
use serde_json::Value;
use simi_http::{Actor, ApiError, Role};
use simi_mavlink::{
    Firmware, FirmwareBuild, FirmwareVersion, IntType, ParamConvention, ParamType, ParamValue,
    Profile,
};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;

pub const S1: u8 = 1;
pub const I8: ParamType = ParamType::Int(IntType::I8);
pub const I16: ParamType = ParamType::Int(IntType::I16);
pub const I32: ParamType = ParamType::Int(IntType::I32);
pub const REAL: ParamType = ParamType::Real32;

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

pub fn name(text: &str) -> ParamName {
    ParamName::new(text).unwrap()
}

pub fn int(value: i64) -> ParamValue {
    ParamValue::Int(value)
}

pub fn real(value: f32) -> ParamValue {
    ParamValue::Real(value)
}

pub fn version(major: u8, minor: u8, patch: u8) -> FirmwareVersion {
    FirmwareVersion {
        major,
        minor,
        patch,
    }
}

pub fn operator() -> Actor {
    Actor::User {
        id: 1,
        username: "operator".to_owned(),
        role: Role::Operator,
    }
}

/// Lets every spawned task run to idle without moving the clock.
pub async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------------------------
// The fleet the guard reads.

#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub armed: Option<Armed>,
    pub alive: bool,
    pub trusted: bool,
    pub epoch: LinkEpoch,
    pub firmware: Firmware,
}

pub struct Fleet {
    fleet: watch::Sender<FleetSnapshot>,
    /// The last shape put for each vehicle. A live vehicle keeps reporting it.
    shapes: Mutex<BTreeMap<u8, Shape>>,
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

impl Fleet {
    pub fn new() -> Arc<Fleet> {
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        Arc::new(Fleet {
            fleet,
            shapes: Mutex::new(BTreeMap::new()),
        })
    }

    /// Every vehicle's last shape again, stamped now: the fake vehicles keep sending telemetry,
    /// so a test that runs longer than `STALE_AFTER` never sees its vehicle go stale. No test
    /// sets up staleness through an old stamp; the shapes carry every blocked state.
    pub fn refresh(&self) {
        let shapes = self.shapes.lock().unwrap().clone();
        for (id, shape) in shapes {
            self.put(id, shape);
        }
    }

    pub fn put(&self, id: u8, shape: Shape) {
        self.shapes.lock().unwrap().insert(id, shape);
        self.fleet.send_modify(|fleet| {
            let mut vehicles = BTreeMap::clone(fleet);
            vehicles.insert(sysid(id), Arc::new(snapshot(sysid(id), shape)));
            *fleet = Arc::new(vehicles);
        });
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

// ---------------------------------------------------------------------------------------------
// The vehicle.

#[derive(Debug, Clone, Copy)]
pub enum ReadFault {
    NoResponse,
    InFlight,
    /// Never answers.
    Hang,
    /// Answers after this long.
    Delay(Duration),
    /// No answer, known after this long: a try the link gave up on.
    LateNoResponse(Duration),
    Link(ops_api::LinkUnavailable),
}

#[derive(Debug, Clone, Copy)]
pub enum WriteFault {
    /// The PARAM_SET never arrives.
    Lost,
    /// The vehicle stores this value instead.
    Stores(ParamValue),
    /// The value lands, and no read after it answers.
    Silent,
    /// The link is down when the row is due: nothing is sent.
    Link(ops_api::LinkUnavailable),
}

/// When a test hook runs, with the vehicle's state in hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// At the end of the parameter write call.
    AfterWrites,
    /// Inside the rally upload, before it stores.
    RallyUpload,
    /// Inside the fence upload, before it stores.
    FenceUpload,
}

pub type Hook = Box<dyn FnOnce(&mut Vehicle) + Send>;
/// Runs after each send with the number of sends so far.
pub type SendHook = Box<dyn FnMut(usize) + Send>;

pub struct Vehicle {
    pub firmware: Firmware,
    pub version: Option<FirmwareVersion>,
    pub epoch: LinkEpoch,
    /// The fleet knows the vehicle.
    pub known: bool,
    pub params: BTreeMap<String, (ParamValue, ParamType)>,
    pub index: Result<(), IndexRefusal>,
    pub read_faults: BTreeMap<String, VecDeque<ReadFault>>,
    /// Every read asked, by name.
    pub reads: Vec<String>,
    /// Every PARAM_SET sent, as the value asked for.
    pub sends: Vec<(String, ParamValue)>,
    pub write_faults: BTreeMap<String, VecDeque<WriteFault>>,
    pub write_calls: usize,
    /// The whole write call is refused.
    pub write_refusal: Option<PortError>,
    pub rally: Vec<RallyPoint>,
    pub rally_downloads: usize,
    pub rally_uploads: Vec<Vec<RallyPoint>>,
    pub rally_download_fault: Option<RallyFault>,
    pub rally_upload_fault: Option<RallyFault>,
    pub fence: Option<(Vec<FenceName>, FenceAction)>,
    pub fence_uploads: Vec<(Vec<FenceName>, FenceAction)>,
    pub fence_fault: Option<FenceFault>,
    pub mission_on_vehicle: bool,
    /// The fence item set the vehicle stores, put there by another tool or by an upload. `None`:
    /// what an upload of `fence` left, or no items when `fence` is `None`.
    pub onboard: Option<FenceSet>,
    /// The G2-17 fence registry: each fence's shapes, by name.
    pub registry: BTreeMap<FenceName, Vec<FenceShape>>,
    /// Asking the registry for the planned fence fails with this.
    pub planned_fault: Option<FenceFault>,
    /// How many fence downloads began.
    pub fence_downloads: usize,
    /// Every fence download fails with this.
    pub fence_download_fault: Option<MissionError>,
    /// AUTOPILOT_VERSION `flight_custom_version` (S2, R20, V6d).
    pub custom_version: [u8; 8],
    /// The build type in the last byte of `flight_sw_version` (255 official).
    pub build_type: u8,
    /// The latest fresh battery report carries a remaining percentage (S3, Q32, Q33).
    pub battery_remaining_reported: bool,
    hooks: BTreeMap<Stage, Hook>,
}

impl Vehicle {
    fn new(
        firmware: Firmware,
        version: FirmwareVersion,
        params: &[(&str, ParamValue, ParamType)],
    ) -> Self {
        Vehicle {
            firmware,
            version: Some(version),
            epoch: LinkEpoch::fresh(),
            known: true,
            params: params
                .iter()
                .map(|(name, value, ty)| ((*name).to_owned(), (*value, *ty)))
                .collect(),
            index: Ok(()),
            read_faults: BTreeMap::new(),
            reads: Vec::new(),
            sends: Vec::new(),
            write_faults: BTreeMap::new(),
            write_calls: 0,
            write_refusal: None,
            rally: Vec::new(),
            rally_downloads: 0,
            rally_uploads: Vec::new(),
            rally_download_fault: None,
            rally_upload_fault: None,
            fence: None,
            fence_uploads: Vec::new(),
            fence_fault: None,
            mission_on_vehicle: false,
            onboard: None,
            registry: BTreeMap::new(),
            planned_fault: None,
            fence_downloads: 0,
            fence_download_fault: None,
            custom_version: [0xAB; 8],
            build_type: 255,
            battery_remaining_reported: true,
            hooks: BTreeMap::new(),
        }
    }

    /// ArduCopter 4.6.3 with the values a fresh vehicle reports.
    pub fn ardupilot() -> Self {
        Vehicle::new(
            Firmware::ArduPilot,
            version(4, 6, 3),
            &[
                ("RTL_ALT", int(1500), I32),
                ("RTL_ALT_FINAL", int(0), I16),
                ("RTL_ALT_TYPE", int(0), I8),
                ("RTL_CONE_SLOPE", real(3.0), REAL),
                ("FS_THR_ENABLE", int(0), I8),
                ("FS_OPTIONS", int(0b1_0000), I32),
                ("FS_GCS_ENABLE", int(0), I8),
                ("FS_GCS_TIMEOUT", real(5.0), REAL),
                ("SYSID_MYGCS", int(255), I16),
                ("RC_OPTIONS", int(0), I32),
                ("BATT_MONITOR", int(4), I8),
                ("BATT_CAPACITY", int(5200), I32),
                ("BATT_CRT_MAH", real(0.0), REAL),
                ("BATT_LOW_MAH", real(0.0), REAL),
                ("BATT_FS_LOW_ACT", int(0), I8),
                ("FENCE_ACTION", int(1), I8),
                ("FENCE_TYPE", int(0b011), I8),
                ("FENCE_ALT_MAX", real(100.0), REAL),
                ("FENCE_ENABLE", int(0), I8),
                ("MIS_RESTART", int(0), I8),
            ],
        )
    }

    /// ArduCopter 4.7.3: the metre and GCS-range names replace the old ones.
    pub fn ardupilot_47() -> Self {
        let mut vehicle = Vehicle::ardupilot();
        vehicle.version = Some(version(4, 7, 3));
        vehicle.params.remove("RTL_ALT");
        vehicle.params.remove("RTL_ALT_FINAL");
        vehicle.params.remove("SYSID_MYGCS");
        vehicle.set("RTL_ALT_M", real(15.0), REAL);
        vehicle.set("RTL_ALT_FINAL_M", real(0.0), REAL);
        vehicle.set("MAV_GCS_SYSID", int(255), I16);
        vehicle.set("MAV_GCS_SYSID_HI", int(255), I16);
        vehicle
    }

    /// PX4 1.18.0 with the values a fresh vehicle reports.
    pub fn px4() -> Self {
        Vehicle::new(
            Firmware::Px4,
            version(1, 18, 0),
            &[
                ("RTL_RETURN_ALT", real(30.0), REAL),
                ("RTL_DESCEND_ALT", real(10.0), REAL),
                ("RTL_CONE_ANG", int(45), I32),
                ("RTL_TYPE", int(0), I32),
                ("NAV_RCL_ACT", int(2), I32),
                ("COM_RCL_EXCEPT", int(0), I32),
                ("COM_RC_IN_MODE", int(3), I32),
                ("NAV_DLL_ACT", int(0), I32),
                ("COM_DL_LOSS_T", int(10), I32),
                ("COM_DLL_EXCEPT", int(0), I32),
                ("COM_LOW_BAT_ACT", int(0), I32),
                ("BAT_CRIT_THR", real(0.07), REAL),
                ("BAT_LOW_THR", real(0.15), REAL),
                ("BAT_EMERGEN_THR", real(0.05), REAL),
                ("BAT1_SOURCE", int(0), I32),
                ("GF_ACTION", int(2), I32),
                ("RTL_MIN_DIST", real(10.0), REAL),
                ("NAV_ACC_RAD", real(10.0), REAL),
            ],
        )
    }

    pub fn set(&mut self, name: &str, value: ParamValue, ty: ParamType) {
        self.params.insert(name.to_owned(), (value, ty));
    }

    /// Changes the value, keeping the type the vehicle reports.
    pub fn put(&mut self, name: &str, value: ParamValue) {
        let ty = self.params[name].1;
        self.params.insert(name.to_owned(), (value, ty));
    }

    pub fn held(&self, name: &str) -> ParamValue {
        self.params[name].0
    }

    pub fn fault_reads(&mut self, name: &str, faults: impl IntoIterator<Item = ReadFault>) {
        self.read_faults
            .entry(name.to_owned())
            .or_default()
            .extend(faults);
    }

    pub fn fault_writes(&mut self, name: &str, faults: impl IntoIterator<Item = WriteFault>) {
        self.write_faults
            .entry(name.to_owned())
            .or_default()
            .extend(faults);
    }

    pub fn on(&mut self, stage: Stage, hook: impl FnOnce(&mut Vehicle) + Send + 'static) {
        self.hooks.insert(stage, Box::new(hook));
    }

    fn run(&mut self, stage: Stage) {
        if let Some(hook) = self.hooks.remove(&stage) {
            hook(self);
        }
    }

    /// The vehicle's identity as AUTOPILOT_VERSION gives it.
    pub fn identity(&self) -> VehicleIdentity {
        VehicleIdentity {
            firmware: self.firmware,
            version: self.version,
            epoch: self.epoch,
            build: self.version.map(|v| FirmwareBuild {
                sw_version: (u32::from(v.major) << 24)
                    | (u32::from(v.minor) << 16)
                    | (u32::from(v.patch) << 8)
                    | u32::from(self.build_type),
                custom_version: self.custom_version,
            }),
        }
    }

    /// The fence item set an upload of `names` leaves, from the registry as it is now.
    pub fn planned_set(&self, names: &[FenceName]) -> FenceSet {
        let shapes: Vec<FenceShape> = names
            .iter()
            .flat_map(|name| self.registry.get(name).cloned().unwrap_or_default())
            .collect();
        let hash = content_hash(&format!("{names:?}|{shapes:?}"));
        FenceSet {
            shapes: Ok(shapes),
            hash,
        }
    }

    /// The fence item set the vehicle stores now.
    pub fn onboard_set(&self) -> FenceSet {
        match (&self.onboard, &self.fence) {
            (Some(set), _) => set.clone(),
            (None, Some((names, _))) => self.planned_set(names),
            (None, None) => empty_fence(),
        }
    }

    fn reading(&self, name: &ParamName) -> Option<ParamReading> {
        let index = self.params.keys().position(|n| n == name.as_str())?;
        let (value, ty) = self.params[name.as_str()];
        Some(ParamReading {
            name: name.clone(),
            value,
            ty,
            index: index as u16,
            count: self.params.len() as u16,
        })
    }
}

pub fn same(a: ParamValue, b: ParamValue) -> bool {
    match (a, b) {
        (ParamValue::Int(a), ParamValue::Int(b)) => a == b,
        (ParamValue::Real(a), ParamValue::Real(b)) => a.to_bits() == b.to_bits(),
        _ => false,
    }
}

fn as_f64(value: ParamValue) -> f64 {
    match value {
        ParamValue::Int(value) => value as f64,
        ParamValue::Real(value) => f64::from(value),
    }
}

fn value_of(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

/// A fence hash a test names by number: distinct numbers, distinct sets.
pub fn hash(n: u8) -> FenceHash {
    FenceHash::parse(&format!("{n:064x}")).expect("64 hex digits")
}

/// No fence items.
pub fn empty_fence() -> FenceSet {
    FenceSet {
        shapes: Ok(Vec::new()),
        hash: hash(0),
    }
}

/// A fence item set of `shapes`, hashing as `hash(n)`.
pub fn fence_set(shapes: Vec<FenceShape>, n: u8) -> FenceSet {
    FenceSet {
        shapes: Ok(shapes),
        hash: hash(n),
    }
}

/// A hash of `text` in the 64-digit form, FNV-1a four times over.
fn content_hash(text: &str) -> FenceHash {
    let mut hex = String::new();
    for seed in 0..4u64 {
        let mut value: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
        for byte in text.bytes() {
            value ^= u64::from(byte);
            value = value.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hex.push_str(&format!("{value:016x}"));
    }
    FenceHash::parse(&hex).expect("64 hex digits")
}

/// Gates that hold every read or every write call until opened.
struct Gate(watch::Sender<bool>);

impl Gate {
    fn open() -> Gate {
        Gate(watch::Sender::new(true))
    }

    async fn pass(&self) {
        let mut open = self.0.subscribe();
        let _ = open.wait_for(|open| *open).await;
    }
}

pub struct FakeVehicle {
    id: Sysid,
    state: Mutex<Vehicle>,
    fleet: Arc<Fleet>,
    guard: ArmedGuard,
    reads: Gate,
    writes: Gate,
    after_send: Mutex<Option<SendHook>>,
    overlap: Overlap,
}

/// G4-37 V7: once armed, every parameter read after the first waits until a fence download
/// began, and a fence download answers only after a parameter read was answered. Done one after
/// the other, either order waits forever.
struct Overlap {
    armed: AtomicBool,
    reads_begun: Mutex<usize>,
    reads_answered: watch::Sender<usize>,
    fence_begun: watch::Sender<bool>,
}

impl Overlap {
    fn new() -> Overlap {
        Overlap {
            armed: AtomicBool::new(false),
            reads_begun: Mutex::new(0),
            reads_answered: watch::Sender::new(0),
            fence_begun: watch::Sender::new(false),
        }
    }

    async fn before_read(&self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let begun = {
            let mut begun = self.reads_begun.lock().unwrap();
            *begun += 1;
            *begun
        };
        if begun > 1 {
            let mut fence = self.fence_begun.subscribe();
            let _ = fence.wait_for(|begun| *begun).await;
        }
    }

    fn after_read(&self) {
        if self.armed.load(Ordering::SeqCst) {
            self.reads_answered.send_modify(|answered| *answered += 1);
        }
    }

    async fn before_fence_answer(&self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        self.fence_begun.send_replace(true);
        let mut answered = self.reads_answered.subscribe();
        let _ = answered.wait_for(|answered| *answered >= 1).await;
    }
}

impl FakeVehicle {
    pub fn lock(&self) -> MutexGuard<'_, Vehicle> {
        self.state.lock().unwrap()
    }

    pub fn hold_reads(&self) {
        self.reads.0.send_replace(false);
    }

    pub fn release_reads(&self) {
        self.reads.0.send_replace(true);
    }

    pub fn hold_writes(&self) {
        self.writes.0.send_replace(false);
    }

    pub fn release_writes(&self) {
        self.writes.0.send_replace(true);
    }

    /// From now on, parameter reads and fence downloads only finish when they overlap (V7).
    pub fn require_overlap(&self) {
        *self.overlap.reads_begun.lock().unwrap() = 0;
        self.overlap.reads_answered.send_replace(0);
        self.overlap.fence_begun.send_replace(false);
        self.overlap.armed.store(true, Ordering::SeqCst);
    }

    /// Runs after every PARAM_SET with the count of sends so far, outside the vehicle's lock.
    pub fn after_send(&self, hook: impl FnMut(usize) + Send + 'static) {
        *self.after_send.lock().unwrap() = Some(Box::new(hook));
    }

    fn guard_blocks(&self) -> Option<PortError> {
        self.fleet.refresh();
        match self.guard.check(
            GuardSite::MissionSafetyPush,
            &GuardScope::Vehicles(SysidSet::one(self.id)),
        ) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => Some(PortError::Blocked(blockers)),
        }
    }

    fn send_hook(&self, sends: usize) {
        if let Some(hook) = self.after_send.lock().unwrap().as_mut() {
            hook(sends);
        }
    }

    fn write_row(&self, epoch: LinkEpoch, write: &ParamWrite) -> (RowOutcome, bool) {
        let key = write.name.as_str().to_owned();
        let (previous, ty, firmware) = {
            let vehicle = self.lock();
            let (value, ty) = *vehicle
                .params
                .get(&key)
                .unwrap_or_else(|| panic!("a write of {key}, which the vehicle does not list"));
            (value, ty, vehicle.firmware)
        };
        let wanted = match write.wanted {
            Wanted::Value(value) => value,
            Wanted::Bits { mask, set } => {
                let ParamValue::Int(bits) = previous else {
                    panic!("bits asked of {key}, a real parameter");
                };
                f64::from((bits as u32 & !mask) | set)
            }
        };
        if let Err(reason) = ParamConvention::of(firmware).encode(wanted, ty) {
            return (
                RowOutcome::Refused(PortError::Invalid {
                    name: write.name.clone(),
                    reason,
                }),
                false,
            );
        }
        let wanted = value_of(wanted, ty);
        if same(previous, wanted) {
            return (RowOutcome::Unchanged(previous), true);
        }
        let mut sends = 0u8;
        loop {
            if let Some(blocked) = self.guard_blocks() {
                return (RowOutcome::Refused(blocked), false);
            }
            if self.lock().epoch != epoch {
                return (RowOutcome::Refused(PortError::EpochChanged), false);
            }
            let fault = self
                .lock()
                .write_faults
                .get_mut(&key)
                .and_then(VecDeque::pop_front);
            if let Some(WriteFault::Link(reason)) = fault {
                return (RowOutcome::Refused(PortError::Link(reason)), false);
            }
            sends += 1;
            let (silent, total) = {
                let mut vehicle = self.lock();
                vehicle.sends.push((key.clone(), wanted));
                let silent = matches!(fault, Some(WriteFault::Silent));
                match fault {
                    None | Some(WriteFault::Silent) => vehicle.put(&key, wanted),
                    Some(WriteFault::Lost) => {}
                    Some(WriteFault::Stores(other)) => vehicle.put(&key, other),
                    Some(WriteFault::Link(_)) => unreachable!("handled before the send"),
                }
                (silent, vehicle.sends.len())
            };
            self.send_hook(total);
            if silent {
                return (RowOutcome::Unknown { previous }, false);
            }
            let read = self.lock().held(&key);
            if same(read, wanted) {
                return (
                    RowOutcome::Written {
                        previous,
                        read,
                        sends,
                    },
                    true,
                );
            }
            if !(same(read, previous) && sends < 3) {
                return (RowOutcome::Rejected { previous, read }, false);
            }
        }
    }
}

impl SafetyReader for FakeVehicle {
    fn identity(&self, id: Sysid) -> Option<VehicleIdentity> {
        assert_eq!(id, self.id);
        let vehicle = self.lock();
        vehicle.known.then(|| vehicle.identity())
    }

    fn read_param(
        &self,
        id: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        assert_eq!(id, self.id);
        Box::pin(async move {
            self.reads.pass().await;
            self.overlap.before_read().await;
            let fault = {
                let mut vehicle = self.lock();
                vehicle.reads.push(name.as_str().to_owned());
                vehicle
                    .read_faults
                    .get_mut(name.as_str())
                    .and_then(VecDeque::pop_front)
            };
            let answer = match fault {
                Some(ReadFault::NoResponse) => Err(ParamError::NoResponse),
                Some(ReadFault::InFlight) => Err(ParamError::RequestInFlight),
                Some(ReadFault::Link(reason)) => Err(ParamError::LinkUnavailable(reason)),
                Some(ReadFault::Hang) => std::future::pending().await,
                Some(ReadFault::Delay(by)) => {
                    tokio::time::sleep(by).await;
                    self.lock().reading(&name).ok_or(ParamError::NoResponse)
                }
                Some(ReadFault::LateNoResponse(by)) => {
                    tokio::time::sleep(by).await;
                    Err(ParamError::NoResponse)
                }
                None => self.lock().reading(&name).ok_or(ParamError::NoResponse),
            };
            self.overlap.after_read();
            answer
        })
    }

    fn battery_remaining_reported(&self, id: Sysid) -> bool {
        assert_eq!(id, self.id);
        self.lock().battery_remaining_reported
    }

    fn download_rally(&self, id: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>> {
        assert_eq!(id, self.id);
        let mut vehicle = self.lock();
        vehicle.rally_downloads += 1;
        let result = match &vehicle.rally_download_fault {
            Some(fault) => Err(fault.clone()),
            None => Ok(vehicle.rally.clone()),
        };
        Box::pin(async move { result })
    }

    fn download_fence(&self, id: Sysid) -> BoxFuture<'_, Result<FenceSet, MissionError>> {
        assert_eq!(id, self.id);
        Box::pin(async move {
            self.lock().fence_downloads += 1;
            self.overlap.before_fence_answer().await;
            let vehicle = self.lock();
            match vehicle.fence_download_fault {
                Some(fault) => Err(fault),
                None => Ok(vehicle.onboard_set()),
            }
        })
    }
}

impl SafetyVehicle for FakeVehicle {
    fn param_index(&self, id: Sysid) -> Result<ParamIndex, IndexRefusal> {
        assert_eq!(id, self.id);
        let vehicle = self.lock();
        vehicle.index?;
        Ok(ParamIndex {
            identity: vehicle.identity(),
            types: vehicle
                .params
                .iter()
                .map(|(n, (_, ty))| (name(n), *ty))
                .collect(),
        })
    }

    fn write_params(
        &self,
        id: Sysid,
        epoch: LinkEpoch,
        writes: Vec<ParamWrite>,
    ) -> BoxFuture<'_, Result<Vec<RowOutcome>, PortError>> {
        assert_eq!(id, self.id);
        Box::pin(async move {
            let refusal = {
                let mut vehicle = self.lock();
                vehicle.write_calls += 1;
                vehicle.write_refusal.take()
            };
            if let Some(refusal) = refusal {
                return Err(refusal);
            }
            self.writes.pass().await;
            let mut outcomes = Vec::new();
            let mut stopped = false;
            for write in &writes {
                if stopped {
                    outcomes.push(RowOutcome::NotAttempted);
                    continue;
                }
                let (outcome, landed) = self.write_row(epoch, write);
                stopped = !landed;
                outcomes.push(outcome);
            }
            self.lock().run(Stage::AfterWrites);
            Ok(outcomes)
        })
    }

    fn upload_rally(
        &self,
        id: Sysid,
        points: Vec<RallyPoint>,
    ) -> BoxFuture<'_, Result<(), RallyFault>> {
        assert_eq!(id, self.id);
        let mut vehicle = self.lock();
        vehicle.run(Stage::RallyUpload);
        let result = match vehicle.rally_upload_fault.clone() {
            Some(fault) => Err(fault),
            None => {
                vehicle.rally_uploads.push(points.clone());
                vehicle.rally = points;
                Ok(())
            }
        };
        Box::pin(async move { result })
    }

    fn planned_fence(&self, id: Sysid, names: Vec<FenceName>) -> Result<FenceSet, FenceFault> {
        assert_eq!(id, self.id);
        let vehicle = self.lock();
        match &vehicle.planned_fault {
            Some(fault) => Err(fault.clone()),
            None => Ok(vehicle.planned_set(&names)),
        }
    }

    fn fence_holds(
        &self,
        id: Sysid,
        expected: FenceHash,
        action: FenceAction,
    ) -> BoxFuture<'_, Result<bool, FenceFault>> {
        assert_eq!(id, self.id);
        let vehicle = self.lock();
        let held = vehicle.onboard_set().hash == expected
            && vehicle.fence.as_ref().map(|(_, held)| *held) == Some(action);
        Box::pin(async move { Ok(held) })
    }

    fn upload_fence(
        &self,
        id: Sysid,
        names: Vec<FenceName>,
        action: FenceAction,
        _actor: Actor,
    ) -> BoxFuture<'_, Result<(), FenceFault>> {
        assert_eq!(id, self.id);
        let mut vehicle = self.lock();
        vehicle.run(Stage::FenceUpload);
        let result = match vehicle.fence_fault.clone() {
            Some(fault) => Err(fault),
            None => {
                vehicle.fence_uploads.push((names.clone(), action));
                vehicle.onboard = Some(vehicle.planned_set(&names));
                vehicle.fence = Some((names, action));
                // G2-17 turns the polygon fence on with the upload.
                if let Some((ParamValue::Int(bits), _)) = vehicle.params.get("FENCE_TYPE").copied()
                {
                    vehicle.put("FENCE_TYPE", int(bits | 0b100));
                }
                Ok(())
            }
        };
        Box::pin(async move { result })
    }

    fn mission_on_vehicle(&self, id: Sysid) -> BoxFuture<'_, Result<bool, MissionError>> {
        assert_eq!(id, self.id);
        let held = self.lock().mission_on_vehicle;
        Box::pin(async move { Ok(held) })
    }
}

// ---------------------------------------------------------------------------------------------
// One vehicle, its guard, store, turns and pass cache.

pub struct Rig {
    pub vehicle: Arc<FakeVehicle>,
    pub fleet: Arc<Fleet>,
    pub guard: ArmedGuard,
    pub store: Store,
    pub turns: VehicleTurns,
    pub cache: PassCache,
    _dir: TempDir,
}

impl Rig {
    pub async fn ardupilot() -> Rig {
        Rig::new(Vehicle::ardupilot()).await
    }

    pub async fn ardupilot_47() -> Rig {
        Rig::new(Vehicle::ardupilot_47()).await
    }

    pub async fn px4() -> Rig {
        Rig::new(Vehicle::px4()).await
    }

    /// The vehicle disarmed, alive and trusted.
    pub async fn new(vehicle: Vehicle) -> Rig {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
            .await
            .unwrap();
        let fleet = Fleet::new();
        let guard = ArmedGuard::new(
            Arc::clone(&fleet) as Arc<dyn VehicleStates>,
            Arc::new(SystemClock),
        );
        let shape = Shape {
            armed: Some(Armed::Disarmed),
            alive: true,
            trusted: true,
            epoch: vehicle.epoch,
            firmware: vehicle.firmware,
        };
        fleet.put(S1, shape);
        let vehicle = Arc::new(FakeVehicle {
            id: sysid(S1),
            state: Mutex::new(vehicle),
            fleet: Arc::clone(&fleet),
            guard: guard.clone(),
            reads: Gate::open(),
            writes: Gate::open(),
            after_send: Mutex::new(None),
            overlap: Overlap::new(),
        });
        Rig {
            vehicle,
            fleet,
            guard,
            store,
            turns: VehicleTurns::new(),
            cache: PassCache::new(),
            _dir: dir,
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Vehicle> {
        self.vehicle.lock()
    }

    pub fn held(&self, name: &str) -> ParamValue {
        self.lock().held(name)
    }

    /// Every PARAM_SET, by name.
    pub fn sent(&self) -> Vec<String> {
        self.lock().sends.iter().map(|(n, _)| n.clone()).collect()
    }

    pub fn forget_sends(&self) {
        let mut vehicle = self.lock();
        vehicle.sends.clear();
        vehicle.reads.clear();
    }

    /// The fleet shows the vehicle as `armed` (or unknown), alive or not, trusted or not.
    pub fn show(&self, armed: Option<Armed>, alive: bool, trusted: bool) {
        let vehicle = self.lock();
        self.fleet.put(
            S1,
            Shape {
                armed,
                alive,
                trusted,
                epoch: vehicle.epoch,
                firmware: vehicle.firmware,
            },
        );
    }

    /// A closure that arms the vehicle as the fleet sees it, for send hooks.
    pub fn arming(&self) -> impl Fn() + Send + 'static {
        let fleet = Arc::clone(&self.fleet);
        let (epoch, firmware) = {
            let vehicle = self.lock();
            (vehicle.epoch, vehicle.firmware)
        };
        move || {
            fleet.put(
                S1,
                Shape {
                    armed: Some(Armed::Armed),
                    alive: true,
                    trusted: true,
                    epoch,
                    firmware,
                },
            );
        }
    }

    /// Arms the vehicle as the fleet sees it.
    pub fn arm(&self) {
        self.show(Some(Armed::Armed), true, true);
    }

    /// A reconnect: a new link epoch for the vehicle and the fleet.
    pub fn new_epoch(&self) {
        let (epoch, firmware) = {
            let mut vehicle = self.lock();
            vehicle.epoch = LinkEpoch::fresh();
            (vehicle.epoch, vehicle.firmware)
        };
        self.fleet.put(
            S1,
            Shape {
                armed: Some(Armed::Disarmed),
                alive: true,
                trusted: true,
                epoch,
                firmware,
            },
        );
    }

    pub async fn prepare(
        &self,
        profile: &SafetyProfile,
        choice: LinkLossChoice,
    ) -> Result<SafetyPlan, ApiError> {
        self.prepare_for(profile, choice, None, &[]).await
    }

    pub async fn prepare_for(
        &self,
        profile: &SafetyProfile,
        choice: LinkLossChoice,
        mission: Option<&[MissionItem]>,
        fences: &[FenceName],
    ) -> Result<SafetyPlan, ApiError> {
        prepare_safety(
            self.vehicle.as_ref(),
            &self.turns,
            sysid(S1),
            profile,
            chosen(choice),
            mission,
            fences,
        )
        .await
        .map_err(ApiError::from)
    }

    pub async fn push_plan(
        &self,
        plan: SafetyPlan,
        acks: &[AckWarning],
    ) -> Result<SafetyPushed, ApiError> {
        self.fleet.refresh();
        push_safety(
            Arc::clone(&self.vehicle) as Arc<dyn SafetyVehicle>,
            self.guard.clone(),
            self.store.clone(),
            self.cache.clone(),
            plan,
            acks.to_vec(),
            operator(),
        )
        .await
        .map_err(ApiError::from)
    }

    /// Prepares and pushes `profile` alone with `choice` (confirmed when it needs it).
    pub async fn push(
        &self,
        profile: &SafetyProfile,
        choice: LinkLossChoice,
    ) -> Result<SafetyPushed, ApiError> {
        self.push_for(profile, choice, None, &[], &[]).await
    }

    pub async fn push_for(
        &self,
        profile: &SafetyProfile,
        choice: LinkLossChoice,
        mission: Option<&[MissionItem]>,
        fences: &[FenceName],
        acks: &[AckWarning],
    ) -> Result<SafetyPushed, ApiError> {
        let plan = self.prepare_for(profile, choice, mission, fences).await?;
        self.push_plan(plan, acks).await
    }

    pub async fn verify(&self, reuse: Reuse) -> Result<(), UnverifiedCause> {
        verify_safety(
            self.vehicle.as_ref(),
            &self.turns,
            &self.store,
            &self.cache,
            sysid(S1),
            reuse,
        )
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

    /// The vehicle's verification record: `(id, firmware, firmware_version, applied)`.
    pub async fn record(&self) -> Option<(i64, String, String, Value)> {
        self.store
            .read(move |conn| {
                let mut statement = conn
                    .prepare(
                        "SELECT id, firmware, firmware_version, applied_json \
                         FROM mission_safety_verified WHERE sysid = ?1",
                    )
                    .map_err(StoreError::from)?;
                let mut rows = statement
                    .query_map([i64::from(S1)], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                rows.next().transpose().map_err(StoreError::from)
            })
            .await
            .unwrap()
            .map(|(id, firmware, version, json)| {
                (id, firmware, version, serde_json::from_str(&json).unwrap())
            })
    }
}

/// The operator's choice through the request boundary, confirmed when it needs it.
pub fn chosen(choice: LinkLossChoice) -> OperatorChoice {
    let confirm = match choice {
        LinkLossChoice::Off {} => Some(ConfirmLinkLoss::Off),
        LinkLossChoice::KeepVehicle {} => Some(ConfirmLinkLoss::KeepVehicle),
        _ => None,
    };
    require_link_loss(Some(choice), confirm).expect("a valid choice")
}

pub fn rtl(gcs_timeout_s: u32) -> LinkLossChoice {
    LinkLossChoice::Rtl { gcs_timeout_s }
}

pub fn land(gcs_timeout_s: u32) -> LinkLossChoice {
    LinkLossChoice::Land { gcs_timeout_s }
}

pub fn continues(gcs_timeout_s: u32) -> LinkLossChoice {
    LinkLossChoice::Continue { gcs_timeout_s }
}

pub fn off() -> LinkLossChoice {
    LinkLossChoice::Off {}
}

pub fn keep() -> LinkLossChoice {
    LinkLossChoice::KeepVehicle {}
}

pub fn empty() -> SafetyProfile {
    SafetyProfile::default()
}

pub fn with_rtl_alt(m: f64) -> SafetyProfile {
    SafetyProfile {
        rtl_alt_m: Some(m),
        ..SafetyProfile::default()
    }
}

pub fn with_battery(min_percent: u8, action: ReserveAction) -> SafetyProfile {
    SafetyProfile {
        battery: Some(BatteryReserve {
            min_percent,
            action,
        }),
        ..SafetyProfile::default()
    }
}

pub fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
    PlanPoint { lat_deg, lon_deg }
}

pub fn rally(lat_deg: f64, lon_deg: f64, alt_m: f64) -> RallyPoint {
    RallyPoint {
        at: point(lat_deg, lon_deg),
        alt_m,
    }
}

pub fn fence(text: &str) -> FenceName {
    FenceName::new(text).unwrap()
}

/// The code, status and params of a refusal.
pub fn code(error: &ApiError) -> &'static str {
    error.code()
}

pub fn params(error: &ApiError) -> Value {
    Value::Object(error.params().clone())
}

/// Each item of a refusal's `progress` as `(item, outcome)`.
pub fn progress(error: &ApiError) -> Vec<(String, String)> {
    params(error)["progress"]
        .as_array()
        .unwrap_or_else(|| panic!("no progress in {error:?}"))
        .iter()
        .map(|row| {
            (
                row["item"].as_str().unwrap().to_owned(),
                row["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Names written by a push, in the order sent.
pub fn names(sent: &[String]) -> BTreeSet<&str> {
    sent.iter().map(String::as_str).collect()
}
