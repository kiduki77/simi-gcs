//! Deleting held sorties from the archive (spec REC-22). An admin names one or many sorties and a
//! reason. The index rows go first, in one `Critical` transaction that also cancels the sortie's
//! open jobs and writes the tombstone and the audit row. The files go after, in a task that holds
//! the sortie's slot and finishes even when the client goes away.

use std::collections::{HashSet, VecDeque};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_store::rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use simi_store::{Durability, StoreError};
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use utoipa::{IntoParams, ToSchema};

use crate::index::{self, ArchiveState, DeviceId, Holding, SortieId, SortieKey};
use crate::release::{self, SortieReleaseState};
use crate::retrieval::{self, PARTIAL_DIR, RetrievalJob, Retrievals, SlotGuard, SlotHolder};
use crate::{RecordOrigin, RecordsError, page_limit, unix_ms};

const DELETE: EventKind = EventKind::setting("records.sortie_delete");
/// Cleanups that remove files at once, each on the blocking pool, so a large batch never fills it.
const CLEANUPS: usize = 4;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// A reason holds 1 to 500 characters after trimming.
pub const REASON_MIN_CHARS: usize = 1;
pub const REASON_MAX_CHARS: usize = 500;
/// Keys in one batch delete, check or rebuild.
pub const MAX_KEYS: usize = 200;
/// Entries the deletion book keeps for the app stream.
pub const DELETION_BOOK_CAPACITY: usize = 1000;

/// Test parts: awaited in the delete task right after its transaction committed, before the job
/// book, the deletion book, the `on_deleted` wake, the answer and the cleanup.
pub type AfterCommit = Arc<dyn Fn(SortieKey) -> BoxFuture<'static, ()> + Send + Sync>;

/// Awaited in the delete task right after its transaction committed, under the sortie's slot,
/// before its files move: it stops every reader that holds them open.
pub type ReleaseReaders = Arc<dyn Fn(SortieKey) -> BoxFuture<'static, ()> + Send + Sync>;

/// What [`Deletions::new`] needs.
pub struct DeletionParts {
    pub retrievals: Retrievals,
    /// The field analyser's [`crate::field_analysis::FieldAnalyses::release`] (G6-20 I9).
    pub release_readers: Option<ReleaseReaders>,
    /// `None` in the product.
    pub after_commit: Option<AfterCommit>,
}

/// `DELETE /sorties/{device_id}/{sortie_id}`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieDeleteRequest {
    /// Missing reads as empty, which answers `invalid_reason`.
    #[serde(default)]
    pub reason: String,
    /// Required when the vehicle original was released, or may have been.
    #[serde(default)]
    pub confirm_last_copy: bool,
    /// The generation the caller means. Another held generation answers `sortie_changed`.
    pub generation: Option<u64>,
}

/// One key of a batch delete.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieDeleteKey {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: Option<u64>,
}

/// `POST /sorties/delete`. `confirm_last_copy` applies to every key.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieBatchDeleteRequest {
    #[serde(default)]
    pub keys: Vec<SortieDeleteKey>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub confirm_last_copy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeletionOutcome {
    Deleted,
    /// A tombstone already records the deletion. Its generation, files and bytes are answered.
    AlreadyDeleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieDeletion {
    pub device_id: String,
    pub sortie_id: String,
    pub outcome: DeletionOutcome,
    pub generation: u64,
    pub file_count: u64,
    pub bytes: u64,
    pub deleted_at_ms: i64,
    pub release_state: Option<SortieReleaseState>,
    pub last_copy_confirmed: bool,
}

/// Why one key of a batch was not deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeleteRefusal {
    SortieNotHeld,
    RetrievalInProgress,
    ReleaseInProgress,
    SortieDeletionInProgress,
    LastCopyUnconfirmed,
    SortieChanged,
    InternalError,
}

/// Exactly one of `deletion` and `refusal` is set. `release_state` is set with
/// `last_copy_unconfirmed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieBatchResult {
    pub device_id: String,
    pub sortie_id: String,
    pub deletion: Option<SortieDeletion>,
    pub refusal: Option<DeleteRefusal>,
    pub release_state: Option<SortieReleaseState>,
}

/// In request order, a repeated key once at its first position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieBatchDeletion {
    pub results: Vec<SortieBatchResult>,
}

/// A deleted sortie, as the app stream sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieDeleted {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub sysid: Option<u8>,
}

/// The newest deletions, each under its sequence, at most [`DELETION_BOOK_CAPACITY`]. `next_seq`
/// is the sequence the next entry gets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionBook {
    pub next_seq: u64,
    pub recent: VecDeque<(u64, SortieDeleted)>,
}

/// What the age of a deletion candidate is counted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgeBasis {
    Disarmed,
    Armed,
    Indexed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DeletionCandidate {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub origin: RecordOrigin,
    pub age_basis: AgeBasis,
    pub aged_at_ms: i64,
    pub bytes: u64,
    pub file_count: u64,
    pub holding: Holding,
    pub archive: ArchiveState,
    pub release_state: Option<SortieReleaseState>,
}

/// Oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DeletionCandidates {
    pub candidates: Vec<DeletionCandidate>,
    /// Pass as `cursor` for the next page. `null` on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CandidatesQuery {
    /// 1 to 3650, default 365.
    older_than_days: Option<u32>,
    cursor: Option<String>,
    limit: Option<u32>,
}

/// The deletions and their tasks. Cheap to clone.
#[derive(Clone)]
pub struct Deletions {
    inner: Arc<Inner>,
}

struct Inner {
    parts: DeletionParts,
    book: watch::Sender<DeletionBook>,
    cleanups: Semaphore,
    batches: Mutex<Vec<JoinHandle<()>>>,
}

/// What a request asks of one key, after the request-level checks.
#[derive(Debug, Clone)]
struct Wanted {
    reason: String,
    confirm_last_copy: bool,
    generation: Option<u64>,
}

/// The newest deletion of a key, as its tombstone holds it.
#[derive(Debug, Clone)]
struct Tombstone {
    generation: NonZeroU64,
    file_count: u64,
    bytes: u64,
    deleted_at_ms: i64,
    release_state: Option<SortieReleaseState>,
    last_copy_confirmed: bool,
}

impl Tombstone {
    fn answer(&self, key: &SortieKey, outcome: DeletionOutcome) -> SortieDeletion {
        SortieDeletion {
            device_id: key.device.to_string(),
            sortie_id: key.sortie.to_string(),
            outcome,
            generation: self.generation.get(),
            file_count: self.file_count,
            bytes: self.bytes,
            deleted_at_ms: self.deleted_at_ms,
            release_state: self.release_state,
            last_copy_confirmed: self.last_copy_confirmed,
        }
    }
}

/// What the delete transaction did.
enum Committed {
    /// No row, and a tombstone records an earlier deletion.
    Already(Tombstone),
    Deleted {
        tombstone: Tombstone,
        sysid: Option<u8>,
        cancelled: Vec<RetrievalJob>,
    },
}

impl Deletions {
    pub fn new(parts: DeletionParts) -> Self {
        Self {
            inner: Arc::new(Inner {
                parts,
                book: watch::Sender::new(DeletionBook::default()),
                cleanups: Semaphore::new(CLEANUPS),
                batches: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Deletes one held sortie in a task that holds its slot, and answers at the commit.
    pub async fn delete(
        &self,
        actor: &Actor,
        device_id: &str,
        sortie_id: &str,
        request: SortieDeleteRequest,
    ) -> Result<SortieDeletion, RecordsError> {
        let wanted = Wanted {
            reason: valid_reason(&request.reason)?,
            confirm_last_copy: request.confirm_last_copy,
            generation: request.generation,
        };
        let key = parse_key(device_id, sortie_id).ok_or(RecordsError::SortieNotHeld)?;
        Arc::clone(&self.inner)
            .delete_key(actor.clone(), key, wanted)
            .await
    }

    /// Deletes each key in order in one detached task.
    pub async fn delete_batch(
        &self,
        actor: &Actor,
        request: SortieBatchDeleteRequest,
    ) -> Result<SortieBatchDeletion, RecordsError> {
        let reason = valid_reason(&request.reason)?;
        if request.keys.is_empty() {
            return Err(RecordsError::NoSortiesChosen);
        }
        if request.keys.len() > MAX_KEYS {
            return Err(RecordsError::TooManySorties { max: MAX_KEYS });
        }
        // A key that parses is the same sortie under every spelling of its device id.
        let (mut parsed, mut unparsed) = (HashSet::new(), HashSet::new());
        let keys: Vec<SortieDeleteKey> = request
            .keys
            .into_iter()
            .filter(|key| match parse_key(&key.device_id, &key.sortie_id) {
                Some(sortie) => parsed.insert(sortie),
                None => unparsed.insert((key.device_id.clone(), key.sortie_id.clone())),
            })
            .collect();
        let (answer, answered) = oneshot::channel();
        let (inner, actor, confirm_last_copy) = (
            Arc::clone(&self.inner),
            actor.clone(),
            request.confirm_last_copy,
        );
        let task = tokio::spawn(async move {
            let mut results = Vec::with_capacity(keys.len());
            for asked in keys {
                let wanted = Wanted {
                    reason: reason.clone(),
                    confirm_last_copy,
                    generation: asked.generation,
                };
                let deleted = match parse_key(&asked.device_id, &asked.sortie_id) {
                    Some(key) => {
                        Arc::clone(&inner)
                            .delete_key(actor.clone(), key, wanted)
                            .await
                    }
                    None => Err(RecordsError::SortieNotHeld),
                };
                results.push(batch_result(asked, deleted));
            }
            let _ = answer.send(SortieBatchDeletion { results });
        });
        {
            let mut batches = self.inner.lock_batches();
            batches.retain(|batch| !batch.is_finished());
            batches.push(task);
        }
        answered.await.map_err(|_| {
            tracing::error!("sortie batch delete ended without an answer");
            RecordsError::Storage
        })
    }

    /// The newest deletions, for the app stream.
    pub fn book(&self) -> watch::Receiver<DeletionBook> {
        self.inner.book.subscribe()
    }

    /// Waits for the batch tasks, which end once every reserve refuses after `Retrievals::stop`.
    pub async fn stop(&self) {
        let batches: Vec<JoinHandle<()>> = self.inner.lock_batches().drain(..).collect();
        for batch in batches {
            let _ = batch.await;
        }
    }

    async fn candidates(&self, query: CandidatesQuery) -> Result<DeletionCandidates, RecordsError> {
        let days = query.older_than_days.unwrap_or(365);
        if !(1..=3650).contains(&days) {
            return Err(RecordsError::InvalidQuery);
        }
        let after = match query.cursor.as_deref() {
            Some(cursor) => Some(parse_cursor(cursor).ok_or(RecordsError::InvalidQuery)?),
            None => None,
        };
        let limit = page_limit(query.limit);
        let cutoff = unix_ms(SystemTime::now()) - i64::from(days) * DAY_MS;
        let candidates = self
            .inner
            .parts
            .retrievals
            .parts()
            .store
            .read(move |conn| candidates(conn, cutoff, after.as_ref(), limit))
            .await?;
        let next_cursor = (candidates.len() == limit as usize)
            .then(|| candidates.last().map(cursor_of))
            .flatten();
        Ok(DeletionCandidates {
            candidates,
            next_cursor,
        })
    }
}

impl Inner {
    fn lock_batches(&self) -> std::sync::MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.batches.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn retrievals(&self) -> &Retrievals {
        &self.parts.retrievals
    }

    /// One key, in the design's error order: the tombstone pre-read, the slot, then the
    /// transaction under the slot. Everything after the slot runs in a task that owns it.
    async fn delete_key(
        self: Arc<Self>,
        actor: Actor,
        key: SortieKey,
        wanted: Wanted,
    ) -> Result<SortieDeletion, RecordsError> {
        let found = key.clone();
        let (held, tombstone) = self
            .retrievals()
            .parts()
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((index::get(conn, &found)?, newest_tombstone(conn, &found)?))
            })
            .await?;
        if held.is_none()
            && let Some(tombstone) = tombstone
        {
            let answer = tombstone.answer(&key, DeletionOutcome::AlreadyDeleted);
            // A retry cleans up only when the slot is free; a held slot answers the same.
            if let Ok(guard) = self.retrievals().reserve(&key, SlotHolder::Deletion) {
                let inner = Arc::clone(&self);
                self.retrievals()
                    .spawn_holding(guard, move |guard| async move {
                        inner.clean_retry(&key, tombstone.generation, guard).await;
                    });
            }
            return Ok(answer);
        }
        let guard = self.retrievals().reserve(&key, SlotHolder::Deletion)?;
        let (answer, answered) = oneshot::channel();
        let inner = Arc::clone(&self);
        self.retrievals()
            .spawn_holding(guard, move |guard| async move {
                inner.run(actor, key, wanted, guard, answer).await;
            });
        answered.await.unwrap_or_else(|_| {
            tracing::error!("sortie delete task ended without an answer");
            Err(RecordsError::Storage)
        })
    }

    /// The deletion under the slot: the transaction, then the job book, the deletion book, the
    /// filler wake, the answer, and the cleanup, before the slot is freed.
    async fn run(
        &self,
        actor: Actor,
        key: SortieKey,
        wanted: Wanted,
        guard: SlotGuard,
        answer: oneshot::Sender<Result<SortieDeletion, RecordsError>>,
    ) {
        let restored = self.retrievals().parts().archive.restored();
        let now = unix_ms(SystemTime::now());
        let found = key.clone();
        let committed = self
            .retrievals()
            .parts()
            .store
            .write(Durability::Critical, move |tx| {
                delete_transaction(tx, &actor, &found, &wanted, restored, now)
            })
            .await;
        let (tombstone, sysid, cancelled) = match committed {
            Err(error) => {
                let _ = answer.send(Err(error));
                return;
            }
            Ok(Committed::Already(tombstone)) => {
                let _ = answer.send(Ok(tombstone.answer(&key, DeletionOutcome::AlreadyDeleted)));
                self.clean_retry(&key, tombstone.generation, guard).await;
                return;
            }
            Ok(Committed::Deleted {
                tombstone,
                sysid,
                cancelled,
            }) => (tombstone, sysid, cancelled),
        };
        if let Some(release) = &self.parts.release_readers {
            release(key.clone()).await;
        }
        if let Some(after_commit) = &self.parts.after_commit {
            after_commit(key.clone()).await;
        }
        let cancelled_jobs: Vec<(i64, NonZeroU64)> = cancelled
            .iter()
            .filter_map(|job| Some((job.id, NonZeroU64::new(job.generation)?)))
            .collect();
        self.retrievals().publish(cancelled);
        self.book.send_modify(|book| {
            let seq = book.next_seq;
            book.recent.push_back((
                seq,
                SortieDeleted {
                    device_id: key.device.to_string(),
                    sortie_id: key.sortie.to_string(),
                    generation: tombstone.generation.get(),
                    sysid,
                },
            ));
            book.next_seq += 1;
            while book.recent.len() > DELETION_BOOK_CAPACITY {
                book.recent.pop_front();
            }
        });
        (self.retrievals().parts().on_deleted)();
        let _ = answer.send(Ok(tombstone.answer(&key, DeletionOutcome::Deleted)));
        self.clean(&key, tombstone.generation, &cancelled_jobs, guard)
            .await;
    }

    /// Removes the deleted generation and, unless the restore marker exists, the generations of
    /// the jobs the deletion cancelled, each only when no row or open job names it now; then the
    /// cancelled jobs' partial directories and the sortie and device directories once empty. Frees
    /// the slot once nothing of the sortie is left where a new job could write.
    async fn clean(
        &self,
        key: &SortieKey,
        deleted: NonZeroU64,
        cancelled: &[(i64, NonZeroU64)],
        guard: SlotGuard,
    ) {
        let mut others: Vec<NonZeroU64> = Vec::new();
        if !self.retrievals().parts().archive.restored() {
            others.extend(cancelled.iter().map(|(_, generation)| *generation));
        }
        let partials = cancelled
            .iter()
            .map(|(id, _)| self.retrievals().staging(*id))
            .collect();
        self.remove(key, Some(deleted), others, partials, guard)
            .await;
    }

    /// A retry's cleanup: the tombstone's generation when no row or open job names it, never while
    /// the restore marker exists, and the sortie and device directories once empty.
    async fn clean_retry(&self, key: &SortieKey, deleted: NonZeroU64, guard: SlotGuard) {
        let deleted = (!self.retrievals().parts().archive.restored()).then_some(deleted);
        self.remove(key, deleted, Vec::new(), Vec::new(), guard)
            .await;
    }

    /// Under the slot: removes `partials` and the unnamed `others`, moves the deleted generation
    /// out of the sortie directory, and removes the sortie and device directories once empty. The
    /// slot is freed right after the move, so a start that sees the generation gone is not
    /// refused; the moved directory is removed after.
    async fn remove(
        &self,
        key: &SortieKey,
        deleted: Option<NonZeroU64>,
        others: Vec<NonZeroU64>,
        partials: Vec<PathBuf>,
        guard: SlotGuard,
    ) {
        let Ok(_permit) = self.cleanups.acquire().await else {
            return;
        };
        let parts = self.retrievals().parts();
        let found = key.clone();
        let named = match parts
            .store
            .write(Durability::Normal, move |tx| {
                retrieval::directory_generations(tx, &found)
            })
            .await
        {
            Ok(named) => named,
            Err(error) => {
                tracing::error!(%error, "named generations not read, deleted files kept");
                return;
            }
        };
        let deleted = deleted.filter(|generation| !named.contains(generation));
        let mut others: Vec<NonZeroU64> = others
            .into_iter()
            .filter(|generation| !named.contains(generation) && Some(*generation) != deleted)
            .collect();
        others.sort_unstable();
        others.dedup();
        let directories: Vec<PathBuf> = others
            .into_iter()
            .map(|generation| parts.archive.generation_dir(key, generation))
            .chain(partials)
            .collect();
        let _ = tokio::task::spawn_blocking(move || {
            for dir in &directories {
                remove_dir_all(dir);
            }
        })
        .await;
        let moved = deleted.and_then(|generation| {
            let dir = parts.archive.generation_dir(key, generation);
            let trash = parts.archive.root().join(PARTIAL_DIR).join(format!(
                "deleted-{}-{}",
                unix_ms(SystemTime::now()),
                TRASH.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::create_dir_all(parts.archive.root().join(PARTIAL_DIR));
            match std::fs::rename(&dir, &trash) {
                Ok(()) => Some(Ok(trash)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                // A file held open refuses the move on Windows: removed in place, under the slot.
                Err(_) => Some(Err(dir)),
            }
        });
        let trash = match moved {
            Some(Err(dir)) => {
                let _ = tokio::task::spawn_blocking(move || remove_dir_all(&dir)).await;
                None
            }
            Some(Ok(trash)) => Some(trash),
            None => None,
        };
        let sortie_dir = parts.archive.sortie_dir(key);
        let _ = std::fs::remove_dir(&sortie_dir);
        if let Some(device_dir) = sortie_dir.parent() {
            let _ = std::fs::remove_dir(device_dir);
        }
        drop(guard);
        if let Some(trash) = trash {
            let _ = tokio::task::spawn_blocking(move || remove_dir_all(&trash)).await;
        }
    }
}

/// Moved deleted generations, so no two share a name.
static TRASH: AtomicU64 = AtomicU64::new(0);

fn remove_dir_all(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, dir = %dir.display(), "deleted sortie files kept"),
    }
}

/// The delete transaction, in the design's order: no row answers from the tombstone or 404, an
/// unreadable row fails, then the generation precondition, then the last-copy confirmation. Only
/// then any write: the open jobs are cancelled, the index rows removed, the tombstone and the
/// audit row written.
fn delete_transaction(
    tx: &Transaction<'_>,
    actor: &Actor,
    key: &SortieKey,
    wanted: &Wanted,
    restored: bool,
    now: i64,
) -> Result<Committed, RecordsError> {
    let Some(held) = index::get(tx, key)? else {
        return match newest_tombstone(tx, key)? {
            Some(tombstone) => Ok(Committed::Already(tombstone)),
            None => Err(RecordsError::SortieNotHeld),
        };
    };
    let generation = held.row.generation;
    if let Some(asked) = wanted.generation
        && asked != generation.get()
    {
        return Err(RecordsError::DeleteGenerationChanged {
            held: generation.get(),
        });
    }
    let mut release_state = release::release_state(tx, key, generation)?;
    if release_state.is_none() && restored {
        // A restored database can lack a release row written after the backup.
        release_state = Some(SortieReleaseState::Unknown);
    }
    if let Some(
        state @ (SortieReleaseState::Released
        | SortieReleaseState::Unknown
        | SortieReleaseState::Pending),
    ) = release_state
        && !wanted.confirm_last_copy
    {
        return Err(RecordsError::LastCopyUnconfirmed {
            release_state: state,
        });
    }
    let cancelled = Retrievals::cancel_for_deletion(tx, key, now)?;
    index::remove(tx, key)?;
    let file_count = held.files.len() as u64;
    let bytes: u64 = held.files.iter().map(|file| file.bytes).sum();
    let sysid = held.row.sysid.map(ops_api::Sysid::get);
    let cancelled_jobs: Vec<serde_json::Value> = cancelled
        .iter()
        .map(|job| serde_json::json!({"id": job.id, "generation": job.generation}))
        .collect();
    let (device, sortie) = (key.device.as_str(), key.sortie.as_str());
    tx.execute(
        "INSERT INTO sortie_deletions (device_id, sortie_id, generation, sysid, origin,
             file_count, bytes, release_state, last_copy_confirmed, cancelled_jobs_json, reason,
             deleted_by, deleted_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            device,
            sortie,
            index::generation_column(generation)?,
            sysid,
            held.row.origin.as_str(),
            i64::try_from(file_count).unwrap_or(i64::MAX),
            i64::try_from(bytes).unwrap_or(i64::MAX),
            release_state.map(SortieReleaseState::as_str),
            wanted.confirm_last_copy,
            serde_json::Value::Array(cancelled_jobs.clone()).to_string(),
            wanted.reason,
            release::requested_by(actor),
            now,
        ],
    )
    .map_err(StoreError::from)?;
    let mut params = serde_json::json!({
        "device_id": device,
        "sortie_id": sortie,
        "generation": generation.get(),
        "files": file_count,
        "bytes": bytes,
        "reason": wanted.reason,
        "release_state": release_state,
        "confirm_last_copy": wanted.confirm_last_copy,
        "cancelled_jobs": cancelled_jobs,
    });
    let target = match sysid {
        Some(sysid) => {
            params["sysid"] = serde_json::json!(sysid);
            format!("vehicle:{sysid}")
        }
        None => format!("sortie:{device}/{sortie}"),
    };
    record_audit(tx, actor, DELETE, &target, &params).map_err(StoreError::from)?;
    Ok(Committed::Deleted {
        tombstone: Tombstone {
            generation,
            file_count,
            bytes,
            deleted_at_ms: now,
            release_state,
            last_copy_confirmed: wanted.confirm_last_copy,
        },
        sysid,
        cancelled,
    })
}

fn newest_tombstone(conn: &Connection, key: &SortieKey) -> Result<Option<Tombstone>, StoreError> {
    let row = conn
        .query_row(
            "SELECT generation, file_count, bytes, deleted_at_ms, release_state,
                 last_copy_confirmed
             FROM sortie_deletions WHERE device_id = ?1 AND sortie_id = ?2
             ORDER BY id DESC LIMIT 1",
            params![key.device.as_str(), key.sortie.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((generation, file_count, bytes, deleted_at_ms, release_state, confirmed)) = row else {
        return Ok(None);
    };
    let release_state = match release_state {
        Some(text) => {
            Some(SortieReleaseState::parse(&text).ok_or_else(|| unreadable("release_state"))?)
        }
        None => None,
    };
    Ok(Some(Tombstone {
        generation: u64::try_from(generation)
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| unreadable("generation"))?,
        file_count: u64::try_from(file_count).map_err(|_| unreadable("file_count"))?,
        bytes: u64::try_from(bytes).map_err(|_| unreadable("bytes"))?,
        deleted_at_ms,
        release_state,
        last_copy_confirmed: confirmed,
    }))
}

fn unreadable(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("sortie_deletions.{column} holds a value this build does not read").into(),
    ))
}

fn parse_key(device_id: &str, sortie_id: &str) -> Option<SortieKey> {
    Some(SortieKey {
        device: DeviceId::parse(device_id)?,
        sortie: SortieId::parse(sortie_id)?,
    })
}

/// A deletion or orphan removal reason: 1 to 500 characters after trimming, and no control or
/// bidi control character anywhere, trimmed or not. Returned trimmed.
pub(crate) fn valid_reason(text: &str) -> Result<String, RecordsError> {
    let trimmed = text.trim();
    let chars = trimmed.chars().count();
    if !(REASON_MIN_CHARS..=REASON_MAX_CHARS).contains(&chars)
        || text
            .chars()
            .any(|c| c.is_control() || index::is_bidi_control(c))
    {
        return Err(RecordsError::InvalidReason);
    }
    Ok(trimmed.to_owned())
}

fn batch_result(
    asked: SortieDeleteKey,
    deleted: Result<SortieDeletion, RecordsError>,
) -> SortieBatchResult {
    let (deletion, refusal, release_state) = match deleted {
        Ok(deletion) => (Some(deletion), None, None),
        Err(error) => {
            let (refusal, release_state) = match error {
                RecordsError::SortieNotHeld => (DeleteRefusal::SortieNotHeld, None),
                RecordsError::RetrievalInProgress => (DeleteRefusal::RetrievalInProgress, None),
                RecordsError::ReleaseInProgress => (DeleteRefusal::ReleaseInProgress, None),
                RecordsError::SortieDeletionInProgress => {
                    (DeleteRefusal::SortieDeletionInProgress, None)
                }
                RecordsError::LastCopyUnconfirmed { release_state } => {
                    (DeleteRefusal::LastCopyUnconfirmed, Some(release_state))
                }
                RecordsError::DeleteGenerationChanged { .. } => {
                    (DeleteRefusal::SortieChanged, None)
                }
                _ => (DeleteRefusal::InternalError, None),
            };
            (None, Some(refusal), release_state)
        }
    };
    SortieBatchResult {
        device_id: asked.device_id,
        sortie_id: asked.sortie_id,
        deletion,
        refusal,
        release_state,
    }
}

/// Held sorties aged before `cutoff`, with no open job, in `(aged_at_ms, device, sortie)` order
/// after `after`.
fn candidates(
    conn: &Connection,
    cutoff: i64,
    after: Option<&(i64, String, String)>,
    limit: u32,
) -> Result<Vec<DeletionCandidate>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT device_id, sortie_id, sysid, origin, holding, archive_state, generation, basis,
             aged_at_ms, file_count, bytes FROM (
             SELECT s.device_id, s.sortie_id, s.sysid, s.origin, s.holding, s.archive_state,
                 s.generation,
                 CASE WHEN s.disarmed_at_ms IS NOT NULL THEN 'disarmed'
                      WHEN s.armed_at_ms IS NOT NULL THEN 'armed' ELSE 'indexed' END AS basis,
                 COALESCE(s.disarmed_at_ms, s.armed_at_ms, s.indexed_at_ms) AS aged_at_ms,
                 (SELECT COUNT(*) FROM sortie_files f
                     WHERE f.device_id = s.device_id AND f.sortie_id = s.sortie_id) AS file_count,
                 (SELECT COALESCE(SUM(f.bytes), 0) FROM sortie_files f
                     WHERE f.device_id = s.device_id AND f.sortie_id = s.sortie_id) AS bytes
             FROM sorties s
             WHERE NOT EXISTS (SELECT 1 FROM retrieval_jobs j WHERE j.device_id = s.device_id
                 AND j.sortie_id = s.sortie_id AND j.state IN {open}))
         WHERE aged_at_ms < ?1
             AND (?2 IS NULL OR (aged_at_ms, device_id, sortie_id) > (?2, ?3, ?4))
         ORDER BY aged_at_ms, device_id, sortie_id LIMIT ?5",
        open = retrieval::OPEN_STATES
    ))?;
    let (after_at, after_device, after_sortie) = match after {
        Some((at, device, sortie)) => (Some(*at), Some(device.as_str()), Some(sortie.as_str())),
        None => (None, None, None),
    };
    let rows = statement.query_map(
        params![cutoff, after_at, after_device, after_sortie, limit],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<u8>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
            ))
        },
    )?;
    let mut found = Vec::new();
    for row in rows {
        let (
            device,
            sortie,
            sysid,
            origin,
            holding,
            archive,
            generation,
            basis,
            aged,
            files,
            bytes,
        ) = row?;
        let key = parse_key(&device, &sortie).ok_or_else(|| unreadable("sortie key"))?;
        let generation = u64::try_from(generation)
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| unreadable("generation"))?;
        found.push(DeletionCandidate {
            release_state: release::release_state(conn, &key, generation)?,
            device_id: device,
            sortie_id: sortie,
            sysid,
            origin: RecordOrigin::parse(&origin).ok_or_else(|| unreadable("origin"))?,
            age_basis: match basis.as_str() {
                "disarmed" => AgeBasis::Disarmed,
                "armed" => AgeBasis::Armed,
                _ => AgeBasis::Indexed,
            },
            aged_at_ms: aged,
            bytes: u64::try_from(bytes).unwrap_or(0),
            file_count: u64::try_from(files).unwrap_or(0),
            holding: Holding::parse(&holding).ok_or_else(|| unreadable("holding"))?,
            archive: ArchiveState::parse(&archive).ok_or_else(|| unreadable("archive_state"))?,
        });
    }
    Ok(found)
}

/// `aged_at_ms~device_id~sortie_id`: ids never hold `~`, and it needs no escaping in a URL.
fn cursor_of(candidate: &DeletionCandidate) -> String {
    format!(
        "{}~{}~{}",
        candidate.aged_at_ms, candidate.device_id, candidate.sortie_id
    )
}

fn parse_cursor(cursor: &str) -> Option<(i64, String, String)> {
    let mut parts = cursor.split('~');
    let at = parts.next()?.parse().ok()?;
    let key = parse_key(parts.next()?, parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((at, key.device.to_string(), key.sortie.to_string()))
}

/// Deletes a held sortie with a reason. Admins only. A sortie whose vehicle original was released,
/// or may have been, needs `confirm_last_copy`.
#[utoipa::path(delete, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = SortieDeleteRequest,
    responses(
        (status = 200, body = SortieDeletion),
        (status = 400, description = "invalid_reason"),
        (status = 404, description = "sortie_not_held"),
        (status = 409, description = "retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, sortie_export_in_progress, sortie_import_in_progress, last_copy_unconfirmed or sortie_changed"),
        (status = 500, description = "internal_error"),
    ))]
pub(crate) async fn delete_sortie(
    State(deletions): State<Deletions>,
    actor: Actor,
    UrlPath((device_id, sortie_id)): UrlPath<(String, String)>,
    Json(request): Json<SortieDeleteRequest>,
) -> Result<Json<SortieDeletion>, RecordsError> {
    Ok(Json(
        deletions
            .delete(&actor, &device_id, &sortie_id, request)
            .await?,
    ))
}

/// Deletes up to 200 held sorties with one reason, answering each.
#[utoipa::path(post, path = "/sorties/delete",
    request_body = SortieBatchDeleteRequest,
    responses(
        (status = 200, body = SortieBatchDeletion),
        (status = 400, description = "invalid_reason, no_sorties_chosen or too_many_sorties"),
    ))]
pub(crate) async fn delete_sorties(
    State(deletions): State<Deletions>,
    actor: Actor,
    Json(request): Json<SortieBatchDeleteRequest>,
) -> Result<Json<SortieBatchDeletion>, RecordsError> {
    Ok(Json(deletions.delete_batch(&actor, request).await?))
}

/// Held sorties older than `older_than_days`, oldest first, without those being retrieved.
#[utoipa::path(get, path = "/sorties/deletion-candidates", params(CandidatesQuery),
    responses(
        (status = 200, body = DeletionCandidates),
        (status = 400, description = "invalid_query"),
    ))]
pub(crate) async fn deletion_candidates(
    State(deletions): State<Deletions>,
    Query(query): Query<CandidatesQuery>,
) -> Result<Json<DeletionCandidates>, RecordsError> {
    Ok(Json(deletions.candidates(query).await?))
}
