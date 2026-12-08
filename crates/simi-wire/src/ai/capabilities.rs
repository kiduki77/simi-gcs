//! The agent's capability report (`GET /api/v1/capabilities`): the `compute`, `ai`, and `video` blocks
//! and the capability words. Read leniently, after the old GCS's `capability_blocks_from_wire`: a block
//! that is missing or not an object is unknown (`None`), a list that is not a list is empty, and a field
//! that does not fit is unknown. Integers are unsigned where the agent writes counts and sizes, so a
//! negative one reads as unknown, as an out-of-range ratio does.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

use super::lenient;

vocabulary! {
    /// Capability words the AI contract adds to the agent's `capabilities` list.
    pub enum AiCapability {
        AiDeploy = "ai_deploy",
        AiTaskProfile = "ai_task_profile",
        AiControl = "ai_control",
        AiLogs = "ai_logs",
        AiRollbackDeferred = "ai_rollback_deferred",
        AiTaskRegions = "ai_task_regions",
    }
}

vocabulary! {
    pub enum CommitState {
        Empty = "empty",
        Committed = "committed",
        PendingCommit = "pending_commit",
    }
}

vocabulary! {
    pub enum LoadingPhase {
        ReadingModel = "reading_model",
        CreatingSession = "creating_session",
        BuildingEngine = "building_engine",
    }
}

vocabulary! {
    pub enum DisabledBySource {
        Control = "control",
        Env = "env",
    }
}

vocabulary! {
    /// The agent's `RUNTIME_STATES` (`dxsky_common/ai_store.py`). The vectors carry no list of these.
    pub enum RuntimeState {
        Disabled = "disabled",
        Stopped = "stopped",
        Starting = "starting",
        Running = "running",
        Degraded = "degraded",
        Failed = "failed",
    }
}

impl RuntimeState {
    pub const fn alive(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Degraded)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct CapabilityReport {
    /// `None` when the agent sent no list, so support is unknown rather than absent.
    #[serde(rename = "capabilities", deserialize_with = "lenient::known_list")]
    pub words: Option<Vec<String>>,
    #[serde(deserialize_with = "lenient::value")]
    pub compute: Option<Compute>,
    #[serde(deserialize_with = "lenient::value")]
    pub ai: Option<AiBlock>,
    /// An agent without the block pushes video, the behaviour from before relays.
    #[serde(deserialize_with = "lenient::value")]
    pub video: Video,
}

impl CapabilityReport {
    pub fn supports(&self, capability: AiCapability) -> Option<bool> {
        let words = self.words.as_ref()?;
        Some(words.iter().any(|word| word == capability.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Compute {
    #[serde(deserialize_with = "lenient::value")]
    pub board: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub machine: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub os: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub memory_mb: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub jetpack: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub l4t: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub cuda: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub tensorrt: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub gpu: Option<Gpu>,
    #[serde(deserialize_with = "lenient::value")]
    pub memory_used_mb: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub gpu_temp_c: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Gpu {
    #[serde(deserialize_with = "lenient::value")]
    pub name: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub compute_capability: Option<String>,
}

pub const AI_SCHEMA_MAJOR: i64 = 1;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct AiBlock {
    #[serde(deserialize_with = "lenient::value")]
    pub schema_version: Option<i64>,
    #[serde(deserialize_with = "lenient::value")]
    pub runtime_version: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub simulated: Option<bool>,
    /// `None` when the agent's probe has not answered: unknown, where an empty list means none.
    #[serde(deserialize_with = "backends")]
    pub backends: Option<Vec<AiBackend>>,
    #[serde(deserialize_with = "lenient::list")]
    pub contracts: Vec<String>,
    #[serde(deserialize_with = "lenient::list")]
    pub adapters: Vec<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub storage: Option<AiStorage>,
    #[serde(deserialize_with = "lenient::map")]
    pub workloads: BTreeMap<String, Workload>,
    #[serde(deserialize_with = "lenient::value")]
    pub deploy: Option<AiDeployBlock>,
    #[serde(deserialize_with = "lenient::list")]
    pub engine_cache: Vec<EngineCacheEntry>,
}

impl AiBlock {
    /// A block of another major version is kept but not acted on. A missing version is version 1.
    pub fn understood(&self) -> bool {
        self.schema_version.unwrap_or(AI_SCHEMA_MAJOR) == AI_SCHEMA_MAJOR
    }
}

/// Older agents list a backend as its bare name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AiBackend {
    pub name: String,
    #[serde(default, deserialize_with = "lenient::value")]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "lenient::list")]
    pub providers: Vec<String>,
    #[serde(default, deserialize_with = "lenient::list")]
    pub precisions: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BackendEntry {
    Name(String),
    Full(AiBackend),
}

fn backends<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<AiBackend>>, D::Error> {
    let entries: Option<Vec<BackendEntry>> = lenient::known_list(deserializer)?;
    Ok(entries.map(|entries| {
        entries
            .into_iter()
            .map(|entry| match entry {
                BackendEntry::Name(name) => AiBackend {
                    name,
                    version: None,
                    providers: Vec::new(),
                    precisions: Vec::new(),
                },
                BackendEntry::Full(backend) => backend,
            })
            .collect()
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct AiStorage {
    #[serde(deserialize_with = "lenient::value")]
    pub free_mb: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub used_mb: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub total_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Workload {
    #[serde(deserialize_with = "lenient::value")]
    pub commit_state: Option<CommitState>,
    #[serde(deserialize_with = "lenient::value")]
    pub slots: Slots,
    #[serde(deserialize_with = "lenient::value")]
    pub runtime: Option<WorkloadRuntime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct Slots {
    #[serde(deserialize_with = "lenient::value")]
    pub active: Option<Slot>,
    #[serde(deserialize_with = "lenient::value")]
    pub previous: Option<Slot>,
    #[serde(deserialize_with = "lenient::value")]
    pub staging: Option<Slot>,
}

/// A slot without a `release_digest` string is not a slot.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Slot {
    pub release_digest: String,
    #[serde(default, deserialize_with = "lenient::value")]
    pub blob_sha256: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub model_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub backend: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub provider: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub precision: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub engine_key: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub installed_at: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub test: Option<SelfTest>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub rollout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct SelfTest {
    #[serde(deserialize_with = "lenient::value")]
    pub passed: Option<bool>,
    #[serde(deserialize_with = "lenient::value")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct WorkloadRuntime {
    #[serde(deserialize_with = "lenient::value")]
    pub state: Option<RuntimeState>,
    #[serde(deserialize_with = "lenient::value")]
    pub fps: Option<f64>,
    #[serde(deserialize_with = "lenient::value")]
    pub latency_ms_p50: Option<f64>,
    #[serde(deserialize_with = "lenient::value")]
    pub latency_ms_p95: Option<f64>,
    #[serde(deserialize_with = "lenient::value")]
    pub dropped_frames: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub restarts: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub last_error: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub stream_id: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub stream_epoch: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub profile_revision: Option<u32>,
    #[serde(deserialize_with = "lenient::value")]
    pub rss_mb: Option<f64>,
    #[serde(deserialize_with = "lenient::value")]
    pub self_test: Option<SelfTest>,
    #[serde(deserialize_with = "lenient::value")]
    pub published_total: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub boxes_total: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub enabled: Option<bool>,
    #[serde(deserialize_with = "lenient::value")]
    pub disabled_by: Option<DisabledBy>,
    #[serde(deserialize_with = "lenient::value")]
    pub loading_phase: Option<LoadingPhase>,
    #[serde(deserialize_with = "lenient::value")]
    pub dropped_ratio_10m: Option<Ratio>,
    #[serde(deserialize_with = "lenient::value")]
    pub process_starts_24h: Option<u64>,
    #[serde(deserialize_with = "lenient::value")]
    pub engine: Option<RuntimeEngine>,
    #[serde(deserialize_with = "lenient::value")]
    pub profile_id: Option<String>,
}

impl WorkloadRuntime {
    pub fn alive(&self) -> Option<bool> {
        self.state.map(RuntimeState::alive)
    }
}

/// A fraction in `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(try_from = "f64")]
pub struct Ratio(f64);

impl Ratio {
    pub fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Ratio {
    type Error = &'static str;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err("a ratio is between 0 and 1")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DisabledBy {
    #[serde(deserialize_with = "lenient::value")]
    pub source: Option<DisabledBySource>,
    #[serde(deserialize_with = "lenient::value")]
    pub actor: Option<DisabledByActor>,
    #[serde(deserialize_with = "lenient::value")]
    pub at: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct DisabledByActor {
    #[serde(deserialize_with = "lenient::value")]
    pub id: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub name: Option<String>,
}

/// Names as the runtime writes them (`provider` is `cpu`, `cuda`, or `tensorrt`, not an ONNX Runtime
/// class name). `cached` is a bool only for TensorRT.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct RuntimeEngine {
    #[serde(deserialize_with = "lenient::value")]
    pub backend: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub provider: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub precision: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub version: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub cached: Option<bool>,
}

/// The deploy job the agent says it is running, which may differ from the GCS's own record.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct AiDeployBlock {
    #[serde(deserialize_with = "lenient::value")]
    pub version: Option<u32>,
    #[serde(deserialize_with = "lenient::value")]
    pub active_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct EngineCacheEntry {
    pub blob_sha256: String,
    #[serde(default, deserialize_with = "lenient::value")]
    pub precision: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    pub build_s: Option<f64>,
}

/// Any `mode` but `relay` is a push.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(from = "VideoFields")]
pub enum Video {
    #[default]
    Push,
    Relay(Option<VideoRelay>),
}

#[derive(Deserialize)]
struct VideoFields {
    #[serde(default, deserialize_with = "lenient::value")]
    mode: Option<String>,
    #[serde(default, deserialize_with = "lenient::value")]
    relay: Option<VideoRelay>,
}

impl From<VideoFields> for Video {
    fn from(fields: VideoFields) -> Self {
        match fields.mode.as_deref() {
            Some("relay") => Self::Relay(fields.relay),
            _ => Self::Push,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct VideoRelay {
    #[serde(deserialize_with = "lenient::value")]
    pub port: Option<u16>,
    #[serde(deserialize_with = "lenient::value")]
    pub path: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub stream_epoch: Option<u64>,
}
