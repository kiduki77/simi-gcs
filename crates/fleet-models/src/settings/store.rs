//! Where the model store is and whether it can be used: the marker check, its bounded blocking
//! slots, re-checks, sweeps, the store view and adoption.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use simi_store::Durability;
use simi_store::rusqlite::{self, Connection};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{ModelStoreState, ModelStoreUnavailableReason as Reason, ModelStoreView, fs_event};
use crate::download::{entry_kind, is_link};
use crate::error::ModelsError;
use crate::seams::{FsEvent, Point, Seams};
use crate::{FleetModels, now_ms};

pub(crate) const MARKER_FILE: &str = "simi-model-store.json";
pub(crate) const BLOBS_DIR: &str = "blobs";
pub(crate) const TMP_DIR: &str = "tmp";
pub(crate) const PARTIAL_SUFFIX: &str = ".partial";

/// One marker check, free-space read or target inspection. A share's timeout runs 20 to 60 s;
/// the GCS start and its requests must not wait on it.
pub(crate) const CHECK_BOUND: Duration = Duration::from_secs(2);
/// While the store is unavailable, an operation re-reads the marker at most this often.
const RECHECK_EVERY: Duration = Duration::from_secs(5);
/// A free-space value younger than this is shown without a new read.
const SPACE_FRESH: Duration = Duration::from_secs(5);
/// Adoption lists and checks `blobs/`; a slow share with hundreds of blobs still answers.
const ADOPT_BOUND: Duration = Duration::from_secs(10);
/// Names an adopt refusal lists.
const MAX_REFUSED_NAMES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreState {
    Available,
    Unavailable(Reason),
}

impl StoreState {
    pub fn view(self) -> ModelStoreState {
        match self {
            StoreState::Available => ModelStoreState::Available,
            StoreState::Unavailable(reason) => ModelStoreState::Unavailable { reason },
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StoreLocation {
    pub path: PathBuf,
    pub default: bool,
    pub state: StoreState,
    pub checked_at: Instant,
    /// Bumped by every switch and adoption; tags re-checks and sweeps.
    pub generation: u64,
}

/// At most one blocking thread, however long the work hangs. The slot keeps the task's own
/// handle, so a caller that gives up never frees it while the thread still runs.
pub(crate) struct BlockingSlot<T> {
    running: std::sync::Mutex<Option<Running<T>>>,
}

type Running<T> = (JoinHandle<()>, watch::Receiver<Option<T>>);

impl<T: Clone + Send + Sync + 'static> BlockingSlot<T> {
    pub fn new() -> BlockingSlot<T> {
        BlockingSlot {
            running: std::sync::Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Running<T>>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn busy(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|(handle, _)| !handle.is_finished())
    }

    /// Waits at most `bound` for the running task, or for `work` started on a free slot.
    pub async fn run(
        &self,
        bound: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let mut result = {
            let mut running = self.lock();
            match running.as_ref() {
                Some((handle, result)) if !handle.is_finished() => result.clone(),
                _ => {
                    let (sender, result) = watch::channel(None);
                    let handle = tokio::task::spawn_blocking(move || {
                        let _ = sender.send(Some(work()));
                    });
                    *running = Some((handle, result.clone()));
                    result
                }
            }
        };
        match tokio::time::timeout(bound, result.wait_for(Option::is_some)).await {
            Ok(Ok(value)) => value.clone(),
            _ => None,
        }
    }

    /// `run` on a free slot only; `None` when a task still runs.
    pub async fn run_if_free(
        &self,
        bound: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<Option<T>> {
        if self.busy() {
            return None;
        }
        Some(self.run(bound, work).await)
    }
}

/// Blob names the GCS knows: model rows with their sizes, and names it recorded for removal
/// (pending rows and tombstones).
#[derive(Debug, Clone, Default)]
pub(crate) struct KnownNames {
    pub models: HashMap<String, u64>,
    pub recorded: HashSet<String>,
}

impl KnownNames {
    fn knows(&self, name: &str) -> bool {
        self.models.contains_key(name) || self.recorded.contains(name)
    }

    /// Recorded for removal and not a model.
    fn removable(&self, name: &str) -> bool {
        !self.models.contains_key(name) && self.recorded.contains(name)
    }
}

pub(crate) fn read_known(conn: &Connection) -> rusqlite::Result<KnownNames> {
    let mut known = KnownNames::default();
    let mut statement = conn.prepare("SELECT sha256, size FROM models")?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })? {
        let (sha256, size) = row?;
        known.models.insert(sha256, size.cast_unsigned());
    }
    for sql in [
        "SELECT sha256 FROM model_blob_pending",
        "SELECT sha256 FROM model_revocations",
    ] {
        let mut statement = conn.prepare(sql)?;
        for name in statement.query_map([], |row| row.get::<_, String>(0))? {
            known.recorded.insert(name?);
        }
    }
    Ok(known)
}

#[derive(Debug, Clone)]
pub(crate) enum MarkerOutcome {
    Available,
    /// A default store marked at its first open; the listing that decided it.
    Marked {
        listing: Vec<String>,
    },
    Unavailable(Reason),
}

/// What one marker check needs. `first_open` carries the known names when the store is the
/// default one and the GCS is starting: only then is a missing folder created or a marker-less
/// folder marked.
pub(crate) struct MarkerCheck {
    pub root: PathBuf,
    pub store_id: String,
    pub first_open: Option<KnownNames>,
    pub seams: Seams,
}

fn linked(path: &Path) -> io::Result<Option<bool>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(is_link(&meta))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

enum MarkerRead {
    Absent,
    Ours,
    Other(String),
    Unparsable,
    Unopenable,
}

fn read_marker(root: &Path, store_id: &str) -> MarkerRead {
    match std::fs::read(root.join(MARKER_FILE)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => MarkerRead::Absent,
        Err(_) => MarkerRead::Unopenable,
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value["store_id"].as_str().map(str::to_owned))
        {
            Some(id) if id == store_id => MarkerRead::Ours,
            Some(id) => MarkerRead::Other(id),
            None => MarkerRead::Unparsable,
        },
    }
}

/// The store id a marker names, `None` when it cannot be read or parsed.
pub(crate) fn read_marker_id(root: &Path) -> Option<String> {
    let bytes = std::fs::read(root.join(MARKER_FILE)).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("store_id")?
        .as_str()
        .map(str::to_owned)
}

/// Writes the marker through a temp name in `tmp/`, synced, then renamed into the root.
pub(crate) fn write_marker(root: &Path, store_id: &str, seams: Option<&Seams>) -> io::Result<()> {
    use std::io::Write as _;
    let tmp = root.join(TMP_DIR);
    std::fs::create_dir_all(&tmp)?;
    let temp = tmp.join(format!("{MARKER_FILE}{PARTIAL_SUFFIX}"));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(json!({ "store_id": store_id }).to_string().as_bytes())?;
    if let Some(seams) = seams {
        fs_event(seams, FsEvent::MoveSyncFile { path: &temp })?;
    }
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, root.join(MARKER_FILE))
}

/// Drops whatever a stopped upload left in `tmp/`.
pub(crate) fn reset_tmp(root: &Path) {
    let tmp = root.join(TMP_DIR);
    match std::fs::remove_dir_all(&tmp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(%error, "the model store's tmp/ could not be cleared");
        }
        _ => {}
    }
    if let Err(error) = std::fs::create_dir_all(&tmp) {
        tracing::warn!(%error, "the model store's tmp/ could not be created");
    }
}

/// The blob names in `blobs/`, `.partial` files left out.
fn list_blobs(root: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    match std::fs::read_dir(root.join(BLOBS_DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(names),
        Err(error) => return Err(error),
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if !name.ends_with(PARTIAL_SUFFIX) {
                    names.push(name);
                }
            }
        }
    }
    Ok(names)
}

/// Decides whether the folder at `check.root` is this GCS's model store. Runs on a blocking
/// thread. A folder that is not touches nothing.
pub(crate) fn check_marker(check: MarkerCheck) -> MarkerOutcome {
    let MarkerCheck {
        root,
        store_id,
        first_open,
        seams,
    } = check;
    if fs_event(&seams, FsEvent::MarkerCheck { root: &root }).is_err() {
        return MarkerOutcome::Unavailable(Reason::Unreadable);
    }
    let creates = first_open.is_some();
    match linked(&root) {
        Ok(Some(true)) => return MarkerOutcome::Unavailable(Reason::Linked),
        Ok(Some(false)) if root.is_dir() => {}
        Ok(Some(false)) => {
            return MarkerOutcome::Unavailable(if creates {
                Reason::Unwritable
            } else {
                Reason::NotThisStore
            });
        }
        Ok(None) | Err(_) if creates => {
            if let Err(error) = create_store_dirs(&root) {
                tracing::error!(%error, root = %root.display(), "the default model store cannot be created");
                return MarkerOutcome::Unavailable(Reason::Unwritable);
            }
        }
        Ok(None) => return MarkerOutcome::Unavailable(Reason::Missing),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return MarkerOutcome::Unavailable(Reason::Missing);
        }
        Err(_) => return MarkerOutcome::Unavailable(Reason::Unreadable),
    }
    match linked(&root.join(BLOBS_DIR)) {
        Ok(Some(true)) => return MarkerOutcome::Unavailable(Reason::Linked),
        Ok(_) => {}
        Err(_) => return MarkerOutcome::Unavailable(Reason::Unreadable),
    }
    match read_marker(&root, &store_id) {
        MarkerRead::Ours => {}
        MarkerRead::Other(_) => return MarkerOutcome::Unavailable(Reason::NotThisStore),
        MarkerRead::Unparsable | MarkerRead::Unopenable => {
            return MarkerOutcome::Unavailable(Reason::Unreadable);
        }
        MarkerRead::Absent => {
            let Some(known) = first_open else {
                return MarkerOutcome::Unavailable(Reason::NotThisStore);
            };
            let listing = match list_blobs(&root) {
                Ok(listing) => listing,
                Err(_) => return MarkerOutcome::Unavailable(Reason::Unreadable),
            };
            if !listing.iter().all(|name| known.knows(name)) {
                return MarkerOutcome::Unavailable(Reason::NotThisStore);
            }
            if let Err(error) =
                create_store_dirs(&root).and_then(|()| write_marker(&root, &store_id, None))
            {
                tracing::error!(%error, root = %root.display(), "the default model store cannot be marked");
                return MarkerOutcome::Unavailable(Reason::Unwritable);
            }
            return MarkerOutcome::Marked { listing };
        }
    }
    if let Err(error) = create_store_dirs(&root) {
        tracing::warn!(%error, root = %root.display(), "the model store's folders cannot be created");
        return MarkerOutcome::Unavailable(Reason::Unwritable);
    }
    MarkerOutcome::Available
}

fn create_store_dirs(root: &Path) -> io::Result<()> {
    std::fs::create_dir_all(root.join(BLOBS_DIR))?;
    std::fs::create_dir_all(root.join(TMP_DIR))
}

/// Which names a sweep may remove.
pub(crate) enum Sweep {
    /// G5-22's open sweep: every listed entry without a model row.
    Orphans,
    /// Exactly the recorded names in the listing that decided a marking or an adoption.
    Recorded(Vec<String>),
}

/// The admission a store operation got: the store root it may use and the location generation.
#[derive(Debug, Clone)]
pub(crate) struct Located {
    pub root: PathBuf,
    pub generation: u64,
}

impl FleetModels {
    pub(crate) fn location(&self) -> StoreLocation {
        self.inner
            .location
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn update_location(&self, change: impl FnOnce(&mut StoreLocation)) {
        let mut location = self
            .inner
            .location
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut location);
    }

    /// 503 `model_store_unavailable` for the store at `root`.
    pub(crate) fn unavailable(root: &Path) -> ModelsError {
        ModelsError::ModelStoreUnavailable {
            path: root.display().to_string(),
        }
    }

    /// Admits an operation that needs the store's files. An unavailable store is re-checked at
    /// most every 5 s; a check that still runs is joined, never doubled.
    pub(crate) async fn usable_store(&self) -> Result<Located, ModelsError> {
        let location = self.location();
        let located = Located {
            root: location.path.clone(),
            generation: location.generation,
        };
        if location.state == StoreState::Available {
            return Ok(located);
        }
        let now = Instant::now();
        if now.duration_since(location.checked_at) < RECHECK_EVERY {
            return Err(FleetModels::unavailable(&location.path));
        }
        self.update_location(|current| {
            if current.generation == location.generation {
                current.checked_at = now;
            }
        });
        match self.recheck(&located).await {
            StoreState::Available => Ok(located),
            StoreState::Unavailable(_) => Err(FleetModels::unavailable(&location.path)),
        }
    }

    /// After a store I/O error while the store was available: re-reads the marker. `true` when
    /// the store is still this GCS's and reachable.
    pub(crate) async fn still_available(&self, located: &Located) -> bool {
        self.recheck(located).await == StoreState::Available
    }

    /// Runs a marker check of `located` in the marker slot and applies its result, unless the
    /// location changed meanwhile.
    async fn recheck(&self, located: &Located) -> StoreState {
        let check = MarkerCheck {
            root: located.root.clone(),
            store_id: self.inner.store_id.clone(),
            first_open: None,
            seams: self.inner.seams.clone(),
        };
        let outcome = self
            .inner
            .marker_slot
            .run(CHECK_BOUND, move || MarkerTask::Check(check_marker(check)))
            .await;
        let state = match outcome {
            Some(MarkerTask::Check(MarkerOutcome::Available | MarkerOutcome::Marked { .. })) => {
                StoreState::Available
            }
            Some(MarkerTask::Check(MarkerOutcome::Unavailable(reason))) => {
                StoreState::Unavailable(reason)
            }
            Some(MarkerTask::Adopt(_)) | None => StoreState::Unavailable(Reason::Unreachable),
        };
        self.point(Point::RecheckChecked {
            generation: located.generation,
        })
        .await;
        let mut returned = false;
        let mut current_state = state;
        self.update_location(|current| {
            if current.generation != located.generation {
                current_state = current.state;
                return;
            }
            returned = current.state != StoreState::Available && state == StoreState::Available;
            current.state = state;
            current.checked_at = Instant::now();
        });
        if returned {
            self.spawn_sweep(located.clone());
        }
        current_state
    }

    /// The sweep of a store that came back while the GCS runs. It needs the store to itself,
    /// so it runs only when no upload, delete or move holds it; otherwise the next open sweeps.
    fn spawn_sweep(&self, located: Located) {
        let Ok(guard) = self.inner.store_use.clone().try_write_owned() else {
            return;
        };
        let models = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            models.sweep(&located, Sweep::Orphans).await;
        });
    }

    /// Removes the blobs `kind` allows from `located`'s `blobs/`, then the pending rows whose
    /// file is gone. Stops when the location changes.
    pub(crate) async fn sweep(&self, located: &Located, kind: Sweep) {
        let known = match self
            .inner
            .store
            .read(|conn| Ok::<_, ModelsError>(read_known(conn)?))
            .await
        {
            Ok(known) => known,
            Err(_) => return,
        };
        let listing = match kind {
            Sweep::Recorded(listing) => listing
                .into_iter()
                .map(|name| {
                    let remove = known.removable(&name);
                    (name, remove)
                })
                .collect::<Vec<_>>(),
            Sweep::Orphans => {
                let mut listing = Vec::new();
                let blobs = located.root.join(BLOBS_DIR);
                let mut entries = match tokio::fs::read_dir(&blobs).await {
                    Ok(entries) => entries,
                    Err(error) => {
                        tracing::warn!(%error, "the model store's blobs/ could not be listed");
                        return;
                    }
                };
                loop {
                    match entries.next_entry().await {
                        Ok(Some(entry)) => {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            let remove = !known.models.contains_key(&name);
                            listing.push((name, remove));
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(%error, "the model store's blobs/ could not be listed");
                            return;
                        }
                    }
                }
                listing
            }
        };
        let mut remaining = HashSet::new();
        for (name, remove) in listing {
            if self.location().generation != located.generation {
                return;
            }
            if !remove {
                remaining.insert(name);
                continue;
            }
            let path = located.root.join(BLOBS_DIR).join(&name);
            if let Err(error) = tokio::fs::remove_file(&path).await
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, blob = name, "an orphan model blob could not be removed");
                remaining.insert(name);
            }
        }
        let result = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let pending: Vec<String> = {
                    let mut statement = tx.prepare("SELECT sha256 FROM model_blob_pending")?;
                    statement
                        .query_map([], |row| row.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                for name in pending.iter().filter(|name| !remaining.contains(*name)) {
                    tx.execute("DELETE FROM model_blob_pending WHERE sha256 = ?1", [name])?;
                }
                Ok::<_, ModelsError>(())
            })
            .await;
        if result.is_err() {
            tracing::warn!("pending blob names could not be cleaned up");
        }
    }

    /// Free space on the volume of `root`: a value younger than 5 s, else one bounded read.
    async fn free_space(&self, root: &Path) -> Option<u64> {
        let now = Instant::now();
        {
            let cache = self
                .inner
                .space_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((path, free, at)) = cache.as_ref()
                && path == root
                && now.duration_since(*at) < SPACE_FRESH
            {
                return Some(*free);
            }
        }
        let path = root.to_path_buf();
        let seams = self.inner.seams.clone();
        let read = self
            .inner
            .space_slot
            .run(CHECK_BOUND, move || {
                read_free_space(&path, &seams).map_err(|error| error.to_string())
            })
            .await;
        match read {
            Some(Ok(free)) => {
                *self
                    .inner
                    .space_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((root.to_path_buf(), free, Instant::now()));
                Some(free)
            }
            Some(Err(error)) => {
                tracing::warn!(error, "free space of the model store could not be read");
                None
            }
            None => None,
        }
    }

    pub(crate) async fn store_view(&self) -> Result<ModelStoreView, ModelsError> {
        let (used_bytes, previous_path) = self
            .inner
            .store
            .read(|conn| {
                let used: i64 =
                    conn.query_row("SELECT coalesce(sum(size), 0) FROM models", [], |row| {
                        row.get(0)
                    })?;
                let previous: Option<String> = conn.query_row(
                    "SELECT previous_store_path FROM model_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?;
                Ok::<_, ModelsError>((used.cast_unsigned(), previous))
            })
            .await?;
        let location = self.location();
        let free_bytes = match location.state {
            StoreState::Available => self.free_space(&location.path).await,
            StoreState::Unavailable(_) => None,
        };
        Ok(ModelStoreView {
            path: location.path.display().to_string(),
            default: location.default,
            state: location.state.view(),
            used_bytes,
            free_bytes,
            r#move: self.move_view(),
            previous_path,
        })
    }

    /// Takes a foreign, marker-less or unparsable-marker folder as this GCS's store when every
    /// blob in it is a name the GCS knows. Answers the audit outcome.
    pub(crate) async fn adopt(&self) -> Result<serde_json::Value, ModelsError> {
        if self.moving() {
            return Err(ModelsError::ModelStoreMoving);
        }
        let location = self.location();
        match location.state {
            StoreState::Available => return Ok(json!({ "changed": false })),
            StoreState::Unavailable(Reason::NotThisStore | Reason::Unreadable) => {}
            StoreState::Unavailable(_) => return Err(FleetModels::unavailable(&location.path)),
        }
        let Ok(guard) = self.inner.store_use.clone().try_write_owned() else {
            return Err(if self.moving() {
                ModelsError::ModelStoreMoving
            } else {
                ModelsError::ModelStoreBusy
            });
        };
        let known = self
            .inner
            .store
            .read(|conn| Ok::<_, ModelsError>(read_known(conn)?))
            .await?;
        let root = location.path.clone();
        let inspect = {
            let root = root.clone();
            let store_id = self.inner.store_id.clone();
            let seams = self.inner.seams.clone();
            move || inspect_for_adoption(&root, &store_id, &known, &seams)
        };
        let listed = self
            .inner
            .marker_slot
            .run(ADOPT_BOUND, move || MarkerTask::Adopt(inspect()))
            .await;
        let listed = match listed {
            Some(MarkerTask::Adopt(Ok(listed))) => listed,
            Some(MarkerTask::Adopt(Err(AdoptRefusal::NotAdoptable {
                unknown_files,
                unknown_count,
                size_mismatches,
            }))) => {
                return Err(ModelsError::ModelStoreNotAdoptable {
                    unknown_files,
                    unknown_count,
                    size_mismatches,
                });
            }
            _ => return Err(FleetModels::unavailable(&root)),
        };
        self.point(Point::AdoptListed).await;
        let write = {
            let root = root.clone();
            let store_id = self.inner.store_id.clone();
            move || write_marker(&root, &store_id, None)
        };
        match tokio::task::spawn_blocking(write).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(%error, "the adopted model store's marker could not be written");
                return Err(FleetModels::unavailable(&root));
            }
            Err(_) => return Err(ModelsError::Storage),
        }
        let mut generation = location.generation;
        self.update_location(|current| {
            current.generation += 1;
            current.state = StoreState::Available;
            current.checked_at = Instant::now();
            generation = current.generation;
        });
        let blobs = listed.listing.len();
        self.sweep(
            &Located {
                root: root.clone(),
                generation,
            },
            Sweep::Recorded(listed.listing),
        )
        .await;
        drop(guard);
        tracing::info!(root = %root.display(), at_ms = now_ms(), "model store adopted");
        Ok(json!({
            "path": root.display().to_string(),
            "blobs": blobs,
            "replaced_store_id": listed.replaced,
        }))
    }
}

/// What the marker slot runs: a marker check, or an adoption's listing of the same folder.
#[derive(Debug, Clone)]
pub(crate) enum MarkerTask {
    Check(MarkerOutcome),
    Adopt(Result<Listed, AdoptRefusal>),
}

#[derive(Debug, Clone)]
pub(crate) enum AdoptRefusal {
    Unavailable,
    NotAdoptable {
        unknown_files: Vec<String>,
        unknown_count: usize,
        size_mismatches: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Listed {
    listing: Vec<String>,
    replaced: Option<String>,
}

fn inspect_for_adoption(
    root: &Path,
    store_id: &str,
    known: &KnownNames,
    seams: &Seams,
) -> Result<Listed, AdoptRefusal> {
    let unavailable = || AdoptRefusal::Unavailable;
    fs_event(seams, FsEvent::MarkerCheck { root }).map_err(|_| unavailable())?;
    for path in [root.to_path_buf(), root.join(BLOBS_DIR)] {
        if linked(&path).map_err(|_| unavailable())? == Some(true) {
            return Err(unavailable());
        }
    }
    let replaced = match read_marker(root, store_id) {
        MarkerRead::Absent | MarkerRead::Unparsable => None,
        MarkerRead::Other(id) => Some(id),
        MarkerRead::Ours => Some(store_id.to_owned()),
        MarkerRead::Unopenable => return Err(unavailable()),
    };
    let listing = list_blobs(root).map_err(|_| unavailable())?;
    let mut unknown = Vec::new();
    let mut size_mismatches = Vec::new();
    for name in &listing {
        let path = root.join(BLOBS_DIR).join(name);
        let regular_len = match entry_kind(&path) {
            Ok(Some(len)) => len,
            Ok(None) => {
                unknown.push(name.clone());
                continue;
            }
            Err(_) => return Err(unavailable()),
        };
        match known.models.get(name) {
            Some(&size) if size != regular_len => size_mismatches.push(name.clone()),
            Some(_) => {}
            None if known.recorded.contains(name) => {}
            None => unknown.push(name.clone()),
        }
    }
    if !unknown.is_empty() || !size_mismatches.is_empty() {
        unknown.sort();
        size_mismatches.sort();
        let unknown_count = unknown.len();
        unknown.truncate(MAX_REFUSED_NAMES);
        return Err(AdoptRefusal::NotAdoptable {
            unknown_files: unknown,
            unknown_count,
            size_mismatches,
        });
    }
    Ok(Listed { listing, replaced })
}

pub(crate) fn read_free_space(path: &Path, seams: &Seams) -> io::Result<u64> {
    let mut free = None;
    fs_event(
        seams,
        FsEvent::FreeSpace {
            path,
            free: &mut free,
        },
    )?;
    match free {
        Some(free) => Ok(free),
        None => fs4::available_space(path),
    }
}
