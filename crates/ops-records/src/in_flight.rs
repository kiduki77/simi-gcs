//! In-flight capture quality (G4-35, spec MIS-48, appendix B decision 2026-12-24).
//!
//! While a PX4 vehicle flies a distance-triggered world capture, the analyser builds a capture
//! record for every shutter it hears on the GCS's own MAVLink feed, keeps a coverage map of the
//! ground flown, and at capture end files one `Geometry`-only reshoot request for the flight
//! through the field analyser's [`ReshootSink`]. It sends nothing to a vehicle. Ground it did not
//! see is `unknown` and never becomes a target.
//!
//! Runs go through a pool of `min(2, max(1, cores / 2))` below-normal priority threads, with one
//! audit row (`records.in_flight_analysis_throttle`) per flight at its first run.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::extract::{Path, State};
use capture_quality::{
    AssessInput, GroundModel, QualityMap, RequestHeader, Weights, assess, ground_bounds,
    plan_reshoot,
};
use ops_api::{AnchorFeed, Clock, FixType, IdentityState, LinkId, MissionState, Stamp, Sysid};
use record_api::archive::ManifestSortie;
use record_api::capture::{CameraRef, CaptureSet};
use serde::Serialize;
use sha2::{Digest, Sha256};
use simi_http::{BoxFuture, EventKind, record_system_audit};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use utoipa::ToSchema;
use world_api::ReshootRequestId;
use world_api::reshoot::{CaptureSetId, RequestSource, ReshootBudget, ReshootRequest};

use crate::RecordsError;
use crate::field_analysis::LonLatBounds;
pub use crate::field_analysis::{
    CapturePlan, FieldAnalysisSettings, FieldGround, IntakeState, ReshootSink, SinkAnswer,
};

// ---------------------------------------------------------------------------------------------
// What the assembly feeds in.

/// One frame of a vehicle's MAVLink feed, as the assembly decodes it. Values keep the wire's
/// units.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveFrame {
    pub sysid: Sysid,
    pub link: LinkId,
    /// The sender's MAVLink component id.
    pub component: u8,
    /// The sysid's identity state when the frame arrived (spec A-15).
    pub identity: IdentityState,
    pub received: Stamp,
    pub message: LiveMessage,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveMessage {
    /// HEARTBEAT: `base_mode` has `MAV_MODE_FLAG_SAFETY_ARMED`.
    Heartbeat {
        armed: bool,
    },
    GlobalPosition {
        time_boot_ms: u32,
        lat_e7: i32,
        lon_e7: i32,
        /// Above sea level.
        alt_mm: i32,
        relative_alt_mm: i32,
        /// NED, cm/s.
        vx: i16,
        vy: i16,
        vz: i16,
    },
    Attitude {
        time_boot_ms: u32,
        roll: f32,
        pitch: f32,
        yaw: f32,
    },
    GpsRaw {
        time_usec: u64,
        fix: FixType,
        /// `None` where the frame carries 0 or no MAVLink 2 extension.
        alt_ellipsoid_mm: Option<i32>,
        h_acc_mm: Option<u32>,
        v_acc_mm: Option<u32>,
    },
    MissionCurrent {
        seq: u16,
        state: MissionState,
    },
    /// PX4's CAMERA_TRIGGER: the shutter's FC boot time and its sequence number.
    CameraTrigger {
        time_usec: u64,
        seq: u32,
    },
    /// GIMBAL_DEVICE_ATTITUDE_STATUS.
    GimbalAttitude {
        time_boot_ms: u32,
        q: [f32; 4],
        flags: u16,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveInput {
    Frame(Box<LiveFrame>),
    /// The frame feed fell behind and dropped this many frames, of any vehicle.
    Lagged(u64),
    Anchor(AnchorFeed),
}

// ---------------------------------------------------------------------------------------------
// What the routes and the stream show.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InFlightState {
    WaitingCapture,
    Capturing,
    Proposed,
    NoReshootNeeded,
    NotAnalysable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InFlightReason {
    ArmNotSeen,
    AutoOff,
    MissionUnknown,
    NoCapture,
    ReshootMission,
    TriggerNotDistance,
    SiteUnknown,
    GroundUnknown,
    NoShutterFeed,
    FcRebooted,
    TooManyShutters,
    CaptureEndNotSeen,
    NothingJudged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InFlightNote {
    ShuttersLost { count: u32 },
    PoseConfidenceLow { skipped: u32 },
    FeedLagged { frames: u64 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct ShutterCounts {
    pub received: u32,
    pub counted: u32,
    pub lost: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct CellCounts {
    pub covered: u32,
    pub gap: u32,
    pub unknown: u32,
    pub not_flown: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct InFlightRequest {
    pub id: ReshootRequestId,
    pub targets: u32,
    pub intake: IntakeState,
}

/// A vehicle's newest flight as this process saw it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct InFlightAnalysis {
    pub sysid: u8,
    pub upload_id: Option<i64>,
    /// Unix milliseconds of the arm this process saw.
    pub armed_at_ms: i64,
    pub state: InFlightState,
    pub reason: Option<InFlightReason>,
    pub shutters: ShutterCounts,
    pub cells: CellCounts,
    /// Judged cells only.
    pub quality_map: Option<QualityMap>,
    pub request: Option<InFlightRequest>,
    pub notes: Vec<InFlightNote>,
}

/// The newest analysis of each vehicle, by sysid.
pub type InFlightBook = BTreeMap<u8, InFlightAnalysis>;

/// The `records` `in_flight_analysis_progress` frame: one per state change of a vehicle's
/// analysis.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct InFlightAnalysisProgress {
    pub sysid: u8,
    pub state: InFlightState,
    /// The request the analysis filed, once intake answered.
    pub request: Option<ReshootRequestId>,
}

impl InFlightAnalysisProgress {
    pub fn of(analysis: &InFlightAnalysis) -> InFlightAnalysisProgress {
        InFlightAnalysisProgress {
            sysid: analysis.sysid,
            state: analysis.state,
            request: analysis.request.as_ref().map(|request| request.id),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Ports.

/// What the mission side knows of the flight a vehicle armed for.
pub trait InFlightPlans: Send + Sync + 'static {
    /// The upload the vehicle held at `armed_at_ms` and the first world capture it flies.
    fn of_flight(&self, sysid: Sysid, armed_at_ms: i64) -> BoxFuture<'_, InFlightPlan>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum InFlightPlan {
    /// No upload record tells what the vehicle holds.
    Unknown,
    /// No upload, or one without a capture manifest.
    NoCapture,
    Capture(Box<FlightCapture>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlightCapture {
    /// Site, basis, upload and digest, as the landed analysis reads them. The camera is
    /// `plan.basis.camera`, the manifest's.
    pub plan: CapturePlan,
    pub trigger: LiveTrigger,
    /// What the vehicle was sent, in its order.
    pub wire: Vec<FlownItem>,
    /// The wire seqs of the analysed capture, its first item to its last.
    pub span: RangeInclusive<u32>,
    /// The lowest and highest height above the ground the capture plans, metres.
    pub agl_m: (f64, f64),
}

/// The manifest's trigger.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LiveTrigger {
    Distance { m: f64 },
    Time { s: f64 },
}

/// One uploaded MISSION_ITEM_INT. A parameter that is not a number is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct FlownItem {
    pub seq: u32,
    pub frame: u32,
    pub command: u32,
    pub param1: Option<f64>,
    pub param2: Option<f64>,
    pub param3: Option<f64>,
    pub param4: Option<f64>,
    pub x: i32,
    pub y: i32,
    pub z: Option<f64>,
}

/// Called on a pool thread when a run starts, before its work, with the vehicle analysed. It
/// may block. Tests only; the product passes `None`.
pub type RunHook = Arc<dyn Fn(Sysid) + Send + Sync>;

pub struct InFlightParts {
    /// `gcs.db`, for the throttle audit rows.
    pub store: Store,
    pub plans: Arc<dyn InFlightPlans>,
    pub ground: Arc<dyn FieldGround>,
    pub sink: Arc<dyn ReshootSink>,
    /// `ArchiveSigner::gcs_id`.
    pub gcs_id: String,
    /// `field_analysis` of the GCS settings: `auto` and `reshoot` apply here too.
    pub settings: Arc<dyn Fn() -> FieldAnalysisSettings + Send + Sync>,
    pub clock: Arc<dyn Clock>,
    /// The machine's cores; the pool runs `min(2, max(1, cores / 2))` threads.
    pub cores: u32,
    pub on_run: Option<RunHook>,
}

mod live;
mod track;

use live::{RecordContext, Shutter, Telemetry};
use track::{Coverage, Plane, Reaches, Seen, Shot, Track, TrackPoint, Trigger};

const THROTTLE: EventKind = EventKind::setting("records.in_flight_analysis_throttle");
/// The `system:<name>` actor of the throttle audit rows.
const AUDIT_ACTOR: &str = "in_flight_analysis";
/// The request id's domain: a UUID v8 over it and what names a flight.
const ID_DOMAIN: &str = "simi.in_flight.v1";
/// A run starts once this many records were placed since the last one. The first run waits for
/// them, so the first map shows a stretch of the capture.
const RUN_AFTER_RECORDS: u32 = 20;
/// The reassessment tick: a run for a capture that ran before and has a new record since, and
/// intake asked again.
const TICK: Duration = Duration::from_secs(10);
/// G6-20's SfM cap: a flight with more shutters is not analysed.
const MAX_SHUTTERS: usize = 5_000;
/// A shutter is placed once the feed is this far past it, so the samples after it are in.
const SETTLE_US: u64 = crate::capture_join::POSE_MAX_GAP_NS / 1000;
const AUTOPILOT: u8 = 1;
const DO_MOUNT_CONTROL: u32 = 205;
const DO_SET_CAM_TRIGG_DIST: u32 = 206;

/// Whether the sender is the sysid's trusted autopilot (spec A-15).
fn trusted(frame: &LiveFrame) -> bool {
    frame.component == AUTOPILOT
        && match &frame.identity {
            IdentityState::Ok => true,
            IdentityState::Conflict { .. } => false,
            IdentityState::Restricted { routable, .. } => routable.contains(&frame.link),
        }
}

fn wall_ms(stamp: &Stamp) -> i64 {
    stamp
        .wall
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// One request per flight: a UUID v8 over the GCS, the vehicle, its upload and its arm.
fn request_id(gcs_id: &str, sysid: Sysid, upload_id: i64, armed_at_ms: i64) -> ReshootRequestId {
    let text =
        serde_json::json!([ID_DOMAIN, gcs_id, sysid.get(), upload_id, armed_at_ms]).to_string();
    let digest = Sha256::digest(text.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    ReshootRequestId::from_uuid(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

fn capture_id(sysid: Sysid, armed_at_ms: i64) -> CaptureSetId {
    serde_json::from_value(serde_json::Value::String(format!(
        "live-{}-{armed_at_ms}",
        sysid.get()
    )))
    .expect("a capture set id is a JSON string")
}

/// The trigger and the commanded camera while each wire item flies, by the seq MISSION_CURRENT
/// reports: what the items before it set.
struct Labels {
    trigger: Vec<bool>,
    camera: Vec<Option<(f64, f64)>>,
}

impl Labels {
    fn of(wire: &[FlownItem]) -> Labels {
        let len = wire
            .iter()
            .map(|item| item.seq as usize + 2)
            .max()
            .unwrap_or(1);
        let mut items: Vec<&FlownItem> = wire.iter().collect();
        items.sort_by_key(|item| item.seq);
        let (mut trigger, mut camera) = (vec![false; len], vec![None; len]);
        let (mut on, mut pointed) = (false, None);
        let mut next = items.iter().peekable();
        for seq in 0..len {
            trigger[seq] = on;
            camera[seq] = pointed;
            while let Some(item) = next.next_if(|item| item.seq as usize == seq) {
                match item.command {
                    DO_SET_CAM_TRIGG_DIST => on = item.param1.is_some_and(|m| m > 0.0),
                    DO_MOUNT_CONTROL => {
                        pointed = item.param1.map(|pitch| (pitch, item.param3.unwrap_or(0.0)));
                    }
                    _ => {}
                }
            }
        }
        Labels { trigger, camera }
    }

    fn at(&self, current: Option<u16>) -> (Trigger, Option<(f64, f64)>) {
        let Some(seq) = current else {
            return (Trigger::Unknown, None);
        };
        let seq = usize::from(seq).min(self.trigger.len() - 1);
        let trigger = if self.trigger[seq] {
            Trigger::On
        } else {
            Trigger::Off
        };
        (trigger, self.camera[seq])
    }
}

/// A record's shutter as the run reads it.
#[derive(Debug, Clone, Copy)]
struct Placed {
    fc_seq: u32,
    t_us: u64,
    pitch_deg: Option<f64>,
}

/// What a live flight holds besides its records and track.
struct Live {
    capture: Arc<FlightCapture>,
    ground: Arc<dyn GroundModel + Send + Sync>,
    plane: Plane,
    reaches: Reaches,
    labels: Labels,
    /// The seq of the capture's last DO_SET_CAM_TRIGG_DIST 0.
    off_seq: u32,
    camera: CameraRef,
    sortie: ManifestSortie,
    /// Every shutter heard: FC seq to its FC time.
    heard: BTreeMap<u32, u64>,
    pending: Vec<Shutter>,
    /// Parallel to the flight's records.
    placed: Vec<Placed>,
    new_records: u32,
    runs: u32,
    started: bool,
    /// When capture end arrived, and the feed's FC time then.
    capture_end: Option<(Stamp, u64)>,
    final_sent: bool,
    lags: Vec<(u64, u64)>,
    lag_open: Option<u64>,
    lagged: u64,
}

impl Live {
    fn lost(&self) -> u32 {
        match (self.heard.keys().next(), self.heard.keys().next_back()) {
            (Some(first), Some(last)) => {
                let span = u64::from(last - first) + 1;
                u32::try_from(span - self.heard.len() as u64).unwrap_or(u32::MAX)
            }
            _ => 0,
        }
    }

    /// Whether a new shutter fits the ones heard on one FC boot; `None` for one heard already.
    fn fits(&self, seq: u32, t_us: u64) -> Option<bool> {
        if let Some(&known) = self.heard.get(&seq) {
            return (known != t_us).then_some(false);
        }
        let before = self.heard.range(..seq).next_back();
        let after = self.heard.range(seq.saturating_add(1)..).next();
        Some(before.is_none_or(|(_, &t)| t < t_us) && after.is_none_or(|(_, &t)| t > t_us))
    }
}

/// The request filed for a flight, frozen at capture end.
struct Frozen {
    request: ReshootRequest,
    intake: IntakeState,
    sending: bool,
}

struct Flight {
    id: u64,
    armed_at_ms: i64,
    view: InFlightAnalysis,
    captures: CaptureSet,
    track: Track,
    live: Option<Box<Live>>,
    request: Option<Frozen>,
}

#[derive(Default)]
struct Vehicle {
    armed: Option<bool>,
    telemetry: Telemetry,
    mission: Option<(u16, MissionState)>,
    flight: Option<Flight>,
}

/// A flight that just armed, whose plan and ground are looked up outside the lock.
struct Resolve {
    sysid: Sysid,
    flight: u64,
    armed_at_ms: i64,
}

struct RunInput {
    captures: CaptureSet,
    placed: Vec<Placed>,
    pending: bool,
    track: Vec<TrackPoint>,
    lags: Vec<(u64, u64)>,
    end_us: u64,
    capture: Arc<FlightCapture>,
    ground: Arc<dyn GroundModel + Send + Sync>,
    plane: Plane,
    reaches: Reaches,
    /// Present for the run at capture end.
    plan: Option<(RequestHeader, ReshootBudget)>,
}

struct Job {
    sysid: Sysid,
    flight: u64,
    first: bool,
    upload_id: i64,
    shutters: ShutterCounts,
    lagged: u64,
    input: RunInput,
}

impl Job {
    fn is_final(&self) -> bool {
        self.input.plan.is_some()
    }
}

enum Outcome {
    NotAnalysable(InFlightReason),
    NoReshoot,
    Request(Box<ReshootRequest>),
}

struct Ran {
    sysid: Sysid,
    flight: u64,
    shutters: ShutterCounts,
    lagged: u64,
    skipped: u32,
    cells: CellCounts,
    map: Option<QualityMap>,
    /// Present for the run at capture end.
    outcome: Option<Outcome>,
}

/// Judges the flight so far: Geometry over every record, then the cells that leaves judged, and
/// at capture end the request for the judged ones. CPU only; runs on a pool thread.
fn run(job: &Job) -> Ran {
    let input = &job.input;
    let weights = Weights::v1();
    let plan = &input.capture.plan;
    let map = assess(
        &AssessInput {
            captures: &input.captures,
            site: &plan.site,
            targets: &plan.basis.targets,
            sfm: None,
            predicted: None,
            weights,
        },
        input.ground.as_ref(),
    );
    let skipped: HashSet<&str> = map.skipped.iter().map(|s| s.name.as_str()).collect();
    let mut counted: Vec<Shot> = input
        .captures
        .records
        .iter()
        .zip(&input.placed)
        .filter(|(record, _)| !skipped.contains(record.image.name.as_str()))
        .filter_map(|(record, placed)| {
            let position = record.position?;
            let (x, y) = input.plane.xy(position.lat_deg, position.lon_deg)?;
            Some(Shot {
                fc_seq: placed.fc_seq,
                t_us: placed.t_us,
                x,
                y,
                pitch_deg: placed.pitch_deg,
            })
        })
        .collect();
    counted.sort_by_key(|shot| shot.fc_seq);
    let last = counted.last().map(|shot| shot.fc_seq);
    let after_last = input.pending
        || input
            .placed
            .iter()
            .any(|placed| last.is_some_and(|last| placed.fc_seq > last));
    let at: Vec<Option<(f64, f64)>> = map
        .cells
        .iter()
        .map(|cell| input.plane.xy(cell.at.lat, cell.at.lon))
        .collect();
    let placeable: Vec<(f64, f64)> = at.iter().flatten().copied().collect();
    let coverage = Coverage {
        track: &input.track,
        counted: &counted,
        after_last,
        lags: &input.lags,
        end_us: input.end_us,
        reaches: &input.reaches,
    };
    let mut seen = coverage.seen(&placeable).into_iter();
    let seen: Vec<Seen> = at
        .iter()
        .map(|at| match at {
            Some(_) => seen.next().unwrap_or(Seen::NotFlown),
            None => Seen::NotFlown,
        })
        .collect();
    let mut cells = CellCounts::default();
    let mut judged = Vec::new();
    for (cell, seen) in map.cells.iter().zip(&seen) {
        match seen {
            Seen::Unknown => cells.unknown += 1,
            Seen::NotFlown => cells.not_flown += 1,
            Seen::Judged => {
                if cell.score < weights.plan.target_below {
                    cells.gap += 1;
                } else {
                    cells.covered += 1;
                }
                judged.push(cell.clone());
            }
        }
    }
    let site_empty = map.cells.is_empty();
    let no_ground = map.cells.iter().all(|cell| cell.ground_h_m.is_none());
    let judged_map = QualityMap {
        cells: judged,
        ..map
    };
    let shutters = ShutterCounts {
        counted: u32::try_from(counted.len()).unwrap_or(u32::MAX),
        ..job.shutters
    };
    let outcome = input.plan.as_ref().map(|(header, budget)| {
        if site_empty {
            Outcome::NotAnalysable(InFlightReason::SiteUnknown)
        } else if no_ground {
            Outcome::NotAnalysable(InFlightReason::GroundUnknown)
        } else if counted.is_empty() || judged_map.cells.is_empty() {
            Outcome::NotAnalysable(InFlightReason::NothingJudged)
        } else {
            match plan_reshoot(&judged_map, input.ground.as_ref(), budget, header, weights) {
                Some(request) => Outcome::Request(Box::new(request)),
                None => Outcome::NoReshoot,
            }
        }
    });
    Ran {
        sysid: job.sysid,
        flight: job.flight,
        shutters,
        lagged: job.lagged,
        skipped: u32::try_from(judged_map.skipped.len()).unwrap_or(u32::MAX),
        cells,
        map: Some(judged_map),
        outcome,
    }
}

// ---------------------------------------------------------------------------------------------
// The pool.

#[derive(Default)]
struct Queue {
    /// Vehicles with a job waiting, oldest first.
    order: VecDeque<u8>,
    jobs: HashMap<u8, Job>,
    running: HashSet<u8>,
    closed: bool,
}

type Shared = (Mutex<Queue>, Condvar);

/// `workers` threads at below-normal priority. One job per vehicle runs at a time, and a newer
/// job replaces a vehicle's waiting one unless that one is the run at capture end.
struct Pool {
    shared: Arc<Shared>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    fn start(workers: u32, on_run: Option<&RunHook>, ran: &mpsc::UnboundedSender<Ran>) -> Pool {
        let shared: Arc<Shared> = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        for n in 0..workers {
            let shared = Arc::clone(&shared);
            let on_run = on_run.cloned();
            let ran = ran.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("in-flight-analysis-{n}"))
                .spawn(move || {
                    priority::below_normal();
                    Pool::work(&shared, on_run.as_ref(), &ran);
                });
            if let Err(error) = spawned {
                tracing::error!(%error, "in-flight analysis worker not started");
            }
        }
        Pool { shared }
    }

    fn next(shared: &Shared) -> Option<Job> {
        let (queue, ready) = shared;
        let mut queue = lock(queue);
        loop {
            if queue.closed {
                return None;
            }
            let next = queue
                .order
                .iter()
                .position(|sysid| !queue.running.contains(sysid));
            if let Some(at) = next
                && let Some(sysid) = queue.order.remove(at)
                && let Some(job) = queue.jobs.remove(&sysid)
            {
                queue.running.insert(sysid);
                return Some(job);
            }
            queue = ready.wait(queue).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn work(shared: &Shared, on_run: Option<&RunHook>, ran: &mpsc::UnboundedSender<Ran>) {
        while let Some(job) = Pool::next(shared) {
            if let Some(on_run) = on_run {
                on_run(job.sysid);
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&job)))
                .unwrap_or_else(|_| {
                    tracing::error!(sysid = job.sysid.get(), "in-flight analysis run panicked");
                    Ran {
                        sysid: job.sysid,
                        flight: job.flight,
                        shutters: job.shutters,
                        lagged: job.lagged,
                        skipped: 0,
                        cells: CellCounts::default(),
                        map: None,
                        outcome: job
                            .is_final()
                            .then_some(Outcome::NotAnalysable(InFlightReason::NothingJudged)),
                    }
                });
            let _ = ran.send(result);
            let (queue, ready) = shared;
            lock(queue).running.remove(&job.sysid.get());
            ready.notify_all();
        }
    }

    fn submit(&self, job: Job) {
        let (queue, ready) = &*self.shared;
        let mut queue = lock(queue);
        let sysid = job.sysid.get();
        match queue.jobs.get(&sysid) {
            Some(waiting) if waiting.is_final() && !job.is_final() => return,
            Some(_) => {}
            None => queue.order.push_back(sysid),
        }
        queue.jobs.insert(sysid, job);
        ready.notify_all();
    }

    fn close(&self) {
        let (queue, ready) = &*self.shared;
        lock(queue).closed = true;
        ready.notify_all();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.close();
    }
}

/// The pool threads' priority: below normal, so the real-time core always goes first.
mod priority {
    #[cfg(windows)]
    pub(super) fn below_normal() {
        use thread_priority::{ThreadPriority, WinAPIThreadPriority};
        let below = ThreadPriority::Os(WinAPIThreadPriority::BelowNormal.into());
        if let Err(error) = thread_priority::set_current_thread_priority(below) {
            tracing::warn!(?error, "in-flight analysis thread priority not lowered");
        }
    }

    /// Nice 10, as `cli-sandbox` gives a below-normal child. On Linux a thread id names one
    /// thread, not the process.
    #[cfg(target_os = "linux")]
    pub(super) fn below_normal() {
        let thread = rustix::thread::gettid();
        if let Err(error) = rustix::process::setpriority_process(Some(thread), 10) {
            tracing::warn!(%error, "in-flight analysis thread priority not lowered");
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub(super) fn below_normal() {}
}

// ---------------------------------------------------------------------------------------------
// The analyser.

struct Inner {
    parts: InFlightParts,
    workers: u32,
    vehicles: Mutex<BTreeMap<u8, Vehicle>>,
    flights: AtomicU64,
    book: watch::Sender<InFlightBook>,
    pool: Pool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// What one input left to do outside the lock.
#[derive(Default)]
struct Step {
    jobs: Vec<Job>,
    resolve: Option<Resolve>,
}

/// The analyses and their pool. Cheap to clone.
#[derive(Clone)]
pub struct InFlightAnalyses {
    inner: Arc<Inner>,
}

impl InFlightAnalyses {
    pub fn start(parts: InFlightParts) -> InFlightAnalyses {
        let workers = (parts.cores / 2).clamp(1, 2);
        let (ran, mut results) = mpsc::unbounded_channel();
        let pool = Pool::start(workers, parts.on_run.as_ref(), &ran);
        let (book, _) = watch::channel(InFlightBook::new());
        let inner = Arc::new(Inner {
            parts,
            workers,
            vehicles: Mutex::new(BTreeMap::new()),
            flights: AtomicU64::new(0),
            book,
            pool,
            tasks: Mutex::new(Vec::new()),
        });
        let weak = Arc::downgrade(&inner);
        let merge = tokio::spawn(async move {
            while let Some(ran) = results.recv().await {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.merge(ran).await;
            }
        });
        let weak = Arc::downgrade(&inner);
        let tick = tokio::spawn(async move {
            let mut every = tokio::time::interval(TICK);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            every.tick().await;
            loop {
                every.tick().await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.tick().await;
            }
        });
        lock(&inner.tasks).extend([merge, tick]);
        InFlightAnalyses { inner }
    }

    /// Takes one input in order. It never waits for a run.
    pub async fn feed(&self, input: LiveInput) {
        let inner = &self.inner;
        let mut step = inner.take(input);
        if let Some(resolve) = step.resolve.take() {
            inner.resolve(resolve).await;
        }
        inner.dispatch(step.jobs).await;
    }

    pub fn subscribe(&self) -> watch::Receiver<InFlightBook> {
        self.inner.book.subscribe()
    }

    pub fn newest(&self, sysid: Sysid) -> Option<InFlightAnalysis> {
        self.inner.book.borrow().get(&sysid.get()).cloned()
    }

    /// The live capture records of the vehicle's current or last flight and their calibration.
    pub fn live_captures(&self, sysid: Sysid) -> Option<CaptureSet> {
        let vehicles = lock(&self.inner.vehicles);
        let flight = vehicles.get(&sysid.get())?.flight.as_ref()?;
        Some(flight.captures.clone())
    }

    /// How many points the flight's track holds now.
    pub fn track_points(&self, sysid: Sysid) -> Option<usize> {
        let vehicles = lock(&self.inner.vehicles);
        let flight = vehicles.get(&sysid.get())?.flight.as_ref()?;
        Some(flight.track.len())
    }

    /// Stops the pool and every task of the analyser.
    pub async fn stop(&self) {
        self.inner.pool.close();
        let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut *lock(&self.inner.tasks));
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Inner {
    fn publish(&self, sysid: Sysid, view: &InFlightAnalysis) {
        let view = view.clone();
        self.book.send_if_modified(|book| {
            let changed = book.get(&sysid.get()) != Some(&view);
            book.insert(sysid.get(), view);
            changed
        });
    }

    /// Ends the flight with `state`: it takes no more input.
    fn end(
        &self,
        sysid: Sysid,
        flight: &mut Flight,
        state: InFlightState,
        reason: Option<InFlightReason>,
    ) {
        flight.live = None;
        flight.view.state = state;
        flight.view.reason = reason;
        self.publish(sysid, &flight.view);
    }

    fn not_analysable(&self, sysid: Sysid, flight: &mut Flight, reason: InFlightReason) {
        self.end(sysid, flight, InFlightState::NotAnalysable, Some(reason));
    }

    fn take(&self, input: LiveInput) -> Step {
        let mut step = Step::default();
        let mut vehicles = lock(&self.vehicles);
        match input {
            LiveInput::Frame(frame) => {
                if trusted(&frame) {
                    let vehicle = vehicles.entry(frame.sysid.get()).or_default();
                    self.frame(vehicle, *frame, &mut step);
                }
            }
            LiveInput::Lagged(frames) => {
                for vehicle in vehicles.values_mut() {
                    let feed = vehicle.telemetry.feed_us.unwrap_or(0);
                    if let Some(live) = vehicle.flight.as_mut().and_then(|f| f.live.as_mut()) {
                        live.lagged = live.lagged.saturating_add(frames);
                        live.lag_open.get_or_insert(feed);
                    }
                }
            }
            LiveInput::Anchor(AnchorFeed::Anchor(anchor)) => {
                vehicles
                    .entry(anchor.sysid.get())
                    .or_default()
                    .telemetry
                    .anchor(anchor);
            }
            LiveInput::Anchor(AnchorFeed::Reset(sysid)) => {
                if let Some(vehicle) = vehicles.get_mut(&sysid.get()) {
                    vehicle.telemetry.forget_anchors();
                }
            }
        }
        step
    }

    fn frame(&self, vehicle: &mut Vehicle, frame: LiveFrame, step: &mut Step) {
        let LiveFrame {
            sysid,
            received,
            message,
            ..
        } = frame;
        let timed = match &message {
            LiveMessage::GlobalPosition { time_boot_ms, .. }
            | LiveMessage::Attitude { time_boot_ms, .. }
            | LiveMessage::GimbalAttitude { time_boot_ms, .. } => {
                Some(u64::from(*time_boot_ms) * 1000)
            }
            LiveMessage::CameraTrigger { time_usec, .. } => Some(*time_usec),
            _ => None,
        };
        if let Some(t_us) = timed
            && let Some(live) = vehicle.flight.as_mut().and_then(|f| f.live.as_mut())
            && let Some(open) = live.lag_open.take()
        {
            live.lags.push((open, t_us.max(open)));
        }
        match message {
            LiveMessage::Heartbeat { armed } => {
                let was = vehicle.armed.replace(armed);
                if armed && was != Some(true) {
                    self.arm(vehicle, sysid, &received, was == Some(false), step);
                } else if !armed && was == Some(true) {
                    self.disarm(vehicle, sysid, step);
                }
            }
            LiveMessage::GlobalPosition {
                time_boot_ms,
                lat_e7,
                lon_e7,
                alt_mm,
                relative_alt_mm,
                vx,
                vy,
                vz,
            } => {
                vehicle.telemetry.position(
                    time_boot_ms,
                    lat_e7,
                    lon_e7,
                    alt_mm,
                    relative_alt_mm,
                    [vx, vy, vz],
                );
                self.track(vehicle, u64::from(time_boot_ms) * 1000, lat_e7, lon_e7);
                self.place(vehicle, sysid, false, step);
            }
            LiveMessage::Attitude {
                time_boot_ms,
                roll,
                pitch,
                yaw,
            } => {
                vehicle.telemetry.attitude(time_boot_ms, roll, pitch, yaw);
                self.place(vehicle, sysid, false, step);
            }
            LiveMessage::GimbalAttitude {
                time_boot_ms,
                q,
                flags,
            } => {
                vehicle.telemetry.gimbal(time_boot_ms, q, flags);
                self.place(vehicle, sysid, false, step);
            }
            LiveMessage::GpsRaw {
                fix,
                alt_ellipsoid_mm,
                h_acc_mm,
                v_acc_mm,
                ..
            } => vehicle
                .telemetry
                .gnss(fix, alt_ellipsoid_mm, h_acc_mm, v_acc_mm),
            LiveMessage::MissionCurrent { seq, state } => {
                vehicle.mission = Some((seq, state));
                self.mission(vehicle, sysid, seq, state, &received, step);
            }
            LiveMessage::CameraTrigger { time_usec, seq } => {
                self.shutter(vehicle, sysid, seq, time_usec);
            }
        }
    }

    fn arm(&self, vehicle: &mut Vehicle, sysid: Sysid, at: &Stamp, seen: bool, step: &mut Step) {
        let id = self.flights.fetch_add(1, Ordering::Relaxed);
        let armed_at_ms = wall_ms(at);
        let mut flight = Flight {
            id,
            armed_at_ms,
            view: InFlightAnalysis {
                sysid: sysid.get(),
                upload_id: None,
                armed_at_ms,
                state: InFlightState::WaitingCapture,
                reason: None,
                shutters: ShutterCounts::default(),
                cells: CellCounts::default(),
                quality_map: None,
                request: None,
                notes: Vec::new(),
            },
            captures: CaptureSet {
                records: Vec::new(),
                calibrations: Vec::new(),
            },
            track: Track::default(),
            live: None,
            request: None,
        };
        if !seen {
            self.not_analysable(sysid, &mut flight, InFlightReason::ArmNotSeen);
        } else if !(self.parts.settings)().auto {
            self.not_analysable(sysid, &mut flight, InFlightReason::AutoOff);
        } else {
            self.publish(sysid, &flight.view);
            step.resolve = Some(Resolve {
                sysid,
                flight: id,
                armed_at_ms,
            });
        }
        vehicle.flight = Some(flight);
    }

    /// What the vehicle flies and the ground under its site, or why it is not analysed.
    async fn capture_of(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
    ) -> Result<
        (
            Box<FlightCapture>,
            u32,
            Reaches,
            Arc<dyn GroundModel + Send + Sync>,
        ),
        InFlightReason,
    > {
        let capture = match self.parts.plans.of_flight(sysid, armed_at_ms).await {
            InFlightPlan::Unknown => return Err(InFlightReason::MissionUnknown),
            InFlightPlan::NoCapture => return Err(InFlightReason::NoCapture),
            InFlightPlan::Capture(capture) => capture,
        };
        if capture.plan.reshoot {
            return Err(InFlightReason::ReshootMission);
        }
        let LiveTrigger::Distance { m } = capture.trigger else {
            return Err(InFlightReason::TriggerNotDistance);
        };
        let off_seq = capture
            .wire
            .iter()
            .filter(|item| capture.span.contains(&item.seq))
            .filter(|item| item.command == DO_SET_CAM_TRIGG_DIST && item.param1 == Some(0.0))
            .map(|item| item.seq)
            .max()
            .ok_or(InFlightReason::TriggerNotDistance)?;
        let reaches = Reaches::of(&capture.plan.basis.camera, capture.agl_m, m)
            .ok_or(InFlightReason::SiteUnknown)?;
        let budget = (self.parts.settings)().reshoot;
        let (south_west, north_east) = ground_bounds(
            &capture.plan.site,
            &capture.plan.basis,
            &budget,
            Weights::v1(),
        )
        .ok_or(InFlightReason::SiteUnknown)?;
        let answer = self
            .parts
            .ground
            .over(LonLatBounds {
                south_west,
                north_east,
            })
            .await;
        Ok((capture, off_seq, reaches, answer.ground))
    }

    async fn resolve(&self, resolve: Resolve) {
        let Resolve {
            sysid,
            flight: id,
            armed_at_ms,
        } = resolve;
        let ready = self.capture_of(sysid, armed_at_ms).await;
        let mut vehicles = lock(&self.vehicles);
        let Some(flight) = vehicles
            .get_mut(&sysid.get())
            .and_then(|vehicle| vehicle.flight.as_mut())
            .filter(|flight| flight.id == id)
        else {
            return;
        };
        let (capture, off_seq, reaches, ground) = match ready {
            Ok(ready) => ready,
            Err(reason) => {
                self.not_analysable(sysid, flight, reason);
                return;
            }
        };
        let camera = live::camera_ref(&capture.plan.basis.camera);
        flight.captures.calibrations = vec![live::calibration(&capture.plan.basis.camera, &camera)];
        flight.view.upload_id = Some(capture.plan.upload_id);
        let capture: Arc<FlightCapture> = Arc::from(capture);
        flight.live = Some(Box::new(Live {
            plane: Plane::of(&capture.plan.site),
            labels: Labels::of(&capture.wire),
            reaches,
            off_seq,
            camera,
            sortie: ManifestSortie {
                device_id: format!("sysid-{}", sysid.get()),
                sortie_id: format!("live-{}-{}", sysid.get(), flight.armed_at_ms),
                generation: 1,
            },
            capture,
            ground,
            heard: BTreeMap::new(),
            pending: Vec::new(),
            placed: Vec::new(),
            new_records: 0,
            runs: 0,
            started: false,
            capture_end: None,
            final_sent: false,
            lags: Vec::new(),
            lag_open: None,
            lagged: 0,
        }));
        self.publish(sysid, &flight.view);
    }

    fn disarm(&self, vehicle: &mut Vehicle, sysid: Sysid, step: &mut Step) {
        let Some(flight) = vehicle.flight.as_mut() else {
            return;
        };
        let Some(live) = flight.live.as_ref() else {
            return;
        };
        if live.capture_end.is_some() {
            self.place(vehicle, sysid, true, step);
        } else {
            self.not_analysable(sysid, flight, InFlightReason::CaptureEndNotSeen);
        }
    }

    fn track(&self, vehicle: &mut Vehicle, t_us: u64, lat_e7: i32, lon_e7: i32) {
        let current = vehicle.mission.map(|(seq, _)| seq);
        let measured = vehicle.telemetry.measured_pitch_deg();
        let Some(flight) = vehicle.flight.as_mut() else {
            return;
        };
        let Some(live) = flight.live.as_ref() else {
            return;
        };
        let Some((x, y)) = live
            .plane
            .xy(f64::from(lat_e7) / 1e7, f64::from(lon_e7) / 1e7)
        else {
            return;
        };
        let (trigger, camera) = live.labels.at(current);
        flight.track.push(TrackPoint {
            t_us,
            x,
            y,
            trigger,
            pitch_deg: camera.map(|(pitch, _)| pitch).or(measured),
        });
    }

    fn mission(
        &self,
        vehicle: &mut Vehicle,
        sysid: Sysid,
        seq: u16,
        state: MissionState,
        at: &Stamp,
        step: &mut Step,
    ) {
        let feed = vehicle.telemetry.feed_us.unwrap_or(0);
        let Some(flight) = vehicle.flight.as_mut() else {
            return;
        };
        let Some(live) = flight.live.as_mut() else {
            return;
        };
        let seq = u32::from(seq);
        if !live.started && seq >= *live.capture.span.start() {
            live.started = true;
            flight.view.state = InFlightState::Capturing;
            self.publish(sysid, &flight.view);
        }
        let past = seq > live.off_seq || (state == MissionState::Complete && seq >= live.off_seq);
        if !live.started || live.capture_end.is_some() || !past {
            return;
        }
        live.capture_end = Some((*at, feed));
        if !(self.parts.settings)().auto {
            self.not_analysable(sysid, flight, InFlightReason::AutoOff);
        } else if live.heard.is_empty() {
            self.not_analysable(sysid, flight, InFlightReason::NoShutterFeed);
        } else {
            self.place(vehicle, sysid, false, step);
        }
    }

    fn shutter(&self, vehicle: &mut Vehicle, sysid: Sysid, seq: u32, t_us: u64) {
        let current = vehicle.mission.map(|(seq, _)| seq);
        let Some(flight) = vehicle.flight.as_mut() else {
            return;
        };
        let Some(live) = flight.live.as_mut() else {
            return;
        };
        if !live.started || live.capture_end.is_some() {
            return;
        }
        match live.fits(seq, t_us) {
            None => {}
            Some(false) => self.not_analysable(sysid, flight, InFlightReason::FcRebooted),
            Some(true) => {
                live.heard.insert(seq, t_us);
                if live.heard.len() > MAX_SHUTTERS {
                    self.not_analysable(sysid, flight, InFlightReason::TooManyShutters);
                    return;
                }
                live.pending.push(Shutter {
                    fc_seq: seq,
                    t_us,
                    mission_seq: current,
                    commanded: live.labels.at(current).1,
                });
            }
        }
    }

    /// Places the shutters the feed has moved past (every one when `all`), then starts a run when
    /// one is due.
    fn place(&self, vehicle: &mut Vehicle, sysid: Sysid, all: bool, step: &mut Step) {
        let measured = vehicle.telemetry.measured_pitch_deg();
        let Vehicle {
            telemetry, flight, ..
        } = vehicle;
        let Some(flight) = flight.as_mut() else {
            return;
        };
        let Some(live) = flight.live.as_mut() else {
            return;
        };
        let feed = telemetry.feed_us.unwrap_or(0);
        let due = |shutter: &Shutter| all || shutter.t_us.saturating_add(SETTLE_US) <= feed;
        if live.pending.iter().any(due) {
            let mut pending = std::mem::take(&mut live.pending);
            pending.sort_by_key(|shutter| shutter.fc_seq);
            let (now, later): (Vec<Shutter>, Vec<Shutter>) = pending.into_iter().partition(due);
            live.pending = later;
            for shutter in now {
                let context = RecordContext {
                    sortie: &live.sortie,
                    camera: &live.camera,
                    upload_id: Some(live.capture.plan.upload_id),
                    lags: &live.lags,
                };
                let seq = u32::try_from(flight.captures.records.len()).unwrap_or(u32::MAX);
                flight
                    .captures
                    .records
                    .push(telemetry.record(seq, &shutter, &context));
                live.placed.push(Placed {
                    fc_seq: shutter.fc_seq,
                    t_us: shutter.t_us,
                    pitch_deg: shutter.commanded.map(|(pitch, _)| pitch).or(measured),
                });
                live.new_records += 1;
            }
        }
        let job = match live.capture_end {
            Some(_) if live.pending.is_empty() && !live.final_sent => {
                Some(self.job(sysid, flight, true))
            }
            None if live.new_records >= RUN_AFTER_RECORDS => Some(self.job(sysid, flight, false)),
            _ => None,
        };
        step.jobs.extend(job);
    }

    /// A run of the flight as it stands: the one at capture end when `last`.
    fn job(&self, sysid: Sysid, flight: &mut Flight, last: bool) -> Job {
        let Flight {
            id,
            armed_at_ms,
            view,
            captures,
            track,
            live,
            ..
        } = flight;
        let live = live.as_mut().expect("only a live flight runs");
        live.new_records = 0;
        live.runs += 1;
        live.final_sent |= last;
        let upload_id = live.capture.plan.upload_id;
        let end_us = match live.capture_end {
            Some((_, end_us)) if last => end_us,
            _ => track.points().last().map_or(0, |point| point.t_us),
        };
        let plan = live.capture_end.filter(|_| last).map(|(at, _)| {
            let header = RequestHeader {
                id: request_id(&self.parts.gcs_id, sysid, upload_id, *armed_at_ms),
                world: None,
                capture: capture_id(sysid, *armed_at_ms),
                round: 1,
                created_at: wall_ms(&at),
                source: RequestSource::InFlight { sysid: sysid.get() },
                basis: live.capture.plan.basis.clone(),
            };
            (header, (self.parts.settings)().reshoot)
        });
        let mut lags = live.lags.clone();
        lags.extend(live.lag_open.map(|open| (open, u64::MAX)));
        Job {
            sysid,
            flight: *id,
            first: live.runs == 1,
            upload_id,
            shutters: ShutterCounts {
                received: u32::try_from(live.heard.len()).unwrap_or(u32::MAX),
                counted: view.shutters.counted,
                lost: live.lost(),
            },
            lagged: live.lagged,
            input: RunInput {
                captures: captures.clone(),
                placed: live.placed.clone(),
                pending: !live.pending.is_empty(),
                track: track.points().to_vec(),
                lags,
                end_us,
                capture: Arc::clone(&live.capture),
                ground: Arc::clone(&live.ground),
                plane: live.plane.clone(),
                reaches: live.reaches,
                plan,
            },
        }
    }

    /// Hands the jobs to the pool, the throttle audit row first for a flight's first run.
    async fn dispatch(&self, jobs: Vec<Job>) {
        for job in jobs {
            if job.first {
                let target = format!("vehicle:{}", job.sysid.get());
                let params = serde_json::json!({
                    "sysid": job.sysid.get(),
                    "upload_id": job.upload_id,
                    "workers": self.workers,
                });
                let written = self
                    .parts
                    .store
                    .write(Durability::Normal, move |tx| {
                        record_system_audit(tx, AUDIT_ACTOR, THROTTLE, &target, &params)?;
                        Ok::<_, StoreError>(())
                    })
                    .await;
                if let Err(error) = written {
                    tracing::error!(%error, "in-flight analysis throttle not audited");
                }
            }
            self.pool.submit(job);
        }
    }

    /// Takes a run's result into its flight, and files the request a run at capture end made.
    async fn merge(&self, ran: Ran) {
        let filed = {
            let mut vehicles = lock(&self.vehicles);
            let flight = vehicles
                .get_mut(&ran.sysid.get())
                .and_then(|vehicle| vehicle.flight.as_mut())
                .filter(|flight| flight.id == ran.flight && flight.live.is_some());
            match flight {
                None => match ran.outcome {
                    Some(Outcome::Request(request)) => Some((None, *request)),
                    _ => None,
                },
                Some(flight) => {
                    let view = &mut flight.view;
                    view.shutters = ran.shutters;
                    view.cells = ran.cells;
                    view.quality_map = ran.map;
                    view.notes = [
                        (ran.shutters.lost > 0).then_some(InFlightNote::ShuttersLost {
                            count: ran.shutters.lost,
                        }),
                        (ran.skipped > 0).then_some(InFlightNote::PoseConfidenceLow {
                            skipped: ran.skipped,
                        }),
                        (ran.lagged > 0).then_some(InFlightNote::FeedLagged { frames: ran.lagged }),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    match ran.outcome {
                        None => {
                            self.publish(ran.sysid, &flight.view);
                            None
                        }
                        Some(Outcome::NotAnalysable(reason)) => {
                            self.not_analysable(ran.sysid, flight, reason);
                            None
                        }
                        Some(Outcome::NoReshoot) => {
                            self.end(ran.sysid, flight, InFlightState::NoReshootNeeded, None);
                            None
                        }
                        Some(Outcome::Request(request)) => {
                            flight.live = None;
                            flight.request = Some(Frozen {
                                request: (*request).clone(),
                                intake: IntakeState::Pending,
                                sending: true,
                            });
                            Some((Some(flight.id), *request))
                        }
                    }
                }
            }
        };
        if let Some((flight, request)) = filed {
            let answer = self.parts.sink.submit(request.clone()).await;
            if let Some(flight) = flight {
                self.answered(ran.sysid, flight, &request, answer);
            }
        }
    }

    /// Intake's answer to the flight's request.
    fn answered(&self, sysid: Sysid, id: u64, request: &ReshootRequest, answer: SinkAnswer) {
        let intake = match answer {
            SinkAnswer::Received => IntakeState::Received,
            SinkAnswer::Planned => IntakeState::Planned,
            SinkAnswer::Approved => IntakeState::Approved,
            SinkAnswer::Rejected => IntakeState::Rejected,
            SinkAnswer::Refused(reason) => {
                tracing::warn!(sysid = sysid.get(), %reason, "in-flight request refused");
                IntakeState::Refused
            }
            SinkAnswer::Unavailable => IntakeState::Pending,
        };
        let mut vehicles = lock(&self.vehicles);
        let Some(flight) = vehicles
            .get_mut(&sysid.get())
            .and_then(|vehicle| vehicle.flight.as_mut())
            .filter(|flight| flight.id == id)
        else {
            return;
        };
        if let Some(frozen) = flight.request.as_mut() {
            frozen.intake = intake;
            frozen.sending = false;
        }
        flight.view.state = InFlightState::Proposed;
        flight.view.request = Some(InFlightRequest {
            id: request.id,
            targets: u32::try_from(request.targets.len()).unwrap_or(u32::MAX),
            intake,
        });
        self.publish(sysid, &flight.view);
    }

    /// The reassessment tick: a run for each capture with a new record since its last, the run at capture end
    /// for one whose feed went quiet, and the frozen request again where intake could not store
    /// it.
    async fn tick(&self) {
        let mut jobs = Vec::new();
        let mut resend = Vec::new();
        {
            let now = self.parts.clock.now();
            let mut vehicles = lock(&self.vehicles);
            for (&sysid, vehicle) in vehicles.iter_mut() {
                let Some(sysid) = Sysid::new(sysid) else {
                    continue;
                };
                let quiet = vehicle
                    .flight
                    .as_ref()
                    .and_then(|flight| flight.live.as_ref())
                    .and_then(|live| live.capture_end)
                    .is_some_and(|(at, _)| now.mono.saturating_duration_since(at.mono) >= TICK);
                if quiet {
                    let mut step = Step::default();
                    self.place(vehicle, sysid, true, &mut step);
                    jobs.extend(step.jobs);
                }
                let Some(flight) = vehicle.flight.as_mut() else {
                    continue;
                };
                if flight.live.as_ref().is_some_and(|live| {
                    live.runs > 0 && live.capture_end.is_none() && live.new_records > 0
                }) {
                    jobs.push(self.job(sysid, flight, false));
                }
                if let Some(frozen) = flight.request.as_mut()
                    && frozen.intake == IntakeState::Pending
                    && !frozen.sending
                {
                    frozen.sending = true;
                    resend.push((sysid, flight.id, frozen.request.clone()));
                }
            }
        }
        self.dispatch(jobs).await;
        for (sysid, flight, request) in resend {
            let answer = self.parts.sink.submit(request.clone()).await;
            self.answered(sysid, flight, &request, answer);
        }
    }
}

/// The vehicle's newest in-flight analysis in this process.
#[utoipa::path(get, path = "/vehicles/{sysid}/in-flight-analysis",
    params(("sysid" = String, Path)),
    responses(
        (status = 200, body = InFlightAnalysis),
        (status = 400, description = "invalid_sysid"),
        (status = 404, description = "in_flight_analysis_not_found"),
    ))]
pub(crate) async fn in_flight_analysis(
    State(analyses): State<InFlightAnalyses>,
    Path(sysid): Path<String>,
) -> Result<Json<InFlightAnalysis>, RecordsError> {
    let sysid = sysid
        .parse::<u8>()
        .ok()
        .and_then(Sysid::new)
        .ok_or(RecordsError::InvalidSysid)?;
    analyses
        .newest(sysid)
        .map(Json)
        .ok_or(RecordsError::InFlightAnalysisNotFound)
}
