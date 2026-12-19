//! The live move of the model store to another folder: target checks, copy with digest and
//! sync, the switch, and an undo that removes only what the move created.

use std::collections::HashSet;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::StatusCode;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, AuditCloser};
use simi_store::Durability;
use simi_store::rusqlite::params;
use tokio::sync::OwnedRwLockWriteGuard;

use super::store::{
    BLOBS_DIR, CHECK_BOUND, Located, MARKER_FILE, PARTIAL_SUFFIX, StoreState, Sweep, TMP_DIR,
    read_free_space, read_marker_id, write_marker,
};
use super::{
    ModelStoreMove, ModelStoreMoveFailure as Failure, ModelStoreMoveRequest, ModelStoreMoveState,
    ModelStoreUnavailableReason, PathIdentity, StorePath, fs_event, outcome_of,
};
use crate::download::{BlobRefusal, is_link, open_blob};
use crate::error::ModelsError;
use crate::seams::{FsEvent, Point, Seams};
use crate::{FleetModels, actor_name, now_ms};

/// Room left on the target volume after the copy.
const MOVE_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;
/// One read and write of the copy; a stop takes effect within one buffer.
const COPY_BUFFER: usize = 1024 * 1024;

/// The move as the store view shows it. In memory only: the audit row is the record.
#[derive(Debug, Clone)]
pub(crate) struct MoveStatus {
    target: String,
    by: String,
    at_ms: i64,
    state: ModelStoreMoveState,
}

/// What a target inspection decided. Runs in the target slot.
#[derive(Debug, Clone)]
pub(crate) enum Inspection {
    /// The target is the current store.
    Same,
    Ready {
        /// Folders the inspection created, outermost first.
        created: Vec<PathBuf>,
        had_marker: bool,
    },
    Refused(&'static str),
    NoRoom {
        needed: u64,
        free: u64,
    },
}

pub(crate) enum Prepared {
    Same,
    Start(Box<Plan>),
}

pub(crate) struct Plan {
    guard: OwnedRwLockWriteGuard<()>,
    from: Located,
    from_available: bool,
    target: PathBuf,
    target_text: String,
    blobs: Vec<(String, u64)>,
    discard_missing: bool,
    created: Vec<PathBuf>,
    had_marker: bool,
}

struct TargetCheck {
    target: PathBuf,
    current: PathBuf,
    current_available: bool,
    current_reachable: bool,
    store_id: String,
    seams: Seams,
    needed: u64,
}

fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    hex::encode(bytes)
}

fn undo(created: &[PathBuf]) {
    for path in created.iter().rev() {
        let removed = match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir(path),
            Ok(_) => std::fs::remove_file(path),
            Err(_) => Ok(()),
        };
        if let Err(error) = removed {
            tracing::warn!(%error, path = %path.display(), "a path a failed move created stays");
        }
    }
}

/// The root entries of a store and the folders inside its `blobs/` and `tmp/`. A store holds
/// only its marker, `blobs/` and `tmp/`, so a path that appears here while a move creates its
/// target folders means the target is inside the store under another name.
fn store_shape(root: &Path) -> Option<HashSet<PathBuf>> {
    let mut shape = HashSet::new();
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        shape.insert(entry.path());
    }
    for folder in [BLOBS_DIR, TMP_DIR] {
        let Ok(entries) = std::fs::read_dir(root.join(folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) if meta.is_dir() || is_link(&meta) => {
                    shape.insert(entry.path());
                }
                _ => {}
            }
        }
    }
    Some(shape)
}

/// What an existing target holds: `Ok(true)` when it carries this GCS's marker.
fn target_contents(target: &Path, store_id: &str) -> Result<bool, &'static str> {
    let entries = std::fs::read_dir(target).map_err(|_| "unwritable")?;
    let mut names = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(|_| "unwritable")?;
        names.insert(entry.file_name().to_string_lossy().into_owned());
    }
    if names
        .iter()
        .any(|name| ![MARKER_FILE, BLOBS_DIR, TMP_DIR].contains(&name.as_str()))
    {
        return Err("not_empty");
    }
    let had_marker = if names.contains(MARKER_FILE) {
        match read_marker_id(target) {
            Some(id) if id == store_id => true,
            Some(_) => return Err("other_store"),
            None => return Err("not_empty"),
        }
    } else {
        false
    };
    for folder in [BLOBS_DIR, TMP_DIR] {
        let path = target.join(folder);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link(&meta) || !meta.is_dir() {
            return Err("not_empty");
        }
        let empty = std::fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_none());
        if !had_marker && !empty {
            return Err("not_empty");
        }
    }
    Ok(had_marker)
}

/// Writes a probe into the current store's `tmp/` and looks for it under the target: found,
/// the target is the current store under another name.
fn alias_probe(current: &Path, target: &Path, seams: &Seams) -> bool {
    let name = format!("simi-probe-{}", random_hex());
    let probe = current.join(TMP_DIR).join(&name);
    if fs_event(seams, FsEvent::Probe { path: &probe }).is_err()
        || std::fs::File::create(&probe).is_err()
    {
        return false;
    }
    let found = target.join(TMP_DIR).join(&name).exists();
    let _ = std::fs::remove_file(&probe);
    found
}

fn writable_probe(target: &Path, seams: &Seams) -> bool {
    let probe = target.join(format!("simi-probe-{}", random_hex()));
    if fs_event(seams, FsEvent::Probe { path: &probe }).is_err()
        || std::fs::File::create(&probe).is_err()
    {
        return false;
    }
    std::fs::remove_file(&probe).is_ok()
}

/// Creates the target's missing folders one level at a time, recording each.
fn create_missing(target: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut path = target;
    while std::fs::symlink_metadata(path).is_err() {
        missing.push(path.to_path_buf());
        match path.parent() {
            Some(parent) => path = parent,
            None => break,
        }
    }
    for folder in missing.into_iter().rev() {
        std::fs::create_dir(&folder)?;
        created.push(folder);
    }
    Ok(())
}

/// Every check of a move target, on one blocking thread.
fn inspect_target(check: TargetCheck) -> Inspection {
    let TargetCheck {
        target,
        current,
        current_available,
        current_reachable,
        store_id,
        seams,
        needed,
    } = check;
    if fs_event(&seams, FsEvent::TargetInspect { target: &target }).is_err() {
        return Inspection::Refused("unreachable");
    }
    let exists = match std::fs::symlink_metadata(&target) {
        Ok(meta) if is_link(&meta) => return Inspection::Refused("linked"),
        Ok(meta) if !meta.is_dir() => return Inspection::Refused("not_a_directory"),
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            return Inspection::Refused("not_a_directory");
        }
        Err(_) => return Inspection::Refused("unwritable"),
    };
    let Ok(target_id) = PathIdentity::of_with(&target, &seams) else {
        return Inspection::Refused("unwritable");
    };
    if current_reachable && let Ok(current_id) = PathIdentity::of_with(&current, &seams) {
        if target_id == current_id {
            return Inspection::Same;
        }
        if target_id.is_within(&current_id) || current_id.is_within(&target_id) {
            return Inspection::Refused("nested");
        }
    }
    if exists && current_available && alias_probe(&current, &target, &seams) {
        return Inspection::Same;
    }
    let had_marker = if exists {
        match target_contents(&target, &store_id) {
            Ok(had_marker) => had_marker,
            Err(reason) => return Inspection::Refused(reason),
        }
    } else {
        false
    };
    let shape_before = current_available.then(|| store_shape(&current)).flatten();
    let mut created = Vec::new();
    if create_missing(&target, &mut created).is_err() {
        undo(&created);
        return Inspection::Refused("unwritable");
    }
    if !created.is_empty()
        && let Some(before) = shape_before
        && store_shape(&current).is_none_or(|after| !after.is_subset(&before))
    {
        undo(&created);
        return Inspection::Refused("nested");
    }
    if !writable_probe(&target, &seams) {
        undo(&created);
        return Inspection::Refused("unwritable");
    }
    match read_free_space(&target, &seams) {
        Err(_) => {
            undo(&created);
            Inspection::Refused("space_unknown")
        }
        Ok(free) if free < needed => {
            undo(&created);
            Inspection::NoRoom { needed, free }
        }
        Ok(_) => Inspection::Ready {
            created,
            had_marker,
        },
    }
}

fn write_failure(error: &io::Error) -> Failure {
    if error.kind() == io::ErrorKind::StorageFull {
        Failure::InsufficientStorage
    } else {
        Failure::Io
    }
}

enum CopyOutcome {
    Kept,
    Copied(u64),
    Discarded,
}

/// Hashes the file at `path` when it is a regular file of `size` bytes.
fn verified(path: &Path, size: u64, sha256: &str) -> bool {
    let Ok((mut file, _)) = open_blob(path, size) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; COPY_BUFFER];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return false,
        }
    }
    hex::encode(hasher.finalize()) == sha256
}

struct BlobCopy {
    models: FleetModels,
    source: PathBuf,
    target: PathBuf,
    sha256: String,
    size: u64,
    discard_missing: bool,
    stop: Arc<AtomicBool>,
}

impl BlobCopy {
    /// Copies one blob to `<sha256>.partial`, checks its digest, syncs it and renames it into
    /// place. Blocking.
    fn run(self, created: &mut Vec<PathBuf>) -> Result<CopyOutcome, Failure> {
        let seams = self.models.inner.seams.clone();
        let sha = self.sha256.clone();
        let dest = self.target.join(BLOBS_DIR).join(&self.sha256);
        if verified(&dest, self.size, &self.sha256) {
            return Ok(CopyOutcome::Kept);
        }
        let source = self.source.join(BLOBS_DIR).join(&self.sha256);
        let (mut input, stamp) = match open_blob(&source, self.size) {
            Ok(opened) => opened,
            Err(BlobRefusal::Missing) if self.discard_missing => return Ok(CopyOutcome::Discarded),
            Err(BlobRefusal::Missing) => return Err(Failure::SourceMissing { sha256: sha }),
            Err(BlobRefusal::Placeholder(_)) => {
                return Err(Failure::SourceUnreadable { sha256: sha });
            }
            Err(BlobRefusal::SizeMismatch(stamp)) => {
                self.models.mark_corrupt(&self.sha256, stamp);
                return Err(Failure::SourceCorrupt { sha256: sha });
            }
            Err(BlobRefusal::NotRegular) => return Err(Failure::SourceCorrupt { sha256: sha }),
            Err(BlobRefusal::Io(error)) => {
                tracing::error!(%error, sha256 = sha, "a move could not open a source blob");
                return Err(Failure::Io);
            }
        };
        let partial = self
            .target
            .join(BLOBS_DIR)
            .join(format!("{}{PARTIAL_SUFFIX}", self.sha256));
        let mut output = std::fs::File::create(&partial).map_err(|error| write_failure(&error))?;
        created.push(partial.clone());
        let mut hasher = Sha256::new();
        let mut copied = 0u64;
        let mut buffer = vec![0u8; COPY_BUFFER];
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(Failure::Stopped);
            }
            let read = input.read(&mut buffer).map_err(|_| Failure::Io)?;
            if read == 0 {
                break;
            }
            fs_event(
                &seams,
                FsEvent::MoveWrite {
                    sha256: &self.sha256,
                    len: read,
                },
            )
            .map_err(|error| write_failure(&error))?;
            output
                .write_all(&buffer[..read])
                .map_err(|error| write_failure(&error))?;
            hasher.update(&buffer[..read]);
            copied += read as u64;
            self.models.move_progress(read as u64);
        }
        if copied != self.size || hex::encode(hasher.finalize()) != self.sha256 {
            self.models.mark_corrupt(&self.sha256, stamp);
            return Err(Failure::SourceCorrupt { sha256: sha });
        }
        fs_event(&seams, FsEvent::MoveSyncFile { path: &partial }).map_err(|_| Failure::Io)?;
        output.sync_all().map_err(|_| Failure::Io)?;
        drop(output);
        std::fs::rename(&partial, &dest).map_err(|_| Failure::Io)?;
        if let Some(last) = created.last_mut() {
            *last = dest;
        }
        Ok(CopyOutcome::Copied(copied))
    }
}

/// Puts `blobs/`, `tmp/` and the marker into the target, and drops `.partial` files a stopped
/// move left. Blocking.
fn prepare_target(
    target: &Path,
    store_id: &str,
    had_marker: bool,
    seams: &Seams,
    created: &mut Vec<PathBuf>,
) -> Result<(), Failure> {
    for folder in [BLOBS_DIR, TMP_DIR] {
        let path = target.join(folder);
        if std::fs::symlink_metadata(&path).is_err() {
            std::fs::create_dir(&path).map_err(|error| write_failure(&error))?;
            created.push(path);
        }
    }
    if !had_marker {
        write_marker(target, store_id, Some(seams)).map_err(|error| write_failure(&error))?;
        created.push(target.join(MARKER_FILE));
    }
    if let Ok(entries) = std::fs::read_dir(target.join(BLOBS_DIR)) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(PARTIAL_SUFFIX)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_unc(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

#[cfg(windows)]
fn flush_dir(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?
        .sync_all()
}

#[cfg(not(windows))]
fn flush_dir(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// A folder flush the file system refuses by design: logged and tolerated.
fn flush_refused(error: &io::Error, target: &Path) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_ACCESS_DENIED: i32 = 5;
        match error.raw_os_error() {
            Some(ERROR_INVALID_FUNCTION) => return true,
            Some(ERROR_ACCESS_DENIED) if is_unc(target) => return true,
            _ => {}
        }
    }
    let _ = target;
    false
}

/// Flushes `blobs/`, the root, then each created folder's parent outward. Blocking.
fn flush_folders(target: &Path, created: &[PathBuf], seams: &Seams) -> Result<(), Failure> {
    let mut order = vec![target.join(BLOBS_DIR), target.to_path_buf()];
    let mut folder = target.to_path_buf();
    while created.contains(&folder) {
        let Some(parent) = folder.parent() else {
            break;
        };
        order.push(parent.to_path_buf());
        folder = parent.to_path_buf();
    }
    for path in order {
        fs_event(seams, FsEvent::MoveSyncDir { path: &path }).map_err(|_| Failure::Io)?;
        if let Err(error) = flush_dir(&path) {
            if flush_refused(&error, target) {
                tracing::warn!(%error, path = %path.display(), "a folder flush was refused");
            } else {
                tracing::error!(%error, path = %path.display(), "a folder flush failed");
                return Err(Failure::Io);
            }
        }
    }
    Ok(())
}

/// Sets the move to `failed { io }` when the move task ends without reporting, as a panic does.
struct PanicGuard {
    models: FleetModels,
    armed: bool,
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if self.armed {
            self.models.end_move(ModelStoreMoveState::Failed {
                at_ms: now_ms(),
                failure: Failure::Io,
            });
        }
    }
}

/// Runs `work` on a blocking thread with the move's created-path record. A panic there panics
/// the move task, so the panic guard reports it.
async fn blocking<T: Send + 'static>(
    created: &mut Vec<PathBuf>,
    work: impl FnOnce(&mut Vec<PathBuf>) -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    let mut record = std::mem::take(created);
    let joined = tokio::task::spawn_blocking(move || {
        let result = work(&mut record);
        (record, result)
    })
    .await;
    match joined {
        Ok((record, result)) => {
            *created = record;
            result
        }
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(Failure::Io),
    }
}

/// What a finished copy reports.
struct Switched {
    copied_bytes: u64,
    blobs: usize,
    discarded: Vec<String>,
}

impl FleetModels {
    pub(crate) fn moving(&self) -> bool {
        self.inner
            .moving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|status| matches!(status.state, ModelStoreMoveState::Copying { .. }))
    }

    pub(crate) fn move_view(&self) -> Option<ModelStoreMove> {
        self.inner
            .moving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|status| ModelStoreMove {
                target: status.target.clone(),
                started_by: status.by.clone(),
                started_at_ms: status.at_ms,
                state: status.state.clone(),
            })
    }

    fn move_progress(&self, bytes: u64) {
        if let Some(status) = self
            .inner
            .moving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            && let ModelStoreMoveState::Copying { copied_bytes, .. } = &mut status.state
        {
            *copied_bytes += bytes;
        }
    }

    fn end_move(&self, state: ModelStoreMoveState) {
        if let Some(status) = self
            .inner
            .moving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            status.state = state;
        }
    }

    /// Every check before a move starts: the path allowlist, the store hold, and the target
    /// inspection within 2 s.
    pub(crate) async fn prepare_move(
        &self,
        actor: &Actor,
        request: ModelStoreMoveRequest,
    ) -> Result<Prepared, ModelsError> {
        let target = StorePath::parse(&request.path)
            .map_err(|reason| ModelsError::InvalidModelStorePath { reason })?;
        if self.moving() {
            return Err(ModelsError::ModelStoreMoving);
        }
        let guard = Arc::clone(&self.inner.store_use)
            .try_write_owned()
            .map_err(|_| {
                if self.moving() {
                    ModelsError::ModelStoreMoving
                } else {
                    ModelsError::ModelStoreBusy
                }
            })?;
        let location = self.location();
        let from_available = location.state == StoreState::Available;
        if !from_available && !request.discard_missing {
            return Err(FleetModels::unavailable(&location.path));
        }
        let blobs = self
            .inner
            .store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT sha256, size FROM models ORDER BY sha256")?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?.cast_unsigned(),
                        ))
                    })?
                    .collect::<simi_store::rusqlite::Result<Vec<_>>>()?;
                Ok::<_, ModelsError>(rows)
            })
            .await?;
        let used: u64 = blobs.iter().map(|(_, size)| size).sum();
        let check = TargetCheck {
            target: target.as_path().to_path_buf(),
            current: location.path.clone(),
            current_available: from_available,
            current_reachable: location.state
                != StoreState::Unavailable(ModelStoreUnavailableReason::Unreachable),
            store_id: self.inner.store_id.clone(),
            seams: self.inner.seams.clone(),
            needed: used.saturating_add(MOVE_MARGIN_BYTES),
        };
        let inspected = self
            .inner
            .target_slot
            .run_if_free(CHECK_BOUND, move || inspect_target(check))
            .await
            .flatten();
        match inspected {
            None => Err(ModelsError::InvalidModelStorePath {
                reason: "unreachable",
            }),
            Some(Inspection::Same) => Ok(Prepared::Same),
            Some(Inspection::Refused(reason)) => Err(ModelsError::InvalidModelStorePath { reason }),
            Some(Inspection::NoRoom { needed, free }) => Err(ModelsError::InsufficientStorage {
                needed_bytes: needed,
                free_bytes: free,
            }),
            Some(Inspection::Ready {
                created,
                had_marker,
            }) => {
                let target_text = request.path.clone();
                *self
                    .inner
                    .moving
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(MoveStatus {
                    target: target_text.clone(),
                    by: actor_name(actor),
                    at_ms: now_ms(),
                    state: ModelStoreMoveState::Copying {
                        copied_bytes: 0,
                        total_bytes: if from_available { used } else { 0 },
                    },
                });
                Ok(Prepared::Start(Box::new(Plan {
                    guard,
                    from: Located {
                        root: location.path,
                        generation: location.generation,
                    },
                    from_available,
                    target: target.as_path().to_path_buf(),
                    target_text,
                    blobs,
                    discard_missing: request.discard_missing,
                    created,
                    had_marker,
                })))
            }
        }
    }

    pub(crate) fn spawn_move(&self, plan: Plan, closer: AuditCloser) {
        let models = self.clone();
        tokio::spawn(async move { models.run_move(plan, closer).await });
    }

    async fn run_move(self, plan: Plan, closer: AuditCloser) {
        let mut panic_guard = PanicGuard {
            models: self.clone(),
            armed: true,
        };
        let Plan {
            guard,
            from,
            from_available,
            target,
            target_text,
            blobs,
            discard_missing,
            mut created,
            had_marker,
        } = plan;
        let from_text = from.root.display().to_string();
        let result = self
            .copy_and_switch(
                &from,
                from_available,
                &target,
                &target_text,
                blobs,
                discard_missing,
                &mut created,
                had_marker,
            )
            .await;
        panic_guard.armed = false;
        match result {
            Ok(switched) => {
                tracing::info!(from = from_text, to = target_text, "model store moved");
                self.end_move(ModelStoreMoveState::Done {
                    at_ms: now_ms(),
                    discarded: switched.discarded.clone(),
                });
                closer.close(
                    StatusCode::OK,
                    Some(outcome_of(json!({
                        "from": from_text,
                        "to": target_text,
                        "copied_bytes": switched.copied_bytes,
                        "blobs": switched.blobs,
                        "discarded": switched.discarded,
                    }))),
                );
            }
            Err(failure) => {
                tracing::error!(?failure, to = target_text, "a model store move failed");
                let status = match failure {
                    Failure::Stopped => StatusCode::SERVICE_UNAVAILABLE,
                    Failure::InsufficientStorage => StatusCode::INSUFFICIENT_STORAGE,
                    Failure::Io => StatusCode::INTERNAL_SERVER_ERROR,
                    _ => StatusCode::CONFLICT,
                };
                if failure != Failure::Stopped {
                    let record = std::mem::take(&mut created);
                    let _ = tokio::task::spawn_blocking(move || undo(&record)).await;
                }
                let mut outcome = json!({
                    "reason": failure.reason(),
                    "from": from_text,
                    "to": target_text,
                });
                if let Some(sha256) = failure.sha256() {
                    outcome["sha256"] = json!(sha256);
                }
                self.end_move(ModelStoreMoveState::Failed {
                    at_ms: now_ms(),
                    failure,
                });
                closer.close(status, Some(outcome_of(outcome)));
            }
        }
        drop(guard);
    }

    fn stopped(&self) -> Result<(), Failure> {
        if self.inner.stop_flag.load(Ordering::SeqCst) {
            Err(Failure::Stopped)
        } else {
            Ok(())
        }
    }

    #[expect(clippy::too_many_arguments, reason = "the parts of one move plan")]
    async fn copy_and_switch(
        &self,
        from: &Located,
        from_available: bool,
        target: &Path,
        target_text: &str,
        blobs: Vec<(String, u64)>,
        discard_missing: bool,
        created: &mut Vec<PathBuf>,
        had_marker: bool,
    ) -> Result<Switched, Failure> {
        {
            let target = target.to_path_buf();
            let store_id = self.inner.store_id.clone();
            let seams = self.inner.seams.clone();
            blocking(created, move |created| {
                prepare_target(&target, &store_id, had_marker, &seams, created)
            })
            .await?;
        }
        let mut copied_bytes = 0;
        let mut present = 0;
        let mut discarded = Vec::new();
        for (sha256, size) in blobs {
            self.stopped()?;
            if !from_available {
                discarded.push(sha256);
                continue;
            }
            let copy = BlobCopy {
                models: self.clone(),
                source: from.root.clone(),
                target: target.to_path_buf(),
                sha256: sha256.clone(),
                size,
                discard_missing,
                stop: Arc::clone(&self.inner.stop_flag),
            };
            match blocking(created, move |created| copy.run(created)).await? {
                CopyOutcome::Kept => present += 1,
                CopyOutcome::Copied(bytes) => {
                    present += 1;
                    copied_bytes += bytes;
                }
                CopyOutcome::Discarded => discarded.push(sha256),
            }
        }
        self.stopped()?;
        {
            let target = target.to_path_buf();
            let seams = self.inner.seams.clone();
            let folders = created.clone();
            blocking(created, move |_| flush_folders(&target, &folders, &seams)).await?;
        }
        self.stopped()?;
        fs_event(&self.inner.seams, FsEvent::MoveSwitch).map_err(|_| Failure::Io)?;
        let (path, previous) = (target_text.to_owned(), from.root.display().to_string());
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE model_settings SET store_path = ?1, previous_store_path = ?2 \
                     WHERE id = 1",
                    params![path, previous],
                )?;
                Ok::<_, ModelsError>(())
            })
            .await
            .map_err(|_| Failure::Io)?;
        self.point(Point::MoveSwitchWritten).await;
        let generation = {
            let _blobs = self.inner.blobs.lock().await;
            let mut generation = 0;
            self.update_location(|location| {
                location.path = PathBuf::from(target_text);
                location.default = false;
                location.state = StoreState::Available;
                location.checked_at = tokio::time::Instant::now();
                location.generation += 1;
                generation = location.generation;
            });
            generation
        };
        self.sweep(
            &Located {
                root: PathBuf::from(target_text),
                generation,
            },
            Sweep::Orphans,
        )
        .await;
        Ok(Switched {
            copied_bytes,
            blobs: present,
            discarded,
        })
    }
}
