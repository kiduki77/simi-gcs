//! The archive check (spec REC-24): every held file against its recorded size and sha256, and every
//! entry under the archive root that the index and the open jobs do not name. A quick check reads
//! metadata only and only downgrades. A full check hashes, asks `ArmedGuard(BackgroundDefer)`
//! before each file and every [`HASH_GUARD_EVERY`] bytes within one, and may set `ok`. Orphans are
//! removed only by an admin, with a reason, and only from the latest finished archive-scope list.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read as _};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::{ArmedGuard, Stamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::Connection;
use simi_store::{Durability, StoreError};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use utoipa::ToSchema;

use crate::cache::{Registered, background_blockers};
use crate::delete::{MAX_KEYS, valid_reason};
use crate::index::{
    self, ArchiveState, DeviceId, IndexedSortie, RESTORED_MARKER, SortieFile, SortieId, SortieKey,
    SortieKeyRef,
};
use crate::release::{self, SortieReleaseState};
use crate::retrieval::{self, PARTIAL_DIR, Retrievals, SlotHolder};
use crate::{GcsEvent, RecordOrigin, Recorder, RecordsError, unix_ms};

const ORPHANS_REMOVE: EventKind = EventKind::setting("records.archive_orphans_remove");
const ORPHANS_REMOVED: EventKind = EventKind::setting("records.archive_orphans_removed");
/// How often a running check publishes its progress at most; state changes publish at once.
const PUBLISH_EVERY: std::time::Duration = std::time::Duration::from_millis(200);
/// Sorties a quick check reads, stats and writes together.
const CHUNK: usize = 64;
/// Failed paths an orphan removal's outcome audit names.
const AUDITED_FAILURES: usize = 100;

/// How many bytes a full check hashes within one file between two guard checks.
pub const HASH_GUARD_EVERY: u64 = 1 << 30;
/// Result caps. Totals are always counted.
pub const MAX_PROBLEM_SORTIES: usize = 1000;
pub const MAX_FILE_PROBLEMS: usize = 20;
pub const MAX_ORPHANS: usize = 1000;
/// Paths in one orphan removal.
pub const MAX_ORPHAN_PATHS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckDepth {
    /// Metadata only: presence and size.
    Quick,
    /// Every byte against its sha256.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckScope {
    /// Every held sortie and the orphan walk.
    Archive,
    /// The chosen sorties only, no orphan walk.
    Chosen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Running,
    Deferred,
    Done,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CheckCounts {
    pub ok: u64,
    pub files_missing: u64,
    pub hash_mismatch: u64,
    /// Rows that changed between the read and the write. Nothing was written for them.
    pub changed: u64,
    /// Chosen keys the archive does not hold.
    pub not_held: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileProblemKind {
    Missing,
    Size,
    Hash,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileProblem {
    pub path: String,
    pub problem: FileProblemKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SortieProblem {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub generation: u64,
    pub state: ArchiveState,
    /// At most [`MAX_FILE_PROBLEMS`].
    pub files: Vec<FileProblem>,
    pub file_problem_count: u64,
    pub release_state: Option<SortieReleaseState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanKind {
    File,
    Directory,
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanReason {
    UnnamedGeneration,
    UnnamedFile,
    StalePartial,
    UnknownEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanEntry {
    /// Relative to the archive root, `/`-separated.
    pub path: String,
    pub kind: OrphanKind,
    pub bytes: u64,
    pub files: u64,
    pub why: OrphanReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ArchiveCheck {
    /// Counts from 1 in each process.
    pub id: u64,
    pub depth: CheckDepth,
    pub scope: CheckScope,
    pub state: CheckState,
    pub deferred_by: Vec<u8>,
    pub restored_marker: bool,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub sorties_total: u64,
    pub sorties_checked: u64,
    pub bytes_total: u64,
    pub bytes_hashed: u64,
    pub found: CheckCounts,
    /// At most [`MAX_PROBLEM_SORTIES`].
    pub problems: Vec<SortieProblem>,
    pub problem_sorties: u64,
    /// At most [`MAX_ORPHANS`].
    pub orphans: Vec<OrphanEntry>,
    pub orphan_count: u64,
    pub orphan_bytes: u64,
    pub error: Option<String>,
}

/// What the stream sends of a running check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveCheckProgress {
    pub id: u64,
    pub depth: CheckDepth,
    pub state: CheckState,
    pub deferred_by: Vec<u8>,
    pub restored_marker: bool,
    pub sorties_total: u64,
    pub sorties_checked: u64,
    pub bytes_total: u64,
    pub bytes_hashed: u64,
    pub found: CheckCounts,
}

/// `POST /archive/check`. No `keys` checks the whole archive and walks it for orphans.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ArchiveCheckRequest {
    pub depth: Option<CheckDepth>,
    pub keys: Option<Vec<SortieKeyRef>>,
}

/// The running check, else the latest since start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ArchiveCheckView {
    pub check: Option<ArchiveCheck>,
}

/// `POST /archive/orphans/remove`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OrphanRemoveRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanOutcome {
    Removed,
    Gone,
    NotListed,
    NotOrphan,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanRemoveResult {
    pub path: String,
    pub outcome: OrphanOutcome,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanRemoval {
    pub results: Vec<OrphanRemoveResult>,
}

/// What [`ArchiveChecks::new`] needs.
pub struct CheckParts {
    pub retrievals: Retrievals,
    pub guard: ArmedGuard,
    pub registered: Registered,
    /// Where `archive_problems_found` goes.
    pub recorder: Recorder,
    /// [`HASH_GUARD_EVERY`], or smaller in tests.
    pub hash_guard_every: u64,
    /// How often a deferred check asks the guard again: [`crate::cache::DEFER_RECHECK`], or
    /// shorter in tests.
    pub defer_recheck: std::time::Duration,
}

/// The archive checks of this process. Cheap to clone.
#[derive(Clone)]
pub struct ArchiveChecks {
    inner: Arc<Shared>,
}

struct Shared {
    parts: CheckParts,
    state: Mutex<Checks>,
    progress: watch::Sender<Option<ArchiveCheckProgress>>,
}

#[derive(Default)]
struct Checks {
    next_id: u64,
    latest: Option<ArchiveCheck>,
    running: Option<RunningCheck>,
    /// The orphan paths the latest finished archive-scope check listed: the only paths an orphan
    /// removal accepts. `None` until one finished.
    listed: Option<HashSet<String>>,
}

struct RunningCheck {
    id: u64,
    depth: CheckDepth,
    cancel: Arc<Cancel>,
    task: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Cancel {
    flag: AtomicBool,
    woken: Notify,
}

impl Cancel {
    fn set(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.woken.notify_one();
    }

    fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// A sortie's row as the check read it, with its stamp and release state.
type Seen = (IndexedSortie, i64, Option<SortieReleaseState>);

/// Why a check ended short of done.
enum Stopped {
    Cancelled,
    Failed,
}

impl From<StoreError> for Stopped {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "archive check failed");
        Stopped::Failed
    }
}

/// A running check's result as it grows, and when it last went out.
struct Run {
    check: ArchiveCheck,
    published: Instant,
}

impl ArchiveChecks {
    pub fn new(parts: CheckParts) -> Self {
        Self {
            inner: Arc::new(Shared {
                parts,
                state: Mutex::new(Checks::default()),
                progress: watch::Sender::new(None),
            }),
        }
    }

    /// Starts the quick check of the whole archive that runs at every start, in the background.
    pub fn spawn_startup(&self) {
        if let Err(error) = self.inner.begin(CheckDepth::Quick, None) {
            tracing::warn!(%error, "startup archive check not started");
        }
    }

    pub async fn start(
        &self,
        actor: &Actor,
        request: ArchiveCheckRequest,
    ) -> Result<ArchiveCheck, RecordsError> {
        let _ = actor;
        self.inner
            .begin(request.depth.unwrap_or(CheckDepth::Full), request.keys)
    }

    pub async fn cancel(&self) -> Result<ArchiveCheck, RecordsError> {
        let (id, task) = {
            let mut state = self.inner.lock();
            let running = state
                .running
                .as_mut()
                .ok_or(RecordsError::ArchiveCheckNotRunning)?;
            running.cancel.set();
            (running.id, running.task.take())
        };
        self.inner.until_ended(id, task).await;
        self.latest().ok_or(RecordsError::Storage)
    }

    /// The running check, else the latest since start.
    pub fn latest(&self) -> Option<ArchiveCheck> {
        self.inner.lock().latest.clone()
    }

    /// `None` before the first check.
    pub fn subscribe(&self) -> watch::Receiver<Option<ArchiveCheckProgress>> {
        self.inner.progress.subscribe()
    }

    /// Removes paths the latest finished archive-scope check listed. The paths are audited before
    /// anything is removed, and the outcomes after. A path at or under a sortie directory is
    /// removed under that sortie's slot, and only while the named set read through the writer
    /// still leaves it unnamed and every ancestor is a plain directory.
    pub async fn remove_orphans(
        &self,
        actor: &Actor,
        request: OrphanRemoveRequest,
    ) -> Result<OrphanRemoval, RecordsError> {
        let reason = valid_reason(&request.reason)?;
        if request.paths.len() > MAX_ORPHAN_PATHS {
            return Err(RecordsError::TooManyPaths {
                max: MAX_ORPHAN_PATHS,
            });
        }
        let listed = self.inner.lock().listed.clone().unwrap_or_default();
        let store = &self.inner.parts.retrievals.parts().store;
        let (audited_by, paths) = (actor.clone(), request.paths.clone());
        store
            .write(Durability::Critical, move |tx| {
                record_audit(
                    tx,
                    &audited_by,
                    ORPHANS_REMOVE,
                    "archive",
                    &serde_json::json!({
                        "reason": reason,
                        "count": paths.len(),
                        "paths": paths,
                    }),
                )
                .map_err(StoreError::from)
            })
            .await?;
        let mut results = Vec::with_capacity(request.paths.len());
        for path in request.paths {
            let (outcome, bytes) = if path == RESTORED_MARKER {
                (OrphanOutcome::NotOrphan, 0)
            } else if !listed.contains(&path) {
                (OrphanOutcome::NotListed, 0)
            } else {
                self.inner.remove_orphan(&path).await
            };
            results.push(OrphanRemoveResult {
                path,
                outcome,
                bytes,
            });
        }
        let count = |outcome| results.iter().filter(|r| r.outcome == outcome).count();
        let failed_paths: Vec<&str> = results
            .iter()
            .filter(|result| result.outcome == OrphanOutcome::Failed)
            .take(AUDITED_FAILURES)
            .map(|result| result.path.as_str())
            .collect();
        let outcome = serde_json::json!({
            "removed": count(OrphanOutcome::Removed),
            "gone": count(OrphanOutcome::Gone),
            "not_listed": count(OrphanOutcome::NotListed),
            "not_orphan": count(OrphanOutcome::NotOrphan),
            "failed": count(OrphanOutcome::Failed),
            "bytes": results.iter().map(|result| result.bytes).sum::<u64>(),
            "failed_paths": failed_paths,
        });
        let audited_by = actor.clone();
        store
            .write(Durability::Normal, move |tx| {
                record_audit(tx, &audited_by, ORPHANS_REMOVED, "archive", &outcome)
                    .map_err(StoreError::from)
            })
            .await?;
        Ok(OrphanRemoval { results })
    }

    /// Stops a running check where it is.
    pub async fn stop(&self) {
        let running = {
            let mut state = self.inner.lock();
            state.running.as_mut().map(|running| {
                running.cancel.set();
                (running.id, running.task.take())
            })
        };
        if let Some((id, task)) = running {
            self.inner.until_ended(id, task).await;
        }
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Checks> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(
        self: &Arc<Self>,
        depth: CheckDepth,
        keys: Option<Vec<SortieKeyRef>>,
    ) -> Result<ArchiveCheck, RecordsError> {
        if keys.as_ref().is_some_and(|keys| keys.len() > MAX_KEYS) {
            return Err(RecordsError::TooManySorties { max: MAX_KEYS });
        }
        let restored = self.parts.retrievals.parts().archive.restored();
        let cancel = Arc::new(Cancel::default());
        let check = {
            let mut state = self.lock();
            if let Some(running) = &state.running {
                return Err(RecordsError::ArchiveCheckRunning {
                    depth: running.depth,
                });
            }
            state.next_id += 1;
            let check = ArchiveCheck {
                id: state.next_id,
                depth,
                scope: if keys.is_some() {
                    CheckScope::Chosen
                } else {
                    CheckScope::Archive
                },
                state: CheckState::Running,
                deferred_by: Vec::new(),
                restored_marker: restored,
                started_at_ms: unix_ms(SystemTime::now()),
                finished_at_ms: None,
                sorties_total: 0,
                sorties_checked: 0,
                bytes_total: 0,
                bytes_hashed: 0,
                found: CheckCounts::default(),
                problems: Vec::new(),
                problem_sorties: 0,
                orphans: Vec::new(),
                orphan_count: 0,
                orphan_bytes: 0,
                error: None,
            };
            state.latest = Some(check.clone());
            state.running = Some(RunningCheck {
                id: check.id,
                depth,
                cancel: Arc::clone(&cancel),
                task: None,
            });
            self.progress.send_replace(Some(progress_of(&check)));
            check
        };
        let task = tokio::spawn(Arc::clone(self).run(check.clone(), keys, cancel));
        if let Some(running) = self
            .lock()
            .running
            .as_mut()
            .filter(|running| running.id == check.id)
        {
            running.task = Some(task);
        }
        Ok(check)
    }

    /// Waits until check `id` ended, on its task when this caller took it.
    async fn until_ended(&self, id: u64, task: Option<JoinHandle<()>>) {
        if let Some(task) = task {
            let _ = task.await;
            return;
        }
        let mut progress = self.progress.subscribe();
        loop {
            let ended = self
                .lock()
                .running
                .as_ref()
                .is_none_or(|running| running.id != id);
            if ended || progress.changed().await.is_err() {
                return;
            }
        }
    }

    async fn run(
        self: Arc<Self>,
        check: ArchiveCheck,
        keys: Option<Vec<SortieKeyRef>>,
        cancel: Arc<Cancel>,
    ) {
        let mut run = Run {
            check,
            published: Instant::now(),
        };
        let listed = match self.check(&mut run, keys, &cancel).await {
            Ok(listed) => {
                run.check.state = CheckState::Done;
                listed
            }
            Err(Stopped::Cancelled) => {
                run.check.state = CheckState::Cancelled;
                None
            }
            Err(Stopped::Failed) => {
                run.check.state = CheckState::Failed;
                run.check.error = Some("internal_error".to_owned());
                None
            }
        };
        let check = &mut run.check;
        check.finished_at_ms = Some(unix_ms(SystemTime::now()));
        check.deferred_by.clear();
        if check.state == CheckState::Done
            && check.found.files_missing + check.found.hash_mismatch + check.orphan_count > 0
        {
            self.parts.recorder.record(GcsEvent {
                at: Stamp::now(),
                sysid: None,
                origin: RecordOrigin::Real,
                kind: crate::EventKind::ArchiveProblemsFound {
                    depth: check.depth,
                    files_missing: check.found.files_missing,
                    hash_mismatch: check.found.hash_mismatch,
                    orphans: check.orphan_count,
                },
            });
        }
        let mut state = self.lock();
        if state
            .latest
            .as_ref()
            .is_some_and(|latest| latest.id == check.id)
        {
            state.latest = Some(check.clone());
        }
        if listed.is_some() {
            state.listed = listed;
        }
        if state
            .running
            .as_ref()
            .is_some_and(|running| running.id == check.id)
        {
            state.running = None;
        }
        self.progress.send_replace(Some(progress_of(check)));
    }

    /// Puts the running check where `GET /archive/check` and the stream read it: at once with
    /// `now`, else at most every [`PUBLISH_EVERY`].
    fn publish(&self, run: &mut Run, now: bool) {
        if !now && run.published.elapsed() < PUBLISH_EVERY {
            return;
        }
        run.published = Instant::now();
        let mut state = self.lock();
        if state
            .latest
            .as_ref()
            .is_some_and(|latest| latest.id == run.check.id)
        {
            state.latest = Some(run.check.clone());
            self.progress.send_replace(Some(progress_of(&run.check)));
        }
    }

    /// Checks each chosen sortie, then for the whole archive walks it for orphans. Returns the
    /// orphan paths it listed, for an archive-scope check.
    async fn check(
        &self,
        run: &mut Run,
        keys: Option<Vec<SortieKeyRef>>,
        cancel: &Arc<Cancel>,
    ) -> Result<Option<HashSet<String>>, Stopped> {
        let store = &self.parts.retrievals.parts().store;
        let walks = keys.is_none();
        let (held, before) = store
            .write(Durability::Normal, move |tx| {
                let held = index::all(tx)?;
                let before = if walks { Some(named(tx)?) } else { None };
                Ok::<_, StoreError>((held, before))
            })
            .await?;
        let held: HashMap<SortieKey, u64> = held
            .into_iter()
            .map(|sortie| {
                let bytes = sortie.files.iter().map(|file| file.bytes).sum();
                (sortie.row.key, bytes)
            })
            .collect();
        let mut chosen: Vec<SortieKey> = match keys {
            None => held.keys().cloned().collect(),
            Some(keys) => {
                let mut chosen = Vec::new();
                for asked in keys {
                    let key = DeviceId::parse(&asked.device_id)
                        .zip(SortieId::parse(&asked.sortie_id))
                        .map(|(device, sortie)| SortieKey { device, sortie })
                        .filter(|key| held.contains_key(key));
                    match key {
                        Some(key) if !chosen.contains(&key) => chosen.push(key),
                        Some(_) => {}
                        None => run.check.found.not_held += 1,
                    }
                }
                chosen
            }
        };
        chosen.sort();
        run.check.sorties_total = chosen.len() as u64;
        run.check.bytes_total = chosen.iter().filter_map(|key| held.get(key)).sum();
        self.publish(run, true);
        for chunk in chosen.chunks(CHUNK) {
            if cancel.is_set() {
                return Err(Stopped::Cancelled);
            }
            self.check_chunk(run, chunk, cancel).await?;
            self.publish(run, false);
        }
        let Some(before) = before else {
            return Ok(None);
        };
        let root = self.parts.retrievals.parts().archive.root().to_owned();
        let candidates = tokio::task::spawn_blocking(move || walk(&root, &before))
            .await
            .map_err(|_| Stopped::Failed)?;
        let after = store.write(Durability::Normal, |tx| named(tx)).await?;
        let orphans: Vec<OrphanEntry> = candidates
            .into_iter()
            .filter(|orphan| !after.covers(&orphan.path))
            .collect();
        run.check.orphan_count = orphans.len() as u64;
        run.check.orphan_bytes = orphans.iter().map(|orphan| orphan.bytes).sum();
        run.check.orphans = orphans.into_iter().take(MAX_ORPHANS).collect();
        Ok(Some(
            run.check
                .orphans
                .iter()
                .map(|orphan| orphan.path.clone())
                .collect(),
        ))
    }

    /// A few sorties: their rows read right before their files, the files checked, and each
    /// state written only while its row is unchanged. A full check hashes one sortie at a time,
    /// so each row is read again right before its hashing.
    async fn check_chunk(
        &self,
        run: &mut Run,
        keys: &[SortieKey],
        cancel: &Arc<Cancel>,
    ) -> Result<(), Stopped> {
        let full = run.check.depth == CheckDepth::Full;
        if full {
            for key in keys {
                let seen = self.read_rows(std::slice::from_ref(key)).await?;
                let mut checked = Vec::with_capacity(1);
                for (key, seen) in seen {
                    let problems = match &seen {
                        Some((sortie, _, _)) => self.hash_files(run, sortie, cancel).await?,
                        None => Vec::new(),
                    };
                    checked.push((key, seen, problems));
                }
                self.record(run, checked).await?;
            }
            return Ok(());
        }
        let seen = self.read_rows(keys).await?;
        let archive = self.parts.retrievals.parts().archive.clone();
        let checked = tokio::task::spawn_blocking(move || {
            seen.into_iter()
                .map(|(key, seen)| {
                    let problems = match &seen {
                        Some((sortie, _, _)) => {
                            let dir = archive.generation_dir(&key, sortie.row.generation);
                            sortie
                                .files
                                .iter()
                                .filter_map(|file| quick_problem(&dir, file))
                                .collect()
                        }
                        None => Vec::new(),
                    };
                    (key, seen, problems)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|_| Stopped::Failed)?;
        self.record(run, checked).await
    }

    /// Each sortie's row with its stamp and release state, `None` once it is no longer held.
    async fn read_rows(
        &self,
        keys: &[SortieKey],
    ) -> Result<Vec<(SortieKey, Option<Seen>)>, Stopped> {
        let keys = keys.to_vec();
        Ok(self
            .parts
            .retrievals
            .parts()
            .store
            .read(move |conn| {
                keys.into_iter()
                    .map(|key| {
                        let seen = match index::get_stamped(conn, &key)? {
                            Some((sortie, stamp)) => {
                                let release =
                                    release::release_state(conn, &key, sortie.row.generation)?;
                                Some((sortie, stamp, release))
                            }
                            None => None,
                        };
                        Ok((key, seen))
                    })
                    .collect::<Result<Vec<_>, StoreError>>()
            })
            .await?)
    }

    /// Writes each found state that differs from the held one while its row is unchanged, and
    /// counts each sortie. A quick check only downgrades: it never writes `ok` over what a full
    /// check found.
    async fn record(
        &self,
        run: &mut Run,
        checked: Vec<(SortieKey, Option<Seen>, Vec<FileProblem>)>,
    ) -> Result<(), Stopped> {
        let full = run.check.depth == CheckDepth::Full;
        let mut found = Vec::with_capacity(checked.len());
        for (key, seen, problems) in checked {
            run.check.sorties_checked += 1;
            let Some((sortie, stamp, release_state)) = seen else {
                run.check.found.changed += 1;
                continue;
            };
            let found_state = state_of(&problems);
            let held = sortie.row.archive;
            let state = if full || found_state != ArchiveState::Ok {
                found_state
            } else {
                held
            };
            found.push((key, (sortie, stamp), release_state, state, problems));
        }
        let writes: Vec<((IndexedSortie, i64), ArchiveState)> = found
            .iter()
            .filter(|(_, (sortie, _), _, state, _)| *state != sortie.row.archive)
            .map(|(_, seen, _, state, _)| (seen.clone(), *state))
            .collect();
        let marked = if writes.is_empty() {
            Vec::new()
        } else {
            self.parts
                .retrievals
                .parts()
                .store
                .write(Durability::Normal, move |tx| {
                    writes
                        .iter()
                        .map(|(seen, state)| index::mark_checked(tx, seen, *state))
                        .collect::<Result<Vec<_>, _>>()
                })
                .await?
        };
        let mut marked = marked.into_iter();
        for (key, (sortie, _), release_state, state, problems) in found {
            if state != sortie.row.archive && marked.next() != Some(true) {
                run.check.found.changed += 1;
                continue;
            }
            let counts = &mut run.check.found;
            match state {
                ArchiveState::Ok => counts.ok += 1,
                ArchiveState::FilesMissing => counts.files_missing += 1,
                ArchiveState::HashMismatch => counts.hash_mismatch += 1,
            }
            if state == ArchiveState::Ok {
                continue;
            }
            run.check.problem_sorties += 1;
            if run.check.problems.len() < MAX_PROBLEM_SORTIES {
                run.check.problems.push(SortieProblem {
                    device_id: key.device.to_string(),
                    sortie_id: key.sortie.to_string(),
                    sysid: sortie.row.sysid.map(ops_api::Sysid::get),
                    generation: sortie.row.generation.get(),
                    state,
                    file_problem_count: problems.len() as u64,
                    files: problems.into_iter().take(MAX_FILE_PROBLEMS).collect(),
                    release_state,
                });
            }
        }
        Ok(())
    }

    /// Hashes each file, asking the guard before it and every `hash_guard_every` bytes within it.
    /// A deferral inside a file hashes that file again from its start once clear.
    async fn hash_files(
        &self,
        run: &mut Run,
        sortie: &IndexedSortie,
        cancel: &Arc<Cancel>,
    ) -> Result<Vec<FileProblem>, Stopped> {
        let dir = self
            .parts
            .retrievals
            .parts()
            .archive
            .generation_dir(&sortie.row.key, sortie.row.generation);
        let mut problems = Vec::new();
        for file in &sortie.files {
            loop {
                self.wait_clear(run, cancel).await?;
                let (path, expected) = (dir.join(&file.path), file.clone());
                let (guard, registered) =
                    (self.parts.guard.clone(), Arc::clone(&self.parts.registered));
                let every = self.parts.hash_guard_every.max(1);
                let stop = Arc::clone(cancel);
                let hashed = tokio::task::spawn_blocking(move || {
                    hash_file(&path, &expected, every, &|| {
                        stop.is_set() || !background_blockers(&guard, &registered).is_empty()
                    })
                })
                .await
                .map_err(|_| Stopped::Failed)?;
                match hashed {
                    Hashed::Done(problem) => {
                        run.check.bytes_hashed += file.bytes;
                        problems.extend(problem.map(|problem| FileProblem {
                            path: file.path.clone(),
                            problem,
                        }));
                        break;
                    }
                    Hashed::Interrupted => {}
                }
            }
        }
        Ok(problems)
    }

    /// Returns once `ArmedGuard(BackgroundDefer)` clears, showing the check deferred meanwhile.
    async fn wait_clear(&self, run: &mut Run, cancel: &Arc<Cancel>) -> Result<(), Stopped> {
        loop {
            if cancel.is_set() {
                return Err(Stopped::Cancelled);
            }
            let blockers = background_blockers(&self.parts.guard, &self.parts.registered);
            if blockers.is_empty() {
                if run.check.state == CheckState::Deferred {
                    run.check.state = CheckState::Running;
                    run.check.deferred_by.clear();
                    self.publish(run, true);
                }
                return Ok(());
            }
            let deferred_by: Vec<u8> = blockers.iter().map(|blocker| blocker.sysid.get()).collect();
            if run.check.state != CheckState::Deferred || run.check.deferred_by != deferred_by {
                run.check.state = CheckState::Deferred;
                run.check.deferred_by = deferred_by;
                self.publish(run, true);
            }
            tokio::select! {
                () = tokio::time::sleep(self.parts.defer_recheck) => {}
                () = cancel.woken.notified() => {}
            }
        }
    }

    /// One listed path, under its sortie's slot when it is at or under a sortie directory.
    async fn remove_orphan(&self, path: &str) -> (OrphanOutcome, u64) {
        let parts: Vec<&str> = path.split('/').collect();
        let key = match parts.as_slice() {
            [device, sortie, ..] => DeviceId::parse(device)
                .zip(SortieId::parse(sortie))
                .map(|(device, sortie)| SortieKey { device, sortie }),
            _ => None,
        };
        let guard = match &key {
            Some(key) => match self.parts.retrievals.reserve(key, SlotHolder::Deletion) {
                Ok(guard) => Some(guard),
                Err(_) => return (OrphanOutcome::Failed, 0),
            },
            None => None,
        };
        let named = match self
            .parts
            .retrievals
            .parts()
            .store
            .write(Durability::Normal, |tx| named(tx))
            .await
        {
            Ok(named) => named,
            Err(error) => {
                tracing::error!(%error, "named set not read, orphan kept");
                return (OrphanOutcome::Failed, 0);
            }
        };
        if named.covers(path) {
            return (OrphanOutcome::NotOrphan, 0);
        }
        let root = self.parts.retrievals.parts().archive.root().to_owned();
        let owned: Vec<String> = parts.iter().map(|part| (*part).to_owned()).collect();
        let removed = tokio::task::spawn_blocking(move || remove_entry(&root, &owned))
            .await
            .unwrap_or((OrphanOutcome::Failed, 0));
        drop(guard);
        removed
    }
}

/// Removes the entry at `parts` under `root` once every ancestor is a plain directory: a link as a
/// link, a device or sortie directory only when empty. A sortie directory left empty goes too.
fn remove_entry(root: &Path, parts: &[String]) -> (OrphanOutcome, u64) {
    let mut dir = root.to_owned();
    for part in &parts[..parts.len().saturating_sub(1)] {
        dir.push(part);
        match std::fs::symlink_metadata(&dir) {
            Ok(found) if found.is_dir() && !found.file_type().is_symlink() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return (OrphanOutcome::Gone, 0);
            }
            _ => return (OrphanOutcome::NotOrphan, 0),
        }
    }
    let entry = parts
        .iter()
        .fold(root.to_owned(), |path, part| path.join(part));
    let kind = match std::fs::symlink_metadata(&entry) {
        Ok(found) => found.file_type(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (OrphanOutcome::Gone, 0),
        Err(_) => return (OrphanOutcome::Failed, 0),
    };
    let (bytes, _) = measure(&entry);
    let container = match parts {
        [device] => DeviceId::parse(device).is_some(),
        [device, sortie] => DeviceId::parse(device).is_some() && SortieId::parse(sortie).is_some(),
        _ => false,
    };
    let removed = if kind.is_symlink() {
        remove_link(&entry, kind)
    } else if kind.is_dir() && container {
        std::fs::remove_dir(&entry)
    } else if kind.is_dir() {
        std::fs::remove_dir_all(&entry)
    } else {
        std::fs::remove_file(&entry)
    };
    match removed {
        Ok(()) => {
            if parts.len() > 2 && DeviceId::parse(&parts[0]).is_some() {
                let _ = std::fs::remove_dir(root.join(&parts[0]).join(&parts[1]));
            }
            (OrphanOutcome::Removed, bytes)
        }
        Err(error) => {
            tracing::warn!(%error, path = %entry.display(), "orphan not removed");
            (OrphanOutcome::Failed, 0)
        }
    }
}

#[cfg(windows)]
fn remove_link(path: &Path, kind: std::fs::FileType) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt as _;
    if kind.is_symlink_dir() {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(not(windows))]
fn remove_link(path: &Path, _: std::fs::FileType) -> io::Result<()> {
    std::fs::remove_file(path)
}

/// How hashing one file ended.
pub(crate) enum Hashed {
    /// Every byte read, or a problem found first. `None` when the file verifies.
    Done(Option<FileProblemKind>),
    /// The guard blocked or the check was cancelled between two intervals.
    Interrupted,
}

pub(crate) fn hash_file(
    path: &Path,
    file: &SortieFile,
    every: u64,
    interrupted: &dyn Fn() -> bool,
) -> Hashed {
    let mut handle = match std::fs::File::open(path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Hashed::Done(Some(FileProblemKind::Missing));
        }
        Err(_) => return Hashed::Done(Some(FileProblemKind::Unreadable)),
    };
    match handle.metadata() {
        Ok(found) if !found.is_file() => return Hashed::Done(Some(FileProblemKind::Missing)),
        Ok(found) if found.len() != file.bytes => return Hashed::Done(Some(FileProblemKind::Size)),
        Ok(_) => {}
        Err(_) => return Hashed::Done(Some(FileProblemKind::Unreadable)),
    }
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut since_guard = 0;
    loop {
        let read = match handle.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return Hashed::Done(Some(FileProblemKind::Unreadable)),
        };
        hasher.update(&buffer[..read]);
        since_guard += read as u64;
        if since_guard >= every {
            since_guard = 0;
            if interrupted() {
                return Hashed::Interrupted;
            }
        }
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Hashed::Done((hex != file.sha256).then_some(FileProblemKind::Hash))
}

/// What a quick check sees of one file: presence and size.
pub(crate) fn quick_problem(dir: &Path, file: &SortieFile) -> Option<FileProblem> {
    let problem = match std::fs::metadata(dir.join(&file.path)) {
        Ok(found) if !found.is_file() => FileProblemKind::Missing,
        Ok(found) if found.len() != file.bytes => FileProblemKind::Size,
        Ok(_) => return None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => FileProblemKind::Missing,
        Err(_) => FileProblemKind::Unreadable,
    };
    Some(FileProblem {
        path: file.path.clone(),
        problem,
    })
}

/// A missing file makes the sortie `files_missing`; any other problem `hash_mismatch`.
fn state_of(problems: &[FileProblem]) -> ArchiveState {
    if problems
        .iter()
        .any(|problem| problem.problem == FileProblemKind::Missing)
    {
        ArchiveState::FilesMissing
    } else if problems.is_empty() {
        ArchiveState::Ok
    } else {
        ArchiveState::HashMismatch
    }
}

fn progress_of(check: &ArchiveCheck) -> ArchiveCheckProgress {
    ArchiveCheckProgress {
        id: check.id,
        depth: check.depth,
        state: check.state,
        deferred_by: check.deferred_by.clone(),
        restored_marker: check.restored_marker,
        sorties_total: check.sorties_total,
        sorties_checked: check.sorties_checked,
        bytes_total: check.bytes_total,
        bytes_hashed: check.bytes_hashed,
        found: check.found,
    }
}
/// Every generation directory, held file and open job's partial directory that the index and the
/// open jobs name, as one snapshot. Key directories match without ASCII case on every OS, as the
/// sweep and the commit judge them; file paths inside a generation fold case on Windows only.
pub(crate) struct Named {
    /// Each held generation with its file paths and their parent directories, as the volume
    /// compares them.
    held: Vec<(SortieKey, NonZeroU64, HashSet<String>)>,
    open: Vec<(SortieKey, NonZeroU64)>,
    partials: HashSet<i64>,
}

/// Reads the named set. Read it through the writer, so it sees every committed write.
pub(crate) fn named(conn: &Connection) -> Result<Named, StoreError> {
    let held = index::all(conn)?
        .into_iter()
        .map(|sortie| {
            let mut paths = HashSet::new();
            for file in &sortie.files {
                let path = volume_path(&file.path);
                paths.extend(
                    path.match_indices('/')
                        .map(|(end, _)| path[..end].to_owned()),
                );
                paths.insert(path);
            }
            (sortie.row.key, sortie.row.generation, paths)
        })
        .collect();
    let mut open = Vec::new();
    let mut partials = HashSet::new();
    for (key, generation, id) in retrieval::open_jobs(conn)? {
        open.push((key, generation));
        partials.insert(id);
    }
    Ok(Named {
        held,
        open,
        partials,
    })
}

/// A path inside a generation as the volume compares it.
fn volume_path(path: &str) -> String {
    if cfg!(windows) {
        index::fold_case(path)
    } else {
        path.to_owned()
    }
}

impl Named {
    fn keys(&self) -> impl Iterator<Item = &SortieKey> {
        self.held
            .iter()
            .map(|(key, _, _)| key)
            .chain(self.open.iter().map(|(key, _)| key))
    }

    fn open_generation(&self, key: &SortieKey, generation: NonZeroU64) -> bool {
        self.open
            .iter()
            .any(|(open, at)| *at == generation && open.shares_directory(key))
    }

    /// Whether the archive path names something the index or an open job holds, or a directory on
    /// the way to one. The restore marker is always named.
    fn covers(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        match parts.as_slice() {
            [marker] if *marker == RESTORED_MARKER => true,
            [partial] if *partial == PARTIAL_DIR => true,
            [partial, id, ..] if *partial == PARTIAL_DIR => id
                .parse::<i64>()
                .is_ok_and(|id| self.partials.contains(&id)),
            [device] => DeviceId::parse(device).is_some_and(|device| {
                self.keys()
                    .any(|key| key.device.as_str().eq_ignore_ascii_case(device.as_str()))
            }),
            [device, sortie, rest @ ..] => {
                let Some(key) = DeviceId::parse(device)
                    .zip(SortieId::parse(sortie))
                    .map(|(device, sortie)| SortieKey { device, sortie })
                else {
                    return false;
                };
                let Some((generation, inside)) = rest.split_first() else {
                    return self.keys().any(|held| held.shares_directory(&key));
                };
                let Some(generation) = index::parse_generation_dir(generation) else {
                    return false;
                };
                if self.open_generation(&key, generation) {
                    return true;
                }
                let mut held = self
                    .held
                    .iter()
                    .filter(|(held, at, _)| *at == generation && held.shares_directory(&key));
                if inside.is_empty() {
                    return held.next().is_some();
                }
                let path = volume_path(&inside.join("/"));
                held.any(|(_, _, paths)| paths.contains(&path))
            }
            _ => false,
        }
    }
}

/// Walks the archive under `root` without following links, and lists each entry that both
/// snapshots leave unnamed, once, at its topmost unnamed path. The restore marker is never listed.
#[cfg(test)]
pub(crate) fn find_orphans(root: &Path, before: &Named, after: &Named) -> Vec<OrphanEntry> {
    walk(root, before)
        .into_iter()
        .filter(|orphan| !after.covers(&orphan.path))
        .collect()
}

/// Every entry under `root` that `named` leaves unnamed, at its topmost unnamed path, in path
/// order. A device directory is never listed whole unless it is empty, and an unnamed sortie
/// directory only as its children, so no orphan spans a sortie another key may commit into.
fn walk(root: &Path, named: &Named) -> Vec<OrphanEntry> {
    let mut found = Vec::new();
    for (name, kind) in entries(root) {
        let path = root.join(&name);
        if name == RESTORED_MARKER {
            continue;
        }
        if kind == OrphanKind::Directory && name == PARTIAL_DIR {
            for (id, kind) in entries(&path) {
                let relative = format!("{PARTIAL_DIR}/{id}");
                if !named.covers(&relative) {
                    found.push(orphan(
                        &path.join(&id),
                        relative,
                        kind,
                        OrphanReason::StalePartial,
                    ));
                }
            }
        } else if kind == OrphanKind::Directory && DeviceId::parse(&name).is_some() {
            walk_device(&path, &name, named, &mut found);
        } else if !named.covers(&name) {
            found.push(orphan(&path, name, kind, OrphanReason::UnknownEntry));
        }
    }
    found
}

fn walk_device(dir: &Path, device: &str, named: &Named, found: &mut Vec<OrphanEntry>) {
    let children = entries(dir);
    if children.is_empty() {
        if !named.covers(device) {
            found.push(orphan(
                dir,
                device.to_owned(),
                OrphanKind::Directory,
                OrphanReason::UnknownEntry,
            ));
        }
        return;
    }
    for (name, kind) in children {
        let relative = format!("{device}/{name}");
        if kind == OrphanKind::Directory && SortieId::parse(&name).is_some() {
            walk_sortie(&dir.join(&name), &relative, named, found);
        } else if !named.covers(&relative) {
            found.push(orphan(
                &dir.join(&name),
                relative,
                kind,
                OrphanReason::UnknownEntry,
            ));
        }
    }
}

fn walk_sortie(dir: &Path, sortie: &str, named: &Named, found: &mut Vec<OrphanEntry>) {
    let children = entries(dir);
    if children.is_empty() {
        if !named.covers(sortie) {
            found.push(orphan(
                dir,
                sortie.to_owned(),
                OrphanKind::Directory,
                OrphanReason::UnknownEntry,
            ));
        }
        return;
    }
    for (name, kind) in children {
        let relative = format!("{sortie}/{name}");
        let path = dir.join(&name);
        let generation = (kind == OrphanKind::Directory)
            .then(|| index::parse_generation_dir(&name))
            .flatten();
        match generation {
            Some(_) if !named.covers(&relative) => found.push(orphan(
                &path,
                relative,
                kind,
                OrphanReason::UnnamedGeneration,
            )),
            Some(generation) => {
                let open =
                    sortie_key(sortie).is_some_and(|key| named.open_generation(&key, generation));
                if !open {
                    walk_files(&path, &relative, named, found);
                }
            }
            None if !named.covers(&relative) => {
                found.push(orphan(&path, relative, kind, OrphanReason::UnknownEntry));
            }
            None => {}
        }
    }
}

fn walk_files(dir: &Path, prefix: &str, named: &Named, found: &mut Vec<OrphanEntry>) {
    for (name, kind) in entries(dir) {
        let relative = format!("{prefix}/{name}");
        let path = dir.join(&name);
        if !named.covers(&relative) {
            found.push(orphan(&path, relative, kind, OrphanReason::UnnamedFile));
        } else if kind == OrphanKind::Directory {
            walk_files(&path, &relative, named, found);
        }
    }
}

fn sortie_key(relative: &str) -> Option<SortieKey> {
    let (device, sortie) = relative.split_once('/')?;
    Some(SortieKey {
        device: DeviceId::parse(device)?,
        sortie: SortieId::parse(sortie)?,
    })
}

/// The entries of `dir` by name, without following links. A name that is not UTF-8 comes back
/// lossy, so it is listed and never matches a named path.
fn entries(dir: &Path) -> Vec<(String, OrphanKind)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, OrphanKind)> = read
        .flatten()
        .map(|entry| {
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => OrphanKind::Link,
                Ok(kind) if kind.is_dir() => OrphanKind::Directory,
                _ => OrphanKind::File,
            };
            (entry.file_name().to_string_lossy().into_owned(), kind)
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn orphan(path: &Path, relative: String, kind: OrphanKind, why: OrphanReason) -> OrphanEntry {
    let (bytes, files) = measure(path);
    OrphanEntry {
        path: relative,
        kind,
        bytes,
        files,
        why,
    }
}

/// The bytes and file count of an entry, without following links: a link counts nothing.
fn measure(path: &Path) -> (u64, u64) {
    let Ok(found) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    let kind = found.file_type();
    if kind.is_symlink() {
        return (0, 0);
    }
    if !kind.is_dir() {
        return (found.len(), 1);
    }
    let (mut bytes, mut files) = (0, 0);
    if let Ok(read) = std::fs::read_dir(path) {
        for entry in read.flatten() {
            let (more, count) = measure(&entry.path());
            bytes += more;
            files += count;
        }
    }
    (bytes, files)
}

/// Starts a check. Admins only.
#[utoipa::path(post, path = "/archive/check",
    request_body = ArchiveCheckRequest,
    responses(
        (status = 202, body = ArchiveCheck),
        (status = 400, description = "too_many_sorties"),
        (status = 409, description = "archive_check_running"),
    ))]
pub(crate) async fn start_check(
    State(checks): State<ArchiveChecks>,
    actor: Actor,
    Json(request): Json<ArchiveCheckRequest>,
) -> Result<(StatusCode, Json<ArchiveCheck>), RecordsError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(checks.start(&actor, request).await?),
    ))
}

/// The running check, else the latest since start.
#[utoipa::path(get, path = "/archive/check", responses((status = 200, body = ArchiveCheckView)))]
pub(crate) async fn latest_check(
    State(checks): State<ArchiveChecks>,
) -> Result<Json<ArchiveCheckView>, RecordsError> {
    Ok(Json(ArchiveCheckView {
        check: checks.latest(),
    }))
}

/// Cancels the running check. What it already wrote stays.
#[utoipa::path(post, path = "/archive/check/cancel",
    responses(
        (status = 200, body = ArchiveCheck),
        (status = 409, description = "archive_check_not_running"),
    ))]
pub(crate) async fn cancel_check(
    State(checks): State<ArchiveChecks>,
) -> Result<Json<ArchiveCheck>, RecordsError> {
    Ok(Json(checks.cancel().await?))
}

/// Removes orphans the latest finished archive-scope check listed, with a reason. Admins only.
#[utoipa::path(post, path = "/archive/orphans/remove",
    request_body = OrphanRemoveRequest,
    responses(
        (status = 200, body = OrphanRemoval),
        (status = 400, description = "invalid_reason or too_many_paths"),
    ))]
pub(crate) async fn remove_orphans(
    State(checks): State<ArchiveChecks>,
    actor: Actor,
    Json(request): Json<OrphanRemoveRequest>,
) -> Result<Json<OrphanRemoval>, RecordsError> {
    Ok(Json(checks.remove_orphans(&actor, request).await?))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use ops_api::Sysid;
    use simi_store::{Durability, Store};

    use super::*;
    use crate::RecordOrigin;
    use crate::index::{
        self, Archive, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
        SortieIndexRow, SortieKey,
    };

    const DEVICE: &str = "dx-0123456789ABCDEF";

    fn key(sortie: &str) -> SortieKey {
        SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(sortie).unwrap(),
        }
    }

    fn sortie(name: &str, generation: u64, sha: char) -> IndexedSortie {
        IndexedSortie {
            row: SortieIndexRow {
                key: key(name),
                generation: NonZeroU64::new(generation).unwrap(),
                origin: RecordOrigin::Real,
                sysid: Sysid::new(3),
                armed_at_ms: None,
                disarmed_at_ms: None,
                end: EndReason::Disarm,
                holding: Holding::All,
                archive: ArchiveState::Ok,
            },
            files: vec![SortieFile {
                path: "x.bin".to_owned(),
                role: "channel".to_owned(),
                sha256: sha.to_string().repeat(64),
                bytes: 1,
            }],
        }
    }

    async fn store(dir: &Path) -> Store {
        let store = Store::open(&dir.join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
            .await
            .unwrap();
        store
    }

    async fn put(store: &Store, sortie: IndexedSortie, at: i64) {
        store
            .write(Durability::Normal, move |tx| index::put(tx, &sortie, at))
            .await
            .unwrap();
    }

    async fn seen(store: &Store) -> (IndexedSortie, i64) {
        let key = key("3-20261208T101500Z");
        store
            .read(move |conn| index::get_stamped(conn, &key))
            .await
            .unwrap()
            .expect("held")
    }

    async fn mark(store: &Store, seen: (IndexedSortie, i64), state: ArchiveState) -> bool {
        store
            .write(Durability::Normal, move |tx| {
                index::mark_checked(tx, &seen, state)
            })
            .await
            .unwrap()
    }

    async fn state(store: &Store) -> Option<ArchiveState> {
        let key = key("3-20261208T101500Z");
        store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
            .map(|held| held.row.archive)
    }

    #[tokio::test]
    async fn mark_checked_writes_only_an_unchanged_row() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store(dir.path()).await;
        let name = "3-20261208T101500Z";
        put(&store, sortie(name, 1, 'a'), 100).await;

        let read = seen(&store).await;
        assert_eq!(read.1, 100, "the stamp is the row's indexed_at_ms");
        assert!(mark(&store, read, ArchiveState::FilesMissing).await);
        assert_eq!(state(&store).await, Some(ArchiveState::FilesMissing));

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'a'), 101).await;
        assert!(
            !mark(&store, read, ArchiveState::Ok).await,
            "another generation"
        );

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'b'), 101).await;
        assert!(
            !mark(&store, read, ArchiveState::HashMismatch).await,
            "other files"
        );

        let read = seen(&store).await;
        let key = key(name);
        store
            .write(Durability::Normal, move |tx| {
                index::mark_archive(
                    tx,
                    &key,
                    NonZeroU64::new(2).unwrap(),
                    ArchiveState::HashMismatch,
                )
            })
            .await
            .unwrap();
        assert!(
            !mark(&store, read, ArchiveState::Ok).await,
            "another archive_state"
        );
        assert_eq!(state(&store).await, Some(ArchiveState::HashMismatch));

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'b'), 200).await;
        assert!(
            !mark(&store, read, ArchiveState::FilesMissing).await,
            "indexed again"
        );
        assert_eq!(
            state(&store).await,
            Some(ArchiveState::Ok),
            "the new indexing stands"
        );

        let read = seen(&store).await;
        store
            .write(Durability::Normal, |tx| {
                tx.execute("DELETE FROM sorties", [])?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        assert!(!mark(&store, read, ArchiveState::Ok).await, "deleted");
        assert_eq!(state(&store).await, None, "no row is recreated");
    }

    #[tokio::test]
    async fn an_entry_named_by_either_snapshot_is_not_an_orphan() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store(dir.path()).await;
        let archive = Archive::new(dir.path().join("sorties"));
        let s1 = "3-20261208T101500Z";
        let s2 = "3-20261208T111500Z";
        for (name, generation) in [(s1, 1), (s1, 2), (s1, 3), (s2, 1)] {
            let generation_dir =
                archive.generation_dir(&key(name), NonZeroU64::new(generation).unwrap());
            std::fs::create_dir_all(&generation_dir).unwrap();
            std::fs::write(generation_dir.join("x.bin"), b"x").unwrap();
        }
        put(&store, sortie(s1, 1, 'a'), 1).await;
        let before = store.read(named).await.unwrap();
        put(&store, sortie(s1, 2, 'a'), 2).await;
        put(&store, sortie(s2, 1, 'a'), 2).await;
        let after = store.read(named).await.unwrap();

        let orphans = find_orphans(archive.root(), &before, &after);
        let paths: Vec<&str> = orphans.iter().map(|orphan| orphan.path.as_str()).collect();
        assert_eq!(
            paths,
            [format!("{DEVICE}/{s1}/g3").as_str()],
            "g1 is named before, g2 and S2's g1 after; only g3 is named by neither"
        );
        assert_eq!(orphans[0].why, OrphanReason::UnnamedGeneration);
    }
}
