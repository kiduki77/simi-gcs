//! Running one job: fetching each file in ranged chunks into the partial area, verifying it, and
//! committing the job with the index row while the verified files move into the archive.

use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use simi_store::rusqlite::params;
use simi_store::{Durability, StoreError};

use super::jobs::{load, prune, to_i64};
use super::{
    ChunkRequest, Inner, Job, RetrievalJob, RetrievalReason, RetrievalState, Stop, blocked,
};
use crate::RecordsError;
use crate::index::{self, PutError, SortieFile};
use crate::unix_ms;

/// Fetches and verifies every file, and commits the job's `verified` transition with the index row
/// and the files. Whatever stops it short is written as the job's state, unless a person cancelled
/// it. Returns the job as the store now holds it, for the caller to publish once the sortie's slot
/// is free.
pub(super) async fn run(
    inner: &Arc<Inner>,
    mut job: Job,
    cancel: &AtomicBool,
) -> Option<RetrievalJob> {
    let fetched = fetch_all(inner, &job, cancel).await;
    let now = unix_ms(SystemTime::now());
    let (state, reason, received) = match fetched {
        Ok(received) => match commit(inner, &job, now).await {
            Ok(true) => {
                (inner.parts.on_indexed)();
                let staging = inner.staging(&job.key);
                let _ = tokio::task::spawn_blocking(move || remove_dir_if_present(&staging)).await;
                (RetrievalState::Verified, None, received)
            }
            // Cancelled between the last chunk and the commit: the cancel stands.
            Ok(false) => return reread(inner, job.id).await,
            Err(error) => {
                tracing::error!(%error, job = job.id, "verified sortie not indexed");
                (
                    RetrievalState::Failed,
                    Some(RetrievalReason::ArchiveWriteFailed),
                    received,
                )
            }
        },
        Err((Stop::Cancelled, _)) => return reread(inner, job.id).await,
        Err((Stop::At(state, reason), received)) => (state, Some(reason), received),
    };
    if state != RetrievalState::Verified {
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
                Ok::<_, StoreError>(changed == 1)
            })
            .await;
        match stored {
            Ok(true) => {}
            Ok(false) => return reread(inner, job.id).await,
            Err(error) => {
                tracing::error!(%error, job = job.id, "retrieval state not saved");
                return None;
            }
        }
    }
    job.state = state;
    job.reason = reason;
    job.received_bytes = received;
    job.updated_at_ms = now;
    Some(job.view())
}

/// What the store says of a job someone else moved, as a cancel did.
async fn reread(inner: &Inner, id: i64) -> Option<RetrievalJob> {
    match inner.parts.store.read(move |conn| load(conn, id)).await {
        Ok(job) => job.map(|job| job.view()),
        Err(error) => {
            tracing::error!(%error, job = id, "retrieval job not read back");
            None
        }
    }
}

/// The job's `verified` transition and its index row, in one transaction, with the verified files
/// moved into the archive as its last step. `false` when the job is no longer running, as when it
/// was cancelled: then nothing is written or moved. A failed move rolls the transaction back. Only
/// a crash between the moves and the commit leaves archive files ahead of the index, and the job
/// then resumes as `interrupted` and commits without fetching them again.
pub(super) async fn commit(inner: &Inner, job: &Job, now: i64) -> Result<bool, StoreError> {
    let entry = job.index_entry();
    let (id, total) = (job.id, job.total_bytes);
    let (files, staging, sortie_dir) = (
        job.files.clone(),
        inner.staging(&job.key),
        inner.parts.archive.sortie_dir(&job.key),
    );
    inner
        .parts
        .store
        .write(Durability::Critical, move |tx| {
            let changed = tx.execute(
                "UPDATE retrieval_jobs SET state = 'verified', reason = NULL,
                     received_bytes = ?2, updated_at_ms = ?3 WHERE id = ?1 AND state = 'running'",
                params![id, to_i64(total), now],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            index::put(tx, &entry, now).map_err(|error| match error {
                PutError::Store(error) => error,
                PutError::InvalidFile(path) => StoreError::from(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("sortie file {path:?} is not archivable"),
                )),
            })?;
            prune(tx, now)?;
            publish_files(&files, &staging, &sortie_dir)?;
            Ok(true)
        })
        .await
}

/// Every file verified, in the archive already or staged. The bytes held so far go with a stop.
pub(super) async fn fetch_all(
    inner: &Inner,
    job: &Job,
    cancel: &AtomicBool,
) -> Result<u64, (Stop, u64)> {
    let staging = inner.staging(&job.key);
    let sortie_dir = inner.parts.archive.sortie_dir(&job.key);
    let mut received = 0;
    for file in &job.files {
        let held = fetch_file(inner, job, file, &staging, &sortie_dir, received, cancel).await;
        match held {
            Ok(()) => received += file.bytes,
            Err((stop, bytes)) => return Err((stop, received + bytes)),
        }
        inner.progress(job.id, received);
    }
    Ok(received)
}

/// One file to its verified staged copy, unless the archive already holds it with its sha256.
/// The bytes of this file held so far go with a stop.
pub(super) async fn fetch_file(
    inner: &Inner,
    job: &Job,
    file: &SortieFile,
    staging: &Path,
    sortie_dir: &Path,
    before: u64,
    cancel: &AtomicBool,
) -> Result<(), (Stop, u64)> {
    let target = sortie_dir.join(&file.path);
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
    inner.progress(job.id, before + offset);
    while offset < file.bytes {
        if cancel.load(Ordering::SeqCst) {
            return Err((Stop::Cancelled, offset));
        }
        if let Err(RecordsError::VehicleArmed { reason }) = blocked(&inner.parts.guard, job.sysid) {
            return Err((
                Stop::At(
                    RetrievalState::PausedArmed,
                    RetrievalReason::of_block(reason),
                ),
                offset,
            ));
        }
        let len = inner.parts.chunk_bytes.min(file.bytes - offset);
        let chunk = inner
            .parts
            .files
            .fetch(
                job.sysid,
                ChunkRequest {
                    device: job.key.device.clone(),
                    sortie: job.key.sortie.clone(),
                    path: file.path.clone(),
                    offset,
                    len,
                    sha256: file.sha256.clone(),
                    size: file.bytes,
                },
            )
            .await
            .map_err(|error| (Stop::of_chunk(error), offset))?;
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
        inner.progress(job.id, before + offset);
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

/// Moves each verified staged copy to its archive path. A file the archive already held with its
/// sha256 has no staged copy and stays.
pub(super) fn publish_files(
    files: &[SortieFile],
    staging: &Path,
    sortie_dir: &Path,
) -> io::Result<()> {
    for file in files {
        let staged = staging.join(staged_name(file));
        if !staged.is_file() {
            continue;
        }
        let target = sortie_dir.join(&file.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&staged, &target)?;
    }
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

pub(super) fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| metadata.len())
}

pub(super) fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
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
