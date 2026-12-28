//! Retrieving sorties from a vehicle's companion into the archive (spec REC-17, REC-18), at the
//! appendix B site `FlightLogRetrieval` under the `GroundRetrieval` policy.
//!
//! A job names one sortie at one generation and the files it fetches, as the vehicle listed them
//! when the job started. Each file comes in ranged chunks into a partial file named after its path
//! and sha256, so a job that stopped resumes from the first byte it lacks, and a file the vehicle
//! changed never resumes from the old bytes. A file whose sha256 matches waits in the job's partial
//! directory until every file of the job matches. Only then does one transaction write the job's
//! `verified` transition and the sortie's index row, moving the files into the generation's archive
//! directory as its last step. Until that commit the index, and so every listing, says the sortie is
//! not held at that generation.
//!
//! A move never replaces a file the index names with other bytes: a new generation goes into its
//! own directory. After the commit only directories the job has evidence for are removed: the
//! generation the index named before, and the generation of the open job its start superseded.
//! Any other unnamed generation may be restored data, so it waits for a person. A crash between the
//! moves and the commit leaves only files the index does not name, and [`Retrievals::open`] removes
//! every generation directory and partial directory that neither the index nor an open job names,
//! and empty sortie and device directories. While the restore marker exists (or cannot be read) no
//! automatic path removes a generation directory: the commit keeps the superseded job's, and the
//! sweep removes only partial and empty directories. Windows folds ASCII case in paths, so both
//! sweeps keep a generation that any key differing only in case names, and a start is refused while
//! such a key holds a slot.
//!
//! The guard is asked before the job starts, which refuses, and before each chunk, which pauses the
//! job as `paused_armed`. A person resumes a job by starting the sortie again, which makes it theirs.
//! The auto watcher resumes only its own landing jobs, and only those a retry can cure.
//!
//! A person's pause asks the task that runs the job to stop at its next file or chunk boundary,
//! abandoning a chunk in flight, and writes `paused` only under the sortie's slot once the task left
//! it. The partial files stay for the start that resumes the job.
//!
//! A sortie's slot is held from the start's first write until its task ends, by a [`SlotGuard`]
//! that frees it on every exit: a return, an error, a panic and a dropped future. A release and a
//! deletion take the same slot, so no two of them run on one sortie at once.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use ops_api::{
    ArmedGuard, BlockReason, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet, VehicleOrigin,
    VehicleStates,
};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use utoipa::{IntoParams, ToSchema};

use crate::index::{
    self, Archive, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey,
};
use crate::listing::{CompanionListing, CompanionSortiesPort, ListingError, OfferedSortie};
use crate::release::CompanionReleasePort;
use crate::{RecordOrigin, RecordsError, page_limit, unix_ms};

mod book;
pub(crate) mod fetch;
mod jobs;
#[cfg(test)]
mod late_end_tests;

use book::{Book, Change, Epoch};
use fetch::{Attempt, Ended, file_len, part_name, remove_dir_if_present, run, space, staged_name};
use jobs::{load, open_job, plan_job, prune, resumes, select};

/// The bytes asked for in one ranged request, as the old GCS asked.
pub const CHUNK_BYTES: u64 = 1024 * 1024;
/// Where unverified and not yet published files wait, under the archive root, one directory per
/// job id. A dot keeps it apart from every device directory.
pub const PARTIAL_DIR: &str = ".partial";

const START: EventKind = EventKind::setting("records.retrieval_start");
const CANCEL: EventKind = EventKind::setting("records.retrieval_cancel");
const PAUSE: EventKind = EventKind::setting("records.retrieval_pause");

/// Ranged reads of the files a companion lists, as the assembly reaches them.
pub trait CompanionFilesPort: Send + Sync + 'static {
    /// `chunk.len` bytes of the file from `chunk.offset`, or fewer at its end. The answer must be
    /// for the file the listing named: the same sha256 and size.
    fn fetch(
        &self,
        sysid: Sysid,
        chunk: ChunkRequest,
    ) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRequest {
    pub device: DeviceId,
    pub sortie: SortieId,
    pub path: String,
    pub offset: u64,
    pub len: u64,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkError {
    /// No connection, or no answer in time.
    Unreachable,
    /// The TLS pin failed: not the paired device.
    ResponseForged,
    /// Another device is paired for the sysid now.
    DeviceChanged,
    /// The companion answered with another status.
    CompanionFailed { status: u16 },
    /// The vehicle serves other bytes for the file than it listed: another size or sha256.
    SortieChanged,
    /// The answer was not the range asked for.
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalState {
    Running,
    /// The guard blocked between chunks. A person resumes it.
    PausedArmed,
    /// A person paused it. A start resumes it; no automatic start does.
    Paused,
    /// Stopped by a restart or a lost companion. A person resumes it.
    Interrupted,
    /// Stopped for a reason a retry may not cure. A person may still resume it.
    Failed,
    Verified,
    Cancelled,
    /// A start for a newer generation of the sortie replaced it.
    Superseded,
}

impl RetrievalState {
    const ALL: [RetrievalState; 8] = [
        RetrievalState::Running,
        RetrievalState::PausedArmed,
        RetrievalState::Paused,
        RetrievalState::Interrupted,
        RetrievalState::Failed,
        RetrievalState::Verified,
        RetrievalState::Cancelled,
        RetrievalState::Superseded,
    ];

    fn as_str(self) -> &'static str {
        match self {
            RetrievalState::Running => "running",
            RetrievalState::PausedArmed => "paused_armed",
            RetrievalState::Paused => "paused",
            RetrievalState::Interrupted => "interrupted",
            RetrievalState::Failed => "failed",
            RetrievalState::Verified => "verified",
            RetrievalState::Cancelled => "cancelled",
            RetrievalState::Superseded => "superseded",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// It stopped short of verified, and a start may resume it.
    pub(crate) fn is_stopped(self) -> bool {
        matches!(self, RetrievalState::Interrupted | RetrievalState::Failed)
    }

    /// A person can still resume it, so it holds the sortie's one open slot.
    fn is_open(self) -> bool {
        matches!(
            self,
            RetrievalState::Running
                | RetrievalState::PausedArmed
                | RetrievalState::Paused
                | RetrievalState::Interrupted
                | RetrievalState::Failed
        )
    }
}

pub(crate) const OPEN_STATES: &str =
    "('running', 'paused_armed', 'paused', 'interrupted', 'failed')";

/// Why a job is not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalReason {
    GcsRestarted,
    CompanionUnreachable,
    ResponseForged,
    DeviceChanged,
    CompanionFailed,
    /// The vehicle's files changed since the job started. Start the sortie again.
    SortieChanged,
    /// A chunk was not the range asked for.
    ChunkInvalid,
    /// The bytes received do not hash to the listed sha256. They were thrown away.
    HashMismatch,
    /// The archive could not be written, or the verified job could not be indexed.
    ArchiveWriteFailed,
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
    NewerGeneration,
    /// The job's task ended without writing its state: it panicked, its last write failed, or
    /// its start was dropped. A start resumes it.
    TaskFailed,
    /// A listing that read no longer offers the sortie of this landing job.
    NotOnVehicle,
    /// An admin deleted the sortie from the archive while this job was open.
    SortieDeleted,
}

impl RetrievalReason {
    const ALL: [RetrievalReason; 17] = [
        RetrievalReason::GcsRestarted,
        RetrievalReason::CompanionUnreachable,
        RetrievalReason::ResponseForged,
        RetrievalReason::DeviceChanged,
        RetrievalReason::CompanionFailed,
        RetrievalReason::SortieChanged,
        RetrievalReason::ChunkInvalid,
        RetrievalReason::HashMismatch,
        RetrievalReason::ArchiveWriteFailed,
        RetrievalReason::Armed,
        RetrievalReason::ArmedUnknown,
        RetrievalReason::Stale,
        RetrievalReason::LinkLost,
        RetrievalReason::NewerGeneration,
        RetrievalReason::TaskFailed,
        RetrievalReason::NotOnVehicle,
        RetrievalReason::SortieDeleted,
    ];

    fn as_str(self) -> &'static str {
        match self {
            RetrievalReason::GcsRestarted => "gcs_restarted",
            RetrievalReason::CompanionUnreachable => "companion_unreachable",
            RetrievalReason::ResponseForged => "response_forged",
            RetrievalReason::DeviceChanged => "device_changed",
            RetrievalReason::CompanionFailed => "companion_failed",
            RetrievalReason::SortieChanged => "sortie_changed",
            RetrievalReason::ChunkInvalid => "chunk_invalid",
            RetrievalReason::HashMismatch => "hash_mismatch",
            RetrievalReason::ArchiveWriteFailed => "archive_write_failed",
            RetrievalReason::Armed => "armed",
            RetrievalReason::ArmedUnknown => "armed_unknown",
            RetrievalReason::Stale => "stale",
            RetrievalReason::LinkLost => "link_lost",
            RetrievalReason::NewerGeneration => "newer_generation",
            RetrievalReason::TaskFailed => "task_failed",
            RetrievalReason::NotOnVehicle => "not_on_vehicle",
            RetrievalReason::SortieDeleted => "sortie_deleted",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == text)
    }

    fn of_block(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => RetrievalReason::Armed,
            BlockReason::ArmedUnknown => RetrievalReason::ArmedUnknown,
            BlockReason::Stale => RetrievalReason::Stale,
            BlockReason::LinkLost => RetrievalReason::LinkLost,
        }
    }
}

/// Who started a job. A person's start, widen or resume makes it `manual` for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalTrigger {
    Manual,
    /// The auto watcher, after a landing.
    Landing,
    /// The field analyser (G6-20), for the photos of a landed world capture.
    FieldAnalysis,
}

impl RetrievalTrigger {
    fn as_str(self) -> &'static str {
        match self {
            RetrievalTrigger::Manual => "manual",
            RetrievalTrigger::Landing => "landing",
            RetrievalTrigger::FieldAnalysis => "field_analysis",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [
            RetrievalTrigger::Manual,
            RetrievalTrigger::Landing,
            RetrievalTrigger::FieldAnalysis,
        ]
        .into_iter()
        .find(|trigger| trigger.as_str() == text)
    }

    /// A start no person made: it never takes a sortie a person owns, and resumes only what a
    /// retry may cure.
    fn is_automatic(self) -> bool {
        matches!(
            self,
            RetrievalTrigger::Landing | RetrievalTrigger::FieldAnalysis
        )
    }
}

/// A retrieval job as the routes and the stream show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RetrievalJob {
    /// Never given to another job, also after this one is pruned.
    pub id: i64,
    pub trigger: RetrievalTrigger,
    pub sysid: u8,
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub state: RetrievalState,
    pub reason: Option<RetrievalReason>,
    /// How many files it fetches.
    pub file_count: usize,
    pub total_bytes: u64,
    /// Bytes on the GCS so far, verified or not. Equal to `total_bytes` does not mean verified;
    /// only `state: verified` does.
    pub received_bytes: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Every job this process moved, by id, for the app stream.
pub type RetrievalBook = BTreeMap<i64, RetrievalJob>;

/// What [`Retrievals::open`] needs.
pub struct RetrievalParts {
    /// `gcs.db` with `ops_records::MIGRATIONS` applied.
    pub store: Store,
    pub archive: Archive,
    pub guard: ArmedGuard,
    /// Where a vehicle's origin, real or sim, is read when its job starts.
    pub vehicles: Arc<dyn VehicleStates>,
    pub listings: Arc<dyn CompanionSortiesPort>,
    pub files: Arc<dyn CompanionFilesPort>,
    /// The companion's release call.
    pub releases: Arc<dyn CompanionReleasePort>,
    /// Called after a sortie is indexed, as to wake the cache filler.
    pub on_indexed: Arc<dyn Fn() + Send + Sync>,
    /// Called after a deletion committed, as to wake the cache filler.
    pub on_deleted: Arc<dyn Fn() + Send + Sync>,
    /// [`CHUNK_BYTES`], or smaller in tests.
    pub chunk_bytes: u64,
}

/// The retrieval jobs and their running tasks. Cheap to clone.
#[derive(Clone)]
pub struct Retrievals {
    inner: Arc<Inner>,
}

struct Inner {
    parts: RetrievalParts,
    book: Book,
    slots: Mutex<Slots>,
    tokens: AtomicU64,
    /// Test only: holds the next job task between its end write and its end publish.
    #[cfg(test)]
    end_hold: Mutex<Option<late_end_tests::EndHold>>,
    /// Test only: notified once a guard dropped while its thread panicked handled the book.
    #[cfg(test)]
    panic_handled: tokio::sync::Notify,
}

/// Every held sortie slot. No code holds its lock across `tokio::spawn`, an abort or a guard drop.
/// Only [`Inner::name_job`] updates the book under it; the book never takes this lock.
#[derive(Default)]
struct Slots {
    /// Set by [`Retrievals::stop`]: no slot is reserved after it.
    closed: bool,
    map: HashMap<SortieKey, Running>,
}

/// A sortie's slot, taken before its job is written so a cancel or a second start finds it.
struct Running {
    holder: SlotHolder,
    /// The reservation's own token, so a guard frees only its own entry.
    token: u64,
    /// The job and the book epoch of its attempt. `None` until the job is written, and always for a
    /// release.
    job: Option<(i64, Epoch)>,
    /// The id of a job a person cancelled while it held the slot, `0` for none. A job stops only
    /// on its own id, so a job planned after the cancel never inherits it.
    cancelled: Arc<AtomicI64>,
    /// A person's pause of the job this reservation's task runs. A later reservation never shares it.
    pause: PauseRequest,
    /// Dropped with the entry, which tells a waiting pause that the slot is free.
    left: watch::Sender<()>,
    task: Option<JoinHandle<()>>,
}

/// A person's request that a task stop its job at the next file or chunk boundary.
#[derive(Clone)]
pub(super) struct PauseRequest(Arc<watch::Sender<bool>>);

impl PauseRequest {
    fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }

    fn request(&self) {
        self.0.send_replace(true);
    }

    pub(super) fn is_requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the pause is requested.
    pub(super) async fn requested(&self) {
        let _ = self.0.subscribe().wait_for(|requested| *requested).await;
    }
}

/// What a pause found in the sortie's slots.
enum PauseSlot {
    /// The pause holds the slot.
    Taken(SlotGuard),
    /// A task runs the job under the attempt `epoch`. It was asked to stop; `left` closes when its
    /// entry leaves the slots.
    Stopping {
        left: watch::Receiver<()>,
        epoch: Epoch,
    },
}

/// What holds a sortie's slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotHolder {
    Retrieval,
    Release,
    Deletion,
    /// An export stream, from before its manifest until it ends, drops or stalls.
    Export,
    /// An import's commit of the sortie.
    Import,
}

/// Why [`Inner::reserve`] refused. `Held(Retrieval)` answers `retrieval_in_progress`,
/// `Held(Release)` `release_in_progress`, `Held(Deletion)` `sortie_deletion_in_progress`,
/// `Held(Export)` `sortie_export_in_progress`, `Held(Import)` `sortie_import_in_progress`, `Closed`
/// `internal_error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    Held(SlotHolder),
    /// [`Retrievals::stop`] ran.
    Closed,
}

impl From<Refused> for RecordsError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Held(SlotHolder::Retrieval) => RecordsError::RetrievalInProgress,
            Refused::Held(SlotHolder::Release) => RecordsError::ReleaseInProgress,
            Refused::Held(SlotHolder::Deletion) => RecordsError::SortieDeletionInProgress,
            Refused::Held(SlotHolder::Export) => RecordsError::SortieExportInProgress,
            Refused::Held(SlotHolder::Import) => RecordsError::SortieImportInProgress,
            Refused::Closed => RecordsError::Storage,
        }
    }
}

/// A sortie's slot, held from `reserve` until it drops. It frees only the entry with its token.
/// Dropped while its thread panics, it shows its job `interrupted` (`task_failed`).
pub(crate) struct SlotGuard {
    inner: Arc<Inner>,
    key: SortieKey,
    token: u64,
    /// The job and the book epoch of the attempt the guard's task runs.
    attempt: Option<(i64, Epoch)>,
    cancelled: Arc<AtomicI64>,
    pause: PauseRequest,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        {
            let mut slots = self.inner.lock_slots();
            if slots
                .map
                .get(&self.key)
                .is_some_and(|running| running.token == self.token)
            {
                slots.map.remove(&self.key);
            }
        }
        if std::thread::panicking()
            && let Some((id, epoch)) = self.attempt
        {
            self.inner.book.change(epoch, Change::Panicked { id });
            #[cfg(test)]
            self.inner.panic_handled.notify_one();
        }
    }
}

/// Who starts a job. A person's start is audited and makes the job `manual`. A landing start is not
/// audited, never takes a sortie a person owns, and resumes only what a retry can cure.
#[derive(Debug, Clone)]
pub(crate) enum Starter {
    Person(Actor),
    /// Set once the watcher is stopping: a start it is in the middle of spawns no task.
    Landing {
        stopping: Arc<AtomicBool>,
    },
    /// The field analyser, under the landing rules. Set once it is stopping, as for a landing.
    Field {
        stopping: Arc<AtomicBool>,
    },
}

impl Starter {
    fn stopping(&self) -> bool {
        match self {
            Starter::Person(_) => false,
            Starter::Landing { stopping } | Starter::Field { stopping } => {
                stopping.load(Ordering::SeqCst)
            }
        }
    }
}

/// What a start did.
#[derive(Debug)]
pub(crate) enum Taken {
    Job(RetrievalJob),
    /// A landing start found a sortie a person started, widened or cancelled.
    PersonOwned,
    /// A landing start found its open job of this generation stopped for a reason a retry does not
    /// cure. A person looks at it.
    NotResumable,
    /// The watcher stopped while this landing start was under way. No task runs the job; its row
    /// resumes at the next start.
    Stopped,
}

/// Why the auto watcher closes one of its own landing jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LandingClose {
    /// The vehicle lists a newer generation whose judgment files the archive already holds.
    NewerGeneration,
    /// A listing that read no longer offers the sortie.
    NotOnVehicle,
}

/// An open landing job, as the auto watcher sees it before it takes a listing.
#[derive(Debug, Clone)]
pub(crate) struct OpenLandingJob {
    pub(crate) id: i64,
    pub(crate) sortie: SortieId,
    pub(crate) generation: NonZeroU64,
    pub(crate) running: bool,
}

/// A job as stored.
#[derive(Debug, Clone)]
struct Job {
    id: i64,
    trigger: RetrievalTrigger,
    key: SortieKey,
    sysid: Sysid,
    generation: NonZeroU64,
    origin: RecordOrigin,
    armed_at_ms: Option<i64>,
    disarmed_at_ms: Option<i64>,
    end: EndReason,
    holding: Holding,
    files: Vec<SortieFile>,
    total_bytes: u64,
    received_bytes: u64,
    state: RetrievalState,
    reason: Option<RetrievalReason>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl Job {
    fn view(&self) -> RetrievalJob {
        RetrievalJob {
            id: self.id,
            trigger: self.trigger,
            sysid: self.sysid.get(),
            device_id: self.key.device.to_string(),
            sortie_id: self.key.sortie.to_string(),
            generation: self.generation.get(),
            state: self.state,
            reason: self.reason,
            file_count: self.files.len(),
            total_bytes: self.total_bytes,
            received_bytes: self.received_bytes,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }

    fn index_entry(&self) -> IndexedSortie {
        IndexedSortie {
            row: SortieIndexRow {
                key: self.key.clone(),
                generation: self.generation,
                origin: self.origin,
                sysid: Some(self.sysid),
                armed_at_ms: self.armed_at_ms,
                disarmed_at_ms: self.disarmed_at_ms,
                end: self.end,
                holding: self.holding,
                archive: index::ArchiveState::Ok,
            },
            files: self.files.clone(),
        }
    }
}

/// How a run of a job ended short of verified.
enum Stop {
    /// A person cancelled it. The cancel already wrote the state.
    Cancelled,
    /// A person paused it. The pause writes the state once the task left the slot.
    Paused,
    At(RetrievalState, RetrievalReason),
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        tracing::error!(%error, "sortie archive write failed");
        Stop::At(RetrievalState::Failed, RetrievalReason::ArchiveWriteFailed)
    }
}

impl Stop {
    /// A landing job whose vehicle files changed is replaced by the next landing check, not failed.
    fn of_chunk(error: ChunkError, trigger: RetrievalTrigger) -> Self {
        let (state, reason) = match error {
            ChunkError::Unreachable => (
                RetrievalState::Interrupted,
                RetrievalReason::CompanionUnreachable,
            ),
            ChunkError::ResponseForged => (RetrievalState::Failed, RetrievalReason::ResponseForged),
            ChunkError::DeviceChanged => (RetrievalState::Failed, RetrievalReason::DeviceChanged),
            ChunkError::CompanionFailed { .. } => {
                (RetrievalState::Failed, RetrievalReason::CompanionFailed)
            }
            ChunkError::SortieChanged => match trigger {
                RetrievalTrigger::Manual => {
                    (RetrievalState::Failed, RetrievalReason::SortieChanged)
                }
                RetrievalTrigger::Landing | RetrievalTrigger::FieldAnalysis => {
                    (RetrievalState::Superseded, RetrievalReason::SortieChanged)
                }
            },
            ChunkError::Invalid => (RetrievalState::Failed, RetrievalReason::ChunkInvalid),
        };
        Stop::At(state, reason)
    }
}

/// `POST /vehicles/{sysid}/retrievals`. No `files` means every file the vehicle lists.
#[derive(Debug, Deserialize, ToSchema)]
pub struct StartRetrieval {
    pub sortie_id: String,
    pub files: Option<Vec<String>>,
}

impl Retrievals {
    /// Jobs that were running when the GCS stopped become `interrupted` (`gcs_restarted`), and
    /// release attempts still `pending` become `unknown` (`gcs_restarted`): their DELETE may have
    /// left. Every partial directory of a job that is not open is removed, and, unless the restore
    /// marker exists, every generation directory the index and the open jobs do not name. Empty
    /// sortie and device directories go either way.
    pub async fn open(parts: RetrievalParts) -> Result<Self, StoreError> {
        let now = unix_ms(SystemTime::now());
        let (held, open) = parts
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE retrieval_jobs SET state = 'interrupted', reason = 'gcs_restarted',
                         updated_at_ms = ?1 WHERE state = 'running'",
                    [now],
                )?;
                tx.execute(
                    "UPDATE sortie_releases SET state = 'unknown', reason = 'gcs_restarted'
                         WHERE state = 'pending'",
                    [],
                )?;
                prune(tx, now)?;
                Ok::<_, StoreError>((index::rows(tx)?, jobs::open_jobs(tx)?))
            })
            .await?;
        let mut kept: HashSet<(SortieKey, NonZeroU64)> = held
            .into_iter()
            .map(|row| (row.key, row.generation))
            .collect();
        let mut open_ids = HashSet::new();
        for job in open {
            open_ids.insert(job.id);
            kept.insert((job.key, job.generation));
        }
        let root = parts.archive.root().to_owned();
        let restored = parts.archive.restored();
        let _ = tokio::task::spawn_blocking(move || {
            sweep_partials(&root.join(PARTIAL_DIR), &open_ids);
            if !restored {
                sweep_archive(&root, &kept);
            }
            sweep_empty(&root);
        })
        .await;
        Ok(Self {
            inner: Arc::new(Inner {
                parts,
                book: Book::new(),
                slots: Mutex::new(Slots::default()),
                tokens: AtomicU64::new(1),
                #[cfg(test)]
                end_hold: Mutex::new(None),
                #[cfg(test)]
                panic_handled: tokio::sync::Notify::new(),
            }),
        })
    }

    /// The jobs this process moved, after each move and each chunk.
    pub fn subscribe(&self) -> watch::Receiver<RetrievalBook> {
        self.inner.book.subscribe()
    }

    /// Stops every running task, job and release alike, where it is, and refuses every later
    /// reservation. A job stays `running` in the store until the next [`Retrievals::open`] marks it
    /// `interrupted`; a release attempt stays `pending` until it marks it `unknown`.
    pub async fn stop(&self) {
        let running: Vec<Running> = {
            let mut slots = self.inner.lock_slots();
            slots.closed = true;
            slots.map.drain().map(|(_, running)| running).collect()
        };
        for task in running.into_iter().filter_map(|running| running.task) {
            task.abort();
            let _ = task.await;
        }
    }

    async fn start(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: StartRetrieval,
    ) -> Result<RetrievalJob, RecordsError> {
        let parts = &self.inner.parts;
        blocked(&parts.guard, sysid)?;
        let CompanionListing::Paired { device, listing } = parts.listings.list(sysid).await else {
            return Err(RecordsError::DeviceNotPaired);
        };
        let listing = listing.map_err(|error| match error {
            ListingError::Unreachable => RecordsError::CompanionUnreachable,
            _ => RecordsError::CompanionListingFailed,
        })?;
        let sortie = SortieId::parse(&request.sortie_id).ok_or(RecordsError::SortieNotOnVehicle)?;
        let offer = listing
            .sorties
            .into_iter()
            .find(|offer| offer.sortie == sortie)
            .ok_or(RecordsError::SortieNotOnVehicle)?;
        let chosen = chosen_files(&offer, request.files.as_deref())?;
        match self
            .start_offer(
                &Starter::Person(actor.clone()),
                sysid,
                device,
                offer,
                chosen,
            )
            .await?
        {
            Taken::Job(job) => Ok(job),
            Taken::PersonOwned | Taken::NotResumable | Taken::Stopped => Err(RecordsError::Storage),
        }
    }

    /// Starts or resumes the job for `chosen` files of a listed sortie in the sortie's slot.
    pub(crate) async fn start_offer(
        &self,
        starter: &Starter,
        sysid: Sysid,
        device: DeviceId,
        offer: OfferedSortie,
        chosen: Vec<SortieFile>,
    ) -> Result<Taken, RecordsError> {
        let key = SortieKey {
            device,
            sortie: offer.sortie.clone(),
        };
        let guard = self.inner.reserve(&key, SlotHolder::Retrieval)?;
        match self.write_start(starter, sysid, key, offer, chosen).await? {
            // No task runs the job, so it shows as `GET /retrievals` shows a `running` row without
            // a slot, over any late end of an earlier attempt.
            Planned::Job { job, .. } if starter.stopping() => {
                let mut view = job.view();
                view.state = RetrievalState::Interrupted;
                view.reason = Some(RetrievalReason::TaskFailed);
                self.inner.book.replace(view);
                Ok(Taken::Stopped)
            }
            Planned::Job { job, superseded } => Ok(Taken::Job(self.spawn(job, guard, superseded))),
            Planned::PersonOwned => Ok(Taken::PersonOwned),
            Planned::NotResumable => Ok(Taken::NotResumable),
        }
    }

    async fn write_start(
        &self,
        starter: &Starter,
        sysid: Sysid,
        key: SortieKey,
        offer: OfferedSortie,
        chosen: Vec<SortieFile>,
    ) -> Result<Planned, RecordsError> {
        let parts = &self.inner.parts;
        self.check_space(&key, &offer, &chosen).await?;
        let origin = match parts
            .vehicles
            .snapshot(sysid)
            .map(|vehicle| vehicle.origin.clone())
        {
            Some(VehicleOrigin::Sim { .. }) => RecordOrigin::Sim,
            _ => RecordOrigin::Real,
        };
        // Asked again right before the write: the companion round trip took time.
        blocked(&parts.guard, sysid)?;
        let starter = starter.clone();
        let now = unix_ms(SystemTime::now());
        let planned = parts
            .store
            .write(Durability::Normal, move |tx| {
                let trigger = match starter {
                    Starter::Person(_) => RetrievalTrigger::Manual,
                    Starter::Landing { .. } => RetrievalTrigger::Landing,
                    Starter::Field { .. } => RetrievalTrigger::FieldAnalysis,
                };
                let plan = plan_job(tx, &key, sysid, origin, trigger, &offer, &chosen, now)?;
                if let (Starter::Person(actor), Plan::Job { job, .. }) = (&starter, &plan) {
                    record_audit(
                        tx,
                        actor,
                        START,
                        &format!("vehicle:{}", sysid.get()),
                        &serde_json::json!({
                            "sysid": sysid.get(),
                            "device_id": job.key.device.as_str(),
                            "sortie_id": job.key.sortie.as_str(),
                            "job_id": job.id,
                            "generation": job.generation.get(),
                            "files": job.files.len(),
                        }),
                    )
                    .map_err(StoreError::from)?;
                }
                Ok::<_, RecordsError>(plan)
            })
            .await?;
        match planned {
            Plan::Job { job, superseded } => {
                // This start holds the sortie's slot, so no task writes the superseded job's files.
                if let Some((old, _)) = superseded {
                    let staging = self.inner.staging(old);
                    let _ =
                        tokio::task::spawn_blocking(move || remove_dir_if_present(&staging)).await;
                }
                Ok(Planned::Job {
                    job,
                    superseded: superseded.map(|(_, generation)| generation),
                })
            }
            Plan::PersonOwned => Ok(Planned::PersonOwned),
            Plan::NotResumable => Ok(Planned::NotResumable),
        }
    }

    /// Refuses a start that would not fit in the archive's free space. A file counts as held when
    /// the index names it at this generation with its sha256, or the open job this start resumes
    /// has it staged or partly fetched. A job the start supersedes loses its partial files. Free
    /// space that cannot be read does not refuse.
    async fn check_space(
        &self,
        key: &SortieKey,
        offer: &OfferedSortie,
        chosen: &[SortieFile],
    ) -> Result<(), RecordsError> {
        let generation = offer.generation;
        let found = key.clone();
        let (held, open) = self
            .inner
            .parts
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((index::get(conn, &found)?, open_job(conn, &found)?))
            })
            .await?;
        let indexed: HashSet<(String, String)> = held
            .filter(|held| held.row.generation == generation)
            .map(|held| {
                held.files
                    .into_iter()
                    .map(|file| (file.path, file.sha256))
                    .collect()
            })
            .unwrap_or_default();
        let staging = open
            .filter(|job| resumes(job, offer))
            .map(|job| self.inner.staging(job.id));
        let generation_dir = self.inner.parts.archive.generation_dir(key, generation);
        let root = self.inner.parts.archive.root().to_owned();
        let chosen = chosen.to_vec();
        let (needed, free) = tokio::task::spawn_blocking(move || {
            let needed: u64 = chosen
                .iter()
                .map(|file| {
                    let archived = indexed.contains(&(file.path.clone(), file.sha256.clone()))
                        && file_len(&generation_dir.join(&file.path)) == Some(file.bytes);
                    let staged = || {
                        let staging = staging.as_ref()?;
                        file_len(&staging.join(staged_name(file)))
                            .or_else(|| file_len(&staging.join(part_name(file))))
                    };
                    let held = if archived {
                        file.bytes
                    } else {
                        staged().unwrap_or(0)
                    };
                    file.bytes.saturating_sub(held)
                })
                .sum();
            (needed, space(&root).map(|(free, _)| free))
        })
        .await
        .map_err(|_| RecordsError::Storage)?;
        match free {
            Some(free) if free < needed => Err(RecordsError::StorageInsufficient { needed, free }),
            _ => Ok(()),
        }
    }

    async fn cancel(&self, actor: &Actor, id: i64) -> Result<RetrievalJob, RecordsError> {
        let actor = actor.clone();
        let now = unix_ms(SystemTime::now());
        let job = self
            .inner
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                let mut job = load(tx, id)?.ok_or(RecordsError::UnknownRetrieval)?;
                if !job.state.is_open() {
                    return Err(RecordsError::RetrievalFinished);
                }
                tx.execute(
                    &format!(
                        "UPDATE retrieval_jobs SET state = 'cancelled', reason = NULL,
                             updated_at_ms = ?2 WHERE id = ?1 AND state IN {OPEN_STATES}"
                    ),
                    params![id, now],
                )
                .map_err(StoreError::from)?;
                prune(tx, now)?;
                record_audit(
                    tx,
                    &actor,
                    CANCEL,
                    &format!("vehicle:{}", job.sysid.get()),
                    &serde_json::json!({
                        "sysid": job.sysid.get(),
                        "device_id": job.key.device.as_str(),
                        "sortie_id": job.key.sortie.as_str(),
                        "job_id": id,
                    }),
                )
                .map_err(StoreError::from)?;
                job.state = RetrievalState::Cancelled;
                job.reason = None;
                job.updated_at_ms = now;
                Ok::<_, RecordsError>(job)
            })
            .await?;
        // A task running this job stops at its next chunk, removes its partial files itself and
        // publishes the cancel as its end, so the cancel is part of that attempt.
        let attempt = match self.inner.lock_slots().map.get(&job.key) {
            Some(running) => {
                running.cancelled.store(id, Ordering::SeqCst);
                running
                    .job
                    .and_then(|(job, epoch)| (job == id).then_some(epoch))
            }
            None => None,
        };
        if attempt.is_none() {
            let staging = self.inner.staging(id);
            let _ = tokio::task::spawn_blocking(move || remove_dir_if_present(&staging)).await;
        }
        let mut view = job.view();
        if let Some(live) = self.inner.book.borrow().get(&id) {
            view.received_bytes = live.received_bytes;
        }
        match attempt {
            Some(epoch) => {
                self.inner
                    .book
                    .change(epoch, Change::Cancelled(view.clone()));
            }
            // No task holds the job: an attempt that already stored its end publishes nothing
            // over the cancel.
            None => {
                self.inner.book.replace(view.clone());
            }
        }
        Ok(view)
    }

    /// Pauses an open job under the sortie's slot. A task that runs the job is asked to stop at
    /// its next boundary, and the pause takes the slot once the task left it. The stored row goes
    /// to the book before the slot is freed, so a start right after shows over it.
    async fn pause(&self, actor: &Actor, id: i64) -> Result<RetrievalJob, RecordsError> {
        let store = &self.inner.parts.store;
        let job = store
            .read(move |conn| load(conn, id))
            .await?
            .ok_or(RecordsError::UnknownRetrieval)?;
        if !job.state.is_open() {
            return Err(RecordsError::RetrievalFinished);
        }
        let (guard, stopped) = match self.inner.reserve_for_pause(&job.key, id)? {
            PauseSlot::Taken(guard) => (guard, None),
            PauseSlot::Stopping { mut left, epoch } => {
                while left.changed().await.is_ok() {}
                match self.inner.reserve(&job.key, SlotHolder::Retrieval) {
                    Ok(guard) => (guard, Some(epoch)),
                    Err(refused) => {
                        self.inner.stopped_unpaused(id, epoch).await;
                        return Err(refused.into());
                    }
                }
            }
        };
        let live = self
            .inner
            .book
            .borrow()
            .get(&id)
            .map(|job| job.received_bytes);
        let actor = actor.clone();
        let now = unix_ms(SystemTime::now());
        let paused = store
            .write(Durability::Normal, move |tx| {
                let job = load(tx, id)?.ok_or(RecordsError::UnknownRetrieval)?;
                if !job.state.is_open() {
                    return Err(RecordsError::RetrievalFinished);
                }
                if job.state == RetrievalState::Paused {
                    return Ok(job.view());
                }
                tx.execute(
                    "UPDATE retrieval_jobs SET state = 'paused', reason = NULL, trigger = 'manual',
                         received_bytes = ?2, updated_at_ms = ?3 WHERE id = ?1",
                    params![id, jobs::to_i64(live.unwrap_or(job.received_bytes)), now],
                )
                .map_err(StoreError::from)?;
                record_audit(
                    tx,
                    &actor,
                    PAUSE,
                    &format!("vehicle:{}", job.sysid.get()),
                    &serde_json::json!({
                        "sysid": job.sysid.get(),
                        "device_id": job.key.device.as_str(),
                        "sortie_id": job.key.sortie.as_str(),
                        "job_id": id,
                    }),
                )
                .map_err(StoreError::from)?;
                Ok(load(tx, id)?.ok_or(RecordsError::Storage)?.view())
            })
            .await;
        match paused {
            Ok(view) => {
                self.inner.book.replace(view.clone());
                drop(guard);
                Ok(view)
            }
            Err(error) => {
                if let Some(epoch) = stopped {
                    self.inner.stopped_unpaused(id, epoch).await;
                }
                drop(guard);
                Err(error)
            }
        }
    }

    async fn list(&self, query: RetrievalQuery) -> Result<RetrievalPage, RecordsError> {
        let limit = page_limit(query.limit);
        let state = match query.state.as_deref() {
            Some(text) => Some(RetrievalState::parse(text).ok_or(RecordsError::InvalidQuery)?),
            None => None,
        };
        let mut jobs = self
            .inner
            .parts
            .store
            .read(move |conn| select(conn, query.sysid, state, query.before, limit))
            .await?;
        let mut held = self.inner.held_keys();
        let unheld: Vec<i64> = jobs
            .iter()
            .filter(|job| job.state == RetrievalState::Running && !held.contains(&job.key))
            .map(|job| job.id)
            .collect();
        if !unheld.is_empty() {
            // A job's last write frees its slot before it commits, so these rows are read again
            // through the writer, after any write in flight.
            let settled = self
                .inner
                .parts
                .store
                .write(Durability::Normal, move |tx| {
                    unheld
                        .iter()
                        .map(|id| load(tx, *id))
                        .collect::<Result<Vec<_>, StoreError>>()
                })
                .await?;
            for job in settled.into_iter().flatten() {
                if let Some(listed) = jobs.iter_mut().find(|listed| listed.id == job.id) {
                    *listed = job;
                }
            }
            held = self.inner.held_keys();
        }
        let book = self.inner.book.borrow();
        let jobs: Vec<RetrievalJob> = jobs
            .iter()
            .map(|job| {
                let mut view = job.view();
                if job.state != RetrievalState::Running {
                    return view;
                }
                if !held.contains(&job.key) {
                    // A running row whose sortie holds no slot has no task: it panicked, its last
                    // write failed, or its start was dropped. A start resumes it.
                    view.state = RetrievalState::Interrupted;
                    view.reason = Some(RetrievalReason::TaskFailed);
                } else if let Some(live) = book.get(&job.id) {
                    view.received_bytes = live.received_bytes;
                }
                view
            })
            .collect();
        drop(book);
        let next_before = (jobs.len() == limit as usize)
            .then(|| jobs.last().map(|job| job.id))
            .flatten();
        Ok(RetrievalPage { jobs, next_before })
    }

    async fn usage(&self) -> Result<ArchiveUsage, RecordsError> {
        let held_bytes = self.inner.parts.store.read(index::held_bytes).await?;
        let root = self.inner.parts.archive.root().to_owned();
        let space = tokio::task::spawn_blocking(move || space(&root))
            .await
            .map_err(|_| RecordsError::Storage)?;
        Ok(ArchiveUsage {
            held_bytes,
            free_bytes: space.map(|(free, _)| free),
            total_bytes: space.map(|(_, total)| total),
        })
    }

    /// The open landing jobs of the device's sorties.
    pub(crate) async fn open_landing_jobs(
        &self,
        device: &DeviceId,
    ) -> Result<Vec<OpenLandingJob>, StoreError> {
        let device = device.clone();
        let jobs = self
            .inner
            .parts
            .store
            .read(move |conn| jobs::open_landing_jobs(conn, &device))
            .await?;
        Ok(jobs
            .into_iter()
            .map(|job| OpenLandingJob {
                id: job.id,
                sortie: job.key.sortie,
                generation: job.generation,
                running: job.state == RetrievalState::Running,
            })
            .collect())
    }

    /// Closes the sortie's landing job `id` as `superseded` in the sortie's slot, then removes its
    /// partial files. A manual job, a job no longer open and a sortie a person owns are left as
    /// they are.
    pub(crate) async fn close_landing(
        &self,
        key: &SortieKey,
        id: i64,
        why: LandingClose,
    ) -> Result<(), RecordsError> {
        let guard = self.inner.reserve(key, SlotHolder::Retrieval)?;
        let reason = match why {
            LandingClose::NewerGeneration => RetrievalReason::NewerGeneration,
            LandingClose::NotOnVehicle => RetrievalReason::NotOnVehicle,
        };
        let now = unix_ms(SystemTime::now());
        let found = key.clone();
        let closed = self
            .inner
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                jobs::close_landing(tx, &found, id, reason, now)
            })
            .await?;
        if let Some(job) = closed {
            let staging = self.inner.staging(job.id);
            let _ = tokio::task::spawn_blocking(move || remove_dir_if_present(&staging)).await;
            drop(guard);
            self.inner.book.replace(job.view());
        }
        Ok(())
    }

    /// What the jobs were opened with: the store, the archive, the guard and the companion ports.
    pub(crate) fn parts(&self) -> &RetrievalParts {
        &self.inner.parts
    }

    /// Takes the sortie's slot, as a start does, for another holder such as a release.
    pub(crate) fn reserve(
        &self,
        key: &SortieKey,
        holder: SlotHolder,
    ) -> Result<SlotGuard, Refused> {
        self.inner.reserve(key, holder)
    }

    /// Cancels every open job of the sortie in the deletion's transaction, and returns them as the
    /// book should show them.
    pub(crate) fn cancel_for_deletion(
        tx: &simi_store::rusqlite::Transaction<'_>,
        key: &SortieKey,
        now: i64,
    ) -> Result<Vec<RetrievalJob>, StoreError> {
        Ok(jobs::cancel_for_deletion(tx, key, now)?
            .iter()
            .map(Job::view)
            .collect())
    }

    /// Shows jobs that no task holds as the store holds them now, as after a deletion cancelled
    /// them.
    pub(crate) fn publish(&self, jobs: Vec<RetrievalJob>) {
        for job in jobs {
            self.inner.book.replace(job);
        }
    }

    /// A job's partial directory.
    pub(crate) fn staging(&self, job: i64) -> PathBuf {
        self.inner.staging(job)
    }

    /// Runs `work` in its own task, which owns the slot `guard` holds. `stop()` aborts it like a
    /// job's task. `work` drops the guard when it no longer needs the slot.
    pub(crate) fn spawn_holding<F, Fut>(&self, guard: SlotGuard, work: F)
    where
        F: FnOnce(SlotGuard) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (key, token) = (guard.key.clone(), guard.token);
        let task = tokio::spawn(work(guard));
        self.inner.attach(&key, token, task);
    }

    /// Starts the job's task, which owns the sortie's slot from here on. The task frees the slot
    /// with the write that stores how the job ended, so a client that reads the end can start
    /// again. The attempt's progress and end land in the book only while no later view of the job
    /// was published.
    fn spawn(
        &self,
        job: Job,
        mut guard: SlotGuard,
        superseded: Option<NonZeroU64>,
    ) -> RetrievalJob {
        let (id, view) = (job.id, job.view());
        let (key, token) = (guard.key.clone(), guard.token);
        let epoch = self.inner.name_job(&key, token, view.clone());
        guard.attempt = Some((id, epoch));
        let inner = Arc::clone(&self.inner);
        let task = tokio::spawn(async move {
            let attempt = Attempt {
                epoch,
                cancelled: Arc::clone(&guard.cancelled),
                pause: guard.pause.clone(),
            };
            let fallback = job.view();
            let view = match run(&inner, job, &attempt, guard, superseded).await {
                Ended::Stored(view) => view,
                Ended::Unsaved => inner.unsaved_end(fallback).await,
                // The pause writes the job and publishes it.
                Ended::Paused => return,
            };
            #[cfg(test)]
            let published = inner.hold_end().await;
            inner.book.change(epoch, Change::End(view));
            #[cfg(test)]
            if let Some(published) = published {
                let _ = published.send(());
            }
        });
        self.inner.attach(&key, token, task);
        view
    }
}

/// What a start's transaction did, before its task is spawned. `superseded` is the generation of
/// the open job the start replaced, which its commit may remove.
enum Planned {
    Job {
        job: Job,
        superseded: Option<NonZeroU64>,
    },
    PersonOwned,
    NotResumable,
}

/// What [`plan_job`] decided.
enum Plan {
    Job {
        job: Job,
        superseded: Option<(i64, NonZeroU64)>,
    },
    PersonOwned,
    NotResumable,
}

impl Inner {
    /// Takes the sortie's slot for `holder` under a fresh token, or refuses while a sortie that
    /// shares its directory is held, or after [`Retrievals::stop`].
    pub(crate) fn reserve(
        self: &Arc<Self>,
        key: &SortieKey,
        holder: SlotHolder,
    ) -> Result<SlotGuard, Refused> {
        let mut slots = self.lock_slots();
        self.take(&mut slots, key, holder)
    }

    /// For a pause of job `id`: asks the task that runs it to stop, or takes the sortie's slot when
    /// no task does.
    fn reserve_for_pause(self: &Arc<Self>, key: &SortieKey, id: i64) -> Result<PauseSlot, Refused> {
        let mut slots = self.lock_slots();
        if !slots.closed
            && let Some((running, epoch)) = slots.map.values().find_map(|running| {
                let (job, epoch) = running.job?;
                (running.holder == SlotHolder::Retrieval && job == id).then_some((running, epoch))
            })
        {
            running.pause.request();
            return Ok(PauseSlot::Stopping {
                left: running.left.subscribe(),
                epoch,
            });
        }
        self.take(&mut slots, key, SlotHolder::Retrieval)
            .map(PauseSlot::Taken)
    }

    fn take(
        self: &Arc<Self>,
        slots: &mut Slots,
        key: &SortieKey,
        holder: SlotHolder,
    ) -> Result<SlotGuard, Refused> {
        if slots.closed {
            return Err(Refused::Closed);
        }
        if let Some((_, running)) = slots
            .map
            .iter()
            .find(|(held, _)| held.shares_directory(key))
        {
            return Err(Refused::Held(running.holder));
        }
        let cancelled = Arc::new(AtomicI64::new(0));
        let pause = PauseRequest::new();
        let token = self.tokens.fetch_add(1, Ordering::Relaxed);
        slots.map.insert(
            key.clone(),
            Running {
                holder,
                token,
                job: None,
                cancelled: Arc::clone(&cancelled),
                pause: pause.clone(),
                left: watch::channel(()).0,
                task: None,
            },
        );
        Ok(SlotGuard {
            inner: Arc::clone(self),
            key: key.clone(),
            token,
            attempt: None,
            cancelled,
            pause,
        })
    }

    /// Names the job on the slot entry with `token` before its task runs, so a cancel in between
    /// leaves the partial files to the task, and publishes the attempt under a fresh epoch it
    /// returns. Both happen in one hold of the slots lock, so a cancel that finds the job finds its
    /// attempt's epoch.
    fn name_job(&self, key: &SortieKey, token: u64, view: RetrievalJob) -> Epoch {
        let mut slots = self.lock_slots();
        let id = view.id;
        let epoch = self.book.replace(view);
        if let Some(running) = slots
            .map
            .get_mut(key)
            .filter(|running| running.token == token)
        {
            running.job = Some((id, epoch));
        }
        epoch
    }

    /// Attaches a spawned task's handle to the slot entry with `token`. It never inserts: with no
    /// such entry the task already freed its slot, or `stop()` drained it and the task is aborted.
    pub(crate) fn attach(&self, key: &SortieKey, token: u64, task: JoinHandle<()>) {
        let orphan = {
            let mut slots = self.lock_slots();
            let closed = slots.closed;
            match slots
                .map
                .get_mut(key)
                .filter(|running| running.token == token)
            {
                Some(running) => {
                    running.task = Some(task);
                    None
                }
                None => closed.then_some(task),
            }
        };
        if let Some(task) = orphan {
            task.abort();
        }
    }

    /// How a job whose task could not write its end shows: as the store holds it when a cancel
    /// moved it, otherwise `interrupted` (`task_failed`), which a start resumes.
    async fn unsaved_end(&self, mut view: RetrievalJob) -> RetrievalJob {
        let id = view.id;
        if let Ok(Some(job)) = self.parts.store.read(move |conn| load(conn, id)).await
            && job.state == RetrievalState::Cancelled
        {
            return job.view();
        }
        if let Some(live) = self.book.borrow().get(&id) {
            view.received_bytes = live.received_bytes;
        }
        view.state = RetrievalState::Interrupted;
        view.reason = Some(RetrievalReason::TaskFailed);
        view
    }

    /// Shows a job whose task a pause stopped, when the pause then wrote nothing, as a running row
    /// with no task shows: `interrupted` (`task_failed`). Only while it is still stored `running`
    /// and under the stopped attempt's epoch, so a task's own end or a later view stands.
    async fn stopped_unpaused(&self, id: i64, epoch: Epoch) {
        let Ok(Some(job)) = self.parts.store.read(move |conn| load(conn, id)).await else {
            return;
        };
        if job.state != RetrievalState::Running {
            return;
        }
        let mut view = job.view();
        if let Some(live) = self.book.borrow().get(&id) {
            view.received_bytes = live.received_bytes;
        }
        view.state = RetrievalState::Interrupted;
        view.reason = Some(RetrievalReason::TaskFailed);
        self.book.change(epoch, Change::End(view));
    }

    /// Test only: waits while a test holds this end publish, and hands back where to say it ran.
    #[cfg(test)]
    async fn hold_end(&self) -> Option<tokio::sync::oneshot::Sender<()>> {
        let hold = self
            .end_hold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let _ = hold.reached.send(());
        let _ = hold.release.await;
        Some(hold.published)
    }

    fn held_keys(&self) -> HashSet<SortieKey> {
        self.lock_slots().map.keys().cloned().collect()
    }

    /// How many sortie slots are held.
    #[cfg(test)]
    fn slot_entries(&self) -> usize {
        self.lock_slots().map.len()
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn staging(&self, job: i64) -> PathBuf {
        self.parts
            .archive
            .root()
            .join(PARTIAL_DIR)
            .join(job.to_string())
    }
}

/// `Err` with the first blocked vehicle's reason when the guard refuses.
fn blocked(guard: &ArmedGuard, sysid: Sysid) -> Result<(), RecordsError> {
    match guard.check(
        GuardSite::FlightLogRetrieval,
        &GuardScope::Vehicles(SysidSet::one(sysid)),
    ) {
        GuardDecision::Clear => Ok(()),
        GuardDecision::Blocked(blockers) => Err(RecordsError::VehicleArmed {
            reason: blockers[0].reason,
        }),
    }
}

/// The offered files a start asked for, in path order.
pub(crate) fn chosen_files(
    offer: &OfferedSortie,
    asked: Option<&[String]>,
) -> Result<Vec<SortieFile>, RecordsError> {
    let mut chosen: Vec<SortieFile> = match asked {
        None => offer.files.clone(),
        Some([]) => return Err(RecordsError::NoFilesChosen),
        Some(paths) => paths
            .iter()
            .map(|path| {
                offer
                    .files
                    .iter()
                    .find(|file| &file.path == path)
                    .cloned()
                    .ok_or(RecordsError::UnknownSortieFile)
            })
            .collect::<Result<_, _>>()?,
    };
    chosen.sort_by(|a, b| a.path.cmp(&b.path));
    chosen.dedup_by(|a, b| a.path == b.path);
    if let Err(error) = index::check_files(&chosen) {
        tracing::error!(%error, "listed sortie files are not archivable");
        return Err(RecordsError::CompanionListingFailed);
    }
    Ok(chosen)
}

/// Removes every directory under `partial` that is not an open job's.
fn sweep_partials(partial: &Path, open: &HashSet<i64>) {
    let Ok(entries) = std::fs::read_dir(partial) else {
        return;
    };
    for entry in entries.flatten() {
        let keep = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i64>().ok())
            .is_some_and(|id| open.contains(&id));
        if !keep {
            remove_entry(&entry.path());
        }
    }
}

/// Removes every generation directory under the archive that `kept` does not name for any sortie
/// sharing its directory.
fn sweep_archive(root: &Path, kept: &HashSet<(SortieKey, NonZeroU64)>) {
    for (device, device_dir) in named_dirs(root, DeviceId::parse) {
        for (sortie, sortie_dir) in named_dirs(&device_dir, SortieId::parse) {
            let key = SortieKey {
                device: device.clone(),
                sortie,
            };
            let keep: Vec<NonZeroU64> = kept
                .iter()
                .filter(|(held, _)| held.shares_directory(&key))
                .map(|(_, generation)| *generation)
                .collect();
            sweep_sortie(&sortie_dir, &keep);
        }
    }
}

/// Removes every generation directory of one sortie but those in `keep`. Other names stay.
fn sweep_sortie(sortie_dir: &Path, keep: &[NonZeroU64]) {
    for (generation, dir) in named_dirs(sortie_dir, index::parse_generation_dir) {
        if !keep.contains(&generation) {
            remove_dir_if_present(&dir);
        }
    }
}

/// Removes every empty sortie directory and then every empty device directory. A directory that
/// holds anything stays.
fn sweep_empty(root: &Path) {
    for (_, device_dir) in named_dirs(root, DeviceId::parse) {
        for (_, sortie_dir) in named_dirs(&device_dir, SortieId::parse) {
            let _ = std::fs::remove_dir(&sortie_dir);
        }
        let _ = std::fs::remove_dir(&device_dir);
    }
}

/// Every generation that the index or an open job names for a sortie sharing `key`'s directory.
/// Read it through the writer, so it sees every committed write.
pub(crate) fn directory_generations(
    conn: &simi_store::rusqlite::Connection,
    key: &SortieKey,
) -> Result<Vec<NonZeroU64>, StoreError> {
    jobs::directory_generations(conn, key)
}

/// The sortie, generation and id of every job a person can still resume.
pub(crate) fn open_jobs(
    conn: &simi_store::rusqlite::Connection,
) -> Result<Vec<(SortieKey, NonZeroU64, i64)>, StoreError> {
    Ok(jobs::open_jobs(conn)?
        .into_iter()
        .map(|job| (job.key, job.generation, job.id))
        .collect())
}

/// A sortie's jobs as the field analyser waits on them, read in one go.
#[derive(Debug, Clone)]
pub(crate) struct PhotoJobs {
    /// A person started, widened or cancelled a job of the sortie, or deleted it.
    pub(crate) person_owned: bool,
    /// The job `own` named, as stored.
    pub(crate) own: Option<RetrievalJob>,
    /// The sortie's newest job a person started, widened or cancelled.
    pub(crate) person: Option<RetrievalJob>,
    /// The sortie's open job, whoever started it.
    pub(crate) open: Option<RetrievalJob>,
}

pub(crate) fn photo_jobs(
    conn: &simi_store::rusqlite::Connection,
    key: &SortieKey,
    own: Option<i64>,
) -> Result<PhotoJobs, StoreError> {
    let person_owned = jobs::person_owned(conn, key)?;
    let own = match own {
        Some(id) => load(conn, id)?.map(|job| job.view()),
        None => None,
    };
    let person = jobs::newest_person_job(conn, key)?.map(|job| job.view());
    let open = open_job(conn, key)?.map(|job| job.view());
    Ok(PhotoJobs {
        person_owned,
        own,
        person,
        open,
    })
}

/// Whether an automatic start resumes a job stopped so: only when a retry may cure it.
pub(crate) fn retry_may_cure(state: RetrievalState, reason: Option<RetrievalReason>) -> bool {
    jobs::landing_resumes(state, reason)
}

/// The directories under `dir` whose names `parse` reads.
fn named_dirs<T>(dir: &Path, parse: impl Fn(&str) -> Option<T>) -> Vec<(T, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = parse(entry.file_name().to_str()?)?;
            Some((name, entry.path()))
        })
        .collect()
}

fn remove_entry(path: &Path) {
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = removed
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %path.display(), "partial files not removed");
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct RetrievalQuery {
    sysid: Option<u8>,
    /// One `RetrievalState`.
    state: Option<String>,
    /// Only jobs with a smaller id: the `next_before` of the previous page.
    before: Option<i64>,
    limit: Option<u32>,
}

/// Newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RetrievalPage {
    pub jobs: Vec<RetrievalJob>,
    /// Pass as `before` for the next page. `null` on the last page.
    pub next_before: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ArchiveUsage {
    /// The bytes of every file the index holds.
    pub held_bytes: u64,
    /// Free and total bytes of the archive's volume, `null` when they cannot be read.
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// Starts retrieving one sortie, or resumes its open job. Operators may. Refused while the guard
/// blocks the vehicle (`vehicle_armed` with the reason), before the companion is asked.
#[utoipa::path(post, path = "/vehicles/{sysid}/retrievals",
    params(("sysid" = u8, Path)),
    request_body = StartRetrieval,
    responses(
        (status = 202, body = RetrievalJob),
        (status = 400, description = "unknown_sortie_file or no_files_chosen"),
        (status = 404, description = "unknown_vehicle, device_not_paired or sortie_not_on_vehicle"),
        (status = 409, description = "vehicle_armed, retrieval_in_progress, sortie_deletion_in_progress, sortie_export_in_progress, sortie_import_in_progress, sortie_generation_regressed or gcs_storage_insufficient"),
        (status = 502, description = "companion_listing_failed"),
        (status = 503, description = "companion_unreachable"),
    ))]
pub(crate) async fn start_retrieval(
    State(retrievals): State<Retrievals>,
    actor: Actor,
    UrlPath(sysid): UrlPath<u8>,
    Json(request): Json<StartRetrieval>,
) -> Result<(StatusCode, Json<RetrievalJob>), RecordsError> {
    let sysid = Sysid::new(sysid).ok_or(RecordsError::UnknownVehicle)?;
    let job = retrievals.start(&actor, sysid, request).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Retrieval jobs, newest first, by vehicle and state.
#[utoipa::path(get, path = "/retrievals", params(RetrievalQuery),
    responses((status = 200, body = RetrievalPage), (status = 400, description = "invalid_query")))]
pub(crate) async fn list_retrievals(
    State(retrievals): State<Retrievals>,
    Query(query): Query<RetrievalQuery>,
) -> Result<Json<RetrievalPage>, RecordsError> {
    Ok(Json(retrievals.list(query).await?))
}

/// Cancels a job. A running one stops at its next chunk. Its partial files are removed, so a new
/// start fetches from the first byte.
#[utoipa::path(post, path = "/retrievals/{id}/cancel",
    params(("id" = i64, Path)),
    responses(
        (status = 200, body = RetrievalJob),
        (status = 404, description = "unknown_retrieval"),
        (status = 409, description = "retrieval_finished"),
    ))]
pub(crate) async fn cancel_retrieval(
    State(retrievals): State<Retrievals>,
    actor: Actor,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<RetrievalJob>, RecordsError> {
    Ok(Json(retrievals.cancel(&actor, id).await?))
}

/// Pauses a job. A running one stops at its next file or chunk boundary without waiting for the
/// vehicle. Its partial files stay, and a start of the sortie resumes it. No automatic start
/// resumes a paused job.
#[utoipa::path(post, path = "/retrievals/{id}/pause",
    params(("id" = i64, Path)),
    responses(
        (status = 200, body = RetrievalJob),
        (status = 404, description = "unknown_retrieval"),
        (status = 409, description = "retrieval_finished, retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, sortie_export_in_progress or sortie_import_in_progress"),
        (status = 500, description = "internal_error"),
    ))]
pub(crate) async fn pause_retrieval(
    State(retrievals): State<Retrievals>,
    actor: Actor,
    UrlPath(id): UrlPath<i64>,
) -> Result<Json<RetrievalJob>, RecordsError> {
    // Its own task, so a dropped request never leaves a stopped job unwritten.
    let paused = tokio::spawn(async move { retrievals.pause(&actor, id).await })
        .await
        .unwrap_or(Err(RecordsError::Storage))?;
    Ok(Json(paused))
}

/// What the archive holds and the room left on its volume.
#[utoipa::path(get, path = "/archive/usage", responses((status = 200, body = ArchiveUsage)))]
pub(crate) async fn archive_usage(
    State(retrievals): State<Retrievals>,
) -> Result<Json<ArchiveUsage>, RecordsError> {
    Ok(Json(retrievals.usage().await?))
}

#[cfg(test)]
mod tests {
    use ops_api::{FleetSnapshot, SystemClock};

    use super::*;
    use crate::release::{ReleaseAnswer, ReleaseCallError};

    /// Every port, answering nothing useful: the slot handoff never reaches them.
    struct Unused;

    impl CompanionSortiesPort for Unused {
        fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
            Box::pin(async { CompanionListing::NotPaired })
        }
    }

    impl CompanionFilesPort for Unused {
        fn fetch(&self, _: Sysid, _: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
            Box::pin(async { Err(ChunkError::Unreachable) })
        }
    }

    impl CompanionReleasePort for Unused {
        fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
            None
        }

        fn release(
            &self,
            _: Sysid,
            _: &DeviceId,
            _: &SortieId,
            _: NonZeroU64,
        ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
            Box::pin(async { Err(ReleaseCallError::NotPaired) })
        }
    }

    impl VehicleStates for Unused {
        fn snapshot(&self, _: Sysid) -> Option<Arc<ops_api::VehicleSnapshot>> {
            None
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            watch::channel(FleetSnapshot::default()).1
        }
    }

    async fn retrievals(dir: &Path) -> Retrievals {
        let store = Store::open(&dir.join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
            .await
            .unwrap();
        Retrievals::open(RetrievalParts {
            store,
            archive: Archive::new(dir.join("sorties")),
            guard: ArmedGuard::new(Arc::new(Unused), Arc::new(SystemClock)),
            vehicles: Arc::new(Unused),
            listings: Arc::new(Unused),
            files: Arc::new(Unused),
            releases: Arc::new(Unused),
            on_indexed: Arc::new(|| {}),
            on_deleted: Arc::new(|| {}),
            chunk_bytes: CHUNK_BYTES,
        })
        .await
        .unwrap()
    }

    /// On a multi-thread runtime a job with nothing left to fetch can end, and drop its guard,
    /// before `spawn` attaches its handle. Dropping the guard before the attach step is that order.
    #[tokio::test]
    async fn a_task_that_ends_before_its_handle_is_attached_leaves_no_slot() {
        let dir = tempfile::TempDir::new().unwrap();
        let retrievals = retrievals(dir.path()).await;
        let inner = &retrievals.inner;
        let key = SortieKey {
            device: DeviceId::parse("dx-0123456789ABCDEF").unwrap(),
            sortie: SortieId::parse("3-20261208T101500Z").unwrap(),
        };

        let guard = inner
            .reserve(&key, SlotHolder::Retrieval)
            .expect("a free sortie's slot is reserved");
        let token = guard.token;
        drop(guard);
        let ended = tokio::spawn(async {});
        inner.attach(&key, token, ended);

        assert_eq!(
            inner.slot_entries(),
            0,
            "the attach step found no entry with its token and inserted none"
        );
        assert!(
            inner.reserve(&key, SlotHolder::Retrieval).is_ok(),
            "the sortie's slot is free for the next start"
        );
    }
}
