//! Post-landing field analysis (G6-20, spec REC-29), at the appendix B site `FieldAnalysis`.
//!
//! When a vehicle that flew a world capture lands, the analyser fetches the sortie's `capture`
//! files under its own retrieval trigger, joins them into capture records, judges coverage from
//! the recorded poses (`Geometry`), refines it with a pinned COLMAP Preview registration when the
//! budget allows (`PreviewSfm`), blends a predictor when one runs (`Predictor`), and files a
//! `GcsField` reshoot request that waits for an operator in G4-34. A stage that did not run is not
//! in `stages`, every shortcut is an [`AnalysisNote`], and every wait has an end.
//!
//! Auto runs wait while `ArmedGuard(BackgroundDefer)` blocks. An operator's run while blocked
//! uses the CPU build on half the cores at below-normal priority, with an audit row
//! (`records.field_analysis_throttle`) naming the analysed and blocking sysids.
//!
//! Every time the analysis measures, its budget and its waits included, comes from
//! [`FieldAnalysisParts::clock`]. Tokio timers only pace its guard polls and rechecks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
/// What [`FieldGround`] answers with, for the assembly.
pub use capture_quality::GroundModel;
use capture_quality::{PredictorLevel, QualityMap, SparseModel};
/// What [`PredictorRunner`] is given and reads back, for the assembly.
pub use capture_quality::{PredictorOutcome, PredictorRequest};
pub use cli_sandbox::{Limits, Priority};
use ops_api::{
    ArmedGuard, BlockReason, Blocker, Clock, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet,
};
use serde::{Deserialize, Serialize};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use utoipa::ToSchema;
use world_api::ReshootRequestId;
use world_api::reshoot::{AnalysisStage, ReshootBudget};
/// What [`ReshootSink`] takes and [`FieldPlans`] answers, for the assembly that has no
/// `world-api` of its own.
pub use world_api::reshoot::{ReshootBasis, ReshootCamera, ReshootExposure, ReshootRequest};

use crate::RecordsError;
use crate::archive_io::ContextPort;
use crate::cache::{DEFER_RECHECK, Registered, background_blockers};
use crate::index::{DeviceId, SortieId, SortieKey};
use crate::listing::CompanionListing;
use crate::retrieval::{
    RetrievalJob, RetrievalReason, RetrievalState, RetrievalTrigger, Retrievals,
};
use runner::{Progress, RunPlan, Stop};

/// The COLMAP release whose pose-prior schema this build writes. A pin naming another version
/// gives `colmap_schema_unknown`.
pub const COLMAP_VERSION: &str = "4.0.4";
/// At most this many sorties in one analysis.
pub const MAX_SORTIES: usize = 20;

// ---------------------------------------------------------------------------------------------
// What the routes and the stream show.

/// One analysed sortie, at the generation its capture records came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AnalysedSortie {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldTrigger {
    /// After a landing.
    Auto,
    /// `POST .../field-analysis`.
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldMode {
    Full,
    /// Low priority, half the cores, the CPU build, no predictor (appendix B `FieldAnalysis`).
    Throttled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MachineKind {
    Gpu,
    Cpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldState {
    RetrievingPhotos,
    Queued,
    Deferred,
    Geometry,
    PreviewSfm,
    Predictor,
    Planned,
    NotAnalysable,
    /// A manual run a restart stopped. Terminal.
    Interrupted,
    Abandoned,
}

/// Why the photos of one sortie of the run are not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PhotoLoss {
    NotChosen,
    StorageInsufficient,
    Cancelled,
    NotOnVehicle,
    WaitExpired,
    #[serde(untagged)]
    Retrieval(RetrievalReason),
}

/// Why an analysis is `not_analysable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldReason {
    NoPhotos,
    CaptureRecordsUnavailable,
    SiteUnknown,
    DeferredExpired,
    PhotosUnavailable {
        device_id: String,
        sortie_id: String,
        job_id: Option<i64>,
        reason: PhotoLoss,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ColmapBuild {
    Cuda,
    Cpu,
}

/// A stage that produced evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StageRecord {
    pub stage: AnalysisStage,
    pub build: Option<ColmapBuild>,
    pub elapsed_ms: u64,
    pub peak_ram_bytes: Option<u64>,
    /// `null` where the driver reports no per-process use (WDDM), never 0 for unknown.
    pub peak_vram_bytes: Option<u64>,
    pub long_edge_px: Option<u32>,
    pub photos: u32,
}

/// Every shortcut an analysis took. Closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisNote {
    OverBudgetGeometryOnly,
    OverBudgetNarrowed,
    SfmTimedOut,
    SfmOverMemory,
    SfmFailed,
    SfmNoModel,
    ColmapMissing,
    ColmapMismatch,
    ColmapSchemaUnknown,
    PredictorUnavailable,
    CudaUnavailable,
    PredictorSkippedThrottled,
    PredictorDisabled,
    PredictorLowVram,
    PredictorReducedResolution,
    PredictorOverMemory,
    PredictorTimedOut,
    PredictorOverBudget,
    PredictorModelMismatch,
    PredictorFailed,
    PredictorNoScores,
    TooManyPhotosForPreview,
    TerrainPartial,
    NoReshootNeeded,
    NothingFitsBudget,
}

/// What reshoot intake answered for the analysis's request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IntakeState {
    /// Not answered yet, or intake's store failed: submitted again at the next POST or restart.
    Pending,
    Received,
    Planned,
    Approved,
    Rejected,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FieldRequest {
    pub id: ReshootRequestId,
    pub round: u16,
    pub targets: u32,
    pub intake: IntakeState,
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FieldAnalysis {
    pub id: i64,
    pub sorties: Vec<AnalysedSortie>,
    pub trigger: FieldTrigger,
    pub mode: FieldMode,
    pub machine: MachineKind,
    pub state: FieldState,
    pub reason: Option<FieldReason>,
    pub stages: Vec<StageRecord>,
    pub quality_map: Option<QualityMap>,
    pub budget_s: u32,
    pub notes: Vec<AnalysisNote>,
    /// The sysids that deferred or throttled it last.
    pub blockers: Vec<u8>,
    pub request: Option<FieldRequest>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Every analysis this process moved, by id, for the app stream.
pub type FieldAnalysisBook = BTreeMap<i64, FieldAnalysis>;

/// The `records` `field_analysis_progress` frame: one per state change of an analysis.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FieldAnalysisProgress {
    pub id: i64,
    pub sorties: Vec<AnalysedSortie>,
    pub state: FieldState,
    /// The stage running, `null` outside `geometry`, `preview_sfm` and `predictor`.
    pub stage: Option<AnalysisStage>,
    pub notes: Vec<AnalysisNote>,
}

impl FieldAnalysisProgress {
    pub fn of(analysis: &FieldAnalysis) -> FieldAnalysisProgress {
        FieldAnalysisProgress {
            id: analysis.id,
            sorties: analysis.sorties.clone(),
            state: analysis.state,
            stage: match analysis.state {
                FieldState::Geometry => Some(AnalysisStage::Geometry),
                FieldState::PreviewSfm => Some(AnalysisStage::PreviewSfm),
                FieldState::Predictor => Some(AnalysisStage::Predictor),
                _ => None,
            },
            notes: analysis.notes.clone(),
        }
    }
}

/// A sortie a `POST` names besides the one in its path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SortieRef {
    pub device_id: String,
    pub sortie_id: String,
}

/// `POST /sorties/{device_id}/{sortie_id}/field-analysis`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartFieldAnalysis {
    #[serde(default)]
    pub also: Vec<SortieRef>,
}

// ---------------------------------------------------------------------------------------------
// Ports.

/// What the mission side knows of the flight a sortie is.
pub trait FieldPlans: Send + Sync + 'static {
    /// The upload record flown between the times, and its capture manifest.
    fn of_sortie(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
        disarmed_at_ms: i64,
    ) -> BoxFuture<'_, FieldPlan>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldPlan {
    /// No upload record can be read for the window.
    Unknown,
    /// The flown upload carries no capture manifest.
    NoCapture,
    Capture(Box<CapturePlan>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapturePlan {
    pub upload_id: i64,
    /// Names the capture: every sortie of one split capture shares it.
    pub intent_digest: String,
    pub site: ValidPolygon,
    pub basis: ReshootBasis,
    /// `None` for a capture flown in one sortie.
    pub sortie_of: Option<SortiePart>,
    /// The manifest profiles hold `QualityGuidedRevisit`.
    pub reshoot: bool,
    /// The round of the request a reshoot sortie flew.
    pub reshoot_round: Option<u16>,
}

/// One sortie of a capture split for the battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortiePart {
    /// From 0.
    pub index: u32,
    pub count: u32,
}

/// The ground under a site, G4-05 terrain on the GCS.
pub trait FieldGround: Send + Sync + 'static {
    fn over(&self, bounds: LonLatBounds) -> BoxFuture<'_, FieldGroundAnswer>;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LonLatBounds {
    pub south_west: LonLat,
    pub north_east: LonLat,
}

pub struct FieldGroundAnswer {
    pub ground: Arc<dyn GroundModel + Send + Sync>,
    /// Some posts had no data.
    pub partial: bool,
}

/// The machine the GCS runs on.
pub trait Machine: Send + Sync + 'static {
    fn resources(&self) -> MachineResources;
    /// A running child's memory now.
    fn sample(&self, pid: u32) -> ChildSample;
    /// The usable GPU's free memory now, or `None` when it cannot be read.
    fn free_vram(&self) -> Option<u64>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineResources {
    pub cores: u32,
    pub ram_bytes: u64,
    pub gpu: Option<GpuInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: GpuVendor,
    pub vram_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildSample {
    pub rss_bytes: u64,
    /// `None` where the driver reports no per-process use (WDDM).
    pub vram_used_bytes: Option<u64>,
}

/// Reshoot intake (G4-34), as the assembly wires it. It only takes requests in.
pub trait ReshootSink: Send + Sync + 'static {
    fn submit(&self, request: ReshootRequest) -> BoxFuture<'_, SinkAnswer>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkAnswer {
    Received,
    Planned,
    Approved,
    Rejected,
    /// `IntakeError::Invalid` as `<field>: <reason>`, or `conflict`.
    Refused(String),
    /// `IntakeError::Storage`.
    Unavailable,
}

/// The OpenFlyScan predictor run in a helper process (G6-21), one start per attempt, through the
/// same guarded child loop as COLMAP.
pub type FieldPredictor = Arc<dyn PredictorRunner>;

/// Starts the predictor helper and reads what it left in its directory. The product's runner is
/// [`HelperPredictorRunner`].
pub trait PredictorRunner: Send + Sync + 'static {
    /// The resolution ladder, largest first.
    fn levels(&self) -> &[PredictorLevel];
    /// The helper the steps name. The default is a bare name, which no product runner starts.
    fn executable(&self) -> PathBuf {
        PathBuf::from("simi-predictor")
    }
    fn start(&self, step: PredictorStep) -> Result<Box<dyn SfmChild>, SfmStartError>;
    /// `<dir>/outcome.json`, read up to its byte cap and parsed.
    fn outcome(&self, dir: &Path) -> Result<PredictorOutcome, SfmReadError>;
}

/// One helper run: `<executable>` over `<dir>/request.json`, writing `<dir>/outcome.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct PredictorStep {
    pub executable: PathBuf,
    /// `<work_dir>/predictor`.
    pub dir: PathBuf,
    /// The archive root the request's image paths are relative to.
    pub archive_root: PathBuf,
    pub request: PredictorRequest,
    pub limits: Limits,
}

/// Runs one COLMAP subcommand of a build, and reads what the steps left in a work directory. The
/// product's runner goes through `cli-sandbox`.
pub trait SfmRunner: Send + Sync + 'static {
    fn start(&self, step: SfmStep) -> Result<Box<dyn SfmChild>, SfmStartError>;
    /// The photos the extraction stored in the work directory's database.
    fn extracted(&self, work_dir: &Path) -> Result<u32, SfmReadError>;
    /// The sparse model the mapper wrote in the work directory.
    fn model(&self, work_dir: &Path) -> Result<SparseModel, SfmReadError>;
    /// Writes where each extracted photo was taken into the work directory's database, for the
    /// spatial matcher. A runner that keeps no database ignores it.
    fn write_priors(&self, work_dir: &Path, priors: &[PosePrior]) -> Result<(), SfmReadError> {
        let _ = (work_dir, priors);
        Ok(())
    }
}

/// A running step. Dropping it kills the child.
pub trait SfmChild: Send {
    fn id(&self) -> Option<u32>;
    /// Waits for the child to end, killing it at its limits.
    fn wait(&mut self) -> BoxFuture<'_, StepExit>;
    /// Kills the child and waits until it is gone.
    fn kill(&mut self) -> BoxFuture<'_, ()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfmSubcommand {
    FeatureExtractor,
    SpatialMatcher,
    GlobalMapper,
}

/// One child: `<executable> <subcommand> --project_path <project_ini>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SfmStep {
    pub subcommand: SfmSubcommand,
    pub build: ColmapBuild,
    /// The build's pinned `colmap.exe`.
    pub executable: PathBuf,
    pub project_ini: PathBuf,
    pub work_dir: PathBuf,
    /// What `image_list.txt` lists: `<device>/<sortie>/<generation>/<path>`.
    pub images: Vec<String>,
    pub threads: u32,
    pub use_gpu: bool,
    pub priority: Priority,
    pub limits: Limits,
    /// The extraction's longest image edge.
    pub long_edge_px: u32,
    /// The spatial matcher's neighbours per image.
    pub match_neighbors: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepExit {
    Success,
    Failed { code: Option<i32> },
    TimedOut,
    OverMemory,
}

#[derive(Debug)]
pub enum SfmStartError {
    Start(std::io::Error),
    NotAllowed,
}

#[derive(Debug)]
pub enum SfmReadError {
    Missing,
    Corrupt(String),
}

/// Where the two COLMAP builds are installed (`<install>/tools/colmap/{cuda,cpu}/`) and the pin
/// `deploy/windows/colmap.version` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColmapInstall {
    pub cuda_executable: PathBuf,
    pub cpu_executable: PathBuf,
    pub pin: ColmapPin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColmapPin {
    pub version: String,
    pub cuda_sha256: String,
    pub cpu_sha256: String,
}

/// What the install check reads of COLMAP, for the system check codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColmapCheck {
    /// Both builds match the pin. `gpu` is the GPU the CUDA build would use.
    Ready {
        gpu: Option<GpuInfo>,
    },
    Missing,
    Mismatch,
    SchemaUnknown,
}

/// `field_analysis` in the GCS settings.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldAnalysisSettings {
    pub auto: bool,
    /// 60..=3600.
    pub time_budget_s: u32,
    pub reshoot: ReshootBudget,
    /// Run the predictor on a GPU machine (G6-21).
    pub predictor: bool,
}

impl Default for FieldAnalysisSettings {
    fn default() -> Self {
        FieldAnalysisSettings {
            auto: true,
            time_budget_s: 600,
            predictor: true,
            reshoot: ReshootBudget {
                max_images: 200,
                max_path_m: 3000.0,
                max_time_s: 600.0,
                alt_agl_m: (20.0, 120.0),
            },
        }
    }
}

/// One setting outside its range: its path under `field_analysis` and the bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingOutOfRange {
    pub field: &'static str,
    pub min: f64,
    pub max: f64,
}

impl FieldAnalysisSettings {
    pub const TIME_BUDGET_S: std::ops::RangeInclusive<u32> = 60..=3600;

    /// Every setting outside the range intake accepts a request's budget in.
    pub fn out_of_range(&self) -> Vec<SettingOutOfRange> {
        let mut out = Vec::new();
        let mut within = |field: &'static str, value: f64, min: f64, max: f64| {
            if !(value >= min && value <= max) {
                out.push(SettingOutOfRange { field, min, max });
            }
        };
        let budget = Self::TIME_BUDGET_S;
        within(
            "time_budget_s",
            f64::from(self.time_budget_s),
            f64::from(*budget.start()),
            f64::from(*budget.end()),
        );
        let reshoot = &self.reshoot;
        within(
            "reshoot.max_images",
            f64::from(reshoot.max_images),
            1.0,
            f64::from(u32::MAX),
        );
        within(
            "reshoot.max_path_m",
            reshoot.max_path_m,
            f64::MIN_POSITIVE,
            f64::MAX,
        );
        within(
            "reshoot.max_time_s",
            reshoot.max_time_s,
            f64::MIN_POSITIVE,
            f64::MAX,
        );
        let (low, high) = reshoot.alt_agl_m;
        let low_range = world_api::reshoot::ALT_LOW_M;
        within(
            "reshoot.alt_agl_m.0",
            low,
            *low_range.start(),
            *low_range.end(),
        );
        within(
            "reshoot.alt_agl_m.1",
            high,
            low,
            world_api::reshoot::ALT_HIGH_MAX_M,
        );
        out
    }
}

/// Awaited once the analysis has stored and published `state`, before that stage's work starts.
/// Tests only; the product passes `None`.
pub type StateHook = Arc<dyn Fn(i64, FieldState) -> BoxFuture<'static, ()> + Send + Sync>;

/// What [`FieldAnalyses::open`] needs.
pub struct FieldAnalysisParts {
    /// `gcs.db` with `ops_records::MIGRATIONS` applied.
    pub store: Store,
    pub retrievals: Retrievals,
    pub guard: ArmedGuard,
    pub registered: Registered,
    /// The cameras the capture join reads.
    pub context: Arc<dyn ContextPort>,
    pub plans: Arc<dyn FieldPlans>,
    pub ground: Arc<dyn FieldGround>,
    pub machine: Arc<dyn Machine>,
    pub sink: Arc<dyn ReshootSink>,
    pub runner: Arc<dyn SfmRunner>,
    pub predictor: Option<FieldPredictor>,
    pub colmap: ColmapInstall,
    /// `<data>/field-analysis`, outside the archive.
    pub work_root: PathBuf,
    /// `ArchiveSigner::gcs_id`, the request source names.
    pub gcs_id: String,
    pub settings: Arc<dyn Fn() -> FieldAnalysisSettings + Send + Sync>,
    pub clock: Arc<dyn Clock>,
    pub on_state: Option<StateHook>,
}

mod colmap;
mod group;
mod photos;
mod predictor;
mod rows;
mod runner;

pub use colmap::{ColmapRunner, PosePrior};
pub use predictor::{HelperPredictorRunner, MAX_OUTCOME_BYTES};

const START: EventKind = EventKind::setting("records.field_analysis_start");
const THROTTLE: EventKind = EventKind::setting("records.field_analysis_throttle");
/// The photo wait and a deferral end this long after the landing; so does a split capture's wait
/// for its last sortie.
const WAIT_MS: i64 = 12 * 60 * 60 * 1000;
/// A GPU the CUDA build may use: NVIDIA with at least this much memory.
const MIN_GPU_VRAM: u64 = 4 << 30;
/// The role of a photo in a sortie listing.
const CAPTURE_ROLE: &str = "capture";

/// Why an analysis ended short of `planned`, or that its task stops with the analyser.
#[derive(Debug, Clone, PartialEq)]
enum End {
    Abandoned,
    NotAnalysable(FieldReason),
    /// The analyser stops; the row stays as it is for the next open.
    Stopping,
    /// The store failed; the run is given up.
    Storage,
}

/// A sortie of the run, as the index and the mission side know it.
#[derive(Debug, Clone)]
struct Member {
    key: SortieKey,
    generation: NonZeroU64,
    sysid: Sysid,
    disarmed_at_ms: i64,
    plan: CapturePlan,
}

impl Member {
    fn analysed(&self) -> AnalysedSortie {
        AnalysedSortie {
            device_id: self.key.device.to_string(),
            sortie_id: self.key.sortie.to_string(),
            generation: self.generation.get(),
        }
    }
}

/// The child a step runs now, and how a release stops it.
struct Running {
    analysis: i64,
    kill: mpsc::Sender<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Live {
    /// The actor of each manual run, for the audit row a throttle switch writes.
    actors: HashMap<i64, Actor>,
    /// The vehicles each run analyses, for its throttle audit rows.
    sysids: HashMap<i64, Vec<u8>>,
    /// Runs a deletion released: none starts a step again.
    released: HashSet<i64>,
    child: Option<Running>,
}

struct Inner {
    parts: FieldAnalysisParts,
    book: watch::Sender<FieldAnalysisBook>,
    /// One analysis runs at a time, in the order they asked (tokio's semaphore is fair).
    turn: Semaphore,
    /// Held by a `POST` from its look for a running analysis of the set until its own is
    /// published, so two requests for one set make one analysis.
    starting: tokio::sync::Mutex<()>,
    live: Mutex<Live>,
    stopping: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// The analyser clock's first reading; only differences from it are read.
    epoch: std::time::Instant,
}

/// The analyses and their tasks. Cheap to clone.
#[derive(Clone)]
pub struct FieldAnalyses {
    inner: Arc<Inner>,
}

fn is_end(state: FieldState) -> bool {
    matches!(
        state,
        FieldState::Planned
            | FieldState::NotAnalysable
            | FieldState::Interrupted
            | FieldState::Abandoned
    )
}

fn block_reason(reason: BlockReason) -> &'static str {
    match reason {
        BlockReason::Armed => "armed",
        BlockReason::ArmedUnknown => "armed_unknown",
        BlockReason::Stale => "stale",
        BlockReason::LinkLost => "link_lost",
    }
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// `{ analysis_id, sysids: [analysed + blockers], blockers: [{ sysid, reason }] }`.
fn throttle_params(id: i64, analysed: &[u8], blockers: &[Blocker]) -> serde_json::Value {
    let mut sysids: Vec<u8> = analysed
        .iter()
        .copied()
        .chain(blockers.iter().map(|b| b.sysid.get()))
        .collect();
    sysids.sort_unstable();
    sysids.dedup();
    let blockers: Vec<serde_json::Value> = blockers
        .iter()
        .map(|b| serde_json::json!({ "sysid": b.sysid.get(), "reason": block_reason(b.reason) }))
        .collect();
    serde_json::json!({ "analysis_id": id, "sysids": sysids, "blockers": blockers })
}

/// What [`FieldAnalyses::open`] does with an unfinished row.
enum Restart {
    Interrupted,
    Requeue,
    Resubmit(Box<ReshootRequest>),
}

fn parse_key(device_id: &str, sortie_id: &str) -> Option<SortieKey> {
    Some(SortieKey {
        device: DeviceId::parse(device_id)?,
        sortie: SortieId::parse(sortie_id)?,
    })
}

/// The site, basis and round of the run: from its first sortie that is not a reshoot, and one
/// past the highest round a reshoot sortie of it flew.
fn run_plan(members: &[Member]) -> RunPlan {
    let original = members
        .iter()
        .find(|m| !m.plan.reshoot)
        .unwrap_or(&members[0]);
    let round = members
        .iter()
        .filter_map(|m| m.plan.reshoot_round)
        .max()
        .map_or(1, |round| round.saturating_add(1));
    RunPlan {
        site: original.plan.site.clone(),
        basis: original.plan.basis.clone(),
        intent_digest: original.plan.intent_digest.clone(),
        round,
        landed_at_ms: members.iter().map(|m| m.disarmed_at_ms).max().unwrap_or(0),
    }
}

impl FieldAnalyses {
    /// Running rows become `interrupted`; auto ones are queued again once. A request stored but
    /// not answered is submitted again. Every work directory is removed, as nothing runs.
    pub async fn open(parts: FieldAnalysisParts) -> Result<Self, StoreError> {
        let root = parts.work_root.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = std::fs::remove_dir_all(&root)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "field analysis work directories not removed");
            }
        })
        .await;
        let now = millis(parts.clock.now().wall);
        let unfinished = parts
            .store
            .write(Durability::Normal, move |tx| {
                let mut moved = Vec::new();
                for mut stored in rows::unfinished(tx)? {
                    let analysis = &mut stored.analysis;
                    let unanswered = analysis
                        .request
                        .as_ref()
                        .is_none_or(|request| request.intake == IntakeState::Pending);
                    let restart = match stored.request.take() {
                        Some(request) if unanswered => Restart::Resubmit(Box::new(request)),
                        _ if analysis.trigger == FieldTrigger::Auto && !stored.requeued => {
                            rows::set_requeued(tx, analysis.id)?;
                            Restart::Requeue
                        }
                        _ => {
                            analysis.state = FieldState::Interrupted;
                            analysis.finished_at_ms = Some(now);
                            rows::save(tx, analysis)?;
                            Restart::Interrupted
                        }
                    };
                    moved.push((stored.analysis, restart));
                }
                Ok::<_, StoreError>(moved)
            })
            .await?;
        let epoch = parts.clock.now().mono;
        let inner = Arc::new(Inner {
            parts,
            book: watch::channel(FieldAnalysisBook::new()).0,
            turn: Semaphore::new(1),
            starting: tokio::sync::Mutex::new(()),
            live: Mutex::default(),
            stopping: Arc::new(AtomicBool::new(false)),
            tasks: Mutex::default(),
            epoch,
        });
        for (analysis, restart) in unfinished {
            match restart {
                Restart::Interrupted => inner.publish(&analysis),
                Restart::Resubmit(request) => {
                    let task = Arc::clone(&inner);
                    inner.spawn(async move {
                        let mut analysis = analysis;
                        task.submit(&mut analysis, *request).await;
                    });
                }
                Restart::Requeue => {
                    let task = Arc::clone(&inner);
                    inner.spawn(async move { task.requeue(analysis).await });
                }
            }
        }
        let watcher = Arc::clone(&inner);
        inner.spawn(async move { watcher.watch_landings().await });
        Ok(FieldAnalyses { inner })
    }

    pub fn subscribe(&self) -> watch::Receiver<FieldAnalysisBook> {
        self.inner.book.subscribe()
    }

    pub fn check(&self) -> ColmapCheck {
        match colmap::check(&self.inner.parts.colmap) {
            Ok(()) => ColmapCheck::Ready {
                gpu: self.inner.usable_gpu(),
            },
            Err(note) => note.into(),
        }
    }

    /// Kills and awaits every COLMAP child reading `key`, and starts none on it again. A deletion
    /// calls it under the sortie's slot, after its commit.
    pub async fn release(&self, key: &SortieKey) {
        let (device, sortie) = (key.device.to_string(), key.sortie.to_string());
        let reading: Vec<i64> = self
            .inner
            .book
            .borrow()
            .values()
            .filter(|analysis| !is_end(analysis.state))
            .filter(|analysis| {
                analysis
                    .sorties
                    .iter()
                    .any(|s| s.device_id == device && s.sortie_id == sortie)
            })
            .map(|analysis| analysis.id)
            .collect();
        let kill = {
            let mut live = self.inner.lock_live();
            live.released.extend(reading.iter().copied());
            live.child
                .as_ref()
                .filter(|running| reading.contains(&running.analysis))
                .map(|running| running.kill.clone())
        };
        if let Some(kill) = kill {
            let (ack, killed) = oneshot::channel();
            if kill.send(ack).await.is_ok() {
                let _ = killed.await;
            }
        }
    }

    /// Stops every task of the analyser where it is. A COLMAP child dies with its task.
    pub async fn stop(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut *self.inner.lock_tasks());
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
    }

    /// `POST`: the analysis of the sortie and the ones `also` names, or the one already queued or
    /// running for the same set.
    async fn start(
        &self,
        actor: &Actor,
        path: SortieRef,
        body: &[u8],
    ) -> Result<(StatusCode, FieldAnalysis), RecordsError> {
        let request: StartFieldAnalysis = if body.iter().all(u8::is_ascii_whitespace) {
            StartFieldAnalysis::default()
        } else {
            serde_json::from_slice(body).map_err(|_| RecordsError::BadRequest)?
        };
        if 1 + request.also.len() > MAX_SORTIES {
            return Err(RecordsError::TooManySorties { max: MAX_SORTIES });
        }
        let mut members: Vec<Member> = Vec::new();
        for (n, named) in std::iter::once(path).chain(request.also).enumerate() {
            let about = |error: RecordsError| {
                if n == 0 {
                    error
                } else {
                    RecordsError::for_sortie(
                        &crate::index::SortieKeyRef {
                            device_id: named.device_id.clone(),
                            sortie_id: named.sortie_id.clone(),
                        },
                        error,
                    )
                }
            };
            let key = parse_key(&named.device_id, &named.sortie_id)
                .ok_or_else(|| about(RecordsError::SortieNotHeld))?;
            if members.iter().any(|member| member.key == key) {
                continue;
            }
            let member = self.inner.member(&key, None).await.map_err(about)?;
            members.push(member);
        }
        let originals: Vec<&Member> = members.iter().filter(|m| !m.plan.reshoot).collect();
        let Some(first) = originals.first() else {
            return Err(RecordsError::NoOriginalCapture);
        };
        if originals
            .iter()
            .any(|m| m.plan.intent_digest != first.plan.intent_digest)
        {
            return Err(RecordsError::DifferentCaptures);
        }
        let mut missing = 0;
        for member in &members {
            missing += self.inner.photos_missing(member).await?;
        }
        if missing > 0 {
            return Err(RecordsError::PhotosNotHeld { missing });
        }
        members.sort_by(|a, b| a.key.cmp(&b.key));
        let sorties: Vec<AnalysedSortie> = members.iter().map(Member::analysed).collect();
        let same = group::group_key(&sorties);
        let _starting = self.inner.starting.lock().await;
        let running = self
            .inner
            .book
            .borrow()
            .values()
            .find(|a| !is_end(a.state) && group::group_key(&a.sorties) == same)
            .cloned();
        if let Some(running) = running {
            return Ok((StatusCode::OK, running));
        }
        let blockers = self.inner.manual_blockers();
        let analysis = self
            .inner
            .create(&members, FieldTrigger::Manual, Some((actor, &blockers)))
            .await?;
        let task = Arc::clone(&self.inner);
        let driven = analysis.clone();
        self.inner
            .spawn(async move { task.drive(driven, members).await });
        Ok((StatusCode::ACCEPTED, analysis))
    }

    async fn newest(
        &self,
        device_id: &str,
        sortie_id: &str,
    ) -> Result<FieldAnalysis, RecordsError> {
        let key = parse_key(device_id, sortie_id).ok_or(RecordsError::SortieNotHeld)?;
        let stored = self
            .inner
            .parts
            .store
            .read(move |conn| {
                if crate::index::get(conn, &key)?.is_none() {
                    return Ok(Err(RecordsError::SortieNotHeld));
                }
                Ok::<_, StoreError>(
                    rows::newest_of(conn, &key)?.ok_or(RecordsError::FieldAnalysisNotFound),
                )
            })
            .await??;
        Ok(stored.analysis)
    }
}

impl Inner {
    fn lock_live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_tasks(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let task = tokio::spawn(work);
        let mut tasks = self.lock_tasks();
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    fn wall_ms(&self) -> i64 {
        millis(self.parts.clock.now().wall)
    }

    fn mono_ms(&self) -> u64 {
        let now = self.parts.clock.now().mono;
        u64::try_from(now.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
    }

    fn work_dir(&self, id: i64) -> PathBuf {
        self.parts.work_root.join(id.to_string())
    }

    fn archive_root(&self) -> &Path {
        self.parts.retrievals.parts().archive.root()
    }

    fn usable_gpu(&self) -> Option<GpuInfo> {
        self.parts
            .machine
            .resources()
            .gpu
            .filter(|gpu| gpu.vendor == GpuVendor::Nvidia && gpu.vram_bytes >= MIN_GPU_VRAM)
    }

    fn colmap_ready(&self) -> Result<(), AnalysisNote> {
        colmap::check(&self.parts.colmap)
    }

    fn is_released(&self, id: i64) -> bool {
        self.lock_live().released.contains(&id)
    }

    fn auto_blockers(&self) -> Vec<Blocker> {
        background_blockers(&self.parts.guard, &self.parts.registered)
    }

    /// `ArmedGuard(FieldAnalysis)` over the fleet and every registered vehicle.
    fn manual_blockers(&self) -> Vec<Blocker> {
        let guard = &self.parts.guard;
        let mut blockers = Vec::new();
        if let GuardDecision::Blocked(found) =
            guard.check(GuardSite::FieldAnalysis, &GuardScope::AllVehicles)
        {
            blockers.extend(found);
        }
        if let Some(sysids) = SysidSet::new((self.parts.registered)())
            && let GuardDecision::Blocked(found) =
                guard.check(GuardSite::FieldAnalysis, &GuardScope::Vehicles(sysids))
        {
            blockers.extend(found);
        }
        blockers.sort_by_key(|blocker| blocker.sysid);
        blockers.dedup();
        blockers
    }

    fn publish(&self, analysis: &FieldAnalysis) {
        let analysis = analysis.clone();
        self.book.send_modify(|book| {
            book.insert(analysis.id, analysis);
        });
    }

    async fn write(&self, analysis: &FieldAnalysis, map: bool) {
        let stored = analysis.clone();
        let written = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                rows::save(tx, &stored)?;
                if map {
                    rows::save_map(tx, &stored)?;
                }
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, id = analysis.id, "field analysis not stored");
        }
        self.publish(analysis);
    }

    async fn save_with_map(&self, analysis: &FieldAnalysis) {
        self.write(analysis, true).await;
    }

    /// Stores and publishes `state`, then waits for the test hook, before that state's work.
    async fn set_state(&self, analysis: &mut FieldAnalysis, state: FieldState) {
        analysis.state = state;
        self.write(analysis, false).await;
        if let Some(hook) = &self.parts.on_state {
            hook(analysis.id, state).await;
        }
    }

    async fn finish(
        &self,
        analysis: &mut FieldAnalysis,
        state: FieldState,
        reason: Option<FieldReason>,
    ) {
        analysis.reason = reason;
        analysis.finished_at_ms = Some(self.wall_ms());
        self.set_state(analysis, state).await;
        let mut live = self.lock_live();
        live.actors.remove(&analysis.id);
        live.sysids.remove(&analysis.id);
        live.released.remove(&analysis.id);
    }

    /// Switches a manual run to throttled, with its audit row in the same transaction.
    async fn throttle(&self, analysis: &mut FieldAnalysis, blockers: &[Blocker]) {
        analysis.mode = FieldMode::Throttled;
        analysis.blockers = blockers.iter().map(|b| b.sysid.get()).collect();
        let (actor, analysed) = {
            let live = self.lock_live();
            (
                live.actors.get(&analysis.id).cloned(),
                live.sysids.get(&analysis.id).cloned().unwrap_or_default(),
            )
        };
        let params = throttle_params(analysis.id, &analysed, blockers);
        let stored = analysis.clone();
        let written = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                rows::save(tx, &stored)?;
                if let Some(actor) = &actor {
                    let target = format!("field_analysis:{}", stored.id);
                    record_audit(tx, actor, THROTTLE, &target, &params)?;
                }
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, id = analysis.id, "field analysis throttle not stored");
        }
        self.publish(analysis);
    }

    /// The new analysis row, published, with its audit rows when a person started it.
    async fn create(
        &self,
        members: &[Member],
        trigger: FieldTrigger,
        started_by: Option<(&Actor, &[Blocker])>,
    ) -> Result<FieldAnalysis, RecordsError> {
        let machine = if self.usable_gpu().is_some() {
            MachineKind::Gpu
        } else {
            MachineKind::Cpu
        };
        let blockers: Vec<Blocker> = started_by.map_or_else(Vec::new, |(_, b)| b.to_vec());
        let mut analysed: Vec<u8> = members.iter().map(|m| m.sysid.get()).collect();
        analysed.sort_unstable();
        analysed.dedup();
        let mut analysis = FieldAnalysis {
            id: 0,
            sorties: members.iter().map(Member::analysed).collect(),
            trigger,
            mode: if blockers.is_empty() {
                FieldMode::Full
            } else {
                FieldMode::Throttled
            },
            machine,
            state: match trigger {
                FieldTrigger::Auto => FieldState::RetrievingPhotos,
                FieldTrigger::Manual => FieldState::Queued,
            },
            reason: None,
            stages: Vec::new(),
            quality_map: None,
            budget_s: (self.parts.settings)().time_budget_s.clamp(60, 3600),
            notes: Vec::new(),
            blockers: blockers.iter().map(|b| b.sysid.get()).collect(),
            request: None,
            created_at_ms: self.wall_ms(),
            finished_at_ms: None,
        };
        let actor = started_by.map(|(actor, _)| actor.clone());
        let stored = analysis.clone();
        let sysids = analysed.clone();
        let audited = actor.clone();
        let id = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                let id = rows::insert(tx, &stored)?;
                if let Some(actor) = &audited {
                    let target = format!("field_analysis:{id}");
                    let start = serde_json::json!({
                        "analysis_id": id,
                        "sysids": sysids,
                        "sorties": stored.sorties,
                        "mode": rows::name(stored.mode),
                    });
                    record_audit(tx, actor, START, &target, &start)?;
                    if !blockers.is_empty() {
                        let params = throttle_params(id, &sysids, &blockers);
                        record_audit(tx, actor, THROTTLE, &target, &params)?;
                    }
                }
                Ok::<_, StoreError>(id)
            })
            .await?;
        analysis.id = id;
        {
            let mut live = self.lock_live();
            live.sysids.insert(id, analysed);
            if let Some(actor) = actor {
                live.actors.insert(id, actor);
            }
        }
        self.publish(&analysis);
        Ok(analysis)
    }

    /// A held sortie with its flight and plan. `generation` is the one an analysis named.
    async fn member(
        &self,
        key: &SortieKey,
        generation: Option<NonZeroU64>,
    ) -> Result<Member, RecordsError> {
        let found = key.clone();
        let held = self
            .parts
            .store
            .read(move |conn| crate::index::get(conn, &found))
            .await?
            .ok_or(RecordsError::SortieNotHeld)?;
        if generation.is_some_and(|generation| generation != held.row.generation) {
            return Err(RecordsError::SortieNotHeld);
        }
        let (Some(sysid), Some(armed_at_ms), Some(disarmed_at_ms)) = (
            held.row.sysid,
            held.row.armed_at_ms,
            held.row.disarmed_at_ms,
        ) else {
            return Err(RecordsError::PlanUnknown);
        };
        let plan = match self
            .parts
            .plans
            .of_sortie(sysid, armed_at_ms, disarmed_at_ms)
            .await
        {
            FieldPlan::Unknown => return Err(RecordsError::PlanUnknown),
            FieldPlan::NoCapture => return Err(RecordsError::NotWorldCapture),
            FieldPlan::Capture(plan) => *plan,
        };
        Ok(Member {
            key: key.clone(),
            generation: held.row.generation,
            sysid,
            disarmed_at_ms,
            plan,
        })
    }

    /// The capture files the vehicle lists of the member's generation that the archive lacks.
    async fn photos_missing(&self, member: &Member) -> Result<u64, RecordsError> {
        let found = member.key.clone();
        let held: HashSet<(String, String)> = self
            .parts
            .store
            .read(move |conn| crate::index::get(conn, &found))
            .await?
            .map(|held| held.files)
            .unwrap_or_default()
            .into_iter()
            .map(|file| (file.path, file.sha256))
            .collect();
        let listing = self
            .parts
            .retrievals
            .parts()
            .listings
            .list(member.sysid)
            .await;
        let CompanionListing::Paired {
            listing: Ok(listing),
            ..
        } = listing
        else {
            return Ok(0);
        };
        let Some(offer) = listing.sorties.into_iter().find(|offer| {
            offer.sortie == member.key.sortie && offer.generation == member.generation
        }) else {
            return Ok(0);
        };
        Ok(offer
            .files
            .iter()
            .filter(|file| file.role == CAPTURE_ROLE)
            .filter(|file| !held.contains(&(file.path.clone(), file.sha256.clone())))
            .count() as u64)
    }

    /// Every landing job that verifies: a world capture's analysis starts, or waits for the last
    /// sortie of a split capture.
    async fn watch_landings(self: Arc<Self>) {
        let mut book = self.parts.retrievals.subscribe();
        let mut seen: HashSet<i64> = HashSet::new();
        loop {
            let landed: Vec<RetrievalJob> = book
                .borrow_and_update()
                .values()
                .filter(|job| {
                    job.trigger == RetrievalTrigger::Landing
                        && job.state == RetrievalState::Verified
                })
                .filter(|job| seen.insert(job.id))
                .cloned()
                .collect();
            for job in landed {
                self.landed(&job).await;
            }
            if book.changed().await.is_err() {
                return;
            }
        }
    }

    async fn landed(self: &Arc<Self>, job: &RetrievalJob) {
        if !(self.parts.settings)().auto {
            return;
        }
        let (Some(key), Some(generation)) = (
            parse_key(&job.device_id, &job.sortie_id),
            NonZeroU64::new(job.generation),
        ) else {
            return;
        };
        let Ok(member) = self.member(&key, Some(generation)).await else {
            return;
        };
        if member.plan.reshoot {
            return;
        }
        let members = match member.plan.sortie_of {
            None => vec![member],
            Some(part) => match self.split_group(member, part).await {
                Some(members) => members,
                None => return,
            },
        };
        let sorties: Vec<AnalysedSortie> = members.iter().map(Member::analysed).collect();
        let exists = self
            .parts
            .store
            .read(move |conn| rows::exists(conn, &sorties, FieldTrigger::Auto))
            .await;
        if !matches!(exists, Ok(false)) {
            return;
        }
        let analysis = match self.create(&members, FieldTrigger::Auto, None).await {
            Ok(analysis) => analysis,
            Err(error) => {
                tracing::error!(%error, "field analysis not created");
                return;
            }
        };
        let task = Arc::clone(self);
        self.spawn(async move { task.drive(analysis, members).await });
    }

    /// Every sortie of the split capture `member` belongs to, once each part has landed within
    /// the wait, or `None` while one is missing.
    async fn split_group(&self, member: Member, part: SortiePart) -> Option<Vec<Member>> {
        let window = (member.disarmed_at_ms - WAIT_MS)..=member.disarmed_at_ms;
        let rows = self.parts.store.read(crate::index::rows).await.ok()?;
        let mut parts: BTreeMap<u32, Member> = BTreeMap::new();
        for row in rows {
            let in_window = row.disarmed_at_ms.is_some_and(|at| window.contains(&at));
            if row.key == member.key || !in_window {
                continue;
            }
            let Ok(other) = self.member(&row.key, Some(row.generation)).await else {
                continue;
            };
            let Some(of) = other.plan.sortie_of else {
                continue;
            };
            if other.plan.intent_digest == member.plan.intent_digest && of.count == part.count {
                parts.insert(of.index, other);
            }
        }
        parts.insert(part.index, member);
        parts
            .keys()
            .copied()
            .eq(0..part.count)
            .then(|| parts.into_values().collect())
    }

    /// An auto row a restart stopped: its sorties and plans are read again, and it runs anew.
    async fn requeue(self: Arc<Self>, mut analysis: FieldAnalysis) {
        analysis.stages.clear();
        analysis.quality_map = None;
        analysis.notes.clear();
        analysis.request = None;
        let mut members = Vec::new();
        for sortie in analysis.sorties.clone() {
            let member = match (
                parse_key(&sortie.device_id, &sortie.sortie_id),
                NonZeroU64::new(sortie.generation),
            ) {
                (Some(key), Some(generation)) => self.member(&key, Some(generation)).await,
                _ => Err(RecordsError::SortieNotHeld),
            };
            match member {
                Ok(member) => members.push(member),
                Err(RecordsError::SortieNotHeld) => {
                    self.finish(&mut analysis, FieldState::Abandoned, None)
                        .await;
                    return;
                }
                Err(_) => {
                    let reason = Some(FieldReason::SiteUnknown);
                    self.finish(&mut analysis, FieldState::NotAnalysable, reason)
                        .await;
                    return;
                }
            }
        }
        let mut analysed: Vec<u8> = members.iter().map(|m| m.sysid.get()).collect();
        analysed.sort_unstable();
        analysed.dedup();
        self.lock_live().sysids.insert(analysis.id, analysed);
        self.drive(analysis, members).await;
    }

    /// An analysis from its photos to its end.
    async fn drive(self: Arc<Self>, mut analysis: FieldAnalysis, members: Vec<Member>) {
        let ended = self.drive_to_end(&mut analysis, &members).await;
        match ended {
            Ok(()) | Err(End::Stopping) => {}
            Err(End::Abandoned) => {
                self.finish(&mut analysis, FieldState::Abandoned, None)
                    .await;
            }
            Err(End::NotAnalysable(reason)) => {
                self.finish(&mut analysis, FieldState::NotAnalysable, Some(reason))
                    .await;
            }
            Err(End::Storage) => {
                self.finish(&mut analysis, FieldState::Interrupted, None)
                    .await;
            }
        }
        let work_dir = self.work_dir(analysis.id);
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(work_dir)).await;
    }

    async fn drive_to_end(
        &self,
        analysis: &mut FieldAnalysis,
        members: &[Member],
    ) -> Result<(), End> {
        let plan = Arc::new(run_plan(members));
        if analysis.trigger == FieldTrigger::Auto {
            self.gather(analysis, members, plan.landed_at_ms).await?;
        }
        let joined = Arc::new(self.join(members).await?);
        self.set_state(analysis, FieldState::Queued).await;
        let mut progress = Progress::new(joined, Arc::clone(&plan), analysis.machine);
        loop {
            let turn = self.turn.acquire().await.map_err(|_| End::Stopping)?;
            match self.run(analysis, &mut progress).await {
                Ok(()) => return Ok(()),
                Err(Stop::End(end)) => return Err(end),
                Err(Stop::Deferred(blockers)) => {
                    drop(turn);
                    self.defer(analysis, &blockers, plan.landed_at_ms).await?;
                }
            }
        }
    }

    /// `deferred` until the guard clears, or `deferred_expired` 12 h after the landing.
    async fn defer(
        &self,
        analysis: &mut FieldAnalysis,
        blockers: &[Blocker],
        landed_at_ms: i64,
    ) -> Result<(), End> {
        analysis.blockers = blockers.iter().map(|b| b.sysid.get()).collect();
        self.set_state(analysis, FieldState::Deferred).await;
        let deadline = landed_at_ms + WAIT_MS;
        loop {
            let left = deadline - self.wall_ms();
            if left <= 0 {
                return Err(End::NotAnalysable(FieldReason::DeferredExpired));
            }
            let left = Duration::from_millis(u64::try_from(left).unwrap_or(0));
            tokio::time::sleep(left.min(DEFER_RECHECK)).await;
            if self.is_released(analysis.id) {
                return Err(End::Abandoned);
            }
            let blockers = self.auto_blockers();
            if blockers.is_empty() {
                return Ok(());
            }
            let sysids: Vec<u8> = blockers.iter().map(|b| b.sysid.get()).collect();
            if sysids != analysis.blockers {
                analysis.blockers = sysids;
                self.write(analysis, false).await;
            }
        }
    }

    /// The request stored by any analysis under `id`, as it was first submitted.
    async fn stored_request(&self, id: ReshootRequestId) -> Option<ReshootRequest> {
        let id = id.to_string();
        self.parts
            .store
            .read(move |conn| rows::request_named(conn, &id))
            .await
            .ok()
            .flatten()
    }

    /// Stores the request, submits it, and ends the analysis `planned` with intake's answer. A
    /// store failure of intake leaves it `pending`, submitted again at the next POST or restart.
    async fn submit(&self, analysis: &mut FieldAnalysis, request: ReshootRequest) {
        let id = analysis.id;
        let stored = request.clone();
        let saved = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                rows::save_request(tx, id, &stored)
            })
            .await;
        if let Err(error) = saved {
            tracing::error!(%error, id, "field request not stored");
        }
        let answer = self.parts.sink.submit(request.clone()).await;
        let (intake, refusal) = match answer {
            SinkAnswer::Received => (IntakeState::Received, None),
            SinkAnswer::Planned => (IntakeState::Planned, None),
            SinkAnswer::Approved => (IntakeState::Approved, None),
            SinkAnswer::Rejected => (IntakeState::Rejected, None),
            SinkAnswer::Refused(reason) => (IntakeState::Refused, Some(reason)),
            SinkAnswer::Unavailable => (IntakeState::Pending, None),
        };
        let request_id = request.id.to_string();
        let answered = refusal.clone();
        let others = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                rows::set_intake(tx, &request_id, intake, answered.as_deref())?;
                rows::ids_with_request(tx, &request_id)
            })
            .await
            .unwrap_or_default();
        let shown = FieldRequest {
            id: request.id,
            round: request.round,
            targets: u32::try_from(request.targets.len()).unwrap_or(u32::MAX),
            intake,
            refusal,
        };
        analysis.request = Some(shown.clone());
        if analysis.state == FieldState::Planned {
            self.write(analysis, false).await;
        } else {
            self.finish(analysis, FieldState::Planned, None).await;
        }
        let book = self.book.borrow().clone();
        for other in others.into_iter().filter(|other| *other != id) {
            if let Some(mut earlier) = book.get(&other).cloned()
                && earlier.request.is_some()
            {
                earlier.request = Some(shown.clone());
                self.publish(&earlier);
            }
        }
    }

    /// Whether every sortie of the run is still held at its analysed generation.
    async fn still_held(&self, analysis: &FieldAnalysis) -> bool {
        let sorties = analysis.sorties.clone();
        self.parts
            .store
            .read(move |conn| {
                for sortie in &sorties {
                    let Some(key) = parse_key(&sortie.device_id, &sortie.sortie_id) else {
                        return Ok(false);
                    };
                    match crate::index::get(conn, &key)? {
                        Some(held) if held.row.generation.get() == sortie.generation => {}
                        _ => return Ok(false),
                    }
                }
                Ok::<_, StoreError>(true)
            })
            .await
            .unwrap_or(false)
    }
}

/// Analyses the sortie with the ones `also` names. A new set answers 202, the same set queued or
/// running answers 200 with it. While the guard blocks it runs throttled and is audited.
#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/field-analysis",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = StartFieldAnalysis,
    responses(
        (status = 200, body = FieldAnalysis),
        (status = 202, body = FieldAnalysis),
        (status = 400, description = "too_many_sorties or bad_request"),
        (status = 404, description = "sortie_not_held"),
        (status = 409, description = "not_world_capture, plan_unknown or photos_not_held"),
        (status = 422, description = "different_captures or no_original_capture"),
    ))]
pub(crate) async fn start_field_analysis(
    State(analyses): State<FieldAnalyses>,
    actor: Actor,
    UrlPath((device_id, sortie_id)): UrlPath<(String, String)>,
    body: Bytes,
) -> Result<(StatusCode, Json<FieldAnalysis>), RecordsError> {
    let path = SortieRef {
        device_id,
        sortie_id,
    };
    let (status, analysis) = analyses.start(&actor, path, &body).await?;
    Ok((status, Json(analysis)))
}

/// The newest analysis that includes the sortie.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/field-analysis",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = FieldAnalysis),
        (status = 404, description = "sortie_not_held or field_analysis_not_found"),
    ))]
pub(crate) async fn field_analysis(
    State(analyses): State<FieldAnalyses>,
    UrlPath((device_id, sortie_id)): UrlPath<(String, String)>,
) -> Result<Json<FieldAnalysis>, RecordsError> {
    Ok(Json(analyses.newest(&device_id, &sortie_id).await?))
}
