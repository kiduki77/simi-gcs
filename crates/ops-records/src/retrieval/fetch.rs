//! Running one job: fetching each file in ranged chunks into the job's partial directory,
//! verifying it, and committing the job with the index row while the verified files move into the
//! generation's archive directory.

use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read, Write as _};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use ops_api::{BlockReason, Sysid};
use sha2::{Digest, Sha256};
use simi_store::rusqlite::params;
use simi_store::{Durability, StoreError};

use super::book::{Change, Epoch};
use super::jobs::{directory_generations, load, prune, to_i64};
use super::{
    ChunkRequest, Inner, Job, PauseRequest, RetrievalJob, RetrievalReason, RetrievalState,
    SlotGuard, Stop, blocked,
};
use crate::RecordsError;
use crate::index::{self, PutError, SortieFile};
use crate::unix_ms;

/// The sortie's slot while a job runs. The write that stores how the job ended frees it inside its
/// transaction, once nothing is left to do under the slot: the store serializes writes, so a start
/// that takes the slot then plans after that write, and no reader sees the job ended while its slot
/// is still held.
type Slot = Arc<Mutex<Option<SlotGuard>>>;

/// One run of a job by its task: the book epoch it writes under and the cancel and pause it stops
/// on.
pub(super) struct Attempt {
    pub(super) epoch: Epoch,
    pub(super) cancelled: Arc<AtomicI64>,
    pub(super) pause: PauseRequest,
}

impl Attempt {
    fn cancelled(&self, id: i64) -> bool {
        self.cancelled.load(Ordering::SeqCst) == id
    }

    /// A person's cancel, then a person's pause, of job `id`.
    fn stop_asked(&self, id: i64) -> Option<Stop> {
        if self.cancelled(id) {
            Some(Stop::Cancelled)
        } else if self.pause.is_requested() {
            Some(Stop::Paused)
        } else {
            None
        }
    }
}

/// How a job's task ended.
pub(super) enum Ended {
    /// As the store holds the job now, for the task to publish.
    Stored(RetrievalJob),
    /// The task could not write its end.
    Unsaved,
    /// A person paused it. The task wrote nothing; the pause writes and publishes the job.
    Paused,
}

fn free(slot: &Slot) {
    drop(slot.lock().unwrap_or_else(PoisonError::into_inner).take());
}

/// Fetches and verifies every file, and commits the job's `verified` transition with the index row
/// and the files. Whatever stops it short is written as the job's state, unless a person cancelled
/// or paused it. The sortie's slot is free by the time it returns. `superseded` is the generation
/// of the open job this job's start replaced.
pub(super) async fn run(
    inner: &Arc<Inner>,
    mut job: Job,
    attempt: &Attempt,
    guard: SlotGuard,
    superseded: Option<NonZeroU64>,
) -> Ended {
    let slot: Slot = Arc::new(Mutex::new(Some(guard)));
    let fetched = fetch_all(inner, &job, attempt).await;
    let now = unix_ms(SystemTime::now());
    let staging = inner.staging(job.id);
    let (state, reason, received) = match fetched {
        Ok(received) => match commit(inner, &job, now, Arc::clone(&slot), superseded).await {
            Ok(Committed::Indexed { replaced }) => {
                (inner.parts.on_indexed)();
                // Only a replaced generation leaves work after the commit, so a sortie retrieved at
                // one generation frees its slot as soon as the store says verified.
                if !replaced.is_empty() {
                    let _ = tokio::task::spawn_blocking(move || {
                        for dir in &replaced {
                            remove_dir_if_present(dir);
                        }
                    })
                    .await;
                }
                free(&slot);
                (RetrievalState::Verified, None, received)
            }
            // Cancelled between the last chunk and the commit: the cancel stands.
            Ok(Committed::NotRunning) => return stopped_by_cancel(inner, job.id, staging).await,
            Ok(Committed::HeldOtherwise) => (
                RetrievalState::Failed,
                Some(RetrievalReason::SortieChanged),
                received,
            ),
            Ok(Committed::HeldNewer) => (
                RetrievalState::Failed,
                Some(RetrievalReason::NewerGeneration),
                received,
            ),
            Err(error) => {
                tracing::error!(%error, job = job.id, "verified sortie not indexed");
                // The transaction freed the slot before its commit failed: another start may own
                // the job now, so this task writes nothing more and the row stays `running`.
                if slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_none()
                {
                    return Ended::Unsaved;
                }
                (
                    RetrievalState::Failed,
                    Some(RetrievalReason::ArchiveWriteFailed),
                    received,
                )
            }
        },
        Err((Stop::Cancelled, _)) => return stopped_by_cancel(inner, job.id, staging).await,
        Err((Stop::Paused, _)) => {
            free(&slot);
            // A cancel that found the slot still held left the partial files to this task.
            if attempt.cancelled(job.id) {
                return stopped_by_cancel(inner, job.id, staging).await;
            }
            return Ended::Paused;
        }
        Err((Stop::At(state, reason), received)) => (state, Some(reason), received),
    };
    if state != RetrievalState::Verified {
        let held = Arc::clone(&slot);
        let stored = inner
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                let changed = tx.execute(
                    "UPDATE retrieval_jobs SET state = ?2, reason = ?3, received_bytes = ?4,
                         updated_at_ms = ?5 WHERE id = ?1 AND state = 'running'",
                    params![
                        job.id,
                        state.as_str(),
                        reason.map(RetrievalReason::as_str),
                        to_i64(received),
                        now
                    ],
                )?;
                prune(tx, now)?;
                free(&held);
                Ok::<_, StoreError>(changed == 1)
            })
            .await;
        free(&slot);
        match stored {
            Ok(true) if !state.is_open() => {
                let staged = staging.clone();
                let _ = tokio::task::spawn_blocking(move || remove_dir_if_present(&staged)).await;
            }
            Ok(true) => {}
            Ok(false) => return stopped_by_cancel(inner, job.id, staging).await,
            Err(error) => {
                tracing::error!(%error, job = job.id, "retrieval state not saved");
                return Ended::Unsaved;
            }
        }
    }
    job.state = state;
    job.reason = reason;
    job.received_bytes = received;
    job.updated_at_ms = now;
    Ended::Stored(job.view())
}

/// What the store says of a job someone else moved, as a cancel did. A cancelled job's partial
/// files go.
async fn stopped_by_cancel(inner: &Inner, id: i64, staging: std::path::PathBuf) -> Ended {
    let job = match inner.parts.store.read(move |conn| load(conn, id)).await {
        Ok(Some(job)) => job,
        Ok(None) => return Ended::Unsaved,
        Err(error) => {
            tracing::error!(%error, job = id, "retrieval job not read back");
            return Ended::Unsaved;
        }
    };
    if job.state == RetrievalState::Cancelled {
        let _ = tokio::task::spawn_blocking(move || remove_dir_if_present(&staging)).await;
    }
    Ended::Stored(job.view())
}

/// How a commit ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Committed {
    /// Indexed. `replaced` holds the directory of the generation the index named before this
    /// commit and, unless the restore marker exists, of the generation of the open job this job's
    /// start superseded: each only when it differs from the new one, exists, and neither the index
    /// nor an open job names it now for any spelling of the key a volume that folds case shares
    /// it with. It is removed after the commit. Any other unnamed generation is left for the
    /// startup sweep or a person.
    Indexed { replaced: Vec<PathBuf> },
    /// The job is no longer running, as when it was cancelled. Nothing was written or moved.
    NotRunning,
    /// The index holds this generation with other bytes at one of the job's paths, which the
    /// vehicle's contract rules out. Nothing was written or moved.
    HeldOtherwise,
    /// The index holds a newer generation. Nothing was written or moved.
    HeldNewer,
}

/// The job's `verified` transition and its index row, in one transaction, with the verified files
/// moved into the generation's directory as its last step. A failed move rolls the transaction
/// back. No move replaces a file the index names with other bytes, so whether the commit lands or
/// not, every file the index names holds its sha256.
pub(super) async fn commit(
    inner: &Inner,
    job: &Job,
    now: i64,
    slot: Slot,
    superseded: Option<NonZeroU64>,
) -> Result<Committed, StoreError> {
    let entry = job.index_entry();
    let (id, total, key, generation) = (job.id, job.total_bytes, job.key.clone(), job.generation);
    let (files, staging, generation_dir, sortie_dir) = (
        job.files.clone(),
        inner.staging(job.id),
        inner.parts.archive.generation_dir(&job.key, job.generation),
        inner.parts.archive.sortie_dir(&job.key),
    );
    let archive = inner.parts.archive.clone();
    inner
        .parts
        .store
        .write(Durability::Critical, move |tx| {
            let held = index::get(tx, &key)?;
            let previous = held.as_ref().map(|held| held.row.generation);
            if let Some(held) = held {
                if held.row.generation > generation {
                    return Ok(Committed::HeldNewer);
                }
                if held.row.generation == generation {
                    let named: HashMap<&str, &str> = held
                        .files
                        .iter()
                        .map(|file| (file.path.as_str(), file.sha256.as_str()))
                        .collect();
                    if files.iter().any(|file| {
                        named
                            .get(file.path.as_str())
                            .is_some_and(|sha256| *sha256 != file.sha256)
                    }) {
                        return Ok(Committed::HeldOtherwise);
                    }
                }
            }
            let changed = tx.execute(
                "UPDATE retrieval_jobs SET state = 'verified', reason = NULL,
                     received_bytes = ?2, updated_at_ms = ?3 WHERE id = ?1 AND state = 'running'",
                params![id, to_i64(total), now],
            )?;
            if changed == 0 {
                return Ok(Committed::NotRunning);
            }
            index::put(tx, &entry, now).map_err(|error| match error {
                PutError::Store(error) => error,
                PutError::InvalidFile(path) => StoreError::from(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("sortie file {path:?} is not archivable"),
                )),
            })?;
            prune(tx, now)?;
            let kept = directory_generations(tx, &key)?;
            publish_files(&files, &staging, &generation_dir)?;
            // Every verified file has moved out, so a commit that still fails loses nothing here.
            remove_dir_if_present(&staging);
            let mut evidence: Vec<NonZeroU64> = previous.into_iter().collect();
            if !archive.restored() {
                evidence.extend(superseded);
            }
            evidence.sort_unstable();
            evidence.dedup();
            let replaced: Vec<PathBuf> = evidence
                .into_iter()
                .filter(|old| *old != generation && !kept.contains(old))
                .map(|old| sortie_dir.join(index::generation_dir_name(old)))
                .filter(|dir| std::fs::symlink_metadata(dir).is_ok_and(|found| found.is_dir()))
                .collect();
            if replaced.is_empty() {
                free(&slot);
            }
            Ok(Committed::Indexed { replaced })
        })
        .await
}

/// Every file verified, in the archive already or staged. The bytes held so far go with a stop.
pub(super) async fn fetch_all(
    inner: &Inner,
    job: &Job,
    attempt: &Attempt,
) -> Result<u64, (Stop, u64)> {
    let staging = inner.staging(job.id);
    let generation_dir = inner.parts.archive.generation_dir(&job.key, job.generation);
    let mut received = 0;
    for file in &job.files {
        let held = fetch_file(
            inner,
            job,
            file,
            &staging,
            &generation_dir,
            received,
            attempt,
        )
        .await;
        match held {
            Ok(()) => received += file.bytes,
            Err((stop, bytes)) => return Err((stop, received + bytes)),
        }
        progress(inner, attempt, job, received);
    }
    Ok(received)
}

fn progress(inner: &Inner, attempt: &Attempt, job: &Job, received: u64) {
    inner.book.change(
        attempt.epoch,
        Change::Progress {
            id: job.id,
            received,
        },
    );
}

/// One file to its verified staged copy, unless the generation's directory already holds it with
/// its sha256. The bytes of this file held so far go with a stop.
pub(super) async fn fetch_file(
    inner: &Inner,
    job: &Job,
    file: &SortieFile,
    staging: &Path,
    generation_dir: &Path,
    before: u64,
    attempt: &Attempt,
) -> Result<(), (Stop, u64)> {
    if let Some(stop) = attempt.stop_asked(job.id) {
        return Err((stop, 0));
    }
    let target = generation_dir.join(&file.path);
    let staged = staging.join(staged_name(file));
    let part = staging.join(part_name(file));
    let expected = file.clone();
    let (archived, verified) =
        blocking(move || Ok((matches(&target, &expected)?, matches(&staged, &expected)?)))
            .await
            .map_err(|error| (Stop::from(error), 0))?;
    if archived || verified {
        return Ok(());
    }
    let start_part = part.clone();
    let size = file.bytes;
    let staging_dir = staging.to_owned();
    let mut offset = blocking(move || {
        std::fs::create_dir_all(&staging_dir)?;
        let len = file_len(&start_part).unwrap_or(0);
        if len > size {
            std::fs::remove_file(&start_part)?;
            return Ok(0);
        }
        Ok(len)
    })
    .await
    .map_err(|error| (Stop::from(error), 0))?;
    progress(inner, attempt, job, before + offset);
    while offset < file.bytes {
        if let Some(stop) = attempt.stop_asked(job.id) {
            return Err((stop, offset));
        }
        let paused = |reason| {
            (
                Stop::At(
                    RetrievalState::PausedArmed,
                    RetrievalReason::of_block(reason),
                ),
                offset,
            )
        };
        if let Err(RecordsError::VehicleArmed { reason }) = blocked(&inner.parts.guard, job.sysid) {
            return Err(paused(reason));
        }
        let len = inner.parts.chunk_bytes.min(file.bytes - offset);
        let request = ChunkRequest {
            device: job.key.device.clone(),
            sortie: job.key.sortie.clone(),
            path: file.path.clone(),
            offset,
            len,
            sha256: file.sha256.clone(),
            size: file.bytes,
        };
        // A vehicle that arms mid-chunk, or a person's pause, stops the chunk, not only the next
        // one. Nothing of an abandoned chunk is appended.
        let chunk = tokio::select! {
            chunk = inner.parts.files.fetch(job.sysid, request) => {
                chunk.map_err(|error| (Stop::of_chunk(error, job.trigger), offset))?
            }
            reason = until_blocked(inner, job.sysid) => return Err(paused(reason)),
            () = attempt.pause.requested() => return Err((Stop::Paused, offset)),
        };
        let got = chunk.len() as u64;
        if got == 0 || got > len {
            return Err((
                Stop::At(RetrievalState::Failed, RetrievalReason::ChunkInvalid),
                offset,
            ));
        }
        let append = part.clone();
        blocking(move || {
            let mut handle = OpenOptions::new().create(true).append(true).open(&append)?;
            handle.write_all(&chunk)?;
            handle.sync_data()
        })
        .await
        .map_err(|error| (Stop::from(error), offset))?;
        offset += got;
        progress(inner, attempt, job, before + offset);
    }
    let (sha256, part_path) = (file.sha256.clone(), part.clone());
    let hashed = blocking(move || sha256_file(&part_path))
        .await
        .map_err(|error| (Stop::from(error), offset))?;
    if hashed != sha256 {
        let _ = blocking(move || std::fs::remove_file(&part)).await;
        return Err((
            Stop::At(RetrievalState::Failed, RetrievalReason::HashMismatch),
            0,
        ));
    }
    let staged = staging.join(staged_name(file));
    blocking(move || std::fs::rename(&part, &staged))
        .await
        .map_err(|error| (Stop::from(error), offset))?;
    Ok(())
}

/// Resolves with the guard's reason once it blocks the vehicle, watching the fleet for the change.
async fn until_blocked(inner: &Inner, sysid: Sysid) -> BlockReason {
    let mut fleet = inner.parts.vehicles.subscribe();
    loop {
        if let Err(RecordsError::VehicleArmed { reason }) = blocked(&inner.parts.guard, sysid) {
            return reason;
        }
        if fleet.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

/// Moves each verified staged copy to its path in the generation's directory, and syncs every
/// directory a move wrote, up to the archive root, before the commit names the files. A file the
/// directory already held with its sha256 has no staged copy and stays. The generation's own
/// directory chain is synced even when nothing moved, as the earlier run of a resumed job may have
/// created it without syncing.
pub(super) fn publish_files(
    files: &[SortieFile],
    staging: &Path,
    generation_dir: &Path,
) -> io::Result<()> {
    std::fs::create_dir_all(generation_dir)?;
    // The generation, sortie and device directories and the archive root.
    let mut written: BTreeSet<PathBuf> = generation_dir
        .ancestors()
        .take(4)
        .map(Path::to_path_buf)
        .collect();
    for file in files {
        let staged = staging.join(staged_name(file));
        if !staged.is_file() {
            continue;
        }
        let target = generation_dir.join(&file.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
            written.extend(
                parent
                    .ancestors()
                    .take_while(|dir| dir.starts_with(generation_dir))
                    .map(Path::to_path_buf),
            );
        }
        std::fs::rename(&staged, &target)?;
    }
    for dir in &written {
        sync_dir(dir)?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// std opens no directory as a file on Windows. NTFS logs the rename's directory entries itself.
#[cfg(not(unix))]
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|panic| Err(io::Error::other(panic.to_string())))
}

/// Whether `path` holds exactly `file`'s bytes.
pub(super) fn matches(path: &Path, file: &SortieFile) -> io::Result<bool> {
    if file_len(path) != Some(file.bytes) {
        return Ok(false);
    }
    Ok(sha256_file(path)? == file.sha256)
}

pub(crate) fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| metadata.len())
}

pub(super) fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_of(&mut std::fs::File::open(path)?)
}

pub(crate) fn sha256_of(reader: &mut impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// One name per path and content, so a changed file never resumes from another file's bytes.
pub(super) fn staged_name(file: &SortieFile) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file.path.as_bytes());
    hasher.update([0]);
    hasher.update(file.sha256.as_bytes());
    hex(&hasher.finalize()[..16])
}

pub(super) fn part_name(file: &SortieFile) -> String {
    format!("{}.part", staged_name(file))
}

pub(super) fn remove_dir_if_present(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, dir = %dir.display(), "partial files not removed"),
    }
}

/// Free and total bytes of the volume the archive is on, read at its nearest existing directory.
pub(super) fn space(root: &Path) -> Option<(u64, u64)> {
    let existing = root.ancestors().find(|dir| dir.is_dir())?;
    let free = fs4::available_space(existing).ok()?;
    let total = fs4::total_space(existing).ok()?;
    Some((free, total))
}
