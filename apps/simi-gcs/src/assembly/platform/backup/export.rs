//! `POST /backups/{id}/export`: a kept backup sealed with the admin's backup password in the old
//! DX-Sky format (spec PLT-21), streamed as a download or written to a removable drive under
//! `Simi GCS Backups/`, optionally with the AI model files beside it as a `.dxsmodels`.
//!
//! The export re-streams the kept tar through the sealing writer. It reads the tar's manifest
//! first, checks every member's sha256 against it while streaming, and writes the final record
//! only after every member matched and the vehicles were checked once more. No export starts
//! while a vehicle may be armed, and none completes if one arms midway (appendix B `BackupRun`).
//! A drive file is written as `.partial` and renamed over the final name only when complete.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fleet_models::{FleetModels, ModelFilesExport, ModelTarError};
use ops_api::{ArmedGuard, Blocker};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use simi_http::{
    ApiError, AssistantClass, Audit, AuditCloser, AuditOutcome, Auth, BoxFuture, DomainError,
    EventKind, Params, Role, RouteSpec, Routes,
};
use simi_store::StoreError;
use simi_store::rusqlite::OptionalExtension;
use tokio::sync::{mpsc, watch};
use utoipa::ToSchema;

use super::sealed::{
    Bounds, Kdf, PASSWORD_MAX_CHARS, Password, SealParams, SealingWriter, password_bounds,
};
use super::{
    BACKUP_DIR, Backups, GUARD_EVERY_BYTES, MANIFEST, blocking, clear, discard_file, partial_name,
};
use crate::assembly::platform::first_run::blockers_param;
use crate::assembly::platform::removable::{
    self, ByteSeam, DrivesPort, RemovableDrive, SeamedWriter, sync_dir,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod drives_tests;

#[cfg(test)]
mod own_tests;

/// The largest file a FAT32 drive holds.
pub const FAT_MAX_FILE_BYTES: u64 = (4 << 30) - 1;
pub const BACKUP_SUFFIX: &str = ".dxsbak";
pub const MODELS_SUFFIX: &str = ".dxsmodels";
pub const PASSWORD_MIN_CHARS: usize = 10;
/// Room left on the drive beyond the files.
const DRIVE_SPARE_BYTES: u64 = 1 << 20;
/// Sealed records a download holds for a slow client: about 16 MiB.
const DOWNLOAD_RECORDS: usize = 4;
/// A download client that takes nothing for this long is cut.
const STALL_LIMIT: Duration = Duration::from_secs(60);
/// The manifest of a kept backup is read into memory; one larger than this is not ours.
const MAX_MANIFEST_BYTES: u64 = 256 << 20;
const COPY_BYTES: usize = 64 * 1024;
const TAR_BLOCK: u64 = 512;

/// Where an export waits on the test hook. Each hook is awaited before the guard check of its
/// step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "named after the design's hook points"
)]
pub enum ExportStep {
    /// Before the `n`-th member of the kept tar, counted from 0 in member order. The tar is
    /// already open.
    BeforeMember(u32),
    /// Every member went out and matched; the final record is next.
    BeforeFinal,
    /// The `.dxsbak` is final; the `.dxsmodels` is next.
    BeforeModels,
}

/// Awaited at each [`ExportStep`]. `None` in the product.
pub type ExportHook = Arc<dyn Fn(ExportStep) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct ExportParts {
    /// The kept backups and their folder.
    pub backups: Backups,
    /// The model files a removable export writes beside the backup.
    pub models: FleetModels,
    /// Checked for `BackupRun` over every vehicle the GCS knows.
    pub guard: ArmedGuard,
    pub drives: DrivesPort,
    /// [`Kdf::WRITER`] in the product.
    pub kdf: Kdf,
    /// The largest file a FAT drive takes: [`FAT_MAX_FILE_BYTES`] in the product.
    pub fat_max_file_bytes: u64,
    /// Before each write to a drive file.
    pub write: Option<ByteSeam>,
    pub step: Option<ExportHook>,
}

impl ExportParts {
    /// What `main` wires: the OS's removable drives, the writer's KDF, the FAT cap, no seams.
    pub fn product(backups: Backups, models: FleetModels, guard: ArmedGuard) -> ExportParts {
        ExportParts {
            backups,
            models,
            guard,
            drives: removable::product(),
            kdf: Kdf::WRITER,
            fat_max_file_bytes: FAT_MAX_FILE_BYTES,
            write: None,
            step: None,
        }
    }
}

/// The exports. One at a time. Cheap to clone.
#[derive(Clone)]
pub struct Exports {
    inner: Arc<Inner>,
}

struct Inner {
    parts: ExportParts,
    stop: watch::Sender<bool>,
    /// Whether an export holds the one slot.
    going: watch::Sender<bool>,
}

/// The one export slot. Freed when the export ended, its files cleaned and its audit closed.
struct Going(Arc<Inner>);

impl Drop for Going {
    fn drop(&mut self) {
        self.0.going.send_replace(false);
    }
}

impl Exports {
    pub fn new(parts: ExportParts) -> Exports {
        Exports {
            inner: Arc::new(Inner {
                parts,
                stop: watch::channel(false).0,
                going: watch::channel(false).0,
            }),
        }
    }

    /// Stops the export that goes and resolves once it ended: no `.partial` stays, and a
    /// download is cut before its final record.
    pub async fn stop(&self) {
        self.inner.stop.send_replace(true);
        self.idle().await;
    }

    /// Resolves once no export goes.
    #[cfg(test)]
    pub async fn settled(&self) {
        self.idle().await;
    }

    async fn idle(&self) {
        let mut going = self.inner.going.subscribe();
        let _ = going.wait_for(|going| !*going).await;
    }

    fn claim(&self) -> Option<Going> {
        let claimed = self.inner.going.send_if_modified(|going| {
            let free = !*going;
            *going = true;
            free
        });
        claimed.then(|| Going(Arc::clone(&self.inner)))
    }

    fn interlock(&self) -> Interlock {
        Interlock {
            guard: self.inner.parts.guard.clone(),
            stop: self.inner.stop.subscribe(),
        }
    }

    /// Awaits the test hook at `step`. A stop while it waits ends the export.
    async fn step(&self, step: ExportStep) -> Result<(), Halt> {
        if let Some(hook) = &self.inner.parts.step {
            let mut stopped = self.inner.stop.subscribe();
            tokio::select! {
                () = hook(step) => {}
                _ = stopped.wait_for(|stopped| *stopped) => return Err(Halt::Stopped),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExportDestination {
    /// The sealed file is the response body.
    Download,
    /// The sealed file goes to `<drive>/Simi GCS Backups/`.
    Removable,
}

impl ExportDestination {
    fn word(self) -> &'static str {
        match self {
            ExportDestination::Download => "download",
            ExportDestination::Removable => "removable",
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportBackup {
    /// The backup password: 10 to 1024 characters. Never stored, logged or audited.
    #[schema(value_type = String)]
    pub password: Password,
    pub destination: ExportDestination,
    /// A listed removable drive's mount. Required for `removable`.
    pub drive: Option<String>,
    /// Defaults to what the backup holds. `true` for a backup without originals is refused.
    pub include_sortie_archives: Option<bool>,
    /// Writes the live models' files beside the backup. Removable only.
    #[serde(default)]
    pub include_models: bool,
}

/// How the `.dxsmodels` part of a removable export ended. Its failure never undoes the backup.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ModelsExported {
    Written {
        file_name: String,
        bytes: u64,
        sha256: String,
        count: u32,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupExported {
    pub backup_id: i64,
    pub file_name: String,
    /// The folder the file is in.
    pub location: String,
    pub bytes: u64,
    pub sha256: String,
    pub includes_sortie_archives: bool,
    pub models: Option<ModelsExported>,
}

#[derive(Debug)]
pub enum ExportError {
    UnknownBackup,
    BackupFileMissing,
    /// Appendix B refuses these vehicles. Nothing was written, or what was is removed.
    Blocked(Vec<Blocker>),
    InProgress,
    PasswordTooShort,
    PasswordTooLong,
    DriveNotRemovable,
    ModelsNeedRemovable,
    SortieArchivesNotInBackup,
    FileTooLargeForDrive {
        max_bytes: u64,
        needed_bytes: u64,
    },
    InsufficientDiskSpace {
        needed_bytes: u64,
        free_bytes: u64,
    },
    BackupCorrupt,
    WriteFailed,
    StoreUnavailable,
}

impl From<StoreError> for ExportError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "backup export store failed");
        ExportError::StoreUnavailable
    }
}

impl DomainError for ExportError {
    fn code(&self) -> &'static str {
        match self {
            ExportError::UnknownBackup => "unknown_backup",
            ExportError::BackupFileMissing => "backup_file_missing",
            ExportError::Blocked(_) => "maintenance_blocked",
            ExportError::InProgress => "export_in_progress",
            ExportError::PasswordTooShort => "password_too_short",
            ExportError::PasswordTooLong => "password_too_long",
            ExportError::DriveNotRemovable => "drive_not_removable",
            ExportError::ModelsNeedRemovable => "models_need_removable",
            ExportError::SortieArchivesNotInBackup => "sortie_archives_not_in_backup",
            ExportError::FileTooLargeForDrive { .. } => "file_too_large_for_drive",
            ExportError::InsufficientDiskSpace { .. } => "insufficient_disk_space",
            ExportError::BackupCorrupt => "backup_corrupt",
            ExportError::WriteFailed => "export_write_failed",
            ExportError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ExportError::UnknownBackup | ExportError::BackupFileMissing => StatusCode::NOT_FOUND,
            ExportError::Blocked(_) | ExportError::InProgress => StatusCode::CONFLICT,
            ExportError::PasswordTooShort
            | ExportError::PasswordTooLong
            | ExportError::DriveNotRemovable
            | ExportError::ModelsNeedRemovable
            | ExportError::SortieArchivesNotInBackup
            | ExportError::FileTooLargeForDrive { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            ExportError::InsufficientDiskSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
            ExportError::BackupCorrupt | ExportError::WriteFailed => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            ExportError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            ExportError::Blocked(blockers) => json!({ "blockers": blockers_param(blockers) }),
            ExportError::PasswordTooShort => json!({ "min_chars": PASSWORD_MIN_CHARS }),
            ExportError::PasswordTooLong => json!({ "max_chars": PASSWORD_MAX_CHARS }),
            ExportError::FileTooLargeForDrive {
                max_bytes,
                needed_bytes,
            } => json!({ "max_bytes": max_bytes, "needed_bytes": needed_bytes }),
            ExportError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes,
            } => json!({ "needed_bytes": needed_bytes, "free_bytes": free_bytes }),
            _ => return Params::new(),
        };
        match value {
            Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "backup_bundle_write_bundle_bundle_invalid",
            "backup_bundle_write_sealed_tar_bundle_write_failed",
            "database_backup_service_export_blocking_bundle_write_failed",
            "database_backups_export_drive_not_removable",
            "database_backups_failed_backup_failed",
            "database_backups_refusal_model_registry_unreadable",
            "database_backups_refusal_model_store_of_another_db",
            "database_backups_refusal_models_need_removable",
            "database_backups_refusal_password_too_short",
            "database_backups_refusal_telemetry_stale",
            "database_backups_refusal_vehicle_armed",
        ]
    }
}

/// Why an export stopped partway.
#[derive(Debug)]
enum Halt {
    Stopped,
    Blocked(Vec<Blocker>),
    /// A member does not match the manifest, or the kept tar could not be read.
    Corrupt,
    /// The drive file or the download failed.
    Write(io::Error),
}

impl Halt {
    fn error(self) -> ExportError {
        match self {
            Halt::Stopped => ExportError::StoreUnavailable,
            Halt::Blocked(blockers) => ExportError::Blocked(blockers),
            Halt::Corrupt => ExportError::BackupCorrupt,
            Halt::Write(error) => {
                tracing::error!(%error, "backup export not written");
                ExportError::WriteFailed
            }
        }
    }
}

/// What an export checks before each step and every [`GUARD_EVERY_BYTES`] of a member.
#[derive(Clone)]
struct Interlock {
    guard: ArmedGuard,
    stop: watch::Receiver<bool>,
}

impl Interlock {
    fn check(&self) -> Result<(), Halt> {
        if *self.stop.borrow() {
            return Err(Halt::Stopped);
        }
        clear(&self.guard).map_err(Halt::Blocked)
    }
}

/// One member of the kept tar, as the export copies it.
#[derive(Debug, Clone)]
struct SourceMember {
    path: String,
    size: u64,
    mode: u32,
    mtime: u64,
    /// Where its data starts in the kept tar.
    data_at: u64,
    /// What the kept manifest says it hashes to.
    sha256: String,
}

/// The kept tar, open, and what the export writes from it.
struct Source {
    file: File,
    members: Vec<SourceMember>,
    manifest: Vec<u8>,
    manifest_mode: u32,
    manifest_mtime: u64,
    includes_sortie_archives: bool,
    /// The exact length of the tar the export seals.
    plain_bytes: u64,
}

/// The header blocks `tar` writes for a regular member, a GNU long-name entry included.
fn member_head(path: &str, size: u64, mode: u32, mtime: u64) -> io::Result<Vec<u8>> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(size);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header.set_uid(0);
    header.set_gid(0);
    let mut builder = tar::Builder::new(Vec::new());
    builder.append_data(&mut header, path, io::empty())?;
    Ok(builder.get_ref().clone())
}

fn padding(size: u64) -> usize {
    usize::try_from(size.next_multiple_of(TAR_BLOCK) - size).expect("less than a block")
}

impl Source {
    /// Opens the kept tar and plans the export from its headers and its manifest, without
    /// reading member data. `include` is the request's choice of flight originals.
    fn open(path: &Path, include: Option<bool>) -> Result<Source, ExportError> {
        use std::io::Read as _;

        let file = File::open(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ExportError::BackupFileMissing
            } else {
                tracing::error!(%error, "kept backup unreadable");
                ExportError::BackupCorrupt
            }
        })?;
        let corrupt = |what: &dyn std::fmt::Display| {
            tracing::error!(%what, file = %path.display(), "kept backup is not as written");
            ExportError::BackupCorrupt
        };
        let mut members = Vec::new();
        let mut manifest = None;
        for entry in tar::Archive::new(&file)
            .entries_with_seek()
            .map_err(|error| corrupt(&error))?
        {
            let mut entry = entry.map_err(|error| corrupt(&error))?;
            if manifest.is_some() {
                return Err(corrupt(&"a member after the manifest"));
            }
            if entry.header().entry_type() != tar::EntryType::Regular {
                return Err(corrupt(&"a member that is not a file"));
            }
            let path = String::from_utf8(entry.path_bytes().into_owned())
                .map_err(|error| corrupt(&error))?;
            let mode = entry.header().mode().map_err(|error| corrupt(&error))?;
            let mtime = entry.header().mtime().map_err(|error| corrupt(&error))?;
            if path == MANIFEST {
                if entry.size() > MAX_MANIFEST_BYTES {
                    return Err(corrupt(&"a manifest too large"));
                }
                let mut bytes = Vec::new();
                entry
                    .read_to_end(&mut bytes)
                    .map_err(|error| corrupt(&error))?;
                manifest = Some((bytes, mode, mtime));
                continue;
            }
            members.push(SourceMember {
                path,
                size: entry.size(),
                mode,
                mtime,
                data_at: entry.raw_file_position(),
                sha256: String::new(),
            });
        }
        let (manifest, manifest_mode, manifest_mtime) =
            manifest.ok_or_else(|| corrupt(&"no manifest"))?;
        let mut document: Value =
            serde_json::from_slice(&manifest).map_err(|error| corrupt(&error))?;
        let listed: HashMap<&str, (u64, &str)> = document["members"]
            .as_array()
            .ok_or_else(|| corrupt(&"no member list"))?
            .iter()
            .filter_map(|entry| {
                Some((
                    entry["path"].as_str()?,
                    (entry["bytes"].as_u64()?, entry["sha256"].as_str()?),
                ))
            })
            .collect();
        if listed.len() != members.len() {
            return Err(corrupt(&"the manifest lists other members"));
        }
        for member in &mut members {
            match listed.get(member.path.as_str()) {
                Some((bytes, sha256)) if *bytes == member.size => {
                    (*sha256).clone_into(&mut member.sha256);
                }
                _ => return Err(corrupt(&"the manifest lists other members")),
            }
        }
        let holds = document["includes_sortie_archives"]
            .as_bool()
            .ok_or_else(|| corrupt(&"no originals flag"))?;
        let (manifest, includes_sortie_archives) = match (include, holds) {
            (Some(true), false) => return Err(ExportError::SortieArchivesNotInBackup),
            (Some(false), true) => {
                let originals = format!("var/{}/", ops_records::index::ARCHIVE_DIR);
                members.retain(|member| !member.path.starts_with(&originals));
                document["includes_sortie_archives"] = Value::Bool(false);
                if let Some(listed) = document["members"].as_array_mut() {
                    listed.retain(|entry| {
                        entry["path"]
                            .as_str()
                            .is_some_and(|path| !path.starts_with(&originals))
                    });
                }
                let rewritten =
                    serde_json::to_vec_pretty(&document).expect("a manifest serializes");
                (rewritten, false)
            }
            _ => (manifest, holds),
        };
        let mut plain_bytes = 2 * TAR_BLOCK;
        for member in &members {
            let head = member_head(&member.path, member.size, member.mode, member.mtime)
                .map_err(|error| corrupt(&error))?;
            plain_bytes += head.len() as u64 + member.size.next_multiple_of(TAR_BLOCK);
        }
        let size = manifest.len() as u64;
        let head = member_head(MANIFEST, size, manifest_mode, manifest_mtime)
            .map_err(|error| corrupt(&error))?;
        plain_bytes += head.len() as u64 + size.next_multiple_of(TAR_BLOCK);
        Ok(Source {
            file,
            members,
            manifest,
            manifest_mode,
            manifest_mtime,
            includes_sortie_archives,
            plain_bytes,
        })
    }

    /// Copies one member into `out`, hashing it, and checks it against the manifest. Blocking.
    fn copy_member(
        &self,
        out: &mut impl io::Write,
        member: &SourceMember,
        interlock: &Interlock,
    ) -> Result<(), Halt> {
        use sha2::Digest as _;
        use std::io::{Read as _, Seek as _};

        let head = member_head(&member.path, member.size, member.mode, member.mtime)
            .map_err(|_| Halt::Corrupt)?;
        out.write_all(&head).map_err(Halt::Write)?;
        let read_failed = |error: io::Error| {
            tracing::error!(%error, "kept backup unreadable");
            Halt::Corrupt
        };
        (&self.file)
            .seek(SeekFrom::Start(member.data_at))
            .map_err(read_failed)?;
        let mut source = (&self.file).take(member.size);
        let mut sha = Sha256::new();
        let mut done = 0u64;
        let mut next_check = GUARD_EVERY_BYTES;
        let mut buffer = vec![0u8; COPY_BYTES];
        loop {
            if done >= next_check {
                next_check += GUARD_EVERY_BYTES;
                interlock.check()?;
            }
            let read = match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(read_failed(error)),
            };
            sha.update(&buffer[..read]);
            out.write_all(&buffer[..read]).map_err(Halt::Write)?;
            done += read as u64;
        }
        if done != member.size || hex::encode(sha.finalize()) != member.sha256 {
            tracing::error!(
                path = member.path,
                "a kept backup member does not match its manifest"
            );
            return Err(Halt::Corrupt);
        }
        out.write_all(&[0; TAR_BLOCK as usize][..padding(member.size)])
            .map_err(Halt::Write)
    }

    /// The manifest member and the tar's end. Blocking.
    fn write_end(&self, out: &mut impl io::Write) -> Result<(), Halt> {
        let size = self.manifest.len() as u64;
        let head = member_head(MANIFEST, size, self.manifest_mode, self.manifest_mtime)
            .map_err(|_| Halt::Corrupt)?;
        out.write_all(&head).map_err(Halt::Write)?;
        out.write_all(&self.manifest).map_err(Halt::Write)?;
        out.write_all(&[0; TAR_BLOCK as usize][..padding(size)])
            .map_err(Halt::Write)?;
        out.write_all(&[0; 2 * TAR_BLOCK as usize])
            .map_err(Halt::Write)
    }
}

/// Hashes and counts what goes to the sink.
struct Counting<S> {
    sink: S,
    sha: Sha256,
    bytes: u64,
}

impl<S: io::Write> Counting<S> {
    fn new(sink: S) -> Counting<S> {
        use sha2::Digest as _;
        Counting {
            sink,
            sha: Sha256::new(),
            bytes: 0,
        }
    }

    fn into_parts(self) -> (S, u64, String) {
        use sha2::Digest as _;
        (self.sink, self.bytes, hex::encode(self.sha.finalize()))
    }
}

impl<S: io::Write> io::Write for Counting<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use sha2::Digest as _;
        let written = self.sink.write(buf)?;
        self.sha.update(&buf[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

/// How a download ended, as its audit row says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Completed,
    CutBlocked,
    CutCorrupt,
    CutStalled,
    Cancelled,
    Stopped,
}

impl Ended {
    fn word(self) -> &'static str {
        match self {
            Ended::Completed => "completed",
            Ended::CutBlocked => "cut_blocked",
            Ended::CutCorrupt => "cut_corrupt",
            Ended::CutStalled => "cut_stalled",
            Ended::Cancelled => "cancelled",
            Ended::Stopped => "stopped",
        }
    }

    /// The status the audit row closes with: `accepted` only for a completed download.
    fn status(self) -> StatusCode {
        match self {
            Ended::Completed => StatusCode::OK,
            Ended::CutBlocked => StatusCode::CONFLICT,
            Ended::CutCorrupt => StatusCode::INTERNAL_SERVER_ERROR,
            Ended::CutStalled => StatusCode::REQUEST_TIMEOUT,
            Ended::Cancelled => StatusCode::BAD_REQUEST,
            Ended::Stopped => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn of(halt: &Halt) -> Ended {
        match halt {
            Halt::Stopped => Ended::Stopped,
            Halt::Blocked(_) => Ended::CutBlocked,
            Halt::Corrupt => Ended::CutCorrupt,
            Halt::Write(error) => match error.get_ref().and_then(|inner| inner.downcast_ref()) {
                Some(Ended::CutStalled) => Ended::CutStalled,
                Some(Ended::Stopped) => Ended::Stopped,
                _ => Ended::Cancelled,
            },
        }
    }
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.word())
    }
}

impl std::error::Error for Ended {}

type Chunk = Result<Bytes, io::Error>;

/// The download body's side of the export: each write is one item to the client, held for at
/// most [`STALL_LIMIT`]. Written on a blocking thread.
struct ChannelSink {
    sender: mpsc::Sender<Chunk>,
    runtime: tokio::runtime::Handle,
    stop: watch::Receiver<bool>,
    stall: Duration,
}

impl io::Write for ChannelSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let chunk = Bytes::copy_from_slice(buf);
        let (sender, mut stop, stall) = (&self.sender, self.stop.clone(), self.stall);
        self.runtime
            .block_on(async {
                tokio::select! {
                    sent = tokio::time::timeout(stall, sender.send(Ok(chunk))) => match sent {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(_)) => Err(Ended::Cancelled),
                        Err(_) => Err(Ended::CutStalled),
                    },
                    _ = stop.wait_for(|stopped| *stopped) => Err(Ended::Stopped),
                }
            })
            .map_err(io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Everything checked before the first byte: the export may go.
struct Prepared {
    going: Going,
    backup_id: i64,
    /// `<backup stem>.dxsbak`.
    file_name: String,
    password: Password,
    source: Source,
    params: SealParams,
    target: Target,
}

enum Target {
    Download,
    Removable {
        folder: PathBuf,
        models: Option<PreparedModels>,
    },
}

enum PreparedModels {
    Write {
        export: ModelFilesExport,
        params: SealParams,
    },
    Failed(&'static str),
}

/// A kept backup's file name: a `done` run that is not pruned.
pub(crate) async fn kept_file_name(
    backups: &Backups,
    id: i64,
) -> Result<Option<String>, StoreError> {
    backups
        .inner
        .parts
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(
                conn.query_row(
                    "SELECT file_name FROM backup_runs
                     WHERE id = ?1 AND outcome = 'done' AND pruned_at_ms IS NULL",
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten(),
            )
        })
        .await
}

fn outcome(value: Value) -> Option<AuditOutcome> {
    match value {
        Value::Object(map) => Some(AuditOutcome(map)),
        _ => None,
    }
}

impl Exports {
    async fn answer(
        &self,
        id: i64,
        closer: AuditCloser,
        request: Result<Json<ExportBackup>, JsonRejection>,
    ) -> Response {
        let Json(request) = match request {
            Ok(request) => request,
            Err(rejection) => {
                let response = rejection.into_response();
                closer.close(
                    response.status(),
                    outcome(json!({ "reason": "bad_request" })),
                );
                return response;
            }
        };
        let destination = request.destination;
        let refused = |closer: AuditCloser, error: ExportError| {
            closer.close(
                error.status(),
                outcome(json!({
                    "backup_id": id,
                    "destination": destination.word(),
                    "reason": error.code(),
                })),
            );
            ApiError::from(error).into_response()
        };
        let prepared = match self.prepare(id, request).await {
            Ok(prepared) => prepared,
            Err(error) => return refused(closer, error),
        };
        if matches!(prepared.target, Target::Download) {
            return self.download(prepared, closer);
        }
        match self.removable(prepared).await {
            Ok(exported) => {
                closer.close(
                    StatusCode::CREATED,
                    outcome(json!({
                        "backup_id": id,
                        "destination": destination.word(),
                        "file_name": exported.file_name,
                        "location": exported.location,
                        "bytes": exported.bytes,
                        "sha256": exported.sha256,
                        "includes_sortie_archives": exported.includes_sortie_archives,
                        "models": exported.models,
                    })),
                );
                (StatusCode::CREATED, Json(exported)).into_response()
            }
            Err(error) => refused(closer, error),
        }
    }

    /// Every check that comes before the first byte, in the order the design gives them.
    async fn prepare(&self, id: i64, request: ExportBackup) -> Result<Prepared, ExportError> {
        let ExportBackup {
            password,
            destination,
            drive,
            include_sortie_archives,
            include_models,
        } = request;
        password_bounds(password.as_str(), PASSWORD_MIN_CHARS).map_err(|bounds| match bounds {
            Bounds::TooShort => ExportError::PasswordTooShort,
            Bounds::TooLong => ExportError::PasswordTooLong,
        })?;
        if include_models && destination == ExportDestination::Download {
            return Err(ExportError::ModelsNeedRemovable);
        }
        let going = self.claim().ok_or(ExportError::InProgress)?;
        let parts = &self.inner.parts;
        if *self.inner.stop.borrow() {
            return Err(ExportError::StoreUnavailable);
        }
        let file_name = kept_file_name(&parts.backups, id)
            .await?
            .ok_or(ExportError::UnknownBackup)?;
        clear(&parts.guard).map_err(ExportError::Blocked)?;
        let drive = match destination {
            ExportDestination::Download => None,
            ExportDestination::Removable => {
                let drives = Arc::clone(&parts.drives);
                let drive = blocking(move || removable::find(&drives, drive.as_deref()?))
                    .await
                    .ok_or(ExportError::DriveNotRemovable)?;
                let folder = drive
                    .backup_folder()
                    .ok_or(ExportError::DriveNotRemovable)?;
                Some((drive, folder))
            }
        };
        let path = parts
            .backups
            .inner
            .parts
            .var
            .join(BACKUP_DIR)
            .join(&file_name);
        let source = blocking(move || Source::open(&path, include_sortie_archives)).await?;
        let params = SealParams::fresh(parts.kdf).map_err(|error| {
            tracing::error!(%error, "no randomness for the seal");
            ExportError::WriteFailed
        })?;
        let sealed_name = file_name
            .strip_suffix(".tar")
            .unwrap_or(&file_name)
            .to_owned()
            + BACKUP_SUFFIX;
        let target = match drive {
            None => Target::Download,
            Some((drive, folder)) => {
                let models = if include_models {
                    Some(self.prepare_models().await)
                } else {
                    None
                };
                let backup_bytes = params.sealed_len(source.plain_bytes);
                let models = self.check_drive(&drive, backup_bytes, models)?;
                Target::Removable { folder, models }
            }
        };
        Ok(Prepared {
            going,
            backup_id: id,
            file_name: sealed_name,
            password,
            source,
            params,
            target,
        })
    }

    async fn prepare_models(&self) -> PreparedModels {
        let export = match self.inner.parts.models.model_files_export().await {
            Ok(export) => export,
            Err(error) => return PreparedModels::Failed(error.code()),
        };
        match SealParams::fresh(self.inner.parts.kdf) {
            Ok(params) => PreparedModels::Write { export, params },
            Err(error) => {
                tracing::error!(%error, "no randomness for the seal");
                PreparedModels::Failed("export_write_failed")
            }
        }
    }

    /// The drive's room for both files, and on FAT each file's own size against the cap. A
    /// models file over the cap fails the models part only.
    fn check_drive(
        &self,
        drive: &RemovableDrive,
        backup_bytes: u64,
        models: Option<PreparedModels>,
    ) -> Result<Option<PreparedModels>, ExportError> {
        let models_bytes = match &models {
            Some(PreparedModels::Write { export, params }) => {
                Some(params.sealed_len(export.tar_len()))
            }
            _ => None,
        };
        let needed_bytes = backup_bytes + models_bytes.unwrap_or(0) + DRIVE_SPARE_BYTES;
        if drive.free_bytes < needed_bytes {
            return Err(ExportError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes: drive.free_bytes,
            });
        }
        let cap = self.inner.parts.fat_max_file_bytes;
        if drive.is_fat() && backup_bytes > cap {
            return Err(ExportError::FileTooLargeForDrive {
                max_bytes: cap,
                needed_bytes: backup_bytes,
            });
        }
        if drive.is_fat() && models_bytes.is_some_and(|bytes| bytes > cap) {
            return Ok(Some(PreparedModels::Failed("file_too_large_for_drive")));
        }
        Ok(models)
    }

    /// Seals the planned tar into `sink`: the head, each member after its hook and a guard
    /// check, the manifest, then the final record after one more check. Answers the sink with
    /// the sealed length and sha256.
    async fn seal_into<S: io::Write + Send + 'static>(
        &self,
        sink: S,
        password: Password,
        params: SealParams,
        source: Source,
    ) -> Result<(S, u64, String), Halt> {
        let interlock = self.interlock();
        let members = source.members.clone();
        let (mut out, mut source) = blocking(move || {
            let out = SealingWriter::new(Counting::new(sink), password.as_str(), &params)
                .map_err(Halt::Write)?;
            Ok::<_, Halt>((out, source))
        })
        .await?;
        for (n, member) in (0u32..).zip(members) {
            self.step(ExportStep::BeforeMember(n)).await?;
            interlock.check()?;
            let check = interlock.clone();
            (out, source) = blocking(move || {
                source.copy_member(&mut out, &member, &check)?;
                Ok::<_, Halt>((out, source))
            })
            .await?;
        }
        out = blocking(move || {
            source.write_end(&mut out)?;
            Ok::<_, Halt>(out)
        })
        .await?;
        self.step(ExportStep::BeforeFinal).await?;
        interlock.check()?;
        let counting = blocking(move || out.finish()).await.map_err(Halt::Write)?;
        Ok(counting.into_parts())
    }

    /// Streams the sealed backup as the response body. The producer owns the slot and the audit
    /// row, and closes the row when the stream ends.
    fn download(&self, prepared: Prepared, closer: AuditCloser) -> Response {
        let Prepared {
            going,
            backup_id,
            file_name,
            password,
            source,
            params,
            target: _,
        } = prepared;
        let (sender, receiver) = mpsc::channel::<Chunk>(DOWNLOAD_RECORDS);
        let sink = ChannelSink {
            sender: sender.clone(),
            runtime: tokio::runtime::Handle::current(),
            stop: self.inner.stop.subscribe(),
            stall: STALL_LIMIT,
        };
        let exports = self.clone();
        let name = file_name.clone();
        tokio::spawn(async move {
            let sealed = exports.seal_into(sink, password, params, source).await;
            let (ended, sealed) = match sealed {
                Ok((_, bytes, sha256)) => (Ended::Completed, Some((bytes, sha256))),
                Err(halt) => (Ended::of(&halt), None),
            };
            if ended != Ended::Completed {
                let mut stop = exports.inner.stop.subscribe();
                let cut = io::Error::other(ended);
                tokio::select! {
                    _ = tokio::time::timeout(STALL_LIMIT, sender.send(Err(cut))) => {}
                    _ = stop.wait_for(|stopped| *stopped) => {}
                }
            }
            drop(sender);
            let mut row = json!({
                "backup_id": backup_id,
                "destination": ExportDestination::Download.word(),
                "file_name": name,
                "end": ended.word(),
            });
            if let Some((bytes, sha256)) = sealed {
                row["bytes"] = bytes.into();
                row["sha256"] = sha256.into();
            }
            closer.close(ended.status(), outcome(row));
            drop(going);
        });
        let body = futures_util::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (chunk, receiver))
        });
        let mut response = Body::from_stream(body).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\"")) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
        response
    }

    /// Writes `<name>.partial` beside `final_path` through `write` and renames it over the final
    /// name. A failure removes the partial.
    async fn write_file<F>(
        &self,
        final_path: PathBuf,
        write: impl FnOnce(SeamedWriter) -> F,
    ) -> Result<(u64, String), Halt>
    where
        F: Future<Output = Result<(SeamedWriter, u64, String), Halt>>,
    {
        let name = final_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("an export file name is UTF-8")
            .to_owned();
        let partial = final_path.with_file_name(partial_name(&name));
        let opened = {
            let partial = partial.clone();
            blocking(move || {
                discard_file(&partial);
                File::create_new(&partial)
            })
            .await
        };
        let file = opened.map_err(Halt::Write)?;
        let sink = SeamedWriter::new(file, self.inner.parts.write.clone());
        let written = match write(sink).await {
            Ok((sink, bytes, sha256)) => {
                let (partial, final_path) = (partial.clone(), final_path.clone());
                blocking(move || {
                    sink.file.sync_all()?;
                    drop(sink);
                    fs::rename(&partial, &final_path)?;
                    sync_dir(final_path.parent().expect("an export sits in its folder"))
                })
                .await
                .map(|()| (bytes, sha256))
                .map_err(Halt::Write)
            }
            Err(halt) => Err(halt),
        };
        if written.is_err() {
            blocking(move || discard_file(&partial)).await;
        }
        written
    }

    async fn removable(&self, prepared: Prepared) -> Result<BackupExported, ExportError> {
        let Prepared {
            going,
            backup_id,
            file_name,
            password,
            source,
            params,
            target,
        } = prepared;
        let Target::Removable { folder, models } = target else {
            unreachable!("a removable export has a folder")
        };
        let created = {
            let folder = folder.clone();
            blocking(move || match fs::create_dir(&folder) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
                _ => Ok(()),
            })
            .await
        };
        if let Err(error) = created {
            return Err(Halt::Write(error).error());
        }
        let includes_sortie_archives = source.includes_sortie_archives;
        let (bytes, sha256) = self
            .write_file(folder.join(&file_name), |sink| {
                self.seal_into(sink, password.clone(), params, source)
            })
            .await
            .map_err(Halt::error)?;
        let models = match models {
            None => None,
            Some(PreparedModels::Failed(error)) => Some(ModelsExported::Failed {
                error: error.to_owned(),
            }),
            Some(PreparedModels::Write { export, params }) => {
                let name = file_name
                    .strip_suffix(BACKUP_SUFFIX)
                    .unwrap_or(&file_name)
                    .to_owned()
                    + MODELS_SUFFIX;
                Some(
                    self.write_models(&folder, name, &password, export, params)
                        .await,
                )
            }
        };
        drop(going);
        Ok(BackupExported {
            backup_id,
            file_name,
            location: folder.display().to_string(),
            bytes,
            sha256,
            includes_sortie_archives,
            models,
        })
    }

    async fn write_models(
        &self,
        folder: &Path,
        file_name: String,
        password: &Password,
        export: ModelFilesExport,
        params: SealParams,
    ) -> ModelsExported {
        let count = export.count();
        let checked = match self.step(ExportStep::BeforeModels).await {
            Ok(()) => self.interlock().check(),
            Err(halt) => Err(halt),
        };
        let written = match checked {
            Ok(()) => {
                let (interlock, password) = (self.interlock(), password.clone());
                self.write_file(folder.join(&file_name), move |sink| {
                    blocking(move || seal_models(sink, &password, &params, &export, &interlock))
                })
                .await
            }
            Err(halt) => Err(halt),
        };
        match written {
            Ok((bytes, sha256)) => ModelsExported::Written {
                file_name,
                bytes,
                sha256,
                count,
            },
            Err(halt) => ModelsExported::Failed {
                error: models_error(halt).to_owned(),
            },
        }
    }
}

fn models_error(halt: Halt) -> &'static str {
    match halt {
        Halt::Stopped => "export_stopped",
        Halt::Blocked(_) => "maintenance_blocked",
        Halt::Corrupt => "model_file_corrupt",
        Halt::Write(error) => match error.get_ref().and_then(|inner| inner.downcast_ref()) {
            Some(ModelsFailure(code)) => code,
            None => {
                tracing::error!(%error, "model files export not written");
                "export_write_failed"
            }
        },
    }
}

/// A store-side failure of the models part, carried through the write path.
#[derive(Debug)]
struct ModelsFailure(&'static str);

impl std::fmt::Display for ModelsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ModelsFailure {}

/// Seals the models' tar into `sink`. Blocking.
fn seal_models(
    sink: SeamedWriter,
    password: &Password,
    params: &SealParams,
    export: &ModelFilesExport,
    interlock: &Interlock,
) -> Result<(SeamedWriter, u64, String), Halt> {
    let out =
        SealingWriter::new(Counting::new(sink), password.as_str(), params).map_err(Halt::Write)?;
    let out = export
        .write_tar(out, || interlock.check())
        .map_err(|error| match error {
            ModelTarError::Checked(halt) => halt,
            ModelTarError::Write(error) => Halt::Write(error),
            other => Halt::Write(io::Error::other(ModelsFailure(
                other.store_code().unwrap_or("export_write_failed"),
            ))),
        })?;
    Ok(out.finish().map_err(Halt::Write)?.into_parts())
}

/// The removable drives an export to `removable` accepts, as `GET /removable-drives` lists them.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RemovableDrives {
    /// The folder on each drive that exports go to.
    pub folder: String,
    /// One per drive, sorted by mount.
    pub drives: Vec<RemovableDriveView>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RemovableDriveView {
    /// What an export's `drive` and a model file list's `drive` name.
    pub mount: String,
    /// As the OS reports it, such as `NTFS`, `exFAT` or `FAT32`.
    pub file_system: String,
    pub free_bytes: u64,
    /// The largest file the drive takes: set for a FAT drive, `null` otherwise.
    pub max_file_bytes: Option<u64>,
}

/// `POST /backups/{id}/export` and `GET /removable-drives`, to nest under `/api/platform/v1`.
pub fn routes(exports: Exports) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(post_export),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("platform.backup.export")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(get_removable_drives),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(exports)
}

/// The removable drives an export to `removable` accepts now: the same drives, file systems and
/// per-file cap the export checks.
#[utoipa::path(
    get,
    path = "/removable-drives",
    responses(
        (status = 200, body = RemovableDrives),
        (status = 500, description = "`internal_error`"),
    ),
)]
async fn get_removable_drives(State(exports): State<Exports>) -> Json<RemovableDrives> {
    let parts = &exports.inner.parts;
    let (drives, cap) = (Arc::clone(&parts.drives), parts.fat_max_file_bytes);
    let listed = blocking(move || removable::listed(&drives)).await;
    Json(RemovableDrives {
        folder: removable::BACKUP_FOLDER.to_owned(),
        drives: listed
            .into_iter()
            .map(|drive| RemovableDriveView {
                max_file_bytes: drive.is_fat().then_some(cap),
                mount: drive.mount,
                file_system: drive.file_system,
                free_bytes: drive.free_bytes,
            })
            .collect(),
    })
}

/// Seals a kept backup to a download or a removable drive, unless a vehicle may be armed.
#[utoipa::path(
    post,
    path = "/backups/{id}/export",
    params(("id" = i64, Path)),
    request_body = ExportBackup,
    responses(
        (status = 200, description = "The sealed backup, `application/octet-stream`"),
        (status = 201, body = BackupExported),
        (status = 404, description = "`unknown_backup`, `backup_file_missing`"),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`; `export_in_progress`"),
        (status = 422, description = "`password_too_short`, `password_too_long`, `drive_not_removable`, `models_need_removable`, `sortie_archives_not_in_backup`, `file_too_large_for_drive`"),
        (status = 500, description = "`backup_corrupt`, `export_write_failed`"),
        (status = 503, description = "`store_unavailable`"),
        (status = 507, description = "`insufficient_disk_space` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_export(
    State(exports): State<Exports>,
    UrlPath(id): UrlPath<i64>,
    closer: AuditCloser,
    request: Result<Json<ExportBackup>, JsonRejection>,
) -> Response {
    // The export, its slot, its files and its audit row live in this task; a client that
    // leaves must not drop them.
    let task = tokio::spawn(async move { exports.answer(id, closer, request).await });
    task.await
        .unwrap_or_else(|_| ApiError::from(ExportError::WriteFailed).into_response())
}
