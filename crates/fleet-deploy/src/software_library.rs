//! Signed drone software releases (DEP-20): `POST /software` keeps a bundle a trusted key signed
//! as `var/drone-releases/<bundle_sha256>.tar.xz` with one `drone_releases` row, and
//! `GET /software` lists them.
//!
//! An upload streams to `tmp/` without the library lock, reserving its length against the free
//! space. The lock covers what must agree with the rows: the version lookup, the rename, the
//! insert and the prune, a delete, and a software start's or retry's file check and job insert.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use futures_util::StreamExt as _;
use serde::Serialize;
use serde_json::{Value, json};
use simi_http::{
    Actor, ApiError, BoxFuture, DomainError, EventKind, HttpError, Params, record_audit,
};
use simi_store::rusqlite::{Connection, OptionalExtension, Row};
use simi_store::{Durability, StoreError};
use simi_wire::contract::{self, Contract, ContractVerdict, ReportedContracts};
use simi_wire::release::{ReleaseRejected, SignatureRejected, verify_release};
use simi_wire::strict_text;
use tokio::io::AsyncWriteExt as _;
use utoipa::ToSchema;

use crate::kinds::software::{SoftwareObserved, SoftwareParts, SoftwarePayload, SoftwareUpdates};
use crate::model::Job;
use crate::routes::{ControlFailure, audit_by};
use crate::store;
use crate::transfer::unix_ms;
use crate::trust::{self, Trusted};

const MIB: u64 = 1024 * 1024;
/// The drone's `MAX_BUNDLE_BYTES`.
pub(crate) const MAX_UPLOAD_BYTES: u64 = 8 * 1024 * MIB;
/// What an upload leaves free on the volume beyond its own length (old GCS).
const RESERVE_BYTES: u64 = 512 * MIB;
/// Uploaded releases kept; older ones no open job uses are pruned (old GCS).
pub(crate) const KEEP_UPLOADED: usize = 3;
const MAX_FILENAME_CHARS: usize = 255;
const MAX_VERSION_CHARS: usize = 64;
const TMP_DIR: &str = "tmp";
const BUNDLE_SUFFIX: &str = ".tar.xz";
const XZ_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0x00];
const UPLOAD: EventKind = EventKind::setting("fleet.software.upload");
const DELETE: EventKind = EventKind::setting("fleet.software.delete");

/// A named moment on an async task. The future the seam returns is awaited there, so a test can
/// hold the moment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Point {
    /// An upload verified its bundle's signature and read its manifest; the library lock is next.
    UploadVerified { version: String },
    /// Under the library lock, a prune found `version` used by no open job; deleting its row is
    /// next.
    PruneChecked { version: String },
    /// Under the library lock, a software start found the bundle file of `version`; the engine
    /// insert is next.
    StartChecked { version: String },
    /// Under the library lock, a retry of a `software` job found the row and the bundle file of
    /// `version`; its job insert is next.
    RetryChecked { version: String },
}

/// A filesystem step on the thread that runs it. The seam may answer `Err` to fail the step with
/// that error instead of running it.
#[derive(Debug)]
#[non_exhaustive]
pub enum FsEvent<'a> {
    /// A free-space read of the library folder. Setting `free` replaces what the volume reports.
    FreeSpace { free: &'a mut Option<u64> },
    /// A release bundle file is about to be removed. `Err` fails the remove, as Windows does while
    /// the transfer listener has the file open.
    Remove { path: &'a Path },
}

pub type PointSeam = Arc<dyn Fn(Point) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FsSeam = Arc<dyn Fn(FsEvent<'_>) -> io::Result<()> + Send + Sync>;

/// Test seams. Production opens with `Seams::default()`, which changes nothing.
#[derive(Clone, Default)]
pub struct Seams {
    pub point: Option<PointSeam>,
    pub fs: Option<FsSeam>,
}

/// A contract verdict as the library and the compatibility table show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SoftwareVerdict {
    /// `compatible`, `unknown` or `mismatch`.
    pub state: String,
    /// Rules outside the range this GCS reads, with the version found.
    pub mismatched: BTreeMap<String, i64>,
}

impl SoftwareVerdict {
    pub(crate) fn of(verdict: &ContractVerdict) -> SoftwareVerdict {
        let (state, mismatched) = match verdict {
            ContractVerdict::Compatible => ("compatible", BTreeMap::new()),
            ContractVerdict::Unknown => ("unknown", BTreeMap::new()),
            ContractVerdict::Mismatch(rules) => (
                "mismatch",
                rules
                    .iter()
                    .map(|(rule, version)| (rule.name().to_owned(), *version))
                    .collect(),
            ),
        };
        SoftwareVerdict {
            state: state.to_owned(),
            mismatched,
        }
    }
}

/// A stored release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DroneRelease {
    pub version: String,
    pub build_sha: Option<String>,
    /// The manifest's rule versions.
    pub contracts: BTreeMap<String, i64>,
    /// Against every rule this GCS reads.
    pub verdict: SoftwareVerdict,
    pub bundle_sha256: String,
    pub bundle_size: u64,
    pub key_id: String,
    /// The signing key is still trusted with the same key bytes.
    pub signer_trusted: bool,
    pub filename: Option<String>,
    pub uploaded_by: String,
    pub uploaded_at: i64,
    /// An unfinished job sends it.
    pub in_use: bool,
    /// The row is kept but its bundle file is gone; a start refuses it.
    pub file_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SoftwareLibrary {
    /// In upload order, oldest first.
    pub releases: Vec<DroneRelease>,
    pub trusted_key_count: u32,
    pub max_upload_mib: u64,
    pub keep_uploaded: u32,
    pub uploaded_bytes: u64,
}

/// One `drone_releases` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseRow {
    pub(crate) version: String,
    pub(crate) build_sha: Option<String>,
    pub(crate) contracts: BTreeMap<String, i64>,
    pub(crate) bundle_sha256: String,
    pub(crate) bundle_size: u64,
    pub(crate) key_id: String,
    pub(crate) key_fingerprint: String,
    pub(crate) filename: Option<String>,
    pub(crate) uploaded_by: String,
    pub(crate) uploaded_at: i64,
}

impl ReleaseRow {
    pub(crate) fn verdict(&self) -> ContractVerdict {
        let reported: ReportedContracts = self
            .contracts
            .iter()
            .map(|(name, version)| (name.clone(), *version))
            .collect();
        contract::verdict(Some(&reported), &Contract::ALL)
    }
}

const COLUMNS: &str = "version, build_sha, contracts, bundle_sha256, bundle_size, key_id, \
                       key_fingerprint, filename, uploaded_by, uploaded_at";

fn release_row(row: &Row<'_>) -> simi_store::rusqlite::Result<ReleaseRow> {
    let contracts: String = row.get(2)?;
    let bundle_size: i64 = row.get(4)?;
    Ok(ReleaseRow {
        version: row.get(0)?,
        build_sha: row.get(1)?,
        contracts: serde_json::from_str(&contracts).unwrap_or_default(),
        bundle_sha256: row.get(3)?,
        bundle_size: u64::try_from(bundle_size).unwrap_or_default(),
        key_id: row.get(5)?,
        key_fingerprint: row.get(6)?,
        filename: row.get(7)?,
        uploaded_by: row.get(8)?,
        uploaded_at: row.get(9)?,
    })
}

/// Every release in upload order, oldest first.
pub(crate) fn releases(conn: &Connection) -> Result<Vec<ReleaseRow>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM drone_releases ORDER BY uploaded_at, rowid"
    ))?;
    let rows = statement
        .query_map([], release_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub(crate) fn release(conn: &Connection, version: &str) -> Result<Option<ReleaseRow>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM drone_releases WHERE version = ?1"),
            [version],
            release_row,
        )
        .optional()?)
}

pub(crate) fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

/// The library's lock and the bytes uploads in flight have reserved.
pub(crate) struct Library {
    pub(crate) lock: tokio::sync::Mutex<()>,
    pending: Mutex<u64>,
}

/// An upload's length, counted against the free space until it ends.
struct Reservation<'a> {
    pending: &'a Mutex<u64>,
    length: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().expect("pending lock");
        *pending = pending.saturating_sub(self.length);
    }
}

/// A temp file removed when dropped, unless it was moved into the library.
struct Partial {
    path: PathBuf,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, path = %self.path.display(), "release temp file not removed");
        }
    }
}

pub(crate) fn bundle_path(dir: &Path, sha256: &str) -> PathBuf {
    dir.join(format!("{sha256}{BUNDLE_SUFFIX}"))
}

impl Library {
    pub(crate) async fn open(parts: &SoftwareParts) -> io::Result<Library> {
        let dir = parts.dir.clone();
        tokio::fs::create_dir_all(&dir).await?;
        let tmp = dir.join(TMP_DIR);
        if let Err(error) = tokio::fs::remove_dir_all(&tmp).await
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, path = %tmp.display(), "release temp files not removed");
        }
        let rows = parts
            .store
            .read(releases)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        let named: HashSet<PathBuf> = rows
            .iter()
            .map(|row| bundle_path(&dir, &row.bundle_sha256))
            .collect();
        let seams = parts.seams.clone();
        tokio::task::spawn_blocking(move || {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_file() && !named.contains(&path) {
                    remove_bundle(&seams, &path);
                }
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Library {
            lock: tokio::sync::Mutex::new(()),
            pending: Mutex::new(0),
        })
    }

    /// Counts `length` against the free space, with every upload in flight reserved too.
    fn reserve(&self, parts: &SoftwareParts, length: u64) -> Result<Reservation<'_>, UploadError> {
        let mut free = fs4::available_space(&parts.dir).ok();
        if let Some(fs) = &parts.seams.fs
            && let Err(error) = fs(FsEvent::FreeSpace { free: &mut free })
        {
            tracing::warn!(%error, "free space unreadable");
        }
        let mut pending = self.pending.lock().expect("pending lock");
        let needed = length
            .saturating_add(RESERVE_BYTES)
            .saturating_add(*pending);
        if let Some(free) = free
            && free < needed
        {
            return Err(UploadError::StorageInsufficient {
                needed_mib: needed.div_ceil(MIB),
                free_mib: free / MIB,
            });
        }
        *pending = pending.saturating_add(length);
        Ok(Reservation {
            pending: &self.pending,
            length,
        })
    }
}

pub(crate) async fn point(seams: &Seams, point: Point) {
    if let Some(seam) = &seams.point {
        seam(point).await;
    }
}

/// Removes a bundle file. One that cannot be removed, as on Windows while the listener has it
/// open, stays for the next open's sweep.
fn remove_bundle(seams: &Seams, path: &Path) {
    let removed = match &seams.fs {
        Some(fs) => fs(FsEvent::Remove { path }),
        None => Ok(()),
    }
    .and_then(|()| std::fs::remove_file(path));
    if let Err(error) = removed
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %path.display(), "release bundle not removed, left for the next open");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UploadError {
    LengthRequired,
    TooLarge,
    StorageInsufficient { needed_mib: u64, free_mib: u64 },
    InvalidBundle { problem: &'static str },
    SignatureRejected { reason: &'static str },
    VersionExists,
    Storage,
}

impl DomainError for UploadError {
    fn code(&self) -> &'static str {
        match self {
            Self::LengthRequired => "release_length_required",
            Self::TooLarge => "release_too_large",
            Self::StorageInsufficient { .. } => "gcs_storage_insufficient",
            Self::InvalidBundle { .. } => "invalid_release_bundle",
            Self::SignatureRejected { .. } => "release_signature_rejected",
            Self::VersionExists => "release_version_exists",
            Self::Storage => "release_store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::LengthRequired => StatusCode::LENGTH_REQUIRED,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::StorageInsufficient { .. } => StatusCode::INSUFFICIENT_STORAGE,
            Self::InvalidBundle { .. } | Self::SignatureRejected { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::VersionExists => StatusCode::CONFLICT,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            Self::TooLarge => json!({ "limit_mib": MAX_UPLOAD_BYTES / MIB }),
            Self::StorageInsufficient {
                needed_mib,
                free_mib,
            } => json!({ "needed_mib": needed_mib, "free_mib": free_mib }),
            Self::InvalidBundle { problem } => json!({ "problem": problem }),
            Self::SignatureRejected { reason } => json!({ "reason": reason }),
            _ => return Params::new(),
        };
        match value {
            Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "drone_release_library_invalid_release_bundle",
            "drone_release_library_release_signature_rejected",
            "drone_release_library_release_store_write_failed",
            "drone_release_library_release_version_exists",
            "drone_release_library_upload_release_drone_release_length_required",
            "drone_release_library_upload_release_drone_release_too_large",
            "drone_release_library_upload_release_gcs_storage_insufficient",
            "drone_release_library_upload_release_invalid_release_bundle",
            "drone_release_library_add_invalid_release_bundle",
            "drone_release_library_add_release_signature_rejected",
            "drone_release_library_add_release_store_write_failed",
            "drone_release_library_add_release_version_exists",
        ]
    }
}

impl From<StoreError> for UploadError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "release library store failed");
        UploadError::Storage
    }
}

fn io_failed(error: &io::Error) -> UploadError {
    tracing::error!(%error, "release library file step failed");
    UploadError::Storage
}

/// What a signed manifest says, read as the drone's `release.py` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    version: String,
    build_sha: Option<String>,
    contracts: BTreeMap<String, i64>,
}

fn valid_version(version: &str) -> bool {
    let mut chars = version.chars();
    version != "legacy"
        && version.len() <= MAX_VERSION_CHARS
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-'))
}

fn valid_build_sha(sha: &str) -> bool {
    (7..=40).contains(&sha.len())
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// No BOM, no repeated key, no NaN (`release.py` `_strict_json`). `sim_companion_image` and other
/// keys are ignored.
fn parse_manifest(bytes: &[u8]) -> Option<Manifest> {
    let manifest = strict_text::parse_object(bytes).ok()?;
    if manifest.get("kind").and_then(Value::as_str) != Some("dx-sky-drone-release")
        || manifest.get("schema").and_then(Value::as_i64) != Some(1)
    {
        return None;
    }
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .filter(|version| valid_version(version))?
        .to_owned();
    let build_sha = match manifest.get("build_sha") {
        None | Some(Value::Null) => None,
        Some(Value::String(sha)) if valid_build_sha(sha) => Some(sha.clone()),
        Some(_) => return None,
    };
    let contracts = manifest
        .get("contracts")?
        .as_object()?
        .iter()
        .map(|(name, version)| Some((name.clone(), version.as_i64()?)))
        .collect::<Option<BTreeMap<_, _>>>()?;
    Some(Manifest {
        version,
        build_sha,
        contracts,
    })
}

/// A bundle whose signature a trusted key checked, as stored bytes.
struct Verified {
    key_id: String,
    bundle_sha256: String,
    manifest: Manifest,
}

fn signature_word(rejected: &SignatureRejected) -> &'static str {
    match rejected {
        SignatureRejected::BadTrustStore => "bad_trust_store",
        SignatureRejected::BadSignatureDocument => "bad_signature_document",
        SignatureRejected::NoTrustedKeys => "no_trusted_keys",
        SignatureRejected::UnknownKey(_) => "unknown_key",
        SignatureRejected::BadSignature(_) => "bad_signature",
    }
}

/// Checks the stored bytes at `path`: an xz stream, the two signed members, a trusted signature,
/// and a manifest the drone would read.
fn verify(path: &Path, trusted: &Trusted) -> Result<Verified, UploadError> {
    let mut file = File::open(path).map_err(|error| io_failed(&error))?;
    let mut magic = [0u8; XZ_MAGIC.len()];
    let read = file.read(&mut magic).map_err(|error| io_failed(&error))?;
    if read < magic.len() || magic != XZ_MAGIC {
        return Err(UploadError::InvalidBundle {
            problem: "not_tar_xz",
        });
    }
    let file = File::open(path).map_err(|error| io_failed(&error))?;
    let signed =
        verify_release(BufReader::new(file), &trusted.keys).map_err(|rejected| match rejected {
            ReleaseRejected::BadBundle(_) => UploadError::InvalidBundle {
                problem: "bad_members",
            },
            ReleaseRejected::Signature(rejected) => UploadError::SignatureRejected {
                reason: signature_word(&rejected),
            },
            ReleaseRejected::Read(kind) => io_failed(&io::Error::from(kind)),
        })?;
    let manifest = parse_manifest(&signed.manifest).ok_or(UploadError::InvalidBundle {
        problem: "bad_manifest",
    })?;
    Ok(Verified {
        key_id: signed.key_id,
        bundle_sha256: signed.bundle_sha256.to_string(),
        manifest,
    })
}

fn content_length(headers: &HeaderMap) -> Result<u64, UploadError> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(UploadError::LengthRequired)
}

/// `X-Release-Filename`, trimmed, if it is printable text.
fn filename(headers: &HeaderMap) -> Option<String> {
    let name = headers.get("x-release-filename")?.to_str().ok()?.trim();
    (!name.is_empty() && !name.chars().any(char::is_control))
        .then(|| name.chars().take(MAX_FILENAME_CHARS).collect())
}

/// Streams `body` into a new temp file, which must end up exactly `length` bytes long.
async fn receive(dir: &Path, body: Body, length: u64) -> Result<Partial, ApiError> {
    let tmp = dir.join(TMP_DIR);
    tokio::fs::create_dir_all(&tmp)
        .await
        .map_err(|error| io_failed(&error))?;
    let mut name = [0u8; 16];
    getrandom::fill(&mut name).expect("the OS has randomness");
    let partial = Partial {
        path: tmp.join(format!("{}.partial", hex::encode(name))),
    };
    let file = tokio::fs::File::create(&partial.path)
        .await
        .map_err(|error| io_failed(&error))?;
    let mut file = tokio::io::BufWriter::with_capacity(MIB as usize, file);
    let mut stream = body.into_data_stream();
    let mut written: u64 = 0;
    let incomplete = || ApiError::from(HttpError::Status(StatusCode::BAD_REQUEST));
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| incomplete())?;
        written = written.saturating_add(chunk.len() as u64);
        if written > length {
            return Err(incomplete());
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| io_failed(&error))?;
    }
    if written != length {
        return Err(incomplete());
    }
    file.flush().await.map_err(|error| io_failed(&error))?;
    file.into_inner()
        .sync_all()
        .await
        .map_err(|error| io_failed(&error))?;
    Ok(partial)
}

/// The library rows as the routes show them.
pub(crate) async fn entries(software: &SoftwareUpdates) -> Result<Vec<DroneRelease>, StoreError> {
    let dir = software.parts.dir.clone();
    software
        .parts
        .store
        .read(move |conn| {
            let trusted = trust::trusted(conn)?;
            releases(conn)?
                .into_iter()
                .map(|row| entry(conn, &dir, &trusted, row))
                .collect()
        })
        .await
}

fn entry(
    conn: &Connection,
    dir: &Path,
    trusted: &Trusted,
    row: ReleaseRow,
) -> Result<DroneRelease, StoreError> {
    let in_use = !store::open_jobs_with_artifact(conn, &row.bundle_sha256)?.is_empty();
    Ok(DroneRelease {
        verdict: SoftwareVerdict::of(&row.verdict()),
        signer_trusted: trusted.still_trusts(&row.key_id, &row.key_fingerprint),
        in_use,
        file_missing: !bundle_path(dir, &row.bundle_sha256).is_file(),
        version: row.version,
        build_sha: row.build_sha,
        contracts: row.contracts,
        bundle_sha256: row.bundle_sha256,
        bundle_size: row.bundle_size,
        key_id: row.key_id,
        filename: row.filename,
        uploaded_by: row.uploaded_by,
        uploaded_at: row.uploaded_at,
    })
}

async fn entry_of(
    software: &SoftwareUpdates,
    version: String,
) -> Result<DroneRelease, UploadError> {
    let dir = software.parts.dir.clone();
    software
        .parts
        .store
        .read(move |conn| {
            let row = release(conn, &version)?.ok_or_else(|| {
                StoreError::from(simi_store::rusqlite::Error::QueryReturnedNoRows)
            })?;
            entry(conn, &dir, &trust::trusted(conn)?, row)
        })
        .await
        .map_err(UploadError::from)
}

/// The oldest releases beyond [`KEEP_UPLOADED`] that no open job sends, once `adding` is stored.
/// Each is passed through [`Point::PruneChecked`].
async fn prunable(
    software: &SoftwareUpdates,
    rows: &[ReleaseRow],
) -> Result<Vec<ReleaseRow>, UploadError> {
    let mut excess = (rows.len() + 1).saturating_sub(KEEP_UPLOADED);
    let mut pruned = Vec::new();
    for row in rows {
        if excess == 0 {
            break;
        }
        let sha256 = row.bundle_sha256.clone();
        let in_use = software
            .parts
            .store
            .read(move |conn| store::open_jobs_with_artifact(conn, &sha256))
            .await?;
        if !in_use.is_empty() {
            continue;
        }
        point(
            &software.parts.seams,
            Point::PruneChecked {
                version: row.version.clone(),
            },
        )
        .await;
        pruned.push(row.clone());
        excess -= 1;
    }
    Ok(pruned)
}

/// Moves the verified temp file into the library under the lock, inserts its row with the
/// prune and the audit row, then removes the pruned files.
async fn store_verified(
    software: &SoftwareUpdates,
    actor: Actor,
    partial: Partial,
    verified: Verified,
    length: u64,
    filename: Option<String>,
    fingerprint: String,
) -> Result<(StatusCode, DroneRelease), UploadError> {
    let parts = &software.parts;
    let _library = software.library.lock.lock().await;
    let version = verified.manifest.version.clone();
    let lookup = version.clone();
    let existing = parts.store.read(move |conn| release(conn, &lookup)).await?;
    let path = bundle_path(&parts.dir, &verified.bundle_sha256);
    if let Some(row) = existing {
        if row.bundle_sha256 != verified.bundle_sha256 {
            return Err(UploadError::VersionExists);
        }
        if !path.is_file() {
            std::fs::rename(&partial.path, &path).map_err(|error| io_failed(&error))?;
        }
        return Ok((StatusCode::OK, entry_of(software, version).await?));
    }
    let rows = parts.store.read(releases).await?;
    let pruned = prunable(software, &rows).await?;
    let renamed = !path.is_file();
    if renamed {
        std::fs::rename(&partial.path, &path).map_err(|error| io_failed(&error))?;
    }
    let row = ReleaseRow {
        version: version.clone(),
        build_sha: verified.manifest.build_sha,
        contracts: verified.manifest.contracts,
        bundle_sha256: verified.bundle_sha256,
        bundle_size: length,
        key_id: verified.key_id,
        key_fingerprint: fingerprint,
        filename,
        uploaded_by: actor_name(&actor),
        uploaded_at: unix_ms(std::time::SystemTime::now()),
    };
    let by = audit_by(actor, "/software");
    let pruned_versions: Vec<String> = pruned.iter().map(|row| row.version.clone()).collect();
    let audit = json!({
        "version": row.version,
        "bundle_sha256": row.bundle_sha256,
        "key_id": row.key_id,
        "pruned": pruned_versions,
    });
    let inserted = parts
        .store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                &format!("INSERT INTO drone_releases ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"),
                (
                    &row.version,
                    &row.build_sha,
                    serde_json::to_string(&row.contracts).expect("contracts serialize"),
                    &row.bundle_sha256,
                    i64::try_from(row.bundle_size).unwrap_or(i64::MAX),
                    &row.key_id,
                    &row.key_fingerprint,
                    &row.filename,
                    &row.uploaded_by,
                    row.uploaded_at,
                ),
            )?;
            for version in &pruned_versions {
                tx.execute("DELETE FROM drone_releases WHERE version = ?1", [version])?;
            }
            record_audit(tx, &by.actor, UPLOAD, &by.target, &audit)?;
            Ok::<_, StoreError>(())
        })
        .await;
    if let Err(error) = inserted {
        if renamed {
            remove_bundle(&Seams::default(), &path);
        }
        return Err(error.into());
    }
    for row in &pruned {
        remove_bundle(&parts.seams, &bundle_path(&parts.dir, &row.bundle_sha256));
    }
    Ok((StatusCode::CREATED, entry_of(software, version).await?))
}

#[utoipa::path(post, path = "/software",
    request_body(content = inline(Vec<u8>), content_type = "application/octet-stream"),
    params(("X-Release-Filename" = Option<String>, Header, description = "The file's name, kept for display")),
    responses((status = 201, body = DroneRelease, description = "The stored release"),
        (status = 200, body = DroneRelease, description = "The same bytes were already stored")))]
pub(crate) async fn upload_release(
    actor: Actor,
    State(software): State<SoftwareUpdates>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<DroneRelease>), ApiError> {
    let length = content_length(&headers)?;
    if length > MAX_UPLOAD_BYTES {
        return Err(UploadError::TooLarge.into());
    }
    if length == 0 {
        return Err(UploadError::InvalidBundle { problem: "empty" }.into());
    }
    let parts = &software.parts;
    let _reserved = software.library.reserve(parts, length)?;
    let partial = receive(&parts.dir, body, length).await?;
    let trusted = parts
        .store
        .read(trust::trusted)
        .await
        .map_err(UploadError::from)?;
    let path = partial.path.clone();
    let (verified, trusted) = tokio::task::spawn_blocking(move || {
        let verified = verify(&path, &trusted);
        (verified, trusted)
    })
    .await
    .map_err(|_| UploadError::Storage)?;
    let verified = verified?;
    let fingerprint = trusted.fingerprints.get(&verified.key_id).cloned().ok_or(
        UploadError::SignatureRejected {
            reason: "unknown_key",
        },
    )?;
    point(
        &parts.seams,
        Point::UploadVerified {
            version: verified.manifest.version.clone(),
        },
    )
    .await;
    let (status, release) = store_verified(
        &software,
        actor,
        partial,
        verified,
        length,
        filename(&headers),
        fingerprint,
    )
    .await?;
    Ok((status, Json(release)))
}

#[utoipa::path(get, path = "/software", responses((status = 200, body = SoftwareLibrary)))]
pub(crate) async fn list_releases(
    State(software): State<SoftwareUpdates>,
) -> Result<Json<SoftwareLibrary>, ApiError> {
    let releases = entries(&software).await.map_err(UploadError::from)?;
    let trusted_key_count = software
        .parts
        .store
        .read(trust::count)
        .await
        .map_err(UploadError::from)?;
    Ok(Json(SoftwareLibrary {
        uploaded_bytes: releases
            .iter()
            .filter(|release| !release.file_missing)
            .map(|release| release.bundle_size)
            .sum(),
        releases,
        trusted_key_count,
        max_upload_mib: MAX_UPLOAD_BYTES / MIB,
        keep_uploaded: KEEP_UPLOADED as u32,
    }))
}

impl SoftwareUpdates {
    /// Takes the library lock for a retry of the `software` job `of`, once its release row and
    /// bundle file are still there and a start of that release to the vehicle would be accepted.
    /// Hold the guard until the retry is inserted, so no prune or delete removes the bundle of a
    /// job being inserted.
    pub(crate) async fn hold_release(
        &self,
        of: &Job,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, ApiError> {
        let payload: SoftwarePayload = serde_json::from_value(of.payload.clone())
            .map_err(|_| ControlFailure::ReleaseMissing)?;
        let held = self.library.lock.lock().await;
        let version = payload.version.clone();
        let row = self
            .parts
            .store
            .read(move |conn| release(conn, &version))
            .await
            .map_err(ControlFailure::from)?
            .filter(|row| row.bundle_sha256 == payload.bundle_sha256)
            .ok_or(ControlFailure::ReleaseMissing)?;
        if !bundle_path(&self.parts.dir, &row.bundle_sha256).is_file() {
            return Err(ControlFailure::ReleaseMissing.into());
        }
        self.retry_refusal(&row.version, of.sysid).await?;
        point(
            &self.parts.seams,
            Point::RetryChecked {
                version: row.version,
            },
        )
        .await;
        Ok(held)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeleteRefusal {
    UnknownRelease,
    /// Open jobs send it, or vehicles report running it.
    InUse {
        sysids: Vec<u8>,
        rollout_ids: Vec<String>,
    },
    FactsUnavailable,
    Storage,
}

impl DomainError for DeleteRefusal {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownRelease => "unknown_release",
            Self::InUse { .. } => "drone_release_in_use",
            Self::FactsUnavailable => "facts_unavailable",
            Self::Storage => "release_store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownRelease => StatusCode::NOT_FOUND,
            Self::InUse { .. } => StatusCode::CONFLICT,
            Self::FactsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Self::InUse {
            sysids,
            rollout_ids,
        } = self
        {
            params.insert("sysids".to_owned(), json!(sysids));
            params.insert("rollout_ids".to_owned(), json!(rollout_ids));
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "drone_release_library_drone_release_in_use",
            "drone_release_library_unknown_release",
            "drone_release_library_delete_drone_release_in_use",
            "drone_release_library_delete_release_store_write_failed",
            "drone_release_library_delete_unknown_release",
            // The installer ships no drone release, so every library entry can be deleted.
            "drone_release_library_bundled_release_readonly",
            "drone_release_library_delete_bundled_release_readonly",
        ]
    }
}

impl From<StoreError> for DeleteRefusal {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "release library store failed");
        DeleteRefusal::Storage
    }
}

/// Deletes a release no open job sends and no vehicle's cached report names. A vehicle with no
/// report does not hold a release up; a cache that cannot be read refuses the delete.
#[utoipa::path(delete, path = "/software/{version}", params(("version" = String, Path)),
    responses((status = 204, description = "The release row and its bundle file are gone"),
        (status = 409, description = "`drone_release_in_use` with `params.sysids` and `params.rollout_ids`")))]
pub(crate) async fn delete_release(
    actor: Actor,
    State(software): State<SoftwareUpdates>,
    axum::extract::Path(version): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    let parts = &software.parts;
    let _library = software.library.lock.lock().await;
    let lookup = version.clone();
    let row = parts
        .store
        .read(move |conn| release(conn, &lookup))
        .await
        .map_err(DeleteRefusal::from)?
        .ok_or(DeleteRefusal::UnknownRelease)?;
    let sha256 = row.bundle_sha256.clone();
    let open = parts
        .store
        .read(move |conn| store::open_jobs_with_artifact(conn, &sha256))
        .await
        .map_err(DeleteRefusal::from)?;
    let vehicles = parts
        .facts
        .cached()
        .await
        .map_err(|_| DeleteRefusal::FactsUnavailable)?;
    let reporting = vehicles.iter().filter(|vehicle| {
        matches!(&vehicle.observed, SoftwareObserved::Seen { report, .. }
            if report.software_version.as_deref() == Some(version.as_str()))
    });
    let mut sysids: Vec<u8> = open
        .iter()
        .map(|(_, _, sysid)| sysid.get())
        .chain(reporting.map(|vehicle| vehicle.sysid.get()))
        .collect();
    sysids.sort_unstable();
    sysids.dedup();
    if !sysids.is_empty() {
        let mut rollout_ids: Vec<String> = Vec::new();
        for (_, rollout, _) in &open {
            if !rollout_ids.iter().any(|id| id == rollout.as_str()) {
                rollout_ids.push(rollout.as_str().to_owned());
            }
        }
        return Err(DeleteRefusal::InUse {
            sysids,
            rollout_ids,
        }
        .into());
    }
    let by = audit_by(actor, &format!("/software/{version}"));
    let audit = json!({ "version": row.version, "bundle_sha256": row.bundle_sha256 });
    let deleted = row.version.clone();
    parts
        .store
        .write(Durability::Critical, move |tx| {
            tx.execute("DELETE FROM drone_releases WHERE version = ?1", [&deleted])?;
            record_audit(tx, &by.actor, DELETE, &by.target, &audit)?;
            Ok::<_, StoreError>(())
        })
        .await
        .map_err(DeleteRefusal::from)?;
    remove_bundle(&parts.seams, &bundle_path(&parts.dir, &row.bundle_sha256));
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_read_as_the_drone_reads_them() {
        let good = br#"{"kind":"dx-sky-drone-release","schema":1,"version":"1.0.0+gpu","build_sha":"abc1234","contracts":{"sortie":2},"sim_companion_image":"x"}"#;
        let manifest = parse_manifest(good).unwrap();
        assert_eq!(manifest.version, "1.0.0+gpu");
        assert_eq!(manifest.build_sha.as_deref(), Some("abc1234"));
        for bad in [
            br#"{"kind":"dx-sky-drone-release","schema":1.0,"version":"1","contracts":{}}"#
                .as_slice(),
            br#"{"kind":"dx-sky-drone-release","schema":1,"version":"-1","contracts":{}}"#,
            br#"{"kind":"dx-sky-drone-release","schema":1,"version":"1","contracts":{"a":1.5}}"#,
            br#"{"kind":"dx-sky-drone-release","schema":1,"version":"1"}"#,
            br#"[1]"#,
        ] {
            assert_eq!(
                parse_manifest(bad),
                None,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        assert!(!valid_version(&"1".repeat(65)));
    }
}
