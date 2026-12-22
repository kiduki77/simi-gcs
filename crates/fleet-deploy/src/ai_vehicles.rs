//! Each vehicle's AI as the GCS sees it (DEP-16 to DEP-19): the fleet list, one vehicle's resource
//! with its status, reasons and last report, the runtime log tail, and the operator's AI switch.
//!
//! The status comes from [`crate::ai_status::derive`] over the cached capability report, this
//! engine's jobs, the recorded switch and the armed state. A poller asks every paired agent every
//! [`POLL_EVERY`] so reports stay fresh, and keeps each runtime's recent points in memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ops_api::{ArmedGuard, BlockReason, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::Serialize;
use simi_store::rusqlite;
use simi_store::{Durability, Store, StoreError};
use simi_wire::ai::{AiCapability, CapabilityReport, RequestId, Slot, Workload, WorkloadRuntime};
/// The wire types [`AiVehiclePort`] carries, for the assembly that implements it.
pub use simi_wire::ai::{AiControlRequest, AiControlResponse, AiLogsQuery, AiLogsResponse};
use utoipa::ToSchema;

use crate::ai_status::{
    AiGroup, AiStatus, FleetCounts, JobFact, JobKind, RuntimeHistory, StatusDetail, StatusInputs,
    TargetFact, Thresholds, derive, drop_pct_10m, runtime_enabled, summarize, target_differs,
};
use crate::kind::BoxFuture;
use crate::kinds::ai_model::{self, AiModelPayload, FactsUnavailable};
use crate::kinds::ai_rollback;
use crate::model::{HoldReason, Job, JobState};
use crate::store;
use crate::views::JobView;

/// How often the poller asks every paired agent for its report.
pub const POLL_EVERY: Duration = Duration::from_secs(10);
/// How long one agent may take to answer a switch or a log read.
pub const AGENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Jobs read per vehicle: enough to find the newest of each workload.
const JOBS_PER_VEHICLE: u32 = 20;
/// Jobs one vehicle's resource lists.
const RECENT_JOBS: usize = 5;

/// The registry and the agents, as the assembly answers them.
pub trait AiVehiclePort: Send + Sync + 'static {
    /// Every registered vehicle with its cached report. No vehicle I/O.
    fn vehicles(&self) -> BoxFuture<'_, Result<Vec<AiVehicle>, FactsUnavailable>>;
    /// Asks `only`'s agent, or every paired agent when `None`, then reads every registered
    /// vehicle. Each row carries how its ask went; `None` for a vehicle not asked or without a
    /// companion.
    fn refresh(&self, only: Option<Sysid>) -> BoxFuture<'_, Result<Refreshed, FactsUnavailable>>;
    /// `PUT /api/v1/ai/workloads/{workload}/enabled` on the vehicle's agent.
    fn set_enabled(
        &self,
        sysid: Sysid,
        workload: String,
        request: AiControlRequest,
    ) -> BoxFuture<'_, Result<AiControlResponse, AgentCallError>>;
    /// `GET /api/v1/ai/logs` on the vehicle's agent.
    fn logs(
        &self,
        sysid: Sysid,
        query: AiLogsQuery,
    ) -> BoxFuture<'_, Result<AiLogsResponse, AgentCallError>>;
}

/// Every registered vehicle after an ask, with how its ask went.
pub type Refreshed = Vec<(AiVehicle, Option<Asked>)>;

#[derive(Debug, Clone, PartialEq)]
pub struct AiVehicle {
    pub sysid: Sysid,
    pub name: Option<String>,
    pub observed: AiObserved,
}

/// The last capability report of a vehicle. `age` is measured on a monotonic clock from when the
/// report arrived; `at_ms` is Unix milliseconds.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "a few hundred vehicles at most, each read once per request"
)]
pub enum AiObserved {
    NoCompanion,
    /// Paired, never reached since start.
    Never,
    /// The agent has no capabilities route.
    AgentTooOld {
        at_ms: i64,
        age: Duration,
    },
    /// The answer did not read, or the stored device cannot be asked.
    Unreadable {
        at_ms: i64,
        age: Duration,
    },
    Seen {
        report: CapabilityReport,
        at_ms: i64,
        age: Duration,
    },
}

/// How one ask for a report went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    Reached,
    Unreachable,
    TimedOut,
    /// The overall time ran out before this vehicle was asked.
    NotAsked,
}

/// Why a call to a vehicle's agent did not give an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCallError {
    NotPaired,
    Unreachable,
    TimedOut,
    /// The agent answered with an error status; `code` is its error word when it gave one.
    Refused {
        status: u16,
        code: Option<String>,
    },
    /// The answer was not the shape the contract gives.
    Unreadable,
}

/// The agent's switch and log routes over HTTP (`dxsky_agent/routes/ai_control.py`), for the
/// assembly that implements [`AiVehiclePort`].
pub mod agent_http {
    use serde::Deserialize;
    use simi_wire::ai::{AiControlRequest, AiControlResponse, AiLogsQuery, AiLogsResponse};

    use super::AgentCallError;
    use crate::kinds::ai_model::agent_http::segment;

    /// `PUT`.
    pub fn control_path(workload: &str) -> String {
        format!("/api/v1/ai/workloads/{}/enabled", segment(workload))
    }

    pub fn control_body(request: &AiControlRequest) -> Vec<u8> {
        serde_json::to_vec(request).expect("a control request serializes")
    }

    /// `GET`.
    pub fn logs_path(query: &AiLogsQuery) -> String {
        format!(
            "/api/v1/ai/logs?workload={}&lines={}",
            segment(query.workload()),
            query.lines()
        )
    }

    /// A refusal is FastAPI's `{"detail": {"code": ..}}`; its code when it has one.
    fn refused(status: u16, body: &[u8]) -> AgentCallError {
        #[derive(Deserialize)]
        struct Envelope {
            detail: Detail,
        }
        #[derive(Deserialize)]
        struct Detail {
            code: String,
        }
        let code = serde_json::from_slice::<Envelope>(body)
            .ok()
            .map(|envelope| envelope.detail.code);
        AgentCallError::Refused { status, code }
    }

    fn answer<T: serde::de::DeserializeOwned>(
        status: u16,
        body: &[u8],
    ) -> Result<T, AgentCallError> {
        if !(200..300).contains(&status) {
            return Err(refused(status, body));
        }
        serde_json::from_slice(body).map_err(|_| AgentCallError::Unreadable)
    }

    pub fn control_answer(status: u16, body: &[u8]) -> Result<AiControlResponse, AgentCallError> {
        answer(status, body)
    }

    pub fn logs_answer(status: u16, body: &[u8]) -> Result<AiLogsResponse, AgentCallError> {
        answer(status, body)
    }
}

/// Unix milliseconds now.
pub(crate) fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl AiObserved {
    /// When the report arrived, on the wall clock now reads.
    fn observed_at(&self, now: i64) -> Option<i64> {
        match self {
            Self::NoCompanion | Self::Never => None,
            Self::AgentTooOld { age, .. }
            | Self::Unreadable { age, .. }
            | Self::Seen { age, .. } => Some(now.saturating_sub(duration_ms(*age))),
        }
    }

    fn report(&self) -> Option<&CapabilityReport> {
        match self {
            Self::Seen { report, .. } => Some(report),
            _ => None,
        }
    }

    fn workload(&self, workload: &str) -> Option<&Workload> {
        self.report()?.ai.as_ref()?.workloads.get(workload)
    }

    /// `Some(false)` when the agent is known not to offer `capability`.
    fn supports(&self, capability: AiCapability) -> Option<bool> {
        match self {
            Self::AgentTooOld { .. } => Some(false),
            Self::Seen { report, .. } => report.supports(capability),
            _ => None,
        }
    }

    fn seen(&self) -> ObservedState {
        match self {
            Self::NoCompanion => ObservedState::NoCompanion,
            Self::Never => ObservedState::Never,
            Self::AgentTooOld { .. } => ObservedState::AgentTooOld,
            Self::Unreadable { .. } => ObservedState::Unreadable,
            Self::Seen { .. } => ObservedState::Seen,
        }
    }
}

/// What the GCS holds of a vehicle's agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservedState {
    NoCompanion,
    Never,
    AgentTooOld,
    Unreadable,
    Seen,
}

/// The armed state as the AI activation guard reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlightState {
    Armed,
    Disarmed,
    Unknown,
}

impl FlightState {
    fn armed(self) -> Option<bool> {
        match self {
            Self::Armed => Some(true),
            Self::Disarmed => Some(false),
            Self::Unknown => None,
        }
    }
}

/// Whether the operator's switch reached the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Recorded, the vehicle not answered yet.
    Pending,
    Applied,
    /// Recorded; the vehicle was not reached or refused. The record stays.
    Failed,
}

impl DeliveryState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Failed => "failed",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word {
            "pending" => Some(Self::Pending),
            "applied" => Some(Self::Applied),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// The operator's switch as the GCS recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ControlRow {
    enabled: bool,
    actor: String,
    reason: Option<String>,
    changed_at: i64,
    delivery: DeliveryState,
    forced_by_env: bool,
    agent_error: Option<String>,
}

/// The AI switch of one vehicle and workload: the GCS's record when there is one, else what the
/// vehicle reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiControlView {
    pub enabled: bool,
    /// Who switched: the user name recorded here, or the vehicle's actor name.
    pub actor: Option<String>,
    pub reason: Option<String>,
    /// Unix milliseconds of a switch recorded here.
    pub changed_at: Option<i64>,
    /// The vehicle's own `changed_at` text, when the switch was not recorded here.
    pub reported_changed_at: Option<String>,
    /// `None` when the GCS never switched this vehicle.
    pub delivery_state: Option<DeliveryState>,
    /// `DXSKY_AI_ENABLED=0` on the vehicle keeps AI off whatever is asked.
    pub forced_by_env: bool,
    /// Why the last switch did not reach the vehicle.
    pub agent_error: Option<String>,
    /// The agent offers the switch. `false` also when it is not known.
    pub supported: bool,
}

/// The model in a slot, as the vehicle reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiSlotView {
    pub release_digest: String,
    pub model_id: Option<String>,
    pub version: Option<String>,
    /// What the model was built for, in the runtime's words.
    pub backend: Option<String>,
    pub provider: Option<String>,
    pub precision: Option<String>,
    /// The vehicle's own install time text.
    pub installed_at: Option<String>,
    /// The self-test the vehicle ran on the model after installing it.
    pub test: Option<AiSelfTestView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiSelfTestView {
    pub passed: Option<bool>,
    pub detail: Option<String>,
}

impl From<&Slot> for AiSlotView {
    fn from(slot: &Slot) -> Self {
        Self {
            release_digest: slot.release_digest.clone(),
            model_id: slot.model_id.clone(),
            version: slot.version.clone(),
            backend: slot.backend.clone(),
            provider: slot.provider.clone(),
            precision: slot.precision.clone(),
            installed_at: slot.installed_at.clone(),
            test: slot.test.as_ref().map(|test| AiSelfTestView {
                passed: test.passed,
                detail: test.detail.clone(),
            }),
        }
    }
}

/// The inference engine: what the runtime reports it runs, else what the active model was built
/// for. Names are the runtime's (`provider` is `cpu`, `cuda` or `tensorrt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiEngineView {
    pub backend: Option<String>,
    pub provider: Option<String>,
    pub precision: Option<String>,
    /// For TensorRT, the board's TensorRT version when the board reports one.
    pub version: Option<String>,
    /// A TensorRT engine came from the vehicle's engine cache. Only the runtime reports it.
    pub cached: Option<bool>,
}

fn engine_of(
    runtime: Option<&WorkloadRuntime>,
    active: Option<&Slot>,
    board_tensorrt: Option<&String>,
) -> Option<AiEngineView> {
    let mut engine = match (runtime.and_then(|runtime| runtime.engine.as_ref()), active) {
        (Some(engine), _) => AiEngineView {
            backend: engine.backend.clone(),
            provider: engine.provider.clone(),
            precision: engine.precision.clone(),
            version: engine.version.clone(),
            cached: engine.cached,
        },
        (None, Some(slot)) => AiEngineView {
            backend: slot.backend.clone(),
            provider: slot.provider.clone(),
            precision: slot.precision.clone(),
            version: None,
            cached: None,
        },
        (None, None) => return None,
    };
    if engine.provider.is_none() && engine.backend.is_none() {
        return None;
    }
    let tensorrt = engine.backend.as_deref() == Some("tensorrt")
        || matches!(
            engine.provider.as_deref(),
            Some("tensorrt" | "TensorrtExecutionProvider")
        );
    if tensorrt && let Some(version) = board_tensorrt {
        engine.version = Some(version.clone());
    }
    Some(engine)
}

/// One row of the fleet list.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetAiRow {
    pub sysid: u8,
    pub name: Option<String>,
    pub status: AiStatus,
    pub group: AiGroup,
    pub detail: StatusDetail,
    /// Since when this GCS has judged this status. It starts again when the GCS restarts.
    pub status_since: i64,
    /// When the last report arrived, Unix milliseconds.
    pub observed_at: Option<i64>,
    pub running: Option<AiSlotView>,
    /// The release the vehicle should run, only while it runs another.
    pub target_release: Option<String>,
}

/// Every registered vehicle's AI status, most urgent first, and the counts per group.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetAiStatusPage {
    pub workload: String,
    pub generated_at: i64,
    pub counts: FleetCounts,
    pub vehicles: Vec<FleetAiRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiMetrics {
    pub fps: Option<f64>,
    /// The fps the running profile asks for, when known.
    pub fps_target: Option<f64>,
    pub latency_p95_ms: Option<f64>,
    pub latency_threshold_ms: f64,
    pub drop_pct_10m: Option<f64>,
    /// Counted by the GCS from the runtime's totals: the agent reports no ratio.
    pub drop_estimated: bool,
    pub restarts_24h: Option<u64>,
    /// The runtime's restart count since it started, not a 24-hour count: the agent is old.
    pub restarts_estimated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiEnvironment {
    pub board: Option<String>,
    pub engine: Option<AiEngineView>,
    pub memory_used_mb: Option<u64>,
    pub memory_total_mb: Option<u64>,
    pub gpu_temp_c: Option<f64>,
    pub storage_used_mb: Option<u64>,
    pub storage_total_mb: Option<u64>,
}

/// The workload's runtime as the vehicle reported it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiRuntimeView {
    pub state: Option<String>,
    pub enabled: Option<bool>,
    pub loading_phase: Option<String>,
    pub last_error: Option<String>,
    pub profile_id: Option<String>,
    pub profile_revision: Option<u32>,
}

/// The workload's slots as the vehicle reported them.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiSlotsView {
    pub active: Option<AiSlotView>,
    pub previous: Option<AiSlotView>,
    pub staging: Option<AiSlotView>,
}

/// One vehicle's AI: the judged status with its reasons and the report it was judged from, read at
/// one moment.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VehicleAiView {
    pub sysid: u8,
    pub name: Option<String>,
    pub workload: String,
    pub status: AiStatus,
    pub group: AiGroup,
    pub detail: StatusDetail,
    pub status_since: i64,
    pub observed: ObservedState,
    /// When the last report arrived, Unix milliseconds.
    pub observed_at: Option<i64>,
    /// The report is older than the no-response limit, or there is none.
    pub stale: bool,
    /// How asking the agent again went, when the request asked.
    pub refreshed: Option<Asked>,
    pub flight_state: FlightState,
    pub runtime: Option<AiRuntimeView>,
    pub slots: Option<AiSlotsView>,
    pub matches_target: bool,
    pub target_release: Option<String>,
    pub metrics: AiMetrics,
    pub environment: AiEnvironment,
    pub control: AiControlView,
    /// This workload's newest jobs, newest first.
    #[schema(value_type = Vec<JobView>)]
    pub recent_jobs: Vec<JobView>,
}

/// What a vehicle's video card AI chip shows (DEP-17): the same verdict as its resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiChip {
    pub status: AiStatus,
    /// AI is switched on: neither the operator nor the vehicle turned it off. A vehicle with no
    /// model is on, with `status` `ai_off`.
    pub enabled: bool,
    pub model_id: Option<String>,
    pub version: Option<String>,
}

/// The runtime log tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiLogs {
    pub workload: String,
    pub lines: Vec<String>,
    /// The agent kept more lines than it sent.
    pub truncated: bool,
}

/// Why a vehicle AI request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiVehicleError {
    UnknownVehicle,
    NotPaired,
    /// The agent does not offer this.
    AgentTooOld,
    AgentUnreachable,
    AgentTimeout,
    AgentRefused {
        code: Option<String>,
    },
    InvalidReason,
    InvalidLogsRequest,
    FactsUnavailable,
    Storage,
}

impl From<StoreError> for AiVehicleError {
    fn from(_: StoreError) -> Self {
        Self::Storage
    }
}

impl From<FactsUnavailable> for AiVehicleError {
    fn from(_: FactsUnavailable) -> Self {
        Self::FactsUnavailable
    }
}

impl From<AgentCallError> for AiVehicleError {
    fn from(error: AgentCallError) -> Self {
        match error {
            AgentCallError::NotPaired => Self::NotPaired,
            AgentCallError::Unreachable | AgentCallError::Unreadable => Self::AgentUnreachable,
            AgentCallError::TimedOut => Self::AgentTimeout,
            AgentCallError::Refused { status: 404, .. } => Self::AgentTooOld,
            AgentCallError::Refused { code, .. } => Self::AgentRefused { code },
        }
    }
}

pub struct AiVehicleParts {
    /// With [`crate::MIGRATIONS`] applied.
    pub store: Store,
    pub guard: ArmedGuard,
    pub port: Arc<dyn AiVehiclePort>,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct AiVehicles(Arc<Shared>);

struct Shared {
    parts: AiVehicleParts,
    thresholds: Thresholds,
    memory: Mutex<Memory>,
}

#[derive(Default)]
struct Memory {
    histories: HashMap<(Sysid, String), RuntimeHistory>,
    /// The status last judged and since when.
    since: HashMap<(Sysid, String), (AiStatus, i64)>,
}

/// One vehicle with everything its verdict read.
struct Judged {
    vehicle: AiVehicle,
    inputs: StatusInputs,
    status: AiStatus,
    detail: StatusDetail,
    status_since: i64,
    control: Option<ControlRow>,
    jobs: Vec<Job>,
}

impl AiVehicles {
    pub fn new(parts: AiVehicleParts) -> Self {
        Self(Arc::new(Shared {
            parts,
            thresholds: Thresholds::default(),
            memory: Mutex::new(Memory::default()),
        }))
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.0.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks every paired agent now and notes each answer in the history. The assembly runs this
    /// every [`POLL_EVERY`].
    pub async fn poll_once(&self) {
        if let Ok(rows) = self.0.parts.port.refresh(None).await {
            self.note(rows.iter().filter_map(|(vehicle, asked)| {
                (*asked == Some(Asked::Reached)).then_some(vehicle)
            }));
        }
    }

    fn note<'a>(&self, vehicles: impl Iterator<Item = &'a AiVehicle>) {
        let now = wall_ms();
        let mut memory = self.memory();
        for vehicle in vehicles {
            let Some(at) = vehicle.observed.observed_at(now) else {
                continue;
            };
            let Some(ai) = vehicle
                .observed
                .report()
                .and_then(|report| report.ai.as_ref())
            else {
                continue;
            };
            for (workload, reported) in &ai.workloads {
                memory
                    .histories
                    .entry((vehicle.sysid, workload.clone()))
                    .or_default()
                    .add(at, reported.runtime.as_ref());
            }
        }
    }

    fn flight_state(&self, sysid: Sysid) -> FlightState {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.0.parts.guard.check(GuardSite::AiActivate, &scope) {
            GuardDecision::Clear => FlightState::Disarmed,
            GuardDecision::Blocked(blockers)
                if blockers
                    .iter()
                    .any(|blocker| blocker.reason == BlockReason::Armed) =>
            {
                FlightState::Armed
            }
            GuardDecision::Blocked(_) => FlightState::Unknown,
        }
    }

    async fn judge_all(
        &self,
        vehicles: Vec<AiVehicle>,
        workload: &str,
    ) -> Result<Vec<Judged>, AiVehicleError> {
        let wanted = workload.to_owned();
        let (jobs, controls) = self
            .0
            .parts
            .store
            .read(move |conn| {
                let jobs = store::newest_jobs(
                    conn,
                    &[ai_model::KIND, ai_rollback::KIND],
                    JOBS_PER_VEHICLE,
                )?;
                let controls = read_controls(conn, &wanted)?;
                Ok::<_, StoreError>((jobs, controls))
            })
            .await?;
        let mut jobs_of: HashMap<Sysid, Vec<Job>> = HashMap::new();
        for job in jobs {
            if job_workload(&job).as_deref() == Some(workload) {
                jobs_of.entry(job.sysid).or_default().push(job);
            }
        }
        let now = wall_ms();
        let mut memory = self.memory();
        let judged = vehicles
            .into_iter()
            .map(|vehicle| {
                let jobs = jobs_of.remove(&vehicle.sysid).unwrap_or_default();
                let control = controls.get(&vehicle.sysid).cloned();
                let history = memory
                    .histories
                    .get(&(vehicle.sysid, workload.to_owned()))
                    .cloned()
                    .unwrap_or_default();
                let inputs = inputs_of(
                    &vehicle,
                    workload,
                    &jobs,
                    control.as_ref(),
                    self.flight_state(vehicle.sysid).armed(),
                    &history,
                    now,
                );
                let verdict = derive(&inputs, &self.0.thresholds, now);
                let since = match memory.since.get(&(vehicle.sysid, workload.to_owned())) {
                    Some((status, since)) if *status == verdict.status => *since,
                    _ => {
                        memory
                            .since
                            .insert((vehicle.sysid, workload.to_owned()), (verdict.status, now));
                        now
                    }
                };
                Judged {
                    vehicle,
                    inputs,
                    status: verdict.status,
                    detail: verdict.detail,
                    status_since: since,
                    control,
                    jobs,
                }
            })
            .collect();
        Ok(judged)
    }

    pub async fn fleet(&self, workload: &str) -> Result<FleetAiStatusPage, AiVehicleError> {
        let vehicles = self.0.parts.port.vehicles().await?;
        let mut judged = self.judge_all(vehicles, workload).await?;
        judged.sort_by_key(|judged| (judged.status, judged.vehicle.sysid));
        let counts = summarize(judged.iter().map(|judged| judged.status));
        let vehicles = judged
            .into_iter()
            .map(|judged| {
                let target_release = target_release(&judged.inputs);
                FleetAiRow {
                    sysid: judged.vehicle.sysid.get(),
                    name: judged.vehicle.name.clone(),
                    status: judged.status,
                    group: judged.status.group(),
                    status_since: judged.status_since,
                    observed_at: judged.inputs.observed_at,
                    running: judged
                        .vehicle
                        .observed
                        .workload(workload)
                        .and_then(|reported| reported.slots.active.as_ref())
                        .map(AiSlotView::from),
                    target_release,
                    detail: judged.detail,
                }
            })
            .collect();
        Ok(FleetAiStatusPage {
            workload: workload.to_owned(),
            generated_at: wall_ms(),
            counts,
            vehicles,
        })
    }

    async fn one(
        &self,
        sysid: Sysid,
        refresh: bool,
    ) -> Result<(AiVehicle, Option<Asked>), AiVehicleError> {
        let found = if refresh {
            let rows = self.0.parts.port.refresh(Some(sysid)).await?;
            self.note(
                rows.iter()
                    .filter(|(vehicle, asked)| {
                        vehicle.sysid == sysid && *asked == Some(Asked::Reached)
                    })
                    .map(|(vehicle, _)| vehicle),
            );
            rows.into_iter().find(|(vehicle, _)| vehicle.sysid == sysid)
        } else {
            self.0
                .parts
                .port
                .vehicles()
                .await?
                .into_iter()
                .find(|vehicle| vehicle.sysid == sysid)
                .map(|vehicle| (vehicle, None))
        };
        found.ok_or(AiVehicleError::UnknownVehicle)
    }

    pub async fn vehicle(
        &self,
        sysid: Sysid,
        workload: &str,
        refresh: bool,
    ) -> Result<VehicleAiView, AiVehicleError> {
        let (vehicle, asked) = self.one(sysid, refresh).await?;
        let refreshed = match (refresh, asked, &vehicle.observed) {
            (false, _, _) => None,
            (true, None, _) => Some(Asked::NotAsked),
            (true, Some(asked), _) => Some(asked),
        };
        let judged = self
            .judge_all(vec![vehicle], workload)
            .await?
            .pop()
            .ok_or(AiVehicleError::UnknownVehicle)?;
        Ok(self.view(judged, workload, refreshed))
    }

    fn view(&self, judged: Judged, workload: &str, refreshed: Option<Asked>) -> VehicleAiView {
        let Judged {
            vehicle,
            inputs,
            status,
            detail,
            status_since,
            control,
            jobs,
        } = judged;
        let now = wall_ms();
        let reported = vehicle.observed.workload(workload);
        let runtime = reported.and_then(|reported| reported.runtime.as_ref());
        let report = vehicle.observed.report();
        let compute = report.and_then(|report| report.compute.as_ref());
        let storage = report
            .and_then(|report| report.ai.as_ref())
            .and_then(|ai| ai.storage.as_ref());
        let drop_estimated = inputs.drop_pct_10m.is_some()
            && runtime.is_none_or(|runtime| runtime.dropped_ratio_10m.is_none());
        let (restarts_24h, restarts_estimated) = match runtime {
            Some(WorkloadRuntime {
                process_starts_24h: Some(starts),
                ..
            }) => (Some(*starts), false),
            Some(runtime) => (runtime.restarts, runtime.restarts.is_some()),
            None => (None, false),
        };
        VehicleAiView {
            sysid: vehicle.sysid.get(),
            name: vehicle.name.clone(),
            workload: workload.to_owned(),
            status,
            group: status.group(),
            detail,
            status_since,
            observed: vehicle.observed.seen(),
            observed_at: inputs.observed_at,
            stale: inputs
                .observed_at
                .is_none_or(|at| now - at > crate::ai_status::NO_RESPONSE_AFTER_MS),
            refreshed,
            flight_state: self.flight_state(vehicle.sysid),
            runtime: runtime.map(|runtime| AiRuntimeView {
                state: runtime.state.map(|state| state.as_str().to_owned()),
                enabled: runtime.enabled,
                loading_phase: runtime.loading_phase.map(|phase| phase.as_str().to_owned()),
                last_error: runtime.last_error.clone(),
                profile_id: runtime.profile_id.clone(),
                profile_revision: runtime.profile_revision,
            }),
            slots: reported.map(|reported| AiSlotsView {
                active: reported.slots.active.as_ref().map(AiSlotView::from),
                previous: reported.slots.previous.as_ref().map(AiSlotView::from),
                staging: reported.slots.staging.as_ref().map(AiSlotView::from),
            }),
            matches_target: !target_differs(&inputs),
            target_release: target_release(&inputs),
            metrics: AiMetrics {
                fps: runtime.and_then(|runtime| runtime.fps),
                fps_target: inputs.effective_max_hz,
                latency_p95_ms: runtime.and_then(|runtime| runtime.latency_ms_p95),
                latency_threshold_ms: self.0.thresholds.latency_ms,
                drop_pct_10m: inputs.drop_pct_10m,
                drop_estimated,
                restarts_24h,
                restarts_estimated,
            },
            environment: AiEnvironment {
                board: compute.and_then(|compute| compute.board.clone()),
                engine: engine_of(
                    runtime,
                    reported.and_then(|reported| reported.slots.active.as_ref()),
                    compute.and_then(|compute| compute.tensorrt.as_ref()),
                ),
                memory_used_mb: compute.and_then(|compute| compute.memory_used_mb),
                memory_total_mb: compute.and_then(|compute| compute.memory_mb),
                gpu_temp_c: compute.and_then(|compute| compute.gpu_temp_c),
                storage_used_mb: storage.and_then(|storage| storage.used_mb),
                storage_total_mb: storage.and_then(|storage| storage.total_mb),
            },
            control: control_view(control.as_ref(), runtime, &vehicle.observed),
            recent_jobs: jobs.iter().take(RECENT_JOBS).map(JobView::from).collect(),
        }
    }

    /// The video card's AI chip for `sysid`'s default workload. `None` for a vehicle not
    /// registered, or when the facts cannot be read.
    pub async fn chip(&self, sysid: Sysid) -> Option<AiChip> {
        let workload = crate::ai_status::DEFAULT_WORKLOAD;
        let (vehicle, _) = self.one(sysid, false).await.ok()?;
        let judged = self.judge_all(vec![vehicle], workload).await.ok()?.pop()?;
        let active = judged
            .vehicle
            .observed
            .workload(workload)
            .and_then(|reported| reported.slots.active.as_ref());
        Some(AiChip {
            status: judged.status,
            enabled: runtime_enabled(&judged.inputs),
            model_id: active.and_then(|slot| slot.model_id.clone()),
            version: active.and_then(|slot| slot.version.clone()),
        })
    }

    /// Whether the agent offers `capability`: the cached report, asked again once when it does not
    /// say.
    async fn offers(
        &self,
        sysid: Sysid,
        capability: AiCapability,
    ) -> Result<AiVehicle, AiVehicleError> {
        let (vehicle, _) = self.one(sysid, false).await?;
        if vehicle.observed == AiObserved::NoCompanion {
            return Err(AiVehicleError::NotPaired);
        }
        let vehicle = match vehicle.observed.supports(capability) {
            Some(_) => vehicle,
            None => match self.one(sysid, true).await? {
                (vehicle, Some(Asked::Reached)) => vehicle,
                (vehicle, _) if vehicle.observed.supports(capability).is_some() => vehicle,
                _ => return Err(AiVehicleError::AgentUnreachable),
            },
        };
        match vehicle.observed.supports(capability) {
            Some(true) => Ok(vehicle),
            _ => Err(AiVehicleError::AgentTooOld),
        }
    }

    pub async fn logs(
        &self,
        sysid: Sysid,
        workload: String,
        lines: u16,
    ) -> Result<AiLogs, AiVehicleError> {
        let query = AiLogsQuery::new(workload.clone(), lines)
            .map_err(|_| AiVehicleError::InvalidLogsRequest)?;
        self.offers(sysid, AiCapability::AiLogs).await?;
        let answer = tokio::time::timeout(AGENT_TIMEOUT, self.0.parts.port.logs(sysid, query))
            .await
            .map_err(|_| AiVehicleError::AgentTimeout)??;
        Ok(AiLogs {
            workload,
            lines: answer.lines,
            truncated: answer.truncated,
        })
    }

    /// Records the operator's switch as pending, with its audit row, then asks the vehicle and
    /// records how that went. A vehicle not reached keeps the record as `failed`.
    pub async fn set_enabled(
        &self,
        switch: AiSwitch,
        audit: impl FnOnce(&rusqlite::Transaction<'_>, &serde_json::Value) -> rusqlite::Result<()>
        + Send
        + 'static,
    ) -> Result<AiControlView, AiVehicleError> {
        let reason = match switch.reason.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(reason) => Some(reason.to_owned()),
        };
        let request_id = request_id();
        let request = AiControlRequest::new(
            switch.enabled,
            switch.actor_id,
            switch.actor_name.clone(),
            reason.clone(),
            RequestId::try_from(request_id.clone()).map_err(|_| AiVehicleError::Storage)?,
        )
        .map_err(|_| AiVehicleError::InvalidReason)?;
        let vehicle = self.offers(switch.sysid, AiCapability::AiControl).await?;
        let row = ControlRow {
            enabled: switch.enabled,
            actor: switch.actor_name,
            reason,
            changed_at: wall_ms(),
            delivery: DeliveryState::Pending,
            forced_by_env: false,
            agent_error: None,
        };
        let params = serde_json::json!({
            "sysid": switch.sysid.get(),
            "workload": switch.workload,
            "enabled": switch.enabled,
            "reason": row.reason,
        });
        {
            let (sysid, workload, row, request_id) = (
                switch.sysid,
                switch.workload.clone(),
                row.clone(),
                request_id.clone(),
            );
            self.0
                .parts
                .store
                .write(Durability::Critical, move |tx| {
                    write_control(tx, sysid, &workload, &row, &request_id)?;
                    audit(tx, &params)?;
                    Ok::<_, StoreError>(())
                })
                .await?;
        }
        let answer = tokio::time::timeout(
            AGENT_TIMEOUT,
            self.0
                .parts
                .port
                .set_enabled(switch.sysid, switch.workload.clone(), request),
        )
        .await
        .unwrap_or(Err(AgentCallError::TimedOut));
        let settled = match answer {
            Ok(answer) => ControlRow {
                delivery: DeliveryState::Applied,
                forced_by_env: answer.forced_by_env,
                ..row
            },
            Err(error) => ControlRow {
                delivery: DeliveryState::Failed,
                agent_error: Some(agent_error_word(&error)),
                ..row
            },
        };
        {
            let (sysid, workload, settled) =
                (switch.sysid, switch.workload.clone(), settled.clone());
            self.0
                .parts
                .store
                .write(Durability::Critical, move |tx| {
                    settle_control(tx, sysid, &workload, &settled, &request_id)
                })
                .await?;
        }
        let runtime = vehicle
            .observed
            .workload(&switch.workload)
            .and_then(|reported| reported.runtime.as_ref());
        Ok(control_view(Some(&settled), runtime, &vehicle.observed))
    }
}

/// One operator switch, as the route read it.
pub struct AiSwitch {
    pub sysid: Sysid,
    pub workload: String,
    pub enabled: bool,
    pub reason: Option<String>,
    /// For the agent's record: at most 64 characters.
    pub actor_id: String,
    pub actor_name: String,
}

fn request_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    format!("gcs-ai-control-{}", hex::encode(bytes))
}

fn agent_error_word(error: &AgentCallError) -> String {
    match error {
        AgentCallError::NotPaired => "not_paired".to_owned(),
        AgentCallError::Unreachable => "agent_unreachable".to_owned(),
        AgentCallError::TimedOut => "agent_timeout".to_owned(),
        AgentCallError::Unreadable => "agent_unreadable".to_owned(),
        AgentCallError::Refused {
            code: Some(code), ..
        } => code.clone(),
        AgentCallError::Refused { status, code: None } => format!("http_{status}"),
    }
}

fn control_view(
    row: Option<&ControlRow>,
    runtime: Option<&WorkloadRuntime>,
    observed: &AiObserved,
) -> AiControlView {
    let supported = observed.supports(AiCapability::AiControl) == Some(true);
    if let Some(row) = row {
        return AiControlView {
            enabled: row.enabled,
            actor: Some(row.actor.clone()),
            reason: row.reason.clone(),
            changed_at: Some(row.changed_at),
            reported_changed_at: None,
            delivery_state: Some(row.delivery),
            forced_by_env: row.forced_by_env,
            agent_error: row.agent_error.clone(),
            supported,
        };
    }
    let by = runtime.and_then(|runtime| runtime.disabled_by.as_ref());
    AiControlView {
        enabled: runtime.is_none_or(|runtime| runtime.enabled != Some(false)),
        actor: by
            .and_then(|by| by.actor.as_ref())
            .and_then(|actor| actor.name.clone()),
        reason: by.and_then(|by| by.reason.clone()),
        changed_at: None,
        reported_changed_at: by.and_then(|by| by.at.clone()),
        delivery_state: None,
        forced_by_env: false,
        agent_error: None,
        supported,
    }
}

fn target_release(inputs: &StatusInputs) -> Option<String> {
    target_differs(inputs)
        .then(|| inputs.target.as_ref()?.release_digest.clone())
        .flatten()
}

fn job_workload(job: &Job) -> Option<String> {
    job.payload
        .get("workload")
        .and_then(|workload| workload.as_str())
        .map(str::to_owned)
}

/// What the vehicle should run, from its jobs newest first. A deploy names its release, unless the
/// vehicle reverted it. A reverted deploy, like a rollback that has not failed, leaves the vehicle
/// on whatever it went back to, so its own active slot is the target: neither payload names that
/// model, a deploy holds no previous release and a rollback only the slots cached when it started.
/// A failed rollback changed nothing, and a canceled job was taken back, so the job before either
/// decides.
fn target_of(jobs: &[Job]) -> Option<TargetFact> {
    let decisive = jobs.iter().find(|job| {
        !matches!(job.state, JobState::Canceled)
            && !(job.kind == ai_rollback::KIND
                && matches!(
                    job.state,
                    JobState::Failed | JobState::Abandoned | JobState::Lost
                ))
    })?;
    let reverted =
        matches!(decisive.state, JobState::Failed) && decisive.word.as_deref() == Some("reverted");
    (decisive.kind == ai_model::KIND && !reverted).then(|| TargetFact {
        release_digest: serde_json::from_value::<AiModelPayload>(decisive.payload.clone())
            .ok()
            .map(|payload| payload.release_digest),
        profile_id: None,
        profile_revision: None,
    })
}

/// A job in the deploy words the status rules read. An open job carries the vehicle's own word;
/// a closed one its end.
fn job_fact(job: &Job) -> Option<JobFact> {
    let kind = match job.kind.as_str() {
        ai_model::KIND => JobKind::ModelDeploy,
        ai_rollback::KIND => JobKind::ModelRollback,
        _ => return None,
    };
    let state = match job.state {
        JobState::Queued => "queued".to_owned(),
        JobState::Dispatching => "dispatching".to_owned(),
        JobState::Running => job.word.clone().unwrap_or_else(|| "accepted".to_owned()),
        JobState::Succeeded => "committed".to_owned(),
        JobState::Failed => match job.word.as_deref() {
            Some(word @ ("reverted" | "revert_failed")) => word.to_owned(),
            _ => "failed".to_owned(),
        },
        JobState::Abandoned => "failed".to_owned(),
        JobState::Lost => "lost".to_owned(),
        JobState::Canceled => "canceled".to_owned(),
    };
    let held = matches!(job.hold, Some(HoldReason::Armed | HoldReason::ArmedUnknown));
    Some(JobFact {
        job_id: job.id.as_str().to_owned(),
        rollout_id: Some(job.rollout.as_str().to_owned()),
        kind,
        state,
        created_at: job.created_at,
        finished_at: job.finished_at,
        stage: None,
        reason: job.reason.clone(),
        activation: None,
        hold_reason: held.then(|| "waiting_landing".to_owned()),
        scheduled_at: None,
        test: None,
        download: None,
        queue_position: None,
        queue_size: None,
    })
}

fn inputs_of(
    vehicle: &AiVehicle,
    workload: &str,
    jobs: &[Job],
    control: Option<&ControlRow>,
    armed: Option<bool>,
    history: &RuntimeHistory,
    now: i64,
) -> StatusInputs {
    let reported = vehicle.observed.workload(workload);
    let runtime = reported.and_then(|reported| reported.runtime.clone());
    let active_digest = reported
        .and_then(|reported| reported.slots.active.as_ref())
        .map(|slot| slot.release_digest.clone());
    let target = target_of(jobs);
    let blockers = if vehicle.observed.supports(AiCapability::AiDeploy) == Some(false) {
        vec!["agent_too_old".to_owned()]
    } else {
        Vec::new()
    };
    StatusInputs {
        paired: vehicle.observed != AiObserved::NoCompanion,
        observed_at: vehicle.observed.observed_at(now),
        drop_pct_10m: drop_pct_10m(runtime.as_ref(), history, now),
        runtime,
        active_digest,
        target,
        jobs: jobs.iter().filter_map(job_fact).collect(),
        blockers,
        control_enabled: control.map(|control| control.enabled),
        armed,
        runtime_state_since: history.state_since(),
        recent: history.metric_points(),
        effective_max_hz: None,
    }
}

fn read_controls(
    conn: &rusqlite::Connection,
    workload: &str,
) -> Result<HashMap<Sysid, ControlRow>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT sysid, enabled, actor, reason, changed_at, delivery_state, forced_by_env, agent_error
         FROM ai_controls WHERE workload = ?1",
    )?;
    let rows = statement.query_map([workload], |row| {
        let sysid: u8 = row.get(0)?;
        let delivery: String = row.get(5)?;
        Ok((
            Sysid::new(sysid),
            ControlRow {
                enabled: row.get(1)?,
                actor: row.get(2)?,
                reason: row.get(3)?,
                changed_at: row.get(4)?,
                delivery: DeliveryState::parse(&delivery).unwrap_or(DeliveryState::Failed),
                forced_by_env: row.get(6)?,
                agent_error: row.get(7)?,
            },
        ))
    })?;
    let mut controls = HashMap::new();
    for row in rows {
        if let (Some(sysid), control) = row? {
            controls.insert(sysid, control);
        }
    }
    Ok(controls)
}

fn write_control(
    tx: &rusqlite::Transaction<'_>,
    sysid: Sysid,
    workload: &str,
    row: &ControlRow,
    request_id: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO ai_controls (sysid, workload, enabled, actor, reason, changed_at, request_id,
                                  delivery_state, forced_by_env, agent_error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (sysid, workload) DO UPDATE SET
             enabled = excluded.enabled, actor = excluded.actor, reason = excluded.reason,
             changed_at = excluded.changed_at, request_id = excluded.request_id,
             delivery_state = excluded.delivery_state, forced_by_env = excluded.forced_by_env,
             agent_error = excluded.agent_error",
        (
            sysid.get(),
            workload,
            row.enabled,
            &row.actor,
            &row.reason,
            row.changed_at,
            request_id,
            row.delivery.as_str(),
            row.forced_by_env,
            &row.agent_error,
        ),
    )?;
    Ok(())
}

/// Settles the row only while it still holds this request: a later switch wins.
fn settle_control(
    tx: &rusqlite::Transaction<'_>,
    sysid: Sysid,
    workload: &str,
    row: &ControlRow,
    request_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE ai_controls SET delivery_state = ?1, forced_by_env = ?2, agent_error = ?3
         WHERE sysid = ?4 AND workload = ?5 AND request_id = ?6",
        (
            row.delivery.as_str(),
            row.forced_by_env,
            &row.agent_error,
            sysid.get(),
            workload,
            request_id,
        ),
    )?;
    Ok(())
}
