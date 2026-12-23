//! The judgment service (spec REC-13, REC-14): a sortie's or a sortie group's capture judgment,
//! kept in `sortie-cache.db` under the fingerprint of every input it read, computed once per
//! fingerprint on a bounded pool, prefetched after a retrieval while `BackgroundDefer` allows it,
//! and announced on the stream when it is ready.

use std::sync::Arc;
use std::time::Duration;

use ops_api::{ArmedGuard, Sysid};
use serde::Serialize;
use serde_json::value::RawValue;
use simi_http::BoxFuture;
use simi_store::{Store, StoreError};
use tokio::sync::broadcast;
use utoipa::ToSchema;

use super::answer::SortieJudgment;
use super::inputs::{JudgmentInputs, ReinspectionPlanner};
use crate::RecordsError;
use crate::archive_io::ContextPort;
use crate::cache::{DEFER_RECHECK, Registered, SortieCache};
use crate::clearance::SortieTerrain;
use crate::index::{Archive, SortieKey, SortieKeyRef};

/// Raise it whenever the engine answers differently for the same inputs.
pub const JUDGMENT_ENGINE_VERSION: &str = "1";
/// How long a request waits for a computation before it answers `pending`. The web client gives
/// up at 10 s; the stream message replaces polling.
pub const ANSWER_WAIT: Duration = Duration::from_secs(3);
/// Computations of one input key before it answers `failed { retried: true }` until the key
/// changes.
pub const MAX_ATTEMPTS: u32 = 2;
/// Judgments computing at once. A group takes both.
pub const JUDGMENT_PERMITS: u32 = 2;
/// Sorties a group judges together, after resume expansion.
pub const GROUP_MIN: usize = 2;
pub const GROUP_MAX: usize = 12;
/// Raw entries one `POST /sorties/judgments` may name.
pub const GROUP_MAX_KEYS: usize = 64;
pub const GROUP_PHOTO_LIMIT: usize = 8000;
/// The diagonal of the group's extent.
pub const GROUP_EXTENT_LIMIT_M: f64 = 5000.0;
/// The largest gap between two members that still chains them (old `sortie_group_reach.py`).
pub const GROUP_CHAIN_M: f64 = 500.0;
/// Reinspection flights read for a root sortie, and the newest of them judged (old 50/20).
pub const REFLIGHTS_READ: usize = 50;
pub const REFLIGHTS_JUDGED: usize = 20;
/// Stored bodies beyond this are evicted, least recently read first.
pub const CACHE_BODY_BUDGET: u64 = 256 << 20;
/// A body larger than this is answered and not stored.
pub const STORED_BODY_MAX: u64 = 16 << 20;

/// The judgment engine. The product wires [`AssemblyEngine`]; a test wires a hook.
pub trait Engine: Send + Sync + 'static {
    /// Part of every input key: [`JUDGMENT_ENGINE_VERSION`] and the thresholds fingerprint.
    fn version(&self) -> String;
    /// Runs on the judgment pool. A panic stays inside this one judgment.
    fn judge(&self, inputs: &JudgmentInputs, planner: &dyn ReinspectionPlanner) -> SortieJudgment;
}

/// [`super::assembly::judge`].
pub struct AssemblyEngine;

impl Engine for AssemblyEngine {
    fn version(&self) -> String {
        todo!("G6-09c: engine version and thresholds fingerprint")
    }

    fn judge(
        &self,
        _inputs: &JudgmentInputs,
        _planner: &dyn ReinspectionPlanner,
    ) -> SortieJudgment {
        todo!("G6-09c: the assembly engine")
    }
}

/// The survey planner the reshoot zones are timed and routed with. `apps/simi-gcs` wires the
/// mission planner.
pub trait JudgmentPlanner: ReinspectionPlanner + Send + Sync + 'static {
    /// Part of every input key.
    fn version(&self) -> String;
}

/// The reinspection flights of a sortie, resolved by mission key in `gcs.db` (lineage edge
/// `reinspects` on revision 1, the uploads of that mission key at any revision). `apps/simi-gcs`
/// wires it; `ops-records` may not read the mission tables.
pub trait ReflightsPort: Send + Sync + 'static {
    /// The source sortie of the reinspection mission `flight` flew, or `None` when it flew none.
    fn root_of(&self, flight: &SortieKey) -> BoxFuture<'_, Result<Option<SortieKey>, PortFailed>>;
    /// The held sorties that flew a reinspection mission of `root`.
    fn flights_of(&self, root: &SortieKey) -> BoxFuture<'_, Result<ReflightKeys, PortFailed>>;
}

/// At most [`REFLIGHTS_JUDGED`] flights, newest first, and how many of the [`REFLIGHTS_READ`]
/// newest flew the mission.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReflightKeys {
    pub judged: Vec<SortieKey>,
    pub total: usize,
}

/// A port could not answer now. The answer that needed it is not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortFailed;

/// What the service reads, all of it required.
#[derive(Clone)]
pub struct JudgmentPorts {
    /// `gcs.db`: the index, stored sortie context and clock anchors.
    pub index: Store,
    /// The service adds its tables after [`SortieCache::open`].
    pub cache: SortieCache,
    pub archive: Archive,
    pub context: Arc<dyn ContextPort>,
    pub terrain: Arc<dyn SortieTerrain>,
    pub reflights: Arc<dyn ReflightsPort>,
    pub planner: Arc<dyn JudgmentPlanner>,
    /// Asked before each prefetch, as `ArmedGuard(BackgroundDefer, AllVehicles)`.
    pub guard: ArmedGuard,
    pub registered: Registered,
}

/// How the service runs. [`JudgmentParts::new`] gives the product's values.
#[derive(Clone)]
pub struct JudgmentParts {
    pub ports: JudgmentPorts,
    pub engine: Arc<dyn Engine>,
    /// [`ANSWER_WAIT`] in the product.
    pub answer_wait: Duration,
    /// [`DEFER_RECHECK`] in the product.
    pub defer_recheck: Duration,
    /// Whether the vehicle's registry entry has RTK.
    pub rtk_registered: Arc<dyn Fn(Sysid) -> bool + Send + Sync>,
}

impl JudgmentParts {
    pub fn new(ports: JudgmentPorts) -> JudgmentParts {
        JudgmentParts {
            ports,
            engine: Arc::new(AssemblyEngine),
            answer_wait: ANSWER_WAIT,
            defer_recheck: DEFER_RECHECK,
            rtk_registered: Arc::new(|_| false),
        }
    }
}

/// `GET /sorties/{device_id}/{sortie_id}/judgment`.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SortieJudgmentAnswer {
    Judged {
        input_key: String,
        computed_at_ms: i64,
        #[schema(value_type = Object)]
        judgment: Box<RawValue>,
    },
    Pending {
        input_key: String,
        started_at_ms: i64,
    },
    Failed {
        input_key: String,
        failed_at_ms: i64,
        retried: bool,
    },
}

/// `POST /sorties/judgments`.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GroupJudgmentAnswer {
    Judged {
        input_key: String,
        computed_at_ms: i64,
        #[schema(value_type = Object)]
        judgment: Box<RawValue>,
        members: Vec<GroupMemberNote>,
    },
    Pending {
        input_key: String,
        started_at_ms: i64,
        members: Vec<GroupMemberNote>,
    },
    Failed {
        input_key: String,
        failed_at_ms: i64,
        retried: bool,
        members: Vec<GroupMemberNote>,
    },
    Refused {
        refusal: GroupRefusal,
        members: Vec<GroupMemberNote>,
    },
}

/// One chosen sortie of a group request, filled per request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct GroupMemberNote {
    pub device_id: String,
    pub sortie_id: String,
    /// The battery-resume siblings judged with it.
    pub expanded_sortie_ids: Vec<String>,
    pub reinspection_flights_not_in_group: Vec<String>,
}

/// Why a group is not judged together, in check order: the first failing check answers.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GroupRefusal {
    GroupTooSmall {
        minimum: usize,
    },
    /// Checked on the chosen sorties, then again after resume expansion.
    GroupTooLarge {
        limit: usize,
        count: usize,
    },
    GroupMemberWithoutPlan {
        sorties: Vec<SortieKeyRef>,
    },
    GroupMemberWithoutCamera {
        sorties: Vec<SortieKeyRef>,
    },
    GroupTooManyPhotos {
        limit: usize,
        count: usize,
    },
    GroupNotConnected {
        sorties: Vec<SortieKeyRef>,
    },
    GroupTooWide {
        limit_m: f64,
        extent_m: f64,
    },
    GroupObliqueMixedWithNadir {
        sorties: Vec<SortieKeyRef>,
    },
}

/// `POST /sorties/judgments` body.
#[derive(Debug, Clone, serde::Deserialize, ToSchema)]
pub struct GroupJudgmentRequest {
    pub sorties: Vec<SortieKeyRef>,
}

/// One finished computation, once, for the stream message `sortie_judgment_ready`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JudgmentReady {
    pub sorties: Vec<SortieKeyRef>,
    pub input_key: String,
    pub state: ReadyState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadyState {
    Judged,
    Failed,
}

/// The running service. Cheap to clone.
#[derive(Clone)]
pub struct Judgments {
    _parts: Arc<JudgmentParts>,
}

impl Judgments {
    /// Creates the judgment tables in the cache, sets the prefetch high-water mark to the newest
    /// index stamp (a restart queues no backlog) and starts the prefetch task.
    pub async fn start(_parts: JudgmentParts) -> Result<Judgments, StoreError> {
        todo!("G6-09c: start the judgment service")
    }

    /// For `RetrievalParts::on_indexed` and `on_deleted`: runs [`Judgments::reconcile`] on the
    /// service's task.
    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        todo!("G6-09c: the wake closure")
    }

    /// What one wake does, without asking the guard: forgets every stored judgment whose members
    /// are no longer held or are stamped differently, then queues for prefetch each held sortie
    /// indexed above the high-water mark, with its root. Returns once the forgetting committed.
    pub async fn reconcile(&self) -> Result<(), StoreError> {
        todo!("G6-09c: reconcile on wake")
    }

    /// Every finished computation, on-demand or prefetched.
    pub fn ready(&self) -> broadcast::Receiver<JudgmentReady> {
        todo!("G6-09c: ready messages")
    }

    /// A sortie's judgment: stored for its current inputs, or the computation it joins or starts,
    /// waited for at most `answer_wait`.
    pub async fn sortie(&self, _key: &SortieKey) -> Result<SortieJudgmentAnswer, RecordsError> {
        todo!("G6-09c: sortie judgment")
    }

    /// A group's judgment or refusal.
    pub async fn group(
        &self,
        _sorties: &[SortieKeyRef],
    ) -> Result<GroupJudgmentAnswer, RecordsError> {
        todo!("G6-09c: group judgment")
    }

    /// Stops the prefetch task. A running computation is not stored after this returns.
    pub async fn stop(self) {
        todo!("G6-09c: stop the judgment service")
    }
}
