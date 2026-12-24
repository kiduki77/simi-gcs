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

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use capture_quality::QualityMap;
use ops_api::{AnchorFeed, Clock, FixType, IdentityState, LinkId, MissionState, Stamp, Sysid};
use record_api::capture::CaptureSet;
use serde::Serialize;
use simi_http::BoxFuture;
use simi_store::Store;
use tokio::sync::watch;
use utoipa::ToSchema;
use world_api::ReshootRequestId;

use crate::RecordsError;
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

/// The analyses and their pool. Cheap to clone.
#[derive(Clone)]
pub struct InFlightAnalyses {
    _parts: Arc<InFlightParts>,
}

impl InFlightAnalyses {
    pub fn start(parts: InFlightParts) -> InFlightAnalyses {
        let _parts = Arc::new(parts);
        todo!("G4-35: start the analyser and its pool")
    }

    /// Takes one input in order. It never waits for a run.
    pub async fn feed(&self, input: LiveInput) {
        let _ = input;
        todo!("G4-35: feed the analyser")
    }

    pub fn subscribe(&self) -> watch::Receiver<InFlightBook> {
        todo!("G4-35: the analyses book")
    }

    pub fn newest(&self, sysid: Sysid) -> Option<InFlightAnalysis> {
        let _ = sysid;
        todo!("G4-35: a vehicle's newest analysis")
    }

    /// The live capture records of the vehicle's current or last flight and their calibration.
    pub fn live_captures(&self, sysid: Sysid) -> Option<CaptureSet> {
        let _ = sysid;
        todo!("G4-35: the live capture set")
    }

    /// How many points the flight's track holds now.
    pub fn track_points(&self, sysid: Sysid) -> Option<usize> {
        let _ = sysid;
        todo!("G4-35: the track size")
    }

    /// Stops the pool and every task of the analyser.
    pub async fn stop(&self) {
        todo!("G4-35: stop the analyser")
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
    let _ = (analyses, sysid);
    todo!("G4-35: GET in-flight-analysis")
}
