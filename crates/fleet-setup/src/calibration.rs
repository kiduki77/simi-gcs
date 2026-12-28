//! Sensor and RC calibration sessions (spec FLT-31). One session per vehicle runs as a task that
//! holds the vehicle's setup turn for its life, sends every command only after `ArmedGuard`
//! passes at that moment, and takes its outcome only from what the vehicle said. Progress goes
//! out on the app stream as `ops` `calibration`.
//!
//! How a session is judged depends on the firmware and the kind ([`Protocol`]). ArduCopter
//! answers a gyro, level or simple accelerometer start only after the work, so that ACK is the
//! verdict. Its compass calibration reports through MAG_CAL_PROGRESS and MAG_CAL_REPORT. PX4
//! accepts every start at once and says how it ended in `[cal]` STATUSTEXT lines. In RC
//! calibration the GCS measures the ranges from RC_CHANNELS and writes them when asked.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{
    ArmedGuard, BlockReason, Clock, EarlierCopies, FleetSnapshot, GuardDecision, GuardScope,
    GuardSite, LinkControl, LinkEpoch, LinkUnavailable, MavlinkFrame, ParamName, QueuedBy,
    SendError, Stamp, Sysid, SysidSet, TargetComponent, VehicleResult, VehicleStates,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params as ErrorParams,
    Role, RouteSpec, Routes,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MagCalStatus, MavCmd, MavMessage, MavResult, RC_CHANNELS_DATA,
};
use simi_mavlink::{
    CalibrationSensor, CommandLong, Firmware, GCS_COMPONENT_ID, GCS_SYSTEM_ID, ParamType,
    ParamValue, Profile,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;
use utoipa::ToSchema;

use crate::params::write::{Inner as Writes, Landed, Target, Turn, WriteError, as_f64, audit};
use crate::params::{ParamFirmware, ParamWrites, Params};
use crate::reboot::{self, RebootOrder};

const SETUP: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the outcome"),
    assistant: AssistantClass::Forbidden,
};

const CALIBRATION: EventKind = EventKind::setting("fleet.calibration");

/// ArduCopter may still answer a gyro step this long after it was sent (`EXPECT_DELAY_MS`).
const SETTLE: Duration = Duration::from_secs(30);
/// The neutral RC sample becomes the trim, so it must be this recent.
const RC_SAMPLE_FRESH: Duration = Duration::from_secs(1);
/// A channel that moved less than this was not swept.
const RC_TRAVEL_MIN: u16 = 400;
/// A reading outside this range is a dead or misconfigured channel.
const RC_LOWEST: u16 = 800;
const RC_HIGHEST: u16 = 2200;
/// ArduCopter refuses to arm when the throttle MIN is at most `FS_THR_VALUE` plus this.
const ARDUPILOT_FAILSAFE_MARGIN: f64 = 10.0;
const KEPT_MESSAGES: usize = 60;
const AUTOPILOT_COMPONENT: u8 = 1;

/// Calibration sessions and autopilot reboots. Clones share them.
#[derive(Clone)]
pub struct Calibrations {
    shared: Arc<Shared>,
}

/// The newest session of each vehicle that had one since the server started.
pub type CalibrationViews = BTreeMap<Sysid, CalibrationView>;

pub(crate) struct Shared {
    writes: Arc<Writes>,
    guard: ArmedGuard,
    clock: Arc<dyn Clock>,
    /// Sessions and reboots subscribe from here when they start, so they never see a frame from
    /// before their own command.
    frames: Mutex<broadcast::Receiver<MavlinkFrame>>,
    views: watch::Sender<CalibrationViews>,
    /// How many times each vehicle's boot time went back since the server started.
    pub(crate) boots: watch::Sender<BTreeMap<Sysid, u64>>,
    vehicles: Mutex<BTreeMap<Sysid, Slot>>,
    next_id: AtomicU64,
}

/// What runs on one vehicle. A session and a reboot each hold the vehicle's setup turn too.
#[derive(Default)]
struct Slot {
    session: Option<Running>,
    rebooting: bool,
    /// An ArduCopter calibration command went unanswered; its late ACK must not answer the next.
    settling: Option<Settle>,
}

struct Running {
    id: u64,
    kind: CalibrationKind,
    mailbox: mpsc::UnboundedSender<Request>,
}

#[derive(Debug, Clone, Copy)]
struct Settle {
    until: Instant,
    until_ms: i64,
}

enum Request {
    Cancel(oneshot::Sender<CalibrationView>),
    ApplyRc(oneshot::Sender<Result<RcApplied, CalibrationError>>),
    Reboot(RebootOrder),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

impl Calibrations {
    /// `guard` is checked right before every command and RC row write. `clock` dates the frames
    /// of `frames`, the link manager's frame feed.
    pub fn new(
        writes: ParamWrites,
        guard: ArmedGuard,
        clock: Arc<dyn Clock>,
        frames: broadcast::Receiver<MavlinkFrame>,
    ) -> Calibrations {
        let watcher = frames.resubscribe();
        let shared = Arc::new(Shared {
            writes: writes.inner,
            guard,
            clock,
            frames: Mutex::new(frames),
            views: watch::Sender::new(CalibrationViews::new()),
            boots: watch::Sender::new(BTreeMap::new()),
            vehicles: Mutex::default(),
            next_id: AtomicU64::new(1),
        });
        tokio::spawn(count_boots(Arc::downgrade(&shared), watcher));
        Calibrations { shared }
    }

    pub fn subscribe(&self) -> watch::Receiver<CalibrationViews> {
        self.shared.views.subscribe()
    }

    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(start_calibration), SETUP)
            .route(simi_http::handler!(cancel_calibration), SETUP)
            .route(simi_http::handler!(apply_rc_calibration), SETUP)
            .route(simi_http::handler!(crate::reboot::reboot), SETUP)
            .with_state(self.clone())
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    async fn start(
        &self,
        sysid: u8,
        kind: CalibrationKind,
        actor: Actor,
    ) -> Result<CalibrationView, CalibrationError> {
        let shared = &self.shared;
        let sysid = Sysid::new(sysid).ok_or(CalibrationError::UnknownVehicle)?;
        let vehicle = shared
            .states()
            .snapshot(sysid)
            .ok_or(CalibrationError::UnknownVehicle)?;
        let Profile::Resolved { firmware } = vehicle.profile else {
            return Err(CalibrationError::ProfileUnresolved);
        };
        let protocol = Protocol::of(firmware, kind);
        let (mailbox, requests) = mpsc::unbounded_channel();
        let id = {
            let mut vehicles = lock(&shared.vehicles);
            let slot = vehicles.entry(sysid).or_default();
            if let Some(running) = &slot.session {
                return Err(CalibrationError::Running {
                    id: running.id,
                    kind: running.kind,
                });
            }
            if slot.rebooting {
                return Err(CalibrationError::SetupBusy);
            }
            if protocol.sends_ardupilot_241()
                && let Some(settle) = slot.settling.filter(|settle| settle.until > Instant::now())
            {
                return Err(CalibrationError::Settling {
                    until: settle.until_ms,
                });
            }
            let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
            slot.session = Some(Running { id, kind, mailbox });
            id
        };
        let (reply, answer) = oneshot::channel();
        let start = Start {
            id,
            sysid,
            kind,
            firmware,
            protocol,
            actor,
            requests,
            reply,
        };
        tokio::spawn(run_session(Arc::clone(shared), start));
        answer.await.expect("a session answers its start")
    }

    async fn cancel(&self, sysid: u8, id: u64) -> Result<CalibrationView, CalibrationError> {
        let shared = &self.shared;
        let sysid = Sysid::new(sysid).ok_or(CalibrationError::UnknownVehicle)?;
        let (reply, answer) = oneshot::channel();
        {
            let vehicles = lock(&shared.vehicles);
            let running = vehicles
                .get(&sysid)
                .and_then(|slot| slot.session.as_ref())
                .filter(|running| running.id == id);
            match running {
                Some(running) => {
                    let _ = running.mailbox.send(Request::Cancel(reply));
                }
                None => {
                    drop(vehicles);
                    let view = shared.ended(sysid, id)?;
                    // The session ended on the guard just before the cancel reached it.
                    if view.state == CalibrationState::Interrupted
                        && shared.blocked(GuardSite::CalibrationStart, sysid).is_some()
                    {
                        return Ok(view);
                    }
                    return Err(CalibrationError::Finished);
                }
            }
        }
        answer.await.map_err(|_| CalibrationError::Finished)
    }

    async fn apply(&self, sysid: u8, session: u64) -> Result<RcApplied, CalibrationError> {
        let shared = &self.shared;
        let sysid = Sysid::new(sysid).ok_or(CalibrationError::UnknownVehicle)?;
        shared
            .states()
            .snapshot(sysid)
            .ok_or(CalibrationError::UnknownVehicle)?;
        if let Some(reason) = shared.blocked(GuardSite::CalibrationRcApply, sysid) {
            return Err(CalibrationError::Blocked(reason));
        }
        let (reply, answer) = oneshot::channel();
        {
            let vehicles = lock(&shared.vehicles);
            let running = vehicles
                .get(&sysid)
                .and_then(|slot| slot.session.as_ref())
                .filter(|running| running.id == session);
            match running {
                Some(running) if running.kind == CalibrationKind::Rc => {
                    let _ = running.mailbox.send(Request::ApplyRc(reply));
                }
                Some(_) => return Err(CalibrationError::NotFound),
                None => {
                    drop(vehicles);
                    let view = shared.ended(sysid, session)?;
                    return Err(if view.kind == CalibrationKind::Rc {
                        CalibrationError::Finished
                    } else {
                        CalibrationError::NotFound
                    });
                }
            }
        }
        answer.await.unwrap_or(Err(CalibrationError::Finished))
    }

    /// Hands the reboot to the vehicle's session, which ends first, or to a task of its own.
    pub(crate) fn order_reboot(
        &self,
        sysid: Sysid,
        order: RebootOrder,
    ) -> Result<(), CalibrationError> {
        let shared = &self.shared;
        let mut vehicles = lock(&shared.vehicles);
        let slot = vehicles.entry(sysid).or_default();
        if slot.rebooting {
            return Err(CalibrationError::RebootInProgress);
        }
        slot.rebooting = true;
        match &slot.session {
            Some(running) => {
                let _ = running.mailbox.send(Request::Reboot(order));
            }
            None => {
                tokio::spawn(reboot::run_alone(Arc::clone(shared), sysid, order));
            }
        }
        Ok(())
    }
}

impl Shared {
    pub(crate) fn writes(&self) -> &Writes {
        &self.writes
    }

    pub(crate) fn params(&self) -> &Params {
        self.writes.params()
    }

    pub(crate) fn states(&self) -> &Arc<dyn VehicleStates> {
        self.params().states()
    }

    fn link(&self) -> &Arc<dyn LinkControl> {
        self.params().link()
    }

    /// Why `site` refuses the vehicle now, or `None` when it may proceed.
    pub(crate) fn blocked(&self, site: GuardSite, sysid: Sysid) -> Option<BlockReason> {
        match self
            .guard
            .check(site, &GuardScope::Vehicles(SysidSet::one(sysid)))
        {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => Some(
                blockers
                    .first()
                    .map_or(BlockReason::ArmedUnknown, |blocker| blocker.reason),
            ),
        }
    }

    /// Queues an operator command to the autopilot and waits for its answer. Callers check the
    /// guard right before.
    pub(crate) async fn queue(&self, sysid: Sysid, command: CommandLong) -> Result<(), SendError> {
        self.link()
            .queue_command(
                sysid,
                TargetComponent::Autopilot,
                command.into(),
                QueuedBy::Operator,
                EarlierCopies::Stop,
            )
            .await
            .await
    }

    pub(crate) fn subscribe_frames(&self) -> broadcast::Receiver<MavlinkFrame> {
        lock(&self.frames).resubscribe()
    }

    pub(crate) fn now(&self) -> Stamp {
        self.clock.now()
    }

    fn publish(&self, view: CalibrationView) {
        self.views.send_modify(|views| {
            views.insert(Sysid::new(view.sysid).expect("a session's sysid"), view);
        });
    }

    /// The vehicle's newest session when it is `id` and has ended.
    fn ended(&self, sysid: Sysid, id: u64) -> Result<CalibrationView, CalibrationError> {
        self.views
            .borrow()
            .get(&sysid)
            .filter(|view| view.id == id && view.state != CalibrationState::Running)
            .cloned()
            .ok_or(CalibrationError::NotFound)
    }

    /// Takes session `id` off the vehicle, keeping `settle` for the next start. No request can
    /// reach the session after this.
    fn vacate(&self, sysid: Sysid, id: u64, settle: Option<Settle>) {
        let mut vehicles = lock(&self.vehicles);
        let Some(slot) = vehicles.get_mut(&sysid) else {
            return;
        };
        if slot
            .session
            .as_ref()
            .is_some_and(|running| running.id == id)
        {
            slot.session = None;
        }
        if let Some(settle) = settle
            && slot
                .settling
                .is_none_or(|settling| settling.until < settle.until)
        {
            slot.settling = Some(settle);
        }
    }

    pub(crate) fn end_reboot(&self, sysid: Sysid) {
        if let Some(slot) = lock(&self.vehicles).get_mut(&sysid) {
            slot.rebooting = false;
        }
    }
}

/// Counts each vehicle's reboots from its boot time going back, per message, so the reboot can
/// tell a restarted autopilot from one still running on the same link epoch.
async fn count_boots(shared: Weak<Shared>, mut frames: broadcast::Receiver<MavlinkFrame>) {
    let mut last: BTreeMap<(Sysid, BootClock), u32> = BTreeMap::new();
    loop {
        let frame = match frames.recv().await {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let Some((sysid, clock, boot_ms)) = boot_time(&frame) else {
            continue;
        };
        let before = last.insert((sysid, clock), boot_ms);
        if before.is_some_and(|before| boot_ms < before) {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            shared
                .boots
                .send_modify(|boots| *boots.entry(sysid).or_default() += 1);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BootClock {
    SystemTime,
    Attitude,
}

fn boot_time(frame: &MavlinkFrame) -> Option<(Sysid, BootClock, u32)> {
    if frame.header.component_id != AUTOPILOT_COMPONENT {
        return None;
    }
    let sysid = Sysid::new(u8::try_from(frame.header.system_id).ok()?)?;
    match &frame.message {
        MavMessage::SYSTEM_TIME(data) => Some((sysid, BootClock::SystemTime, data.time_boot_ms)),
        MavMessage::ATTITUDE(data) => Some((sysid, BootClock::Attitude, data.time_boot_ms)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationKind {
    Gyro,
    Level,
    Accel,
    Compass,
    Rc,
}

impl CalibrationKind {
    fn as_str(self) -> &'static str {
        match self {
            CalibrationKind::Gyro => "gyro",
            CalibrationKind::Level => "level",
            CalibrationKind::Accel => "accel",
            CalibrationKind::Compass => "compass",
            CalibrationKind::Rc => "rc",
        }
    }

    /// How long the session waits for the vehicle. The old GCS's limits; the gyro's covers
    /// ArduCopter's 30 s synchronous step.
    fn deadline(self) -> Duration {
        Duration::from_secs(match self {
            CalibrationKind::Gyro | CalibrationKind::Level => 120,
            CalibrationKind::Accel | CalibrationKind::Compass => 900,
            CalibrationKind::Rc => 1200,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unanswered,
    Rejected,
    LinkLost,
    Interrupted,
    EndedByReboot,
}

impl CalibrationState {
    fn as_str(self) -> &'static str {
        match self {
            CalibrationState::Running => "running",
            CalibrationState::Succeeded => "succeeded",
            CalibrationState::Failed => "failed",
            CalibrationState::Cancelled => "cancelled",
            CalibrationState::Unanswered => "unanswered",
            CalibrationState::Rejected => "rejected",
            CalibrationState::LinkLost => "link_lost",
            CalibrationState::Interrupted => "interrupted",
            CalibrationState::EndedByReboot => "ended_by_reboot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationNote {
    /// The vehicle may still be calibrating: the GCS could not stop it.
    MayStillCalibrate,
    /// The vehicle may have saved the result of the step anyway.
    ResultMayBeApplied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebootAdvice {
    None,
    Advised,
    Required,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CompassView {
    pub id: u8,
    pub progress_pct: Option<u8>,
    /// The vehicle's MAG_CAL_STATUS without its prefix, such as `success` or `failed_radius`.
    pub status: Option<String>,
    pub fitness: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RcChannelView {
    pub channel: u8,
    pub min: u16,
    pub max: u16,
    pub current: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CalibrationView {
    pub id: u64,
    pub sysid: u8,
    pub kind: CalibrationKind,
    pub firmware: ParamFirmware,
    pub state: CalibrationState,
    /// The guard's reason when `state` is `interrupted`.
    pub interrupted_reason: Option<String>,
    pub note: Option<CalibrationNote>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub deadline_at: i64,
    pub progress_pct: Option<u8>,
    pub compasses: Vec<CompassView>,
    pub rc_channels: Vec<RcChannelView>,
    /// The vehicle's STATUSTEXT lines since the start, newest last, at most 60.
    pub messages: Vec<String>,
    pub vehicle_said: Option<String>,
    pub reboot: RebootAdvice,
    /// `None` when the vehicle cannot confirm it.
    pub rc_input_restored: Option<bool>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CalibrationStartBody {
    pub kind: CalibrationKind,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RcApplyBody {
    pub session_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RcApplyOutcome {
    /// Every row was written and read back.
    Applied,
    /// The apply stopped at its first row that was not written.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RcRowOutcome {
    Written,
    /// The vehicle holds `read_back` instead.
    Rejected,
    /// Sent, and nothing says what the vehicle holds now.
    Unknown,
    NotAttempted,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RcRow {
    pub channel: u8,
    pub name: String,
    pub previous: f64,
    pub value: f64,
    pub outcome: RcRowOutcome,
    pub read_back: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RcSkipReason {
    /// The channel moved less than 400 µs.
    NoTravel,
    /// A reading fell outside 800 to 2200 µs.
    OutOfRange,
    /// The vehicle's list has no `RCn_MIN`, `RCn_MAX` or `RCn_TRIM` for it.
    ParameterMissing,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RcSkipped {
    pub channel: u8,
    pub reason: RcSkipReason,
}

/// What an RC apply wrote. Every row carries the value it replaced.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RcApplied {
    pub outcome: RcApplyOutcome,
    /// In write order: by channel, then MIN, MAX, TRIM.
    pub rows: Vec<RcRow>,
    pub skipped: Vec<RcSkipped>,
}

/// Starts a calibration of a disarmed vehicle. An ArduCopter gyro, level or accelerometer start
/// comes back already `succeeded` or `failed`, because the vehicle answers after the work.
#[utoipa::path(post, path = "/vehicles/{sysid}/calibrations",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = CalibrationStartBody,
    responses((status = 201, body = CalibrationView)))]
async fn start_calibration(
    actor: Actor,
    State(calibrations): State<Calibrations>,
    Path(sysid): Path<u8>,
    axum::Json(body): axum::Json<CalibrationStartBody>,
) -> Response {
    match calibrations.start(sysid, body.kind, actor).await {
        Ok(view) => (StatusCode::CREATED, Json(view)).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Ends a running session. The answer claims no more than the vehicle said: a PX4 session stays
/// `running` until the vehicle reports the cancel.
#[utoipa::path(post, path = "/vehicles/{sysid}/calibrations/{id}/cancel",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), ("id" = u64, Path)),
    responses((status = 200, body = CalibrationView)))]
async fn cancel_calibration(
    State(calibrations): State<Calibrations>,
    Path((sysid, id)): Path<(u8, u64)>,
) -> Response {
    match calibrations.cancel(sysid, id).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Writes the RC ranges a running RC session measured, with the newest sample as trim, and ends
/// the session.
#[utoipa::path(post, path = "/vehicles/{sysid}/rc-calibration/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = RcApplyBody,
    responses((status = 200, body = RcApplied)))]
async fn apply_rc_calibration(
    State(calibrations): State<Calibrations>,
    Path(sysid): Path<u8>,
    axum::Json(body): axum::Json<RcApplyBody>,
) -> Response {
    match calibrations.apply(sysid, body.session_id).await {
        Ok(applied) => Json(applied).into_response(),
        Err(error) => error.into_response(),
    }
}

/// How one firmware runs one kind, chosen once per session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    /// ArduCopter gyro, level, simple accelerometer: the ACK comes after the work and is the
    /// verdict. A cancel cannot stop it.
    ArduStep(CalibrationSensor),
    /// ArduCopter onboard compass calibration, judged by MAG_CAL_PROGRESS and MAG_CAL_REPORT.
    ArduCompass,
    /// PX4 sensor calibration, judged by `[cal]` STATUSTEXT.
    Px4Sensor(CalibrationSensor),
    /// RC calibration. The vehicle ignores RC input; the GCS measures the ranges.
    Rc(Firmware),
}

/// What the start's answer means.
enum Started {
    Running,
    Ended(Ending),
    /// Nothing reached the vehicle.
    NotSent(CalibrationError),
}

impl Protocol {
    fn of(firmware: Firmware, kind: CalibrationKind) -> Protocol {
        use CalibrationSensor as S;
        match (firmware, kind) {
            (_, CalibrationKind::Rc) => Protocol::Rc(firmware),
            (Firmware::ArduPilot, CalibrationKind::Gyro) => Protocol::ArduStep(S::Gyro),
            (Firmware::ArduPilot, CalibrationKind::Level) => Protocol::ArduStep(S::Level),
            (Firmware::ArduPilot, CalibrationKind::Accel) => Protocol::ArduStep(S::SimpleAccel),
            (Firmware::ArduPilot, CalibrationKind::Compass) => Protocol::ArduCompass,
            (Firmware::Px4, CalibrationKind::Gyro) => Protocol::Px4Sensor(S::Gyro),
            (Firmware::Px4, CalibrationKind::Level) => Protocol::Px4Sensor(S::Level),
            (Firmware::Px4, CalibrationKind::Accel) => Protocol::Px4Sensor(S::Accel),
            (Firmware::Px4, CalibrationKind::Compass) => Protocol::Px4Sensor(S::Compass),
        }
    }

    fn start(self) -> CommandLong {
        match self {
            Protocol::ArduStep(sensor) | Protocol::Px4Sensor(sensor) => {
                CommandLong::preflight_calibration(sensor)
            }
            Protocol::ArduCompass => CommandLong::start_mag_cal(),
            Protocol::Rc(_) => CommandLong::rc_calibration(),
        }
    }

    /// The start is a MAV_CMD_PREFLIGHT_CALIBRATION to ArduCopter, which a late ACK of an earlier
    /// one could answer.
    fn sends_ardupilot_241(self) -> bool {
        matches!(
            self,
            Protocol::ArduStep(_) | Protocol::Rc(Firmware::ArduPilot)
        )
    }

    fn started(self, answer: Result<(), SendError>) -> Started {
        match (self, answer) {
            (_, Err(SendError::LinkUnavailable(unavailable))) => {
                Started::NotSent(CalibrationError::Link(unavailable))
            }
            (_, Err(SendError::RequestInFlight { .. })) => {
                Started::NotSent(CalibrationError::SetupBusy)
            }
            (Protocol::ArduStep(_), Ok(())) => Started::Ended(Ending::Said(Said::Succeeded)),
            (Protocol::ArduStep(_), Err(SendError::VehicleRejected(VehicleResult::Failed))) => {
                Started::Ended(Ending::Said(Said::Failed))
            }
            // ArduCopter only flags RC calibration and answers UNSUPPORTED by design.
            (
                Protocol::Rc(Firmware::ArduPilot),
                Err(SendError::VehicleRejected(VehicleResult::Unsupported)),
            ) => Started::Running,
            (_, Err(SendError::VehicleRejected(result))) => {
                Started::Ended(Ending::Rejected(result))
            }
            (
                _,
                Ok(()) | Err(SendError::NoAck | SendError::AckAmbiguous | SendError::Superseded),
            ) => Started::Running,
        }
    }

    /// The command that stops the vehicle's calibration at a deadline, when there is one.
    fn stop(self) -> Option<CommandLong> {
        match self {
            Protocol::ArduCompass => Some(CommandLong::cancel_mag_cal()),
            Protocol::Px4Sensor(_) => Some(CommandLong::calibration_cancel()),
            Protocol::ArduStep(_) | Protocol::Rc(_) => None,
        }
    }
}

/// How a session ended, before the end-of-session commands decide the details.
#[derive(Debug, Clone, PartialEq)]
enum Ending {
    Said(Said),
    Rejected(VehicleResult),
    /// The operator cancelled and nothing more is to be heard.
    Cancelled,
    /// An ArduCopter step cancelled: the vehicle finishes it inside the command.
    CancelledStep,
    /// The ArduCopter compass cancel got no clear answer.
    CancelUnanswered,
    Deadline,
    LinkLost,
    Interrupted(BlockReason),
    Rebooting,
    /// An RC apply wrote every row, or stopped.
    Applied {
        complete: bool,
    },
}

impl Ending {
    /// The vehicle may still be in RC calibration, so the session gives RC back when allowed.
    fn restores_rc(&self) -> bool {
        !matches!(
            self,
            Ending::LinkLost | Ending::Interrupted(_) | Ending::Rejected(_)
        )
    }
}

/// What the vehicle itself said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Default)]
struct Compass {
    progress: Option<u8>,
    status: Option<MagCalStatus>,
    fitness: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
struct RcRange {
    min: u16,
    max: u16,
    current: u16,
}

/// The parts of the view that exist once the session ended.
#[derive(Debug, Clone)]
struct Final {
    state: CalibrationState,
    note: Option<CalibrationNote>,
    interrupted: Option<BlockReason>,
    ended_at: i64,
    reboot: RebootAdvice,
    rc_input_restored: Option<bool>,
}

struct Start {
    id: u64,
    sysid: Sysid,
    kind: CalibrationKind,
    firmware: Firmware,
    protocol: Protocol,
    actor: Actor,
    requests: mpsc::UnboundedReceiver<Request>,
    reply: oneshot::Sender<Result<CalibrationView, CalibrationError>>,
}

enum Exit {
    Ended(Ending),
    Reboot(RebootOrder),
}

struct Session {
    shared: Arc<Shared>,
    id: u64,
    sysid: Sysid,
    kind: CalibrationKind,
    firmware: Firmware,
    protocol: Protocol,
    actor: Actor,
    epoch: LinkEpoch,
    started: Stamp,
    deadline: Instant,
    frames: broadcast::Receiver<MavlinkFrame>,
    frames_open: bool,
    fleet: watch::Receiver<FleetSnapshot>,
    fleet_open: bool,
    progress: Option<u8>,
    compasses: BTreeMap<u8, Compass>,
    cal_mask: u8,
    rc: BTreeMap<u8, RcRange>,
    rc_sampled: Option<Stamp>,
    messages: VecDeque<String>,
    vehicle_said: Option<String>,
    /// The newest ArduCopter MAV_CMD_PREFLIGHT_CALIBRATION that no ACK answered yet.
    unanswered_241: Option<Settle>,
    rc_applied: Option<Value>,
    waiting: Vec<oneshot::Sender<CalibrationView>>,
    end: Option<Final>,
}

async fn run_session(shared: Arc<Shared>, start: Start) {
    let Start {
        id,
        sysid,
        kind,
        firmware,
        protocol,
        actor,
        mut requests,
        reply,
    } = start;
    let writes = Arc::clone(&shared.writes);
    let Ok(turn) = writes.turn(sysid) else {
        let error = CalibrationError::SetupBusy;
        return not_started(&shared, (sysid, id), &mut requests, reply, error, None).await;
    };
    let mut fleet = shared.states().subscribe();
    fleet.borrow_and_update();
    let Some(vehicle) = shared.states().snapshot(sysid) else {
        let error = CalibrationError::UnknownVehicle;
        return not_started(
            &shared,
            (sysid, id),
            &mut requests,
            reply,
            error,
            Some(turn),
        )
        .await;
    };
    let frames = shared.subscribe_frames();
    let started = shared.now();
    let mut session = Session {
        shared: Arc::clone(&shared),
        id,
        sysid,
        kind,
        firmware,
        protocol,
        actor,
        epoch: vehicle.link_epoch,
        started,
        deadline: Instant::now() + kind.deadline(),
        frames,
        frames_open: true,
        fleet,
        fleet_open: true,
        progress: None,
        compasses: BTreeMap::new(),
        cal_mask: 0,
        rc: BTreeMap::new(),
        rc_sampled: None,
        messages: VecDeque::new(),
        vehicle_said: None,
        unanswered_241: None,
        rc_applied: None,
        waiting: Vec::new(),
        end: None,
    };
    let answer = match session
        .send(GuardSite::CalibrationStart, protocol.start())
        .await
    {
        Ok(answer) => answer,
        Err(reason) => {
            let error = CalibrationError::Blocked(reason);
            return not_started(
                &shared,
                (sysid, id),
                &mut requests,
                reply,
                error,
                Some(turn),
            )
            .await;
        }
    };
    let (exit, reply) = match protocol.started(answer) {
        Started::NotSent(error) => {
            return not_started(
                &shared,
                (sysid, id),
                &mut requests,
                reply,
                error,
                Some(turn),
            )
            .await;
        }
        Started::Ended(ending) => (Exit::Ended(ending), Some(reply)),
        Started::Running => {
            session.publish();
            let _ = reply.send(Ok(session.view()));
            (session.run(&mut requests).await, None)
        }
    };
    let (ending, order) = match exit {
        Exit::Ended(ending) => (ending, None),
        Exit::Reboot(order) => (Ending::Rebooting, Some(order)),
    };
    session.finish(&ending).await;
    let view = session.view();
    shared.vacate(sysid, id, session.settle());
    let order = order.or(drain(&mut requests, Some(&view)));
    let reboot = match order {
        Some(order) => Some((order, turn)),
        None => {
            drop(turn);
            None
        }
    };
    shared.publish(view.clone());
    for waiting in session.waiting.drain(..) {
        let _ = waiting.send(view.clone());
    }
    if let Some(reply) = reply {
        let answer = match ending {
            Ending::Rejected(result) => Err(CalibrationError::Rejected { result, id }),
            _ => Ok(view.clone()),
        };
        let _ = reply.send(answer);
    }
    session.audit(&view).await;
    if let Some((order, turn)) = reboot {
        reboot::run_holding_turn(&shared, sysid, order, turn).await;
    }
}

/// Ends a session whose start command never ran. A reboot ordered meanwhile still runs, under the
/// session's turn when it took one.
async fn not_started(
    shared: &Arc<Shared>,
    (sysid, id): (Sysid, u64),
    requests: &mut mpsc::UnboundedReceiver<Request>,
    reply: oneshot::Sender<Result<CalibrationView, CalibrationError>>,
    error: CalibrationError,
    turn: Option<Turn<'_>>,
) {
    shared.vacate(sysid, id, None);
    let Some(order) = drain(requests, None) else {
        drop(turn);
        let _ = reply.send(Err(error));
        return;
    };
    let _ = reply.send(Err(error));
    match turn {
        Some(turn) => reboot::run_holding_turn(shared, sysid, order, turn).await,
        None => reboot::run_alone(Arc::clone(shared), sysid, order).await,
    }
}

/// Answers the requests that reached a session before it left the vehicle, and returns the
/// reboot among them. A cancel gets `view`, the session's final state, when it has one.
fn drain(
    requests: &mut mpsc::UnboundedReceiver<Request>,
    view: Option<&CalibrationView>,
) -> Option<RebootOrder> {
    let mut order = None;
    while let Ok(request) = requests.try_recv() {
        match request {
            Request::Cancel(reply) => {
                if let Some(view) = view {
                    let _ = reply.send(view.clone());
                }
            }
            Request::ApplyRc(reply) => {
                let _ = reply.send(Err(CalibrationError::Finished));
            }
            Request::Reboot(reboot) => order = Some(reboot),
        }
    }
    order
}

impl Session {
    /// Checks the guard right before the send. `site` must be a literal at every caller, so each
    /// place that commands the vehicle names its appendix B site. `Err` when the guard refused
    /// and nothing was sent.
    async fn send(
        &mut self,
        site: GuardSite,
        command: CommandLong,
    ) -> Result<Result<(), SendError>, BlockReason> {
        if let Some(reason) = self.shared.blocked(site, self.sysid) {
            return Err(reason);
        }
        let calibration = command.command() == MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION;
        let sent = (Instant::now(), self.shared.now());
        let answer = self.shared.queue(self.sysid, command).await;
        if self.firmware == Firmware::ArduPilot
            && calibration
            && matches!(
                answer,
                Err(SendError::NoAck | SendError::AckAmbiguous | SendError::Superseded)
            )
        {
            self.unanswered_241 = Some(Settle {
                until: sent.0 + SETTLE,
                until_ms: unix_ms(sent.1.wall) + SETTLE.as_millis() as i64,
            });
        }
        Ok(answer)
    }

    async fn run(&mut self, requests: &mut mpsc::UnboundedReceiver<Request>) -> Exit {
        loop {
            if let Some(ending) = self.vehicle_ending() {
                return Exit::Ended(ending);
            }
            tokio::select! {
                request = requests.recv() => match request {
                    Some(Request::Cancel(reply)) => {
                        if let Some(ending) = self.cancel(reply).await {
                            return Exit::Ended(ending);
                        }
                    }
                    Some(Request::ApplyRc(reply)) => {
                        if let Some(ending) = self.apply(reply).await {
                            return Exit::Ended(ending);
                        }
                    }
                    Some(Request::Reboot(order)) => return Exit::Reboot(order),
                    None => unreachable!("the vehicle's slot holds the mailbox while the session runs"),
                },
                changed = self.fleet.changed(), if self.fleet_open => {
                    self.fleet_open = changed.is_ok();
                }
                frame = self.frames.recv(), if self.frames_open => match frame {
                    Ok(frame) => match self.judge(&frame) {
                        Judged::Ended(ending) => return Exit::Ended(ending),
                        Judged::Changed => self.publish(),
                        Judged::Ignored => {}
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => self.frames_open = false,
                },
                () = tokio::time::sleep_until(self.deadline) => return Exit::Ended(Ending::Deadline),
            }
        }
    }

    /// The end the fleet forces: another link epoch, or the guard refusing the vehicle.
    fn vehicle_ending(&self) -> Option<Ending> {
        if let Some(vehicle) = self.shared.states().snapshot(self.sysid)
            && vehicle.link_epoch != self.epoch
        {
            return Some(Ending::LinkLost);
        }
        self.shared
            .blocked(GuardSite::CalibrationStart, self.sysid)
            .map(Ending::Interrupted)
    }

    async fn cancel(&mut self, reply: oneshot::Sender<CalibrationView>) -> Option<Ending> {
        if let Some(ending) = self.vehicle_ending() {
            self.waiting.push(reply);
            return Some(ending);
        }
        let ending = match self.protocol {
            Protocol::ArduStep(_) => Ending::CancelledStep,
            Protocol::Rc(_) => Ending::Cancelled,
            Protocol::ArduCompass => match self
                .send(GuardSite::CalibrationStart, CommandLong::cancel_mag_cal())
                .await
            {
                Err(reason) => Ending::Interrupted(reason),
                Ok(Ok(())) => Ending::Cancelled,
                Ok(Err(_)) => Ending::CancelUnanswered,
            },
            Protocol::Px4Sensor(_) => {
                if let Err(reason) = self
                    .send(
                        GuardSite::CalibrationStart,
                        CommandLong::calibration_cancel(),
                    )
                    .await
                {
                    self.waiting.push(reply);
                    return Some(Ending::Interrupted(reason));
                }
                // PX4 answers the cancel twice, so only its `[cal]` line says it stopped.
                let _ = reply.send(self.view());
                return None;
            }
        };
        self.waiting.push(reply);
        Some(ending)
    }

    async fn apply(
        &mut self,
        reply: oneshot::Sender<Result<RcApplied, CalibrationError>>,
    ) -> Option<Ending> {
        match self.write_rc().await {
            Ok((applied, ending)) => {
                let _ = reply.send(Ok(applied));
                Some(ending)
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                None
            }
        }
    }

    /// Writes every measured channel's MIN, MAX and TRIM in order and stops at the first row that
    /// does not land as written. Refusals before the first write leave the session running.
    async fn write_rc(&mut self) -> Result<(RcApplied, Ending), CalibrationError> {
        let current = self
            .shared
            .params()
            .current(self.sysid)
            .map_err(|reason| CalibrationError::from_list(&WriteError::from(reason)))?;
        let sampled = self.rc_sampled.ok_or(CalibrationError::RcNotMeasured)?;
        if self
            .shared
            .now()
            .mono
            .saturating_duration_since(sampled.mono)
            > RC_SAMPLE_FRESH
        {
            return Err(CalibrationError::RcSampleStale);
        }
        let mut skipped = Vec::new();
        let mut planned: Vec<(u8, RcRange, [Target; 3])> = Vec::new();
        for (&channel, &range) in &self.rc {
            let reason = if range.min < RC_LOWEST || range.max > RC_HIGHEST {
                Some(RcSkipReason::OutOfRange)
            } else if range.max - range.min < RC_TRAVEL_MIN {
                Some(RcSkipReason::NoTravel)
            } else {
                None
            };
            if let Some(reason) = reason {
                skipped.push(RcSkipped { channel, reason });
                continue;
            }
            let target = |end: &str| {
                let name = ParamName::new(&format!("RC{channel}_{end}"))?;
                Target::of(self.sysid, &current, &name).ok()
            };
            match (target("MIN"), target("MAX"), target("TRIM")) {
                (Some(min), Some(max), Some(trim)) => {
                    planned.push((channel, range, [min, max, trim]));
                }
                _ => skipped.push(RcSkipped {
                    channel,
                    reason: RcSkipReason::ParameterMissing,
                }),
            }
        }
        if planned.is_empty() {
            return Err(CalibrationError::RcNotMeasured);
        }
        let held = |name: &str| {
            ParamName::new(name)
                .and_then(|name| current.list.params.get(&name))
                .map(|param| as_f64(param.value))
                .ok_or_else(|| CalibrationError::RcFailsafeUnknown {
                    name: name.to_owned(),
                })
        };
        let ranges: BTreeMap<u8, RcRange> = planned
            .iter()
            .map(|(channel, range, _)| (*channel, *range))
            .collect();
        failsafe_hidden(self.firmware, &ranges, held)?;

        let writes = &self.shared.writes;
        let mut rows = Vec::new();
        let mut stopped: Option<Ending> = None;
        for (channel, range, targets) in &planned {
            for (target, value) in targets.iter().zip([range.min, range.max, range.current]) {
                let outcome = if stopped.is_some() {
                    RowWrite::NotAttempted
                } else {
                    let wanted = param_value(f64::from(value), target.ty);
                    match writes
                        .land(GuardSite::CalibrationRcApply, target, wanted)
                        .await
                    {
                        Ok(Landed::Written(read)) => RowWrite::Landed(Landed::Written(read)),
                        Ok(landed) => {
                            stopped = Some(Ending::Applied { complete: false });
                            RowWrite::Landed(landed)
                        }
                        Err(WriteError::Blocked(reason)) => {
                            stopped = Some(Ending::Interrupted(reason));
                            RowWrite::NotAttempted
                        }
                        Err(_) => {
                            stopped = Some(Ending::Applied { complete: false });
                            RowWrite::NotAttempted
                        }
                    }
                };
                rows.push(outcome.row(*channel, target, f64::from(value)));
            }
        }
        let applied = RcApplied {
            outcome: if stopped.is_some() {
                RcApplyOutcome::Stopped
            } else {
                RcApplyOutcome::Applied
            },
            rows,
            skipped,
        };
        self.rc_applied = Some(serde_json::to_value(&applied).expect("an RC apply serializes"));
        Ok((
            applied,
            stopped.unwrap_or(Ending::Applied { complete: true }),
        ))
    }

    fn judge(&mut self, frame: &MavlinkFrame) -> Judged {
        if frame.header.system_id != u32::from(self.sysid.get())
            || frame.header.component_id != AUTOPILOT_COMPONENT
            || frame.received.mono < self.started.mono
        {
            return Judged::Ignored;
        }
        match &frame.message {
            MavMessage::STATUSTEXT(data) => {
                let Ok(line) = data.text.to_str() else {
                    return Judged::Ignored;
                };
                self.statustext(line)
            }
            MavMessage::COMMAND_ACK(data)
                if data.command == MavCmd::MAV_CMD_PREFLIGHT_CALIBRATION
                    && (data.target_system, data.target_component)
                        == (GCS_SYSTEM_ID, GCS_COMPONENT_ID) =>
            {
                self.unanswered_241 = None;
                match (self.protocol, data.result) {
                    (Protocol::ArduStep(_), MavResult::MAV_RESULT_IN_PROGRESS) => Judged::Ignored,
                    (Protocol::ArduStep(_), MavResult::MAV_RESULT_ACCEPTED) => {
                        Judged::Ended(Ending::Said(Said::Succeeded))
                    }
                    (Protocol::ArduStep(_), MavResult::MAV_RESULT_FAILED) => {
                        Judged::Ended(Ending::Said(Said::Failed))
                    }
                    (Protocol::ArduStep(_), refusal) => {
                        Judged::Ended(Ending::Rejected(vehicle_result(refusal)))
                    }
                    _ => Judged::Ignored,
                }
            }
            MavMessage::MAG_CAL_PROGRESS(data) if self.protocol == Protocol::ArduCompass => {
                self.cal_mask = data.cal_mask;
                self.compasses.entry(data.compass_id).or_default().progress =
                    Some(data.completion_pct.min(100));
                Judged::Changed
            }
            MavMessage::MAG_CAL_REPORT(data) if self.protocol == Protocol::ArduCompass => {
                self.cal_mask = data.cal_mask;
                let compass = self.compasses.entry(data.compass_id).or_default();
                compass.status = Some(data.cal_status);
                compass.fitness = Some(data.fitness);
                self.compass_verdict()
                    .map_or(Judged::Changed, |said| Judged::Ended(Ending::Said(said)))
            }
            MavMessage::RC_CHANNELS(data) if matches!(self.protocol, Protocol::Rc(_)) => {
                self.sample_rc(data, frame.received);
                Judged::Changed
            }
            _ => Judged::Ignored,
        }
    }

    fn statustext(&mut self, line: &str) -> Judged {
        if self.messages.len() == KEPT_MESSAGES {
            self.messages.pop_front();
        }
        self.messages.push_back(line.to_owned());
        if !matches!(self.protocol, Protocol::Px4Sensor(_)) {
            return Judged::Changed;
        }
        match px4_cal(line) {
            Some(Px4Cal::Progress(pct)) => {
                self.progress = Some(pct);
                Judged::Changed
            }
            Some(Px4Cal::Ended(said)) => {
                self.vehicle_said = Some(line.to_owned());
                Judged::Ended(Ending::Said(said))
            }
            None => Judged::Changed,
        }
    }

    /// Every compass in the mask has reported: failed when any failed.
    fn compass_verdict(&self) -> Option<Said> {
        let ids: Vec<u8> = if self.cal_mask == 0 {
            self.compasses.keys().copied().collect()
        } else {
            (0..8).filter(|id| self.cal_mask & (1 << id) != 0).collect()
        };
        let mut said = Said::Succeeded;
        for id in ids {
            let status = self.compasses.get(&id).and_then(|compass| compass.status)?;
            match mag_status(status) {
                MagStatus::Running => return None,
                MagStatus::Success => {}
                MagStatus::Failed => said = Said::Failed,
            }
        }
        Some(said)
    }

    fn sample_rc(&mut self, data: &RC_CHANNELS_DATA, at: Stamp) {
        let raw = [
            data.chan1_raw,
            data.chan2_raw,
            data.chan3_raw,
            data.chan4_raw,
            data.chan5_raw,
            data.chan6_raw,
            data.chan7_raw,
            data.chan8_raw,
            data.chan9_raw,
            data.chan10_raw,
            data.chan11_raw,
            data.chan12_raw,
            data.chan13_raw,
            data.chan14_raw,
            data.chan15_raw,
            data.chan16_raw,
            data.chan17_raw,
            data.chan18_raw,
        ];
        let count = usize::from(data.chancount).min(raw.len());
        for (index, &value) in raw.iter().enumerate().take(count) {
            if value == u16::MAX {
                continue;
            }
            let channel = u8::try_from(index + 1).expect("at most 18 channels");
            self.rc
                .entry(channel)
                .and_modify(|range| {
                    range.min = range.min.min(value);
                    range.max = range.max.max(value);
                    range.current = value;
                })
                .or_insert(RcRange {
                    min: value,
                    max: value,
                    current: value,
                });
        }
        self.rc_sampled = Some(at);
    }

    /// Sends what the end needs and records how the session ended.
    async fn finish(&mut self, ending: &Ending) {
        let mut note = None;
        let mut interrupted = None;
        let state = match ending {
            Ending::Said(Said::Succeeded) | Ending::Applied { complete: true } => {
                CalibrationState::Succeeded
            }
            Ending::Said(Said::Failed) | Ending::Applied { complete: false } => {
                CalibrationState::Failed
            }
            Ending::Said(Said::Cancelled) | Ending::Cancelled => CalibrationState::Cancelled,
            Ending::CancelledStep => {
                note = Some(CalibrationNote::ResultMayBeApplied);
                CalibrationState::Cancelled
            }
            Ending::CancelUnanswered => {
                note = Some(CalibrationNote::MayStillCalibrate);
                CalibrationState::Unanswered
            }
            Ending::Deadline => {
                note = match self.protocol {
                    Protocol::ArduStep(_) => Some(CalibrationNote::ResultMayBeApplied),
                    Protocol::Rc(_) => None,
                    Protocol::ArduCompass | Protocol::Px4Sensor(_) => {
                        let stopped = match self.protocol.stop() {
                            Some(stop) => {
                                matches!(
                                    self.send(GuardSite::CalibrationStart, stop).await,
                                    Ok(Ok(()))
                                )
                            }
                            None => false,
                        };
                        (!stopped).then_some(CalibrationNote::MayStillCalibrate)
                    }
                };
                CalibrationState::Unanswered
            }
            Ending::Rejected(_) => CalibrationState::Rejected,
            Ending::LinkLost => {
                note = Some(CalibrationNote::MayStillCalibrate);
                CalibrationState::LinkLost
            }
            Ending::Interrupted(reason) => {
                note = Some(CalibrationNote::MayStillCalibrate);
                interrupted = Some(*reason);
                CalibrationState::Interrupted
            }
            Ending::Rebooting => CalibrationState::EndedByReboot,
        };
        let (reboot, rc_input_restored) = match self.protocol {
            Protocol::Rc(firmware) => {
                if ending.restores_rc() {
                    let restored = matches!(
                        self.send(
                            GuardSite::CalibrationStart,
                            CommandLong::calibration_cancel()
                        )
                        .await,
                        Ok(Ok(()))
                    );
                    rc_back(firmware, restored)
                } else if matches!(ending, Ending::Rejected(_)) {
                    (RebootAdvice::None, None)
                } else {
                    rc_back(firmware, false)
                }
            }
            Protocol::ArduCompass if state == CalibrationState::Succeeded => {
                (RebootAdvice::Required, None)
            }
            Protocol::Px4Sensor(_) if state == CalibrationState::Succeeded => {
                (RebootAdvice::Advised, None)
            }
            _ => (RebootAdvice::None, None),
        };
        self.end = Some(Final {
            state,
            note,
            interrupted,
            ended_at: unix_ms(self.shared.now().wall),
            reboot,
            rc_input_restored,
        });
    }

    /// The settle the next ArduCopter start must wait out, when one is still due.
    fn settle(&self) -> Option<Settle> {
        self.unanswered_241
            .filter(|settle| settle.until > Instant::now())
    }

    fn publish(&self) {
        self.shared.publish(self.view());
    }

    fn view(&self) -> CalibrationView {
        let started_at = unix_ms(self.started.wall);
        let compasses = self
            .compasses
            .iter()
            .map(|(&id, compass)| CompassView {
                id,
                progress_pct: compass.progress,
                status: compass.status.map(mag_status_name),
                fitness: compass.fitness,
            })
            .collect::<Vec<_>>();
        let progress_pct = match self.protocol {
            Protocol::ArduCompass => compasses.iter().filter_map(|c| c.progress_pct).min(),
            _ => self.progress,
        };
        CalibrationView {
            id: self.id,
            sysid: self.sysid.get(),
            kind: self.kind,
            firmware: match self.firmware {
                Firmware::ArduPilot => ParamFirmware::Ardupilot,
                Firmware::Px4 => ParamFirmware::Px4,
            },
            state: self
                .end
                .as_ref()
                .map_or(CalibrationState::Running, |end| end.state),
            interrupted_reason: self
                .end
                .as_ref()
                .and_then(|end| end.interrupted)
                .map(|reason| reason.as_str().to_owned()),
            note: self.end.as_ref().and_then(|end| end.note),
            started_at,
            ended_at: self.end.as_ref().map(|end| end.ended_at),
            deadline_at: started_at + self.kind.deadline().as_millis() as i64,
            progress_pct,
            compasses,
            rc_channels: self
                .rc
                .iter()
                .map(|(&channel, range)| RcChannelView {
                    channel,
                    min: range.min,
                    max: range.max,
                    current: range.current,
                })
                .collect(),
            messages: self.messages.iter().cloned().collect(),
            vehicle_said: self.vehicle_said.clone(),
            reboot: self
                .end
                .as_ref()
                .map_or(RebootAdvice::None, |end| end.reboot),
            rc_input_restored: self.end.as_ref().and_then(|end| end.rc_input_restored),
        }
    }

    async fn audit(&self, view: &CalibrationView) {
        let mut audited = json!({
            "sysid": self.sysid.get(),
            "session_id": self.id,
            "kind": self.kind.as_str(),
            "firmware": view.firmware,
            "outcome": view.state.as_str(),
            "note": view.note,
            "interrupted_reason": view.interrupted_reason,
            "vehicle_said": view.vehicle_said,
            "started_at": view.started_at,
            "ended_at": view.ended_at,
            "reboot": view.reboot,
            "rc_input_restored": view.rc_input_restored,
        });
        if !view.compasses.is_empty() {
            audited["compasses"] = serde_json::to_value(&view.compasses).expect("compasses");
        }
        if let Some(applied) = &self.rc_applied {
            audited["rc_apply"] = applied.clone();
        }
        let target = format!("/vehicles/{}/calibrations/{}", self.sysid.get(), self.id);
        audit(
            &self.shared.writes.store,
            self.actor.clone(),
            CALIBRATION,
            target,
            audited,
        )
        .await;
    }
}

enum Judged {
    Ignored,
    Changed,
    Ended(Ending),
}

/// How one RC row ended.
enum RowWrite {
    Landed(Landed),
    NotAttempted,
}

impl RowWrite {
    fn row(&self, channel: u8, target: &Target, value: f64) -> RcRow {
        let (outcome, read_back) = match self {
            RowWrite::Landed(Landed::Written(read)) => (RcRowOutcome::Written, Some(*read)),
            RowWrite::Landed(Landed::Rejected(read)) => (RcRowOutcome::Rejected, Some(*read)),
            RowWrite::Landed(Landed::Unknown) => (RcRowOutcome::Unknown, None),
            RowWrite::NotAttempted => (RcRowOutcome::NotAttempted, None),
        };
        RcRow {
            channel,
            name: target.name.as_str().to_owned(),
            previous: as_f64(target.previous),
            value,
            outcome,
            read_back: read_back.map(as_f64),
        }
    }
}

fn param_value(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

/// Whether the vehicle shows RC input as given back, and what the operator should do.
fn rc_back(firmware: Firmware, restored: bool) -> (RebootAdvice, Option<bool>) {
    match firmware {
        // ArduCopter answers the restore UNSUPPORTED like the start, so it cannot confirm it.
        Firmware::ArduPilot => (RebootAdvice::Advised, None),
        Firmware::Px4 if restored => (RebootAdvice::None, Some(true)),
        Firmware::Px4 => (RebootAdvice::Advised, Some(false)),
    }
}

/// Refuses an RC apply whose new ranges the firmware's own RC-loss check could not use.
fn failsafe_hidden(
    firmware: Firmware,
    ranges: &BTreeMap<u8, RcRange>,
    held: impl Fn(&str) -> Result<f64, CalibrationError>,
) -> Result<(), CalibrationError> {
    let overlap =
        |channel: u8, range: &RcRange, threshold: f64| CalibrationError::RcFailsafeOverlap {
            channel,
            min: range.min,
            max: range.max,
            threshold,
        };
    let channel_of = |value: f64| u8::try_from(value as i64).ok();
    match firmware {
        Firmware::ArduPilot => {
            if held("FS_THR_ENABLE")? == 0.0 {
                return Ok(());
            }
            let threshold = held("FS_THR_VALUE")?;
            let throttle = held("RCMAP_THROTTLE")?;
            if let Some(channel) = channel_of(throttle)
                && let Some(range) = ranges.get(&channel)
                && f64::from(range.min) <= threshold + ARDUPILOT_FAILSAFE_MARGIN
            {
                return Err(overlap(channel, range, threshold));
            }
        }
        Firmware::Px4 => {
            let threshold = held("RC_FAILS_THR")?;
            if threshold <= 0.0 {
                return Ok(());
            }
            let failsafe = held("RC_MAP_FAILSAFE")?;
            let mapped = if failsafe > 0.0 {
                failsafe
            } else {
                held("RC_MAP_THROTTLE")?
            };
            if let Some(channel) = channel_of(mapped)
                && let Some(range) = ranges.get(&channel)
                && threshold >= f64::from(range.min)
                && threshold <= f64::from(range.max)
            {
                return Err(overlap(channel, range, threshold));
            }
        }
    }
    Ok(())
}

enum Px4Cal {
    Progress(u8),
    Ended(Said),
}

/// PX4's `calibration_messages.h` lines that move or end a session.
fn px4_cal(line: &str) -> Option<Px4Cal> {
    let rest = line.strip_prefix("[cal] ")?;
    if let Some(pct) = rest
        .strip_prefix("progress <")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        return pct
            .parse::<u8>()
            .ok()
            .map(|pct| Px4Cal::Progress(pct.min(100)));
    }
    let said = if rest.starts_with("calibration done") {
        Said::Succeeded
    } else if rest.starts_with("calibration failed") {
        Said::Failed
    } else if rest.starts_with("calibration cancelled") {
        Said::Cancelled
    } else {
        return None;
    };
    Some(Px4Cal::Ended(said))
}

enum MagStatus {
    Running,
    Success,
    Failed,
}

fn mag_status(status: MagCalStatus) -> MagStatus {
    match status {
        MagCalStatus::MAG_CAL_NOT_STARTED
        | MagCalStatus::MAG_CAL_WAITING_TO_START
        | MagCalStatus::MAG_CAL_RUNNING_STEP_ONE
        | MagCalStatus::MAG_CAL_RUNNING_STEP_TWO => MagStatus::Running,
        MagCalStatus::MAG_CAL_SUCCESS => MagStatus::Success,
        _ => MagStatus::Failed,
    }
}

fn mag_status_name(status: MagCalStatus) -> String {
    let name = format!("{status:?}");
    name.strip_prefix("MAG_CAL_")
        .unwrap_or(&name)
        .to_ascii_lowercase()
}

fn vehicle_result(result: MavResult) -> VehicleResult {
    match result {
        MavResult::MAV_RESULT_TEMPORARILY_REJECTED => VehicleResult::TemporarilyRejected,
        MavResult::MAV_RESULT_DENIED => VehicleResult::Denied,
        MavResult::MAV_RESULT_UNSUPPORTED => VehicleResult::Unsupported,
        MavResult::MAV_RESULT_CANCELLED => VehicleResult::Cancelled,
        _ => VehicleResult::Failed,
    }
}

pub(crate) fn result_name(result: VehicleResult) -> &'static str {
    match result {
        VehicleResult::TemporarilyRejected => "temporarily_rejected",
        VehicleResult::Denied => "denied",
        VehicleResult::Unsupported => "unsupported",
        VehicleResult::Failed => "failed",
        VehicleResult::Cancelled => "cancelled",
    }
}

/// Why a calibration or reboot did not happen, or did not end as asked.
#[derive(Debug, Clone, PartialEq)]
pub enum CalibrationError {
    UnknownVehicle,
    ProfileUnresolved,
    /// Spec appendix B.
    Blocked(BlockReason),
    Running {
        id: u64,
        kind: CalibrationKind,
    },
    /// A parameter write, batch, revert, ESC calibration or reboot holds the vehicle.
    SetupBusy,
    ListBusy,
    ParamsNotLoaded,
    /// The vehicle refused the start.
    Rejected {
        result: VehicleResult,
        id: u64,
    },
    /// A late ACK of an earlier ArduCopter calibration could still arrive until `until` (Unix
    /// milliseconds).
    Settling {
        until: i64,
    },
    NotFound,
    Finished,
    RcNotMeasured,
    RcSampleStale,
    RcFailsafeOverlap {
        channel: u8,
        min: u16,
        max: u16,
        threshold: f64,
    },
    RcFailsafeUnknown {
        name: String,
    },
    RebootNotConfirmed,
    RebootInProgress,
    RebootRejected(VehicleResult),
    RebootUnconfirmed,
    Link(LinkUnavailable),
}

impl CalibrationError {
    fn from_list(error: &WriteError) -> CalibrationError {
        match error {
            WriteError::ListBusy => CalibrationError::ListBusy,
            WriteError::UnknownVehicle => CalibrationError::UnknownVehicle,
            _ => CalibrationError::ParamsNotLoaded,
        }
    }
}

impl DomainError for CalibrationError {
    fn code(&self) -> &'static str {
        match self {
            CalibrationError::UnknownVehicle => "unknown_vehicle",
            CalibrationError::ProfileUnresolved => "profile_unresolved",
            CalibrationError::Blocked(_) => "vehicle_armed",
            CalibrationError::Running { .. } => "calibration_running",
            CalibrationError::SetupBusy => "vehicle_setup_busy",
            CalibrationError::ListBusy => "param_list_busy",
            CalibrationError::ParamsNotLoaded => "params_not_loaded",
            CalibrationError::Rejected { .. } => "calibration_rejected",
            CalibrationError::Settling { .. } => "calibration_settling",
            CalibrationError::NotFound => "calibration_not_found",
            CalibrationError::Finished => "calibration_finished",
            CalibrationError::RcNotMeasured => "rc_not_measured",
            CalibrationError::RcSampleStale => "rc_sample_stale",
            CalibrationError::RcFailsafeOverlap { .. } => "rc_failsafe_overlap",
            CalibrationError::RcFailsafeUnknown { .. } => "rc_failsafe_unknown",
            CalibrationError::RebootNotConfirmed => "reboot_not_confirmed",
            CalibrationError::RebootInProgress => "reboot_in_progress",
            CalibrationError::RebootRejected(_) => "reboot_rejected",
            CalibrationError::RebootUnconfirmed => "reboot_unconfirmed",
            CalibrationError::Link(unavailable) => WriteError::Link(*unavailable).code(),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            CalibrationError::UnknownVehicle | CalibrationError::NotFound => StatusCode::NOT_FOUND,
            CalibrationError::RebootNotConfirmed => StatusCode::UNPROCESSABLE_ENTITY,
            CalibrationError::RebootUnconfirmed => StatusCode::GATEWAY_TIMEOUT,
            CalibrationError::Link(unavailable) => WriteError::Link(*unavailable).status(),
            CalibrationError::ProfileUnresolved
            | CalibrationError::Blocked(_)
            | CalibrationError::Running { .. }
            | CalibrationError::SetupBusy
            | CalibrationError::ListBusy
            | CalibrationError::ParamsNotLoaded
            | CalibrationError::Rejected { .. }
            | CalibrationError::Settling { .. }
            | CalibrationError::Finished
            | CalibrationError::RcNotMeasured
            | CalibrationError::RcSampleStale
            | CalibrationError::RcFailsafeOverlap { .. }
            | CalibrationError::RcFailsafeUnknown { .. }
            | CalibrationError::RebootInProgress
            | CalibrationError::RebootRejected(_) => StatusCode::CONFLICT,
        }
    }

    fn params(&self) -> ErrorParams {
        let mut params = ErrorParams::new();
        let mut put = |key: &str, value: Value| {
            params.insert(key.to_owned(), value);
        };
        match self {
            CalibrationError::Blocked(reason) => put("reason", reason.as_str().into()),
            CalibrationError::Running { id, kind } => {
                put("id", (*id).into());
                put("kind", kind.as_str().into());
            }
            CalibrationError::Rejected { result, id } => {
                put("result", result_name(*result).into());
                put("id", (*id).into());
            }
            CalibrationError::Settling { until } => put("until", (*until).into()),
            CalibrationError::RcFailsafeOverlap {
                channel,
                min,
                max,
                threshold,
            } => {
                put("channel", (*channel).into());
                put("min", (*min).into());
                put("max", (*max).into());
                put("threshold", (*threshold).into());
            }
            CalibrationError::RcFailsafeUnknown { name } => put("name", name.as_str().into()),
            CalibrationError::RebootRejected(result) => put("result", result_name(*result).into()),
            _ => {}
        }
        params
    }

    /// The old GCS's calibration errors were prose, with no situation of their own.
    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_calibration_calibration_busy",
            "vehicle_calibration_no_calibration",
            "vehicle_calibration_profile_unresolved",
            "vehicle_calibration_rc_no_channels",
            "vehicle_calibration_rc_not_measured",
            "vehicle_calibration_unsupported_calibration",
            "vehicle_calibration_vehicle_armed",
        ]
    }
}

impl std::fmt::Display for CalibrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CalibrationError {}

impl IntoResponse for CalibrationError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn px4_lines_move_or_end_a_session() {
        assert!(matches!(
            px4_cal("[cal] progress <40>"),
            Some(Px4Cal::Progress(40))
        ));
        assert!(matches!(
            px4_cal("[cal] progress <140>"),
            Some(Px4Cal::Progress(100))
        ));
        assert!(matches!(
            px4_cal("[cal] calibration done: gyro"),
            Some(Px4Cal::Ended(Said::Succeeded))
        ));
        assert!(matches!(
            px4_cal("[cal] calibration failed: reading sensor"),
            Some(Px4Cal::Ended(Said::Failed))
        ));
        assert!(matches!(
            px4_cal("[cal] calibration cancelled"),
            Some(Px4Cal::Ended(Said::Cancelled))
        ));
        for other in [
            "[cal] calibration started: 2 gyro",
            "[cal] down orientation detected",
            "[cal] calibration warning: x",
            "calibration done: gyro",
        ] {
            assert!(px4_cal(other).is_none(), "{other}");
        }
    }

    #[test]
    fn compass_status_names_drop_the_prefix() {
        assert_eq!(mag_status_name(MagCalStatus::MAG_CAL_SUCCESS), "success");
        assert_eq!(
            mag_status_name(MagCalStatus::MAG_CAL_FAILED_RADIUS),
            "failed_radius"
        );
    }

    #[test]
    fn each_firmware_kind_starts_with_its_own_command() {
        let params = |firmware, kind| Protocol::of(firmware, kind).start().params();
        assert_eq!(params(Firmware::ArduPilot, CalibrationKind::Accel)[4], 4.0);
        assert_eq!(params(Firmware::Px4, CalibrationKind::Accel)[4], 1.0);
        assert_eq!(params(Firmware::Px4, CalibrationKind::Compass)[1], 1.0);
        assert_eq!(
            Protocol::of(Firmware::ArduPilot, CalibrationKind::Compass)
                .start()
                .command(),
            MavCmd::MAV_CMD_DO_START_MAG_CAL
        );
        for firmware in [Firmware::ArduPilot, Firmware::Px4] {
            assert_eq!(params(firmware, CalibrationKind::Rc)[3], 1.0);
            assert_eq!(params(firmware, CalibrationKind::Gyro)[0], 1.0);
            assert_eq!(params(firmware, CalibrationKind::Level)[4], 2.0);
        }
    }
}
