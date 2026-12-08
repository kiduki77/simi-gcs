//! Model deploy and rollback jobs (`dx-ai-deploy/1`): the closed vocabulary, the requests the GCS sends,
//! and the job status the agent answers with. Shapes follow `dxsky_agent/ai_deploy/models.py`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{RequestId, Word};
use crate::{CanonicalError, ContentHash};

vocabulary! {
    pub enum DeploySchema {
        V1 = "dx-ai-deploy/1",
    }
}

vocabulary! {
    pub enum JobKind {
        ModelDeploy = "model_deploy",
        ModelRollback = "model_rollback",
    }
}

vocabulary! {
    /// The `kind` of a [`DeployRequest`], which is always a deploy.
    pub enum DeployKind {
        ModelDeploy = "model_deploy",
    }
}

vocabulary! {
    /// The `kind` of a [`RollbackRequest`], which is always a rollback.
    pub enum RollbackKind {
        ModelRollback = "model_rollback",
    }
}

vocabulary! {
    pub enum AgentState {
        Accepted = "accepted",
        Preflight = "preflight",
        Downloading = "downloading",
        WaitingGround = "waiting_ground",
        Verifying = "verifying",
        Testing = "testing",
        Staged = "staged",
        Switching = "switching",
        Starting = "starting",
        Probation = "probation",
        PendingCommit = "pending_commit",
        Reverting = "reverting",
        RevertPending = "revert_pending",
        Committed = "committed",
        Failed = "failed",
        Canceled = "canceled",
        Reverted = "reverted",
        RevertFailed = "revert_failed",
    }
}

impl AgentState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Committed | Self::Failed | Self::Canceled | Self::Reverted | Self::RevertFailed
        )
    }

    /// A deploy job in these states takes `cancel`. Once switched, the agent answers `already_switched`.
    pub const fn is_cancelable(self) -> bool {
        matches!(
            self,
            Self::Accepted
                | Self::Preflight
                | Self::Downloading
                | Self::WaitingGround
                | Self::Verifying
                | Self::Testing
                | Self::Staged
        )
    }

    /// `None` for `committed`, `failed`, and `canceled`, which keep the stage of the state before them.
    pub const fn stage(self) -> Option<Stage> {
        Some(match self {
            Self::Accepted | Self::Preflight => Stage::Preflight,
            Self::Downloading | Self::WaitingGround => Stage::Download,
            Self::Verifying => Stage::Verify,
            Self::Testing | Self::Staged => Stage::Test,
            Self::Switching => Stage::Switch,
            Self::Starting | Self::Probation | Self::PendingCommit => Stage::Probation,
            Self::Reverting | Self::RevertPending | Self::Reverted | Self::RevertFailed => {
                Stage::Revert
            }
            Self::Committed | Self::Failed | Self::Canceled => return None,
        })
    }
}

vocabulary! {
    pub enum Stage {
        Preflight = "preflight",
        Download = "download",
        Verify = "verify",
        Test = "test",
        Switch = "switch",
        Probation = "probation",
        Revert = "revert",
    }
}

vocabulary! {
    /// Every reason the agent may put on a job, across all stages.
    pub enum AgentReason {
        VehicleArmed = "vehicle_armed",
        FlightStateUnknown = "flight_state_unknown",
        FlightStateStale = "flight_state_stale",
        FlightStateForeignBoot = "flight_state_foreign_boot",
        StorageInsufficient = "storage_insufficient",
        ThermalHigh = "thermal_high",
        WorkloadBusy = "workload_busy",
        VideoUnavailable = "video_unavailable",
        TransferUnreachable = "transfer_unreachable",
        TicketRejected = "ticket_rejected",
        BlobNotFound = "blob_not_found",
        BlobHashMismatch = "blob_hash_mismatch",
        DownloadStalled = "download_stalled",
        SourceUnavailable = "source_unavailable",
        PackageInvalid = "package_invalid",
        ManifestInvalid = "manifest_invalid",
        ReleaseDigestMismatch = "release_digest_mismatch",
        Compatibility = "compatibility",
        StoreWriteDenied = "store_write_denied",
        SignatureInvalid = "signature_invalid",
        TestFailed = "test_failed",
        AiWorkloadNotAllowed = "ai_workload_not_allowed",
        AiNotStaged = "ai_not_staged",
        AiNotActive = "ai_not_active",
        AiBadSlot = "ai_bad_slot",
        AiIntegrity = "ai_integrity",
        AiTestFailed = "ai_test_failed",
        AiFlightStateUnsafe = "ai_flight_state_unsafe",
        ProvisionerUnavailable = "provisioner_unavailable",
        RuntimeStartTimeout = "runtime_start_timeout",
        RuntimeExited = "runtime_exited",
        RuntimeRestarted = "runtime_restarted",
        FpsBelowFloor = "fps_below_floor",
        MemoryGrowth = "memory_growth",
        SelfTestFailed = "self_test_failed",
        NoVideo = "no_video",
        RuntimeSilent = "runtime_silent",
        RevertRefused = "revert_refused",
        RevertUnavailable = "revert_unavailable",
        RuntimeNotRecovered = "runtime_not_recovered",
        Canceled = "canceled",
        AgentRestarted = "agent_restarted",
    }
}

vocabulary! {
    /// Job kinds that run inside the GCS and are never sent to an agent.
    pub enum GcsJobKind {
        ProfileApply = "profile_apply",
    }
}

vocabulary! {
    /// Job states only the GCS records. They never appear in an agent's status.
    pub enum GcsOnlyState {
        Dispatching = "dispatching",
        Lost = "lost",
        Queued = "queued",
        Applying = "applying",
        Applied = "applied",
    }
}

vocabulary! {
    /// Reasons only the GCS records, kept apart from every agent word.
    pub enum GcsReason {
        AgentUnreachable = "agent_unreachable",
        AgentRejected = "agent_rejected",
        JobLost = "job_lost",
        ProfileNotApplied = "profile_not_applied",
        CanaryUnhealthy = "canary_unhealthy",
    }
}

vocabulary! {
    pub enum ActivationPolicy {
        WhenReady = "when_ready",
        InstallOnly = "install_only",
    }
}

vocabulary! {
    pub enum RollbackWhen {
        Immediate = "immediate",
        WhenReady = "when_ready",
    }
}

vocabulary! {
    pub enum ProbationVerdict {
        Passed = "passed",
        Failed = "failed",
    }
}

vocabulary! {
    /// Why a job waits on the vehicle rather than on its own work.
    pub enum WaitingReason {
        VehicleArmed = "vehicle_armed",
        FlightStateUnknown = "flight_state_unknown",
        FlightStateStale = "flight_state_stale",
        FlightStateForeignBoot = "flight_state_foreign_boot",
        ThermalHigh = "thermal_high",
    }
}

vocabulary! {
    pub enum TestItemKey {
        LoadModel = "load_model",
        BuildEngine = "build_engine",
        RunInference = "run_inference",
        CompareOutput = "compare_output",
    }
}

vocabulary! {
    pub enum TestItemState {
        Pending = "pending",
        Running = "running",
        Passed = "passed",
        Failed = "failed",
        Skipped = "skipped",
    }
}

vocabulary! {
    /// The agent's `FlightLabel`. The vectors carry no list of these.
    pub enum FlightState {
        Disarmed = "disarmed",
        Armed = "armed",
        Unknown = "unknown",
        Stale = "stale",
        ForeignBoot = "foreign_boot",
    }
}

vocabulary! {
    /// The agent parses `revoked` too, to refuse it with its own code. The vectors carry no list of these.
    pub enum ApprovalState {
        Imported = "imported",
        Validated = "validated",
        Approved = "approved",
        Revoked = "revoked",
    }
}

vocabulary! {
    /// Error codes the agent answers deploy, activate, cancel, and rollback routes with.
    pub enum DeployRefusal {
        RequestIdReusedWithDifferentPayload = "request_id_reused_with_different_payload",
        WorkloadBusy = "workload_busy",
        VehicleArmed = "vehicle_armed",
        FlightStateUnknown = "flight_state_unknown",
        FlightStateStale = "flight_state_stale",
        FlightStateForeignBoot = "flight_state_foreign_boot",
        ThermalHigh = "thermal_high",
        InvalidDeployRequest = "invalid_deploy_request",
        ReleaseNotApproved = "release_not_approved",
        WorkloadUnsupported = "workload_unsupported",
        StorageInsufficient = "storage_insufficient",
        JobNotFound = "job_not_found",
        NotStaged = "not_staged",
        AlreadySwitched = "already_switched",
        NoPrevious = "no_previous",
        PreviousNotCommitted = "previous_not_committed",
    }
}

vocabulary! {
    /// Error codes the GCS's transfer routes answer the agent's downloads with.
    pub enum TransferRefusal {
        TicketRejected = "ticket_rejected",
        TransferBusy = "transfer_busy",
    }
}

impl TransferRefusal {
    pub const fn http_status(self) -> u16 {
        match self {
            Self::TicketRejected => 401,
            Self::TransferBusy => 503,
        }
    }
}

pub const LOG_TAIL_MAX_LINES: usize = 20;
pub const LOG_TAIL_MAX_BYTES: usize = 4096;

const BLOB_PATH_PREFIX: &str = "/api/v1/ai/transfer/blobs/";
const RELEASE_PATH_PREFIX: &str = "/api/v1/ai/transfer/releases/";

pub fn blob_path(blob_sha256: &str) -> String {
    format!("{BLOB_PATH_PREFIX}{blob_sha256}")
}

pub fn release_path(release_digest: &str) -> String {
    format!("{RELEASE_PATH_PREFIX}{release_digest}.dxrelease")
}

/// A download ticket: 43 base64url characters. The GCS keeps only its sha256 and reissues the request
/// with a new ticket after a restart, which the idempotency digest ignores.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Ticket(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseTicketError;

impl fmt::Display for ParseTicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a ticket is 43 base64url characters")
    }
}

impl std::error::Error for ParseTicketError {}

impl Ticket {
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn sha256_hex(&self) -> String {
        Sha256::digest(self.0.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ticket(..)")
    }
}

impl TryFrom<String> for Ticket {
    type Error = ParseTicketError;

    fn try_from(text: String) -> Result<Self, ParseTicketError> {
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
        if text.len() == 43 && text.bytes().all(allowed) {
            Ok(Self(text))
        } else {
            Err(ParseTicketError)
        }
    }
}

impl From<Ticket> for String {
    fn from(ticket: Ticket) -> Self {
        ticket.0
    }
}

/// `POST /api/v1/ai/deploy/jobs`. The agent refuses unknown keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployRequest {
    pub schema: DeploySchema,
    pub request_id: RequestId,
    pub kind: DeployKind,
    pub vehicle_id: u8,
    pub workload: String,
    pub release_digest: String,
    pub blob_sha256: String,
    pub blob_size: u64,
    pub approval_state: ApprovalState,
    pub rollout_id: String,
    pub source: DeploySource,
    pub policy: DeployPolicy,
}

impl DeployRequest {
    /// The agent's idempotency key: the request's canonical JSON without `source.ticket`. The same
    /// request sent again with a fresh ticket is the same job.
    pub fn idempotency_digest(&self) -> Result<ContentHash, CanonicalError> {
        let mut view = serde_json::to_value(self)
            .map_err(|error| CanonicalError::Serialize(error.to_string()))?;
        if let Some(source) = view.get_mut("source").and_then(Value::as_object_mut) {
            source.remove("ticket");
        }
        ContentHash::of(&view)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploySource {
    /// `http(s)://host[:port]` with no path.
    pub base_url: String,
    pub ticket: Ticket,
    pub blob_path: String,
    pub release_path: String,
    pub release_sha256: String,
    pub release_size: u64,
}

impl DeploySource {
    /// Names the blob and release on the GCS's transfer routes, as the agent checks.
    pub fn new(
        base_url: &str,
        ticket: Ticket,
        blob_sha256: &str,
        release_digest: &str,
        release_sha256: String,
        release_size: u64,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            ticket,
            blob_path: blob_path(blob_sha256),
            release_path: release_path(release_digest),
            release_sha256,
            release_size,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployPolicy {
    pub activation: ActivationPolicy,
    pub download: DownloadPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloadPolicy {
    pub allow_armed: bool,
    /// 0 is unlimited.
    pub max_kbps: u64,
}

/// `POST /api/v1/ai/workloads/{workload}/rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackRequest {
    pub schema: DeploySchema,
    pub request_id: RequestId,
    pub kind: RollbackKind,
    pub vehicle_id: u8,
    pub workload: String,
    /// Send only to an agent that reports `ai_rollback_deferred`. Older agents refuse the key, and its
    /// absence means `immediate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<RollbackPolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackPolicy {
    pub when: RollbackWhen,
}

/// `GET /api/v1/ai/deploy/jobs/{job_id}`. Unknown keys are ignored. A state, stage, or reason this build
/// does not know is kept as text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployJobStatus {
    pub job_id: String,
    pub request_id: String,
    pub kind: JobKind,
    pub workload: String,
    #[serde(default)]
    pub release_digest: Option<String>,
    #[serde(default)]
    pub rollout_id: Option<String>,
    pub state: Word<AgentState>,
    pub stage: Word<Stage>,
    #[serde(default)]
    pub reason: Option<Word<AgentReason>>,
    #[serde(default)]
    pub detail: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub slot_id: Option<String>,
    #[serde(default)]
    pub previous_release_digest: Option<String>,
    #[serde(default)]
    pub waiting_reason: Option<Word<WaitingReason>>,
    #[serde(default)]
    pub download: JobDownload,
    #[serde(default)]
    pub safety: Option<JobSafety>,
    #[serde(default)]
    pub probation: Option<ProbationReport>,
    pub history: Vec<HistoryRow>,
    #[serde(default)]
    pub test: Option<JobTest>,
    #[serde(default)]
    pub engine: Option<JobEngine>,
    /// At most [`LOG_TAIL_MAX_LINES`] lines and [`LOG_TAIL_MAX_BYTES`] bytes joined by newlines.
    #[serde(default)]
    pub log_tail: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobDownload {
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub skipped: bool,
    pub resumed_from: u64,
    pub attempts: u32,
    pub rate_kbps: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSafety {
    pub checked_at: String,
    pub flight_state: FlightState,
    #[serde(default)]
    pub storage_free_mb: Option<u64>,
    #[serde(default)]
    pub thermal_c: Option<f64>,
}

/// The agent's probation verdict on a newly switched model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbationReport {
    pub started_at: String,
    pub duration_s: u32,
    #[serde(default)]
    pub elapsed_s: u32,
    #[serde(default)]
    pub samples: u32,
    #[serde(default)]
    pub fps_p50: Option<f64>,
    pub fps_floor: f64,
    #[serde(default)]
    pub rss_start_mb: Option<f64>,
    #[serde(default)]
    pub rss_end_mb: Option<f64>,
    #[serde(default)]
    pub restarts: u64,
    #[serde(default)]
    pub self_test: Option<ProbationSelfTest>,
    #[serde(default)]
    pub published: u64,
    #[serde(default)]
    pub boxes: u64,
    #[serde(default)]
    pub verdict: Option<ProbationVerdict>,
    #[serde(default)]
    pub reason: Option<Word<AgentReason>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbationSelfTest {
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRow {
    pub state: Word<AgentState>,
    pub at: String,
    #[serde(default)]
    pub reason: Option<Word<AgentReason>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTest {
    pub items: Vec<TestItem>,
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestItem {
    pub key: TestItemKey,
    pub state: TestItemState,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobEngine {
    pub cached: Option<bool>,
    pub est_build_s: Option<f64>,
}
