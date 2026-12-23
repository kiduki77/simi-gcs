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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use capture_quality::{GroundModel, QualityMap, QualityPredictor, SparseModel};
pub use cli_sandbox::{Limits, Priority};
use ops_api::{ArmedGuard, Clock, Sysid};
use serde::{Deserialize, Serialize};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, BoxFuture};
use simi_store::{Store, StoreError};
use tokio::sync::watch;
use utoipa::ToSchema;
use world_api::ReshootRequestId;
/// What [`ReshootSink`] takes, for the assembly that has no `world-api` of its own.
pub use world_api::reshoot::ReshootRequest;
use world_api::reshoot::{AnalysisStage, ReshootBasis, ReshootBudget};

use crate::RecordsError;
use crate::archive_io::ContextPort;
use crate::cache::Registered;
use crate::index::SortieKey;
use crate::retrieval::{RetrievalReason, Retrievals};

/// The COLMAP release whose pose-prior schema this build writes. A pin naming another version
/// gives `colmap_schema_unknown`.
pub const COLMAP_VERSION: &str = "4.0.0";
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

/// A predictor run in a helper process (G6-21).
pub type FieldPredictor = Arc<dyn QualityPredictor + Send + Sync>;

/// Runs one COLMAP subcommand of a build, and reads what the steps left in a work directory. The
/// product's runner goes through `cli-sandbox`.
pub trait SfmRunner: Send + Sync + 'static {
    fn start(&self, step: SfmStep) -> Result<Box<dyn SfmChild>, SfmStartError>;
    /// The photos the extraction stored in the work directory's database.
    fn extracted(&self, work_dir: &Path) -> Result<u32, SfmReadError>;
    /// The sparse model the mapper wrote in the work directory.
    fn model(&self, work_dir: &Path) -> Result<SparseModel, SfmReadError>;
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
}

impl Default for FieldAnalysisSettings {
    fn default() -> Self {
        FieldAnalysisSettings {
            auto: true,
            time_budget_s: 600,
            reshoot: ReshootBudget {
                max_images: 200,
                max_path_m: 3000.0,
                max_time_s: 600.0,
                alt_agl_m: (20.0, 120.0),
            },
        }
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

/// The analyses and their one running task. Cheap to clone.
#[derive(Clone)]
pub struct FieldAnalyses {
    inner: Arc<FieldAnalysisParts>,
}

impl FieldAnalyses {
    /// Running rows become `interrupted`; auto ones are queued again once. Every work directory is
    /// removed, as nothing runs.
    pub async fn open(parts: FieldAnalysisParts) -> Result<Self, StoreError> {
        Ok(FieldAnalyses {
            inner: Arc::new(parts),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<FieldAnalysisBook> {
        let _ = &self.inner;
        todo!("G6-20: the analysis book")
    }

    pub fn check(&self) -> ColmapCheck {
        todo!("G6-20: the COLMAP install check")
    }

    /// Kills and awaits every COLMAP child reading `key`, and starts none on it again. A deletion
    /// calls it under the sortie's slot, after its commit.
    pub async fn release(&self, key: &SortieKey) {
        let _ = key;
        todo!("G6-20: release a sortie")
    }

    pub async fn stop(&self) {
        todo!("G6-20: stop the analyser")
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
    let _ = (analyses, actor, device_id, sortie_id, body);
    todo!("G6-20: start a field analysis")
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
    let _ = (analyses, device_id, sortie_id);
    todo!("G6-20: read a field analysis")
}
