//! The judgment service (spec REC-13, REC-14): a sortie's or a sortie group's capture judgment,
//! kept in `sortie-cache.db` under the fingerprint of every input it read, computed once per
//! fingerprint on a bounded pool, prefetched after a retrieval while `BackgroundDefer` allows it,
//! and announced on the stream when it is ready.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU64;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use ops_api::{ArmedGuard, Sysid};
use record_api::archive::CamerasJson;
use serde::Serialize;
use serde_json::value::RawValue;
use simi_http::BoxFuture;
use simi_store::rusqlite::{OptionalExtension, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Notify, RwLock, Semaphore, broadcast, watch};
use tokio::task::JoinHandle;
use utoipa::ToSchema;

use super::adapter::{
    GroundRead, Member, Read, Source, Stored, StoredCaptures, digest, ground_bounds, material,
    read_ground,
};
use super::answer::SortieJudgment;
use super::assembly::ANALYZER;
use super::capture_geometry::judgment_frame;
use super::geometry::{GroupRefusal as GeometryRefusal, GroupUnit, group_refusal};
use super::inputs::{
    JudgmentInputs, PlanUnit, Reflight, Reflights, ReinspectionFlight, ReinspectionPlanner,
    SortieFlight, SortieRef,
};
use super::material::SortieMaterial;
use super::thresholds::{RULES, SCALE_GRADES};
use crate::RecordsError;
use crate::archive_io::{self, ContextPort};
use crate::cache::{DEFER_RECHECK, Registered, SortieCache, background_blockers};
use crate::clearance::SortieTerrain;
use crate::index::{self, Archive, DeviceId, IndexedSortie, SortieId, SortieKey, SortieKeyRef};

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
/// Sorties of one upload a sortie's own judgment reads as its battery-resume chain, earliest
/// first. A sortie later than these is judged alone (old `MAX_GROUP_SORTIES`). A group reads one
/// more than [`GROUP_MAX`], so that a longer chain is refused instead of cut.
pub const RESUME_CHAIN_MAX: usize = 6;
/// Newest sorties a retrieval scans for the ones that flew at the same time (old
/// `CONCURRENT_SCAN`).
pub const CONCURRENT_SCAN: usize = 60;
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
        static VERSION: OnceLock<String> = OnceLock::new();
        VERSION
            .get_or_init(|| {
                let rules = format!("{RULES:?}{SCALE_GRADES:?}");
                format!(
                    "{JUDGMENT_ENGINE_VERSION}/{ANALYZER}/{}",
                    digest(rules.as_bytes())
                )
            })
            .clone()
    }

    fn judge(&self, inputs: &JudgmentInputs, planner: &dyn ReinspectionPlanner) -> SortieJudgment {
        super::assembly::judge(inputs, planner)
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

/// An input a port could not read now. An answer judged without it is not stored, and no
/// reinspection mission is made from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreadInput {
    /// The upload an own sortie flew, from this GCS's mission records.
    FlownUpload,
    /// The lineage and uploads that tell a sortie's root or its reinspection flights.
    ReinspectionFlights,
    Terrain,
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
#[schema(as = JudgmentReadyState)]
pub enum ReadyState {
    Judged,
    Failed,
}

/// The running service. Cheap to clone.
#[derive(Clone)]
pub struct Judgments {
    inner: Arc<Inner>,
}

struct Inner {
    parts: JudgmentParts,
    pool: Arc<rayon::ThreadPool>,
    permits: Arc<Semaphore>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    /// Failed computations of each input key since this start, and when the last one failed.
    failures: Mutex<HashMap<String, (u32, i64)>>,
    ready: broadcast::Sender<JudgmentReady>,
    queue: Mutex<Queue>,
    /// The newest index stamp a wake has queued.
    mark: Mutex<i64>,
    /// The newest index stamp at start. Only sorties indexed above it form a concurrent group.
    start_mark: i64,
    wake: Notify,
    /// Closed by [`Judgments::stop`]: nothing is stored after.
    gate: RwLock<bool>,
    stopping: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
    runtime: tokio::runtime::Handle,
}

#[derive(Default)]
struct Queue {
    keys: VecDeque<SortieKey>,
    queued: HashSet<SortieKey>,
    /// Indexed sorties whose concurrent group is found once `keys` is empty, so that the
    /// sorties of one formation retrieved one after another make one group.
    groups: BTreeSet<SortieKey>,
    /// Concurrent groups found and not yet prefetched, each its own work behind the guard.
    together: BTreeSet<Vec<SortieKey>>,
}

/// What the prefetch task does next. Each passes the background guard before it runs.
enum Work {
    Sortie(SortieKey),
    Group(Vec<SortieKey>),
    FindGroups,
}

/// A group request after its checks.
enum GroupPlan {
    Refused(GroupRefusal),
    Stored(Answer),
    Compute(Snapshot, Vec<Read>),
}

/// A neighbour of a sortie in its vehicle's arm order, against the sortie's upload.
enum Sibling {
    Same(Box<Member>, BTreeSet<UnreadInput>),
    Other,
    /// Its upload could not be read now.
    Unknown,
    Gone,
}

/// One computation of one input key, joined by every request for it.
struct Job {
    started_at_ms: i64,
    done: watch::Sender<Option<Outcome>>,
}

#[derive(Debug, Clone)]
enum Outcome {
    Judged {
        body: Arc<str>,
        computed_at_ms: i64,
        unread: BTreeSet<UnreadInput>,
    },
    Failed {
        failed_at_ms: i64,
        retried: bool,
    },
}

/// An answer before it takes its route's shape.
enum Answer {
    Judged {
        input_key: String,
        computed_at_ms: i64,
        body: Arc<str>,
        /// Empty for a stored answer.
        unread: BTreeSet<UnreadInput>,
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

fn raw(body: &str) -> Box<RawValue> {
    RawValue::from_string(body.to_owned()).expect("a stored judgment is JSON")
}

impl From<Answer> for SortieJudgmentAnswer {
    fn from(answer: Answer) -> Self {
        match answer {
            Answer::Judged {
                input_key,
                computed_at_ms,
                body,
                ..
            } => SortieJudgmentAnswer::Judged {
                input_key,
                computed_at_ms,
                judgment: raw(&body),
            },
            Answer::Pending {
                input_key,
                started_at_ms,
            } => SortieJudgmentAnswer::Pending {
                input_key,
                started_at_ms,
            },
            Answer::Failed {
                input_key,
                failed_at_ms,
                retried,
            } => SortieJudgmentAnswer::Failed {
                input_key,
                failed_at_ms,
                retried,
            },
        }
    }
}

impl Answer {
    fn group(self, members: Vec<GroupMemberNote>) -> GroupJudgmentAnswer {
        match self {
            Answer::Judged {
                input_key,
                computed_at_ms,
                body,
                ..
            } => GroupJudgmentAnswer::Judged {
                input_key,
                computed_at_ms,
                judgment: raw(&body),
                members,
            },
            Answer::Pending {
                input_key,
                started_at_ms,
            } => GroupJudgmentAnswer::Pending {
                input_key,
                started_at_ms,
                members,
            },
            Answer::Failed {
                input_key,
                failed_at_ms,
                retried,
            } => GroupJudgmentAnswer::Failed {
                input_key,
                failed_at_ms,
                retried,
                members,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sortie,
    Group,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Sortie => "sortie",
            Kind::Group => "group",
        }
    }
}

/// Everything one judgment reads, gathered once: the key and the engine input both come from it.
#[derive(Clone)]
struct Snapshot {
    kind: Kind,
    /// The sortie the answer is for: the one asked, or the first of a group's first unit.
    judged: SortieKey,
    /// One battery-resume chain per plan unit, earlier sortie first, in unit order.
    units: Vec<Vec<Member>>,
    /// The reinspection flights it is judged with, newest first.
    flights: Vec<Member>,
    flights_total: usize,
    sources_key: String,
    /// The judged sortie's vehicle has RTK in the registry (sortie judgments only).
    rtk_registered: bool,
    /// The inputs a port could not read now.
    transient: BTreeSet<UnreadInput>,
    input_key: String,
}

impl Snapshot {
    fn unit_members(&self) -> impl Iterator<Item = &Member> {
        self.units.iter().flatten()
    }

    fn members(&self) -> impl Iterator<Item = &Member> {
        self.unit_members().chain(&self.flights)
    }

    /// What the ready message names: the sortie asked, or every sortie of the group's units.
    fn sorties(&self) -> Vec<SortieKeyRef> {
        match self.kind {
            Kind::Sortie => vec![key_ref(&self.judged)],
            Kind::Group => self
                .unit_members()
                .map(|member| key_ref(&member.held.row.key))
                .collect(),
        }
    }
}

/// The JSON a member's stored row and its membership are kept under.
fn fingerprint(fields: &serde_json::Value) -> String {
    digest(fields.to_string().as_bytes())
}

fn now_ms() -> i64 {
    crate::unix_ms(SystemTime::now())
}

fn unavailable(error: &StoreError) -> RecordsError {
    tracing::warn!(%error, "judgment store unreadable");
    RecordsError::RecordsUnavailable
}

const JUDGMENT_TABLES: &str = "CREATE TABLE IF NOT EXISTS judgments (
        input_key TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        body TEXT NOT NULL,
        bytes INTEGER NOT NULL,
        computed_at_ms INTEGER NOT NULL,
        last_read_ms INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS judgment_members (
        input_key TEXT NOT NULL,
        device_id TEXT NOT NULL,
        sortie_id TEXT NOT NULL,
        generation INTEGER NOT NULL,
        indexed_at_ms INTEGER NOT NULL,
        PRIMARY KEY (input_key, device_id, sortie_id)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS judgment_members_sortie
        ON judgment_members (device_id, sortie_id);";

impl Judgments {
    /// Creates the judgment tables in the cache, sets the prefetch high-water mark to the newest
    /// index stamp (a restart queues no backlog) and starts the prefetch task.
    pub async fn start(parts: JudgmentParts) -> Result<Judgments, StoreError> {
        parts
            .ports
            .cache
            .store()
            .write(Durability::Normal, |tx| {
                tx.execute_batch(JUDGMENT_TABLES)?;
                Ok::<_, StoreError>(())
            })
            .await?;
        let newest = parts
            .ports
            .index
            .read(|conn| Ok::<_, StoreError>(index::stamps(conn)?.into_values().max()))
            .await?;
        let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|n| format!("judgment-{n}"))
            .build()
            .map_err(|error| StoreError::Io(std::io::Error::other(error)))?;
        let (ready, _) = broadcast::channel(256);
        let inner = Arc::new(Inner {
            parts,
            pool: Arc::new(pool),
            permits: Arc::new(Semaphore::new(JUDGMENT_PERMITS as usize)),
            jobs: Mutex::default(),
            failures: Mutex::default(),
            ready,
            queue: Mutex::default(),
            mark: Mutex::new(newest.unwrap_or(i64::MIN)),
            start_mark: newest.unwrap_or(i64::MIN),
            wake: Notify::new(),
            gate: RwLock::new(true),
            stopping: watch::channel(false).0,
            task: Mutex::new(None),
            runtime: tokio::runtime::Handle::current(),
        });
        let judgments = Judgments { inner };
        judgments.forget().await?;
        let task = tokio::spawn(judgments.clone().prefetch());
        *lock(&judgments.inner.task) = Some(task);
        Ok(judgments)
    }

    /// For `RetrievalParts::on_indexed` and `on_deleted`: runs [`Judgments::reconcile`] on the
    /// service's task.
    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let inner = Arc::downgrade(&self.inner);
        let runtime = self.inner.runtime.clone();
        Arc::new(move || {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            runtime.spawn(async move {
                if let Err(error) = (Judgments { inner }).reconcile().await {
                    tracing::warn!(%error, "judgment reconcile failed");
                }
            });
        })
    }

    /// What one wake does, without asking the guard: forgets every stored judgment whose members
    /// are no longer held or are stamped differently, then queues for prefetch each held sortie
    /// indexed above the high-water mark, with its root and its concurrent group. Returns once
    /// the forgetting committed.
    pub async fn reconcile(&self) -> Result<(), StoreError> {
        self.forget().await?;
        let stamps = self.inner.parts.ports.index.read(index::stamps).await?;
        let fresh: Vec<SortieKey> = {
            let mut mark = lock(&self.inner.mark);
            let mut fresh: Vec<(i64, SortieKey)> = stamps
                .into_iter()
                .filter(|(_, stamp)| *stamp > *mark)
                .map(|(key, stamp)| (stamp, key))
                .collect();
            fresh.sort();
            if let Some((newest, _)) = fresh.last() {
                *mark = *newest;
            }
            fresh.into_iter().map(|(_, key)| key).collect()
        };
        for key in fresh {
            let root = self.inner.parts.ports.reflights.root_of(&key).await;
            lock(&self.inner.queue).groups.insert(key.clone());
            self.enqueue(key);
            if let Ok(Some(root)) = root {
                self.enqueue(root);
            }
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Every finished computation, on-demand or prefetched.
    pub fn ready(&self) -> broadcast::Receiver<JudgmentReady> {
        self.inner.ready.subscribe()
    }

    /// A sortie's judgment: stored for its current inputs, or the computation it joins or starts,
    /// waited for at most `answer_wait`.
    pub async fn sortie(&self, key: &SortieKey) -> Result<SortieJudgmentAnswer, RecordsError> {
        Ok(self.sortie_and_unread(key).await?.0)
    }

    /// [`Judgments::sortie`] for a write that acts on the answer: also the inputs a judged answer
    /// was judged without, empty when it is stored or could be.
    pub async fn sortie_and_unread(
        &self,
        key: &SortieKey,
    ) -> Result<(SortieJudgmentAnswer, BTreeSet<UnreadInput>), RecordsError> {
        let snapshot = self.sortie_snapshot(key).await?;
        let answer = self
            .answer(snapshot, None, self.inner.parts.answer_wait)
            .await?;
        let unread = match &answer {
            Answer::Judged { unread, .. } => unread.clone(),
            Answer::Pending { .. } | Answer::Failed { .. } => BTreeSet::new(),
        };
        Ok((answer.into(), unread))
    }

    /// A group's judgment or refusal.
    pub async fn group(
        &self,
        sorties: &[SortieKeyRef],
    ) -> Result<GroupJudgmentAnswer, RecordsError> {
        let (plan, members) = self.group_plan(sorties).await?;
        Ok(match plan {
            GroupPlan::Refused(refusal) => GroupJudgmentAnswer::Refused { refusal, members },
            GroupPlan::Stored(answer) => answer.group(members),
            GroupPlan::Compute(snapshot, reads) => self
                .answer(snapshot, Some(reads), self.inner.parts.answer_wait)
                .await?
                .group(members),
        })
    }

    /// A group request through its checks in order: refused, stored for its current inputs, or
    /// gathered for computing.
    async fn group_plan(
        &self,
        sorties: &[SortieKeyRef],
    ) -> Result<(GroupPlan, Vec<GroupMemberNote>), RecordsError> {
        if sorties.len() > GROUP_MAX_KEYS {
            return Err(RecordsError::SortieKeysTooMany {
                limit: GROUP_MAX_KEYS,
                count: sorties.len(),
            });
        }
        let mut chosen = BTreeSet::new();
        for named in sorties {
            let key = DeviceId::parse(&named.device_id)
                .zip(SortieId::parse(&named.sortie_id))
                .map(|(device, sortie)| SortieKey { device, sortie })
                .ok_or_else(|| RecordsError::ForSortie {
                    device_id: named.device_id.clone(),
                    sortie_id: named.sortie_id.clone(),
                    error: Box::new(RecordsError::InvalidSortieKey {
                        value: format!("{}/{}", named.device_id, named.sortie_id),
                    }),
                })?;
            chosen.insert(key);
        }
        let chosen: Vec<SortieKey> = chosen.into_iter().collect();
        let refused = |refusal, members| Ok((GroupPlan::Refused(refusal), members));
        let bare: Vec<GroupMemberNote> = chosen
            .iter()
            .map(|key| note(key, Vec::new(), Vec::new()))
            .collect();
        if chosen.len() < GROUP_MIN {
            return refused(GroupRefusal::GroupTooSmall { minimum: GROUP_MIN }, bare);
        }
        if chosen.len() > GROUP_MAX {
            let count = chosen.len();
            return refused(
                GroupRefusal::GroupTooLarge {
                    limit: GROUP_MAX,
                    count,
                },
                bare,
            );
        }

        let mut originals = Vec::new();
        let mut flights = Vec::new();
        let mut transient = BTreeSet::new();
        for key in &chosen {
            let (member, port_failed) = self
                .member(key)
                .await
                .map_err(|error| for_sortie(key, error))?;
            transient.extend(port_failed);
            if member.root.is_some() {
                flights.push(member);
            } else {
                originals.push(member);
            }
        }
        if originals.is_empty() {
            return refused(GroupRefusal::GroupTooSmall { minimum: GROUP_MIN }, bare);
        }
        let mut units: Vec<Vec<Member>> = Vec::new();
        let mut seen = HashSet::new();
        for member in originals {
            if seen.contains(&member.held.row.key) {
                continue;
            }
            let key = member.held.row.key.clone();
            let (chain, chain_transient) = self
                .resume_chain(member, GROUP_MAX + 1)
                .await
                .map_err(|error| for_sortie(&key, error))?;
            transient.extend(chain_transient);
            let fresh: Vec<Member> = chain
                .into_iter()
                .filter(|member| seen.insert(member.held.row.key.clone()))
                .collect();
            if !fresh.is_empty() {
                units.push(fresh);
            }
        }
        units.sort_by(|a, b| {
            (a[0].held.row.armed_at_ms, &a[0].held.row.key)
                .cmp(&(b[0].held.row.armed_at_ms, &b[0].held.row.key))
        });
        flights.sort_by(|a, b| {
            (b.held.row.armed_at_ms, &b.held.row.key)
                .cmp(&(a.held.row.armed_at_ms, &a.held.row.key))
        });
        let members = self.notes(&units, &chosen).await;
        let count: usize = units.iter().map(Vec::len).sum();
        if count > GROUP_MAX {
            return refused(
                GroupRefusal::GroupTooLarge {
                    limit: GROUP_MAX,
                    count,
                },
                members,
            );
        }
        let names = |member: &Member| vec![key_ref(&member.held.row.key)];
        if let Some(member) = units
            .iter()
            .flatten()
            .chain(&flights)
            .find(|member| member.archived_plan().is_none())
        {
            return refused(
                GroupRefusal::GroupMemberWithoutPlan {
                    sorties: names(member),
                },
                members,
            );
        }
        if let Some(member) = units
            .iter()
            .flatten()
            .chain(&flights)
            .find(|member| member.camera().is_none())
        {
            return refused(
                GroupRefusal::GroupMemberWithoutCamera {
                    sorties: names(member),
                },
                members,
            );
        }

        let sources_key = self.inner.parts.ports.terrain.sources_key().await;
        let flights_total = flights.len();
        let snapshot = self.snapshot(None, units, flights, flights_total, sources_key, transient);
        if let Some(answer) = self.stored(&snapshot.input_key).await? {
            return Ok((GroupPlan::Stored(answer), members));
        }
        let reads = read_materials(&snapshot)
            .await
            .ok_or(RecordsError::RecordsUnavailable)?;
        let unit_members: Vec<&Member> = snapshot.unit_members().collect();
        let unit_reads = &reads[..unit_members.len()];
        let photos: usize = reads
            .iter()
            .map(|read| read.material.shutters().len())
            .sum();
        if photos > GROUP_PHOTO_LIMIT {
            return refused(
                GroupRefusal::GroupTooManyPhotos {
                    limit: GROUP_PHOTO_LIMIT,
                    count: photos,
                },
                members,
            );
        }
        if let Some(refusal) = group_shape(&unit_members, unit_reads) {
            return refused(refusal, members);
        }
        let group_units: Vec<GroupUnit> = snapshot
            .units
            .iter()
            .map(|chain| GroupUnit {
                plan: chain[0].plan().map(|plan| plan.plan),
                camera: chain[0].camera(),
            })
            .collect();
        let frame = judgment_frame(&unit_reads[0].material);
        if let Some((refusal, index)) = group_refusal(&group_units, frame) {
            let sorties = snapshot.units[index]
                .iter()
                .map(|member| key_ref(&member.held.row.key))
                .collect();
            let refusal = match refusal {
                GeometryRefusal::GroupMemberWithoutPlan => {
                    GroupRefusal::GroupMemberWithoutPlan { sorties }
                }
                GeometryRefusal::GroupMemberWithoutCamera => {
                    GroupRefusal::GroupMemberWithoutCamera { sorties }
                }
                GeometryRefusal::GroupObliqueMixedWithNadir => {
                    GroupRefusal::GroupObliqueMixedWithNadir { sorties }
                }
            };
            return refused(refusal, members);
        }
        Ok((GroupPlan::Compute(snapshot, reads), members))
    }

    /// Stops the prefetch task. A running computation is not stored after this returns.
    pub async fn stop(self) {
        *self.inner.gate.write().await = false;
        self.inner.stopping.send_replace(true);
        self.inner.wake.notify_one();
        let task = lock(&self.inner.task).take();
        if let Some(task) = task
            && let Err(error) = task.await
        {
            tracing::error!(%error, "the judgment prefetch stopped");
        }
    }

    fn enqueue(&self, key: SortieKey) {
        let mut queue = lock(&self.inner.queue);
        if queue.queued.insert(key.clone()) {
            queue.keys.push_back(key);
        }
    }

    /// Drops every stored judgment a member of which is not held at the stamps it was judged at.
    async fn forget(&self) -> Result<(), StoreError> {
        let held: HashMap<(String, String), (i64, i64)> = self
            .inner
            .parts
            .ports
            .index
            .read(|conn| {
                let stamps = index::stamps(conn)?;
                let mut held = HashMap::new();
                for row in index::rows(conn)? {
                    if let Some(stamp) = stamps.get(&row.key) {
                        held.insert(
                            (
                                row.key.device.as_str().to_owned(),
                                row.key.sortie.as_str().to_owned(),
                            ),
                            (index::generation_column(row.generation)?, *stamp),
                        );
                    }
                }
                Ok::<_, StoreError>(held)
            })
            .await?;
        self.inner
            .parts
            .ports
            .cache
            .store()
            .write(Durability::Normal, move |tx| {
                let stale: Vec<String> = {
                    let mut statement = tx.prepare(
                        "SELECT input_key, device_id, sortie_id, generation, indexed_at_ms
                         FROM judgment_members",
                    )?;
                    let rows = statement.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    })?;
                    let mut stale = BTreeSet::new();
                    for row in rows {
                        let (key, device, sortie, generation, stamp) = row?;
                        if held.get(&(device, sortie)) != Some(&(generation, stamp)) {
                            stale.insert(key);
                        }
                    }
                    stale.into_iter().collect()
                };
                for key in &stale {
                    tx.execute("DELETE FROM judgments WHERE input_key = ?1", [key])?;
                    tx.execute("DELETE FROM judgment_members WHERE input_key = ?1", [key])?;
                }
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// One held sortie as a judgment reads it now, and the inputs a port could not read for it.
    async fn member(
        &self,
        key: &SortieKey,
    ) -> Result<(Member, BTreeSet<UnreadInput>), RecordsError> {
        let ports = &self.inner.parts.ports;
        let wanted = key.clone();
        let found = ports
            .index
            .read(move |conn| {
                let Some((held, stamp)) = index::get_stamped(conn, &wanted)? else {
                    return Ok(None);
                };
                let stored = stored_context(conn, &held)?;
                let anchors = match (
                    held.row.sysid,
                    held.row.armed_at_ms,
                    held.row.disarmed_at_ms,
                ) {
                    (Some(sysid), Some(armed), Some(disarmed)) if stored.is_none() => {
                        archive_io::window_anchors(
                            conn,
                            sysid,
                            armed.saturating_sub(archive_io::ANCHOR_READ_MARGIN_MS),
                            disarmed.saturating_add(archive_io::ANCHOR_READ_MARGIN_MS),
                        )?
                    }
                    _ => Vec::new(),
                };
                Ok::<_, StoreError>(Some((held, stamp, stored, anchors)))
            })
            .await
            .map_err(|error| unavailable(&error))?;
        let Some((held, indexed_at_ms, stored, anchors)) = found else {
            return Err(RecordsError::SortieNotHeld);
        };
        let source = match stored {
            Some(stored) => Source::Imported(stored),
            None => {
                let cameras = match held.row.sysid {
                    Some(sysid) => ports.context.cameras(sysid).await,
                    None => None,
                };
                let upload = archive_io::own_flown_upload(ports.context.as_ref(), &held.row).await;
                Source::Own {
                    cameras,
                    upload,
                    anchors,
                }
            }
        };
        let (root, port_failed) = match ports.reflights.root_of(key).await {
            Ok(root) => (root.filter(|root| root != key), BTreeSet::new()),
            Err(PortFailed) => (None, BTreeSet::from([UnreadInput::ReinspectionFlights])),
        };
        let dir = ports
            .archive
            .generation_dir(&held.row.key, held.row.generation);
        let member = Member {
            held,
            indexed_at_ms,
            dir,
            source,
            root: root.as_ref().map(sortie_ref),
        };
        Ok((member, port_failed))
    }

    async fn sortie_snapshot(&self, key: &SortieKey) -> Result<Snapshot, RecordsError> {
        let ports = &self.inner.parts.ports;
        let (member, mut transient) = self.member(key).await?;
        let (chain, chain_transient) = self.resume_chain(member, RESUME_CHAIN_MAX).await?;
        transient.extend(chain_transient);
        let mut flights = Vec::new();
        let mut flights_total = 0;
        match ports.reflights.flights_of(key).await {
            Ok(found) => {
                flights_total = found.total;
                for flight in found.judged.iter().take(REFLIGHTS_JUDGED) {
                    if flight == key {
                        continue;
                    }
                    match self.member(flight).await {
                        Ok((mut flight, port_failed)) => {
                            transient.extend(port_failed);
                            flight.root = Some(sortie_ref(key));
                            flights.push(flight);
                        }
                        Err(RecordsError::SortieNotHeld) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(PortFailed) => {
                transient.insert(UnreadInput::ReinspectionFlights);
            }
        }
        let sources_key = ports.terrain.sources_key().await;
        Ok(self.snapshot(
            Some(key.clone()),
            vec![chain],
            flights,
            flights_total,
            sources_key,
            transient,
        ))
    }

    /// The battery-resume chain `member` belongs to: the held sorties of its vehicle that flew
    /// the same upload, in arm order, at most `limit` from the first of them. Battery resume flies
    /// one upload on, so they are neighbours in the vehicle's arm order. A sortie later than
    /// `limit` of them, or one without a known upload, is a chain of one.
    async fn resume_chain(
        &self,
        member: Member,
        limit: usize,
    ) -> Result<(Vec<Member>, BTreeSet<UnreadInput>), RecordsError> {
        let (Some(upload), Some(sysid), Some(armed)) = (
            member.upload_id(),
            member.held.row.sysid,
            member.held.row.armed_at_ms,
        ) else {
            return Ok((vec![member], BTreeSet::new()));
        };
        let key = member.held.row.key.clone();
        let (before, after) = self
            .inner
            .parts
            .ports
            .index
            .read(move |conn| resume_neighbours(conn, &key, sysid, armed, limit))
            .await
            .map_err(|error| unavailable(&error))?;
        let mut transient = BTreeSet::new();
        let mut earlier = Vec::new();
        for neighbour in &before {
            match self.sibling(neighbour, upload).await? {
                Sibling::Same(sibling, port_failed) => {
                    transient.extend(port_failed);
                    earlier.push(*sibling);
                }
                Sibling::Gone => {}
                Sibling::Other => break,
                Sibling::Unknown => {
                    transient.insert(UnreadInput::FlownUpload);
                    break;
                }
            }
        }
        if earlier.len() >= limit {
            return Ok((vec![member], transient));
        }
        earlier.reverse();
        let mut chain = earlier;
        chain.push(member);
        for neighbour in &after {
            if chain.len() >= limit {
                break;
            }
            match self.sibling(neighbour, upload).await? {
                Sibling::Same(sibling, port_failed) => {
                    transient.extend(port_failed);
                    chain.push(*sibling);
                }
                Sibling::Gone => {}
                Sibling::Other => break,
                Sibling::Unknown => {
                    transient.insert(UnreadInput::FlownUpload);
                    break;
                }
            }
        }
        Ok((chain, transient))
    }

    async fn sibling(&self, key: &SortieKey, upload: i64) -> Result<Sibling, RecordsError> {
        match self.member(key).await {
            Ok((member, port_failed)) if member.upload_id() == Some(upload) => {
                Ok(Sibling::Same(Box::new(member), port_failed))
            }
            Ok((member, _)) if member.transient() => Ok(Sibling::Unknown),
            Ok(_) => Ok(Sibling::Other),
            Err(RecordsError::SortieNotHeld) => Ok(Sibling::Gone),
            Err(error) => Err(error),
        }
    }

    /// A sortie's snapshot when `judged` names it, else a group's, judged for its first unit's
    /// first sortie.
    fn snapshot(
        &self,
        judged: Option<SortieKey>,
        units: Vec<Vec<Member>>,
        flights: Vec<Member>,
        flights_total: usize,
        sources_key: String,
        mut transient: BTreeSet<UnreadInput>,
    ) -> Snapshot {
        let parts = &self.inner.parts;
        let (kind, judged) = match judged {
            Some(judged) => (Kind::Sortie, judged),
            None => (Kind::Group, units[0][0].held.row.key.clone()),
        };
        let rtk_registered = kind == Kind::Sortie
            && units
                .iter()
                .flatten()
                .find(|member| member.held.row.key == judged)
                .and_then(|member| member.held.row.sysid)
                .is_some_and(|sysid| (parts.rtk_registered)(sysid));
        let mut chains: Vec<serde_json::Value> = units
            .iter()
            .map(|chain| chain.iter().map(Member::key_fields).collect())
            .collect();
        if kind == Kind::Group {
            chains.sort_by_key(ToString::to_string);
        }
        let fields = serde_json::json!({
            "engine": parts.engine.version(),
            "planner": parts.ports.planner.version(),
            "kind": kind.as_str(),
            "judged": format!("{}/{}", judged.device.as_str(), judged.sortie.as_str()),
            "units": chains,
            "flights": flights.iter().map(Member::key_fields).collect::<Vec<_>>(),
            "flights_total": flights_total,
            "sources": sources_key,
            "rtk_registered": rtk_registered,
        });
        if units
            .iter()
            .flatten()
            .chain(&flights)
            .any(Member::transient)
        {
            transient.insert(UnreadInput::FlownUpload);
        }
        Snapshot {
            kind,
            judged,
            units,
            flights,
            flights_total,
            sources_key,
            rtk_registered,
            transient,
            input_key: fingerprint(&fields),
        }
    }

    /// The stored answer for `input_key`, read now.
    async fn stored(&self, input_key: &str) -> Result<Option<Answer>, RecordsError> {
        let key = input_key.to_owned();
        let found = self
            .inner
            .parts
            .ports
            .cache
            .store()
            .read(move |conn| {
                Ok::<_, StoreError>(
                    conn.query_row(
                        "SELECT body, computed_at_ms FROM judgments WHERE input_key = ?1",
                        [&key],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?,
                )
            })
            .await
            .map_err(|error| unavailable(&error))?;
        let Some((body, computed_at_ms)) = found else {
            return Ok(None);
        };
        let key = input_key.to_owned();
        let read = self
            .inner
            .parts
            .ports
            .cache
            .store()
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE judgments SET last_read_ms = ?2 WHERE input_key = ?1",
                    params![key, now_ms()],
                )?;
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = read {
            tracing::warn!(%error, "judgment read time not kept");
        }
        Ok(Some(Answer::Judged {
            input_key: input_key.to_owned(),
            computed_at_ms,
            body: Arc::from(body),
            unread: BTreeSet::new(),
        }))
    }

    /// The stored answer, or the computation of `snapshot` joined or started and waited for.
    async fn answer(
        &self,
        snapshot: Snapshot,
        reads: Option<Vec<Read>>,
        wait: Duration,
    ) -> Result<Answer, RecordsError> {
        let input_key = snapshot.input_key.clone();
        if let Some(answer) = self.stored(&input_key).await? {
            return Ok(answer);
        }
        let job = match self.job(snapshot, reads) {
            Ok(job) => job,
            Err(failed_at_ms) => {
                return Ok(Answer::Failed {
                    input_key,
                    failed_at_ms,
                    retried: true,
                });
            }
        };
        let mut done = job.done.subscribe();
        let finished = tokio::time::timeout(wait, done.wait_for(Option::is_some)).await;
        let outcome = match finished {
            Ok(Ok(outcome)) => outcome.clone(),
            Ok(Err(_)) => None,
            Err(_) => None,
        };
        Ok(match outcome {
            Some(Outcome::Judged {
                body,
                computed_at_ms,
                unread,
            }) => Answer::Judged {
                input_key,
                computed_at_ms,
                body,
                unread,
            },
            Some(Outcome::Failed {
                failed_at_ms,
                retried,
            }) => Answer::Failed {
                input_key,
                failed_at_ms,
                retried,
            },
            None => Answer::Pending {
                input_key,
                started_at_ms: job.started_at_ms,
            },
        })
    }

    /// The running computation of the snapshot's key, or a new one. Once the key failed
    /// [`MAX_ATTEMPTS`] times, when it last failed.
    fn job(&self, snapshot: Snapshot, reads: Option<Vec<Read>>) -> Result<Arc<Job>, i64> {
        let mut jobs = lock(&self.inner.jobs);
        if let Some(job) = jobs.get(&snapshot.input_key) {
            return Ok(Arc::clone(job));
        }
        if let Some(&(attempts, failed_at_ms)) = lock(&self.inner.failures).get(&snapshot.input_key)
            && attempts >= MAX_ATTEMPTS
        {
            return Err(failed_at_ms);
        }
        let job = Arc::new(Job {
            started_at_ms: now_ms(),
            done: watch::channel(None).0,
        });
        jobs.insert(snapshot.input_key.clone(), Arc::clone(&job));
        drop(jobs);
        let service = self.clone();
        let running = Arc::clone(&job);
        self.inner.runtime.spawn(async move {
            service.compute(snapshot, reads, running).await;
        });
        Ok(job)
    }

    async fn compute(&self, snapshot: Snapshot, reads: Option<Vec<Read>>, job: Arc<Job>) {
        let needed = match snapshot.kind {
            Kind::Sortie => 1,
            Kind::Group => JUDGMENT_PERMITS,
        };
        let permit = Arc::clone(&self.inner.permits)
            .acquire_many_owned(needed)
            .await;
        let reads = match reads {
            Some(reads) => Some(reads),
            None => read_materials(&snapshot).await,
        };
        let mut unread = snapshot.transient.clone();
        let mut body = None;
        if let Some(reads) = reads {
            let (inputs, ground_transient) = self.inputs(&snapshot, reads).await;
            if ground_transient {
                unread.insert(UnreadInput::Terrain);
            }
            let engine = Arc::clone(&self.inner.parts.engine);
            let planner = Arc::clone(&self.inner.parts.ports.planner);
            let pool = Arc::clone(&self.inner.pool);
            let judged = tokio::task::spawn_blocking(move || {
                pool.install(|| {
                    std::panic::catch_unwind(AssertUnwindSafe(|| {
                        let judgment = engine.judge(&inputs, planner.as_ref());
                        serde_json::to_string(&judgment).ok()
                    }))
                })
            })
            .await;
            if let Ok(Ok(Some(judged))) = judged {
                body = Some(Arc::<str>::from(judged));
            }
        }
        drop(permit);
        let unchanged = self.unchanged(&snapshot).await;
        let outcome = match body {
            Some(body) => {
                let computed_at_ms = now_ms();
                if unchanged && unread.is_empty() {
                    self.keep(&snapshot, &body, computed_at_ms).await;
                }
                Outcome::Judged {
                    body,
                    computed_at_ms,
                    unread,
                }
            }
            None => {
                tracing::error!(input_key = snapshot.input_key, "a judgment failed");
                let failed_at_ms = now_ms();
                let mut failures = lock(&self.inner.failures);
                let failure = failures
                    .entry(snapshot.input_key.clone())
                    .or_insert((0, failed_at_ms));
                *failure = (failure.0 + 1, failed_at_ms);
                Outcome::Failed {
                    failed_at_ms,
                    retried: failure.0 > 1,
                }
            }
        };
        lock(&self.inner.jobs).remove(&snapshot.input_key);
        let state = match outcome {
            Outcome::Judged { .. } => ReadyState::Judged,
            Outcome::Failed { .. } => ReadyState::Failed,
        };
        job.done.send_replace(Some(outcome));
        if unchanged {
            let _ = self.inner.ready.send(JudgmentReady {
                sorties: snapshot.sorties(),
                input_key: snapshot.input_key.clone(),
                state,
            });
        }
    }

    /// The engine input of `snapshot`, and whether its terrain could not be read now.
    async fn inputs(&self, snapshot: &Snapshot, reads: Vec<Read>) -> (JudgmentInputs, bool) {
        let ports = &self.inner.parts.ports;
        let mut reads = reads.into_iter();
        let unit_reads: Vec<Read> = reads
            .by_ref()
            .take(snapshot.unit_members().count())
            .collect();
        let flight_reads: Vec<Read> = reads.collect();
        let ground = read_ground(
            &ports.terrain,
            &snapshot.sources_key,
            ground_bounds(unit_reads.iter().map(|read| &read.material)),
        )
        .await;
        let mut transient = matches!(ground, GroundRead::Transient);
        let mut flights = Vec::with_capacity(flight_reads.len());
        for (member, read) in snapshot.flights.iter().zip(flight_reads) {
            let flight_ground = read_ground(
                &ports.terrain,
                &snapshot.sources_key,
                ground_bounds([&read.material]),
            )
            .await;
            transient |= matches!(flight_ground, GroundRead::Transient);
            flights.push(Reflight::Read(Box::new(ReinspectionFlight {
                sortie: member.sortie(),
                material: read.material,
                plan: member.plan(),
                camera: member.camera(),
                ground: flight_ground.surface(),
            })));
        }
        let world_capture = unit_reads.iter().any(|read| read.world_capture);
        let mut unit_reads = unit_reads.into_iter();
        let units: Vec<PlanUnit> = snapshot
            .units
            .iter()
            .map(|chain| {
                let reads: Vec<Read> = unit_reads.by_ref().take(chain.len()).collect();
                PlanUnit {
                    sorties: chain
                        .iter()
                        .zip(reads)
                        .map(|(member, read)| SortieFlight {
                            sortie: member.sortie(),
                            material: read.material,
                        })
                        .collect(),
                    plan: chain[0].plan(),
                    camera: chain[0].camera(),
                }
            })
            .collect();
        let reflights = (snapshot.flights_total > 0 || !flights.is_empty()).then(|| Reflights {
            total: snapshot.flights_total.max(flights.len()),
            flights,
        });
        let inputs = JudgmentInputs {
            sortie: sortie_ref(&snapshot.judged),
            units,
            grouped: snapshot.kind == Kind::Group,
            ground: ground.surface(),
            reinspection_layout: None,
            georeferencing: None,
            rtk_registered: snapshot.rtk_registered,
            reflights,
            world_capture,
        };
        (inputs, transient)
    }

    /// Whether every member is still held at the stamps the snapshot read, under the same
    /// terrain sources.
    async fn unchanged(&self, snapshot: &Snapshot) -> bool {
        let ports = &self.inner.parts.ports;
        let seen: Vec<(SortieKey, NonZeroU64, i64)> = snapshot
            .members()
            .map(|m| {
                (
                    m.held.row.key.clone(),
                    m.held.row.generation,
                    m.indexed_at_ms,
                )
            })
            .collect();
        let held = ports
            .index
            .read(move |conn| {
                for (key, generation, stamp) in &seen {
                    match index::get_stamped(conn, key)? {
                        Some((held, now))
                            if held.row.generation == *generation && now == *stamp => {}
                        _ => return Ok(false),
                    }
                }
                Ok::<_, StoreError>(true)
            })
            .await
            .unwrap_or(false);
        held && ports.terrain.sources_key().await == snapshot.sources_key
    }

    /// Stores an answer with its members, unless it is too large or the service stopped, then
    /// evicts the least recently read beyond the budget.
    async fn keep(&self, snapshot: &Snapshot, body: &Arc<str>, computed_at_ms: i64) {
        let bytes = body.len() as u64;
        if bytes > STORED_BODY_MAX {
            return;
        }
        let gate = self.inner.gate.read().await;
        if !*gate {
            return;
        }
        let members: Vec<(String, String, NonZeroU64, i64)> = snapshot
            .members()
            .map(|m| {
                (
                    m.held.row.key.device.as_str().to_owned(),
                    m.held.row.key.sortie.as_str().to_owned(),
                    m.held.row.generation,
                    m.indexed_at_ms,
                )
            })
            .collect();
        let (input_key, kind, body) = (
            snapshot.input_key.clone(),
            snapshot.kind.as_str(),
            body.to_string(),
        );
        let kept = self
            .inner
            .parts
            .ports
            .cache
            .store()
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO judgments
                     (input_key, kind, body, bytes, computed_at_ms, last_read_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![input_key, kind, body, bytes as i64, computed_at_ms],
                )?;
                tx.execute(
                    "DELETE FROM judgment_members WHERE input_key = ?1",
                    [&input_key],
                )?;
                for (device, sortie, generation, stamp) in &members {
                    tx.execute(
                        "INSERT OR REPLACE INTO judgment_members
                         (input_key, device_id, sortie_id, generation, indexed_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            input_key,
                            device,
                            sortie,
                            index::generation_column(*generation)?,
                            stamp
                        ],
                    )?;
                }
                evict(tx, &input_key)
            })
            .await;
        drop(gate);
        if let Err(error) = kept {
            tracing::warn!(%error, "judgment not stored");
        }
    }

    /// Notes of the chosen sorties of the group's units: the resume siblings the server added
    /// to each, and which of its reinspection flights the request left out.
    async fn notes(&self, units: &[Vec<Member>], chosen: &[SortieKey]) -> Vec<GroupMemberNote> {
        let mut notes = Vec::new();
        for chain in units {
            let expanded: Vec<String> = chain
                .iter()
                .map(|member| &member.held.row.key)
                .filter(|key| !chosen.contains(key))
                .map(|key| key.sortie.as_str().to_owned())
                .collect();
            for member in chain
                .iter()
                .filter(|member| chosen.contains(&member.held.row.key))
            {
                let key = &member.held.row.key;
                let outside = match self.inner.parts.ports.reflights.flights_of(key).await {
                    Ok(found) => found
                        .judged
                        .iter()
                        .filter(|flight| !chosen.contains(flight))
                        .map(|flight| flight.sortie.as_str().to_owned())
                        .collect(),
                    Err(PortFailed) => Vec::new(),
                };
                notes.push(note(key, expanded.clone(), outside));
            }
        }
        notes
    }

    /// Prefetches queued work one item at a time, each only while the background guard allows it.
    async fn prefetch(self) {
        let mut stopping = self.inner.stopping.subscribe();
        loop {
            if *stopping.borrow() {
                return;
            }
            let work = {
                let queue = lock(&self.inner.queue);
                if let Some(next) = queue.keys.front() {
                    Some(Work::Sortie(next.clone()))
                } else if let Some(group) = queue.together.first() {
                    Some(Work::Group(group.clone()))
                } else {
                    (!queue.groups.is_empty()).then_some(Work::FindGroups)
                }
            };
            let Some(work) = work else {
                tokio::select! {
                    () = self.inner.wake.notified() => {}
                    _ = stopping.changed() => {}
                }
                continue;
            };
            let ports = &self.inner.parts.ports;
            if !background_blockers(&ports.guard, &ports.registered).is_empty() {
                tokio::select! {
                    () = tokio::time::sleep(self.inner.parts.defer_recheck) => {}
                    () = self.inner.wake.notified() => {}
                    _ = stopping.changed() => {}
                }
                continue;
            }
            match work {
                Work::Sortie(next) => {
                    {
                        let mut queue = lock(&self.inner.queue);
                        queue.keys.pop_front();
                        queue.queued.remove(&next);
                    }
                    tokio::select! {
                        () = self.prefetch_one(&next) => {}
                        _ = stopping.changed() => return,
                    }
                }
                Work::Group(together) => {
                    lock(&self.inner.queue).together.remove(&together);
                    tokio::select! {
                        () = self.prefetch_group(&together) => {}
                        _ = stopping.changed() => return,
                    }
                }
                Work::FindGroups => {
                    let fresh = std::mem::take(&mut lock(&self.inner.queue).groups);
                    let found = tokio::select! {
                        found = self.concurrent_groups(&fresh) => found,
                        _ = stopping.changed() => return,
                    };
                    lock(&self.inner.queue).together.extend(found);
                }
            }
        }
    }

    /// The old `concurrent_group_refs`: each sortie's group is the sorties among the
    /// [`CONCURRENT_SCAN`] newest whose armed windows overlap its own, a formation that flew
    /// together. Only sorties indexed since start count, as a start queues no backlog. Each
    /// distinct group of two or more is found once.
    async fn concurrent_groups(&self, fresh: &BTreeSet<SortieKey>) -> BTreeSet<Vec<SortieKey>> {
        let start_mark = self.inner.start_mark;
        let recent = self
            .inner
            .parts
            .ports
            .index
            .read(move |conn| recent_windows(conn, start_mark))
            .await;
        let recent = match recent {
            Ok(recent) => recent,
            Err(error) => {
                tracing::warn!(%error, "concurrent groups not prefetched");
                return BTreeSet::new();
            }
        };
        let mut groups = BTreeSet::new();
        for key in fresh {
            let Some((_, armed, disarmed)) = recent.iter().find(|(held, ..)| held == key) else {
                continue;
            };
            let together: Vec<SortieKey> = recent
                .iter()
                .filter(|(_, a, d)| a < disarmed && armed < d)
                .map(|(held, ..)| held.clone())
                .collect();
            if together.len() >= GROUP_MIN {
                groups.insert(together);
            }
        }
        groups
    }

    /// Judges one concurrent group once, unless it is stored; a refused one is skipped.
    async fn prefetch_group(&self, together: &[SortieKey]) {
        let refs: Vec<SortieKeyRef> = together.iter().map(key_ref).collect();
        match self.group_plan(&refs).await {
            Ok((GroupPlan::Compute(snapshot, reads), _)) => {
                if let Ok(job) = self.job(snapshot, Some(reads)) {
                    let mut done = job.done.subscribe();
                    let _ = done.wait_for(Option::is_some).await;
                }
            }
            Ok((GroupPlan::Stored(_), _)) => {}
            Ok((GroupPlan::Refused(refusal), _)) => {
                tracing::info!(?refusal, "a concurrent group is not prefetched");
            }
            Err(error) => tracing::warn!(?error, "a concurrent group is not prefetched"),
        }
    }

    async fn prefetch_one(&self, key: &SortieKey) {
        let snapshot = match self.sortie_snapshot(key).await {
            Ok(snapshot) => snapshot,
            Err(RecordsError::SortieNotHeld) => return,
            Err(error) => {
                tracing::warn!(?error, sortie = %key.sortie, "prefetch skipped");
                return;
            }
        };
        match self.stored(&snapshot.input_key).await {
            Ok(None) => {}
            Ok(Some(_)) => return,
            Err(_) => return,
        }
        let Ok(job) = self.job(snapshot, None) else {
            return;
        };
        let mut done = job.done.subscribe();
        let _ = done.wait_for(Option::is_some).await;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sortie_ref(key: &SortieKey) -> SortieRef {
    SortieRef {
        device_id: key.device.as_str().to_owned(),
        sortie_id: key.sortie.as_str().to_owned(),
    }
}

fn key_ref(key: &SortieKey) -> SortieKeyRef {
    SortieKeyRef {
        device_id: key.device.as_str().to_owned(),
        sortie_id: key.sortie.as_str().to_owned(),
    }
}

fn note(key: &SortieKey, expanded: Vec<String>, outside: Vec<String>) -> GroupMemberNote {
    GroupMemberNote {
        device_id: key.device.as_str().to_owned(),
        sortie_id: key.sortie.as_str().to_owned(),
        expanded_sortie_ids: expanded,
        reinspection_flights_not_in_group: outside,
    }
}

fn for_sortie(key: &SortieKey, error: RecordsError) -> RecordsError {
    RecordsError::ForSortie {
        device_id: key.device.as_str().to_owned(),
        sortie_id: key.sortie.as_str().to_owned(),
        error: Box::new(error),
    }
}

/// The sorties of `key`'s vehicle on its device next to it in arm order (ties by sortie id):
/// up to `limit` before it, newest first, and `limit - 1` after it, oldest first.
fn resume_neighbours(
    conn: &simi_store::rusqlite::Connection,
    key: &SortieKey,
    sysid: Sysid,
    armed_at_ms: i64,
    limit: usize,
) -> Result<(Vec<SortieKey>, Vec<SortieKey>), StoreError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let side = |sql: &str, limit: i64| -> Result<Vec<SortieKey>, StoreError> {
        let mut statement = conn.prepare(sql)?;
        let ids = statement.query_map(
            params![
                key.device.as_str(),
                sysid.get(),
                armed_at_ms,
                key.sortie.as_str(),
                limit
            ],
            |row| row.get::<_, String>(0),
        )?;
        let mut keys = Vec::new();
        for id in ids {
            if let Some(sortie) = SortieId::parse(&id?) {
                keys.push(SortieKey {
                    device: key.device.clone(),
                    sortie,
                });
            }
        }
        Ok(keys)
    };
    let before = side(
        "SELECT sortie_id FROM sorties
         WHERE device_id = ?1 AND sysid = ?2 AND (armed_at_ms, sortie_id) < (?3, ?4)
         ORDER BY armed_at_ms DESC, sortie_id DESC LIMIT ?5",
        limit,
    )?;
    let after = side(
        "SELECT sortie_id FROM sorties
         WHERE device_id = ?1 AND sysid = ?2 AND (armed_at_ms, sortie_id) > (?3, ?4)
         ORDER BY armed_at_ms, sortie_id LIMIT ?5",
        limit.saturating_sub(1),
    )?;
    Ok((before, after))
}

/// The armed windows of the [`CONCURRENT_SCAN`] newest held sorties indexed above `mark`, by
/// arm time.
fn recent_windows(
    conn: &simi_store::rusqlite::Connection,
    mark: i64,
) -> Result<Vec<(SortieKey, i64, i64)>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT device_id, sortie_id, armed_at_ms, disarmed_at_ms FROM sorties
         WHERE indexed_at_ms > ?1 AND armed_at_ms IS NOT NULL AND disarmed_at_ms IS NOT NULL
         ORDER BY armed_at_ms DESC, device_id DESC, sortie_id DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(
        params![mark, i64::try_from(CONCURRENT_SCAN).unwrap_or(i64::MAX)],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let mut windows = Vec::new();
    for row in rows {
        let (device, sortie, armed, disarmed) = row?;
        if let Some((device, sortie)) = DeviceId::parse(&device).zip(SortieId::parse(&sortie)) {
            windows.push((SortieKey { device, sortie }, armed, disarmed));
        }
    }
    Ok(windows)
}

/// Every member's material, read on a blocking thread, units first.
async fn read_materials(snapshot: &Snapshot) -> Option<Vec<Read>> {
    let members: Vec<Member> = snapshot.members().cloned().collect();
    match tokio::task::spawn_blocking(move || members.iter().map(material).collect()).await {
        Ok(reads) => Some(reads),
        Err(error) => {
            tracing::error!(%error, "sortie material unread");
            None
        }
    }
}

/// What an import kept for a sortie at its held generation, read so that a value that does not
/// parse is unknown instead of an error.
fn stored_context(
    conn: &simi_store::rusqlite::Connection,
    held: &IndexedSortie,
) -> Result<Option<Stored>, StoreError> {
    let row = conn
        .query_row(
            "SELECT cameras, flown_plan, captures FROM sortie_context
             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
            params![
                held.row.key.device.as_str(),
                held.row.key.sortie.as_str(),
                index::generation_column(held.row.generation)?
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((cameras, plan, captures)) = row else {
        return Ok(None);
    };
    let cameras = cameras
        .as_deref()
        .and_then(|text| serde_json::from_str::<CamerasJson>(text).ok())
        .map(|cameras| cameras.cameras)
        .filter(|cameras| !cameras.is_empty());
    Ok(Some(Stored {
        cameras,
        plan: plan
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok()),
        plan_digest: plan.as_deref().map(|text| digest(text.as_bytes())),
        captures_digest: captures.as_deref().map(|text| digest(text.as_bytes())),
        captures: StoredCaptures::parse(captures.as_deref()),
    }))
}

/// Drops the least recently read rows, never `kept`, while the bodies pass the budget.
fn evict(tx: &simi_store::rusqlite::Transaction<'_>, kept: &str) -> Result<(), StoreError> {
    let mut total: i64 =
        tx.query_row("SELECT COALESCE(SUM(bytes), 0) FROM judgments", [], |row| {
            row.get(0)
        })?;
    while total > CACHE_BODY_BUDGET as i64 {
        let oldest: Option<(String, i64)> = tx
            .query_row(
                "SELECT input_key, bytes FROM judgments WHERE input_key != ?1
                 ORDER BY last_read_ms, input_key LIMIT 1",
                [kept],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((key, bytes)) = oldest else {
            break;
        };
        tx.execute("DELETE FROM judgments WHERE input_key = ?1", [&key])?;
        tx.execute("DELETE FROM judgment_members WHERE input_key = ?1", [&key])?;
        total -= bytes;
    }
    Ok(())
}

/// Lat/lon box of a sortie's path.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    south: f64,
    west: f64,
    north: f64,
    east: f64,
}

impl Bounds {
    fn of(material: &SortieMaterial) -> Option<Bounds> {
        let (first, rest) = material.path.split_first()?;
        let mut bounds = Bounds {
            south: first.lat,
            west: first.lon,
            north: first.lat,
            east: first.lon,
        };
        for p in rest {
            bounds = bounds.union(Bounds {
                south: p.lat,
                west: p.lon,
                north: p.lat,
                east: p.lon,
            });
        }
        Some(bounds)
    }

    fn union(self, other: Bounds) -> Bounds {
        Bounds {
            south: self.south.min(other.south),
            west: self.west.min(other.west),
            north: self.north.max(other.north),
            east: self.east.max(other.east),
        }
    }

    fn diagonal_m(self) -> f64 {
        let scale = M_PER_DEG_LAT * ((self.south + self.north) / 2.0).to_radians().cos();
        ((self.north - self.south) * M_PER_DEG_LAT).hypot((self.east - self.west) * scale)
    }

    /// The nearest distance between two boxes, 0 when they overlap.
    fn gap_m(self, other: Bounds) -> f64 {
        let mean_lat = (self.south.max(other.south) + self.north.min(other.north)) / 2.0;
        let north =
            (self.south.max(other.south) - self.north.min(other.north)).max(0.0) * M_PER_DEG_LAT;
        let east = (self.west.max(other.west) - self.east.min(other.east)).max(0.0)
            * M_PER_DEG_LAT
            * mean_lat.to_radians().cos();
        north.hypot(east)
    }
}

const M_PER_DEG_LAT: f64 = 111_320.0;

/// The old `_refuse_shape`: path boxes chained by [`GROUP_CHAIN_M`] into one, and the whole
/// diagonal inside [`GROUP_EXTENT_LIMIT_M`].
fn group_shape(units: &[&Member], reads: &[Read]) -> Option<GroupRefusal> {
    let boxes: Vec<Option<Bounds>> = reads
        .iter()
        .map(|read| Bounds::of(&read.material))
        .collect();
    let n = boxes.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..n {
        for j in i + 1..n {
            if let (Some(a), Some(b)) = (boxes[i], boxes[j])
                && a.gap_m(b) <= GROUP_CHAIN_M
            {
                let (ri, rj) = (root(&mut parent, i), root(&mut parent, j));
                parent[rj] = ri;
            }
        }
    }
    let mut clusters: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let r = root(&mut parent, i);
        clusters.entry(r).or_default().push(i);
    }
    if clusters.len() > 1 {
        let biggest = clusters
            .values()
            .max_by(|a, b| a.len().cmp(&b.len()).then(b[0].cmp(&a[0])))
            .cloned()
            .unwrap_or_default();
        let sorties = (0..n)
            .filter(|i| !biggest.contains(i))
            .map(|i| key_ref(&units[i].held.row.key))
            .collect();
        return Some(GroupRefusal::GroupNotConnected { sorties });
    }
    let whole = boxes.iter().flatten().copied().reduce(Bounds::union)?;
    let extent_m = whole.diagonal_m();
    (extent_m > GROUP_EXTENT_LIMIT_M).then(|| GroupRefusal::GroupTooWide {
        limit_m: GROUP_EXTENT_LIMIT_M,
        extent_m: extent_m.round(),
    })
}
