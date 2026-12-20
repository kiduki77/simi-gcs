//! Staging: a backup's tar written into the private `staged-<id>/` folder member by member,
//! then every check on the copy. Nothing here touches the live files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use simi_identity::{GcsIdentity, KeyOrigin};
use simi_store::rusqlite::{self, OpenFlags};

use super::journal::{self, CONFIG, DB, KEY, SECRETS};
use super::{RestoreError, RestoreLimits, SortieFileCounts};
use crate::assembly::platform::backup::sealed::SealError;
use crate::assembly::platform::retention::DiskSpacePort;

const MANIFEST: &str = "manifest.json";
const MANIFEST_FORMAT: &str = "simi-backup";
const MANIFEST_VERSION: u32 = 1;
/// A manifest longer than this is refused before it is parsed.
const MAX_MANIFEST_BYTES: u64 = 256 << 20;
/// Members before the manifest that may vouch for them.
const MAX_MEMBERS: usize = 1_000_000;
const COPY_BYTES: usize = 64 * 1024;

/// A tar member under one of the names a backup writes. Anything else refuses the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Member {
    Db,
    Key,
    Secrets,
    Config,
    /// `var/sorties/<device>/<sortie>/g<n>/<path>`, every part checked.
    Sortie(String),
    Manifest,
}

impl Member {
    fn parse(path: &str) -> Option<Member> {
        match path {
            "var/gcs.db" => return Some(Member::Db),
            "var/gcs-identity.key" => return Some(Member::Key),
            "var/gcs-secrets.json" => return Some(Member::Secrets),
            "var/gcs-config.json" => return Some(Member::Config),
            MANIFEST => return Some(Member::Manifest),
            _ => {}
        }
        let rest = path.strip_prefix("var/sorties/")?;
        let parts: Vec<&str> = rest.split('/').collect();
        let safe = |part: &&str| {
            !part.is_empty() && *part != "." && *part != ".." && !part.contains(['\\', ':', '\0'])
        };
        let well_formed = parts.len() >= 4
            && parts.iter().all(safe)
            && ops_records::index::parse_generation_dir(parts[2]).is_some();
        well_formed.then(|| Member::Sortie(format!("sorties/{rest}")))
    }

    /// Where it lands under the staging folder, which mirrors `var/`.
    fn staged(&self) -> Option<&str> {
        match self {
            Member::Db => Some(DB),
            Member::Key => Some(KEY),
            Member::Secrets => Some(SECRETS),
            Member::Config => Some(CONFIG),
            Member::Sortie(path) => Some(path),
            Member::Manifest => None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ManifestMember {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct ManifestSortieFile {
    path: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Manifest {
    format: String,
    version: u32,
    pub run_id: i64,
    pub gcs_id: String,
    pub snapshot_at_ms: i64,
    pub software_version: String,
    pub includes_sortie_archives: bool,
    members: Vec<ManifestMember>,
    #[serde(default)]
    sortie_files: Vec<ManifestSortieFile>,
}

/// A member written to the staging folder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Landed {
    staged: String,
    bytes: u64,
    sha256: String,
}

/// What [`extract`] wrote: each member by its tar path, and the manifest.
pub(super) struct Extracted {
    landed: BTreeMap<String, Landed>,
    pub manifest: Manifest,
}

/// What every staged byte is checked against while it lands.
pub(super) struct Bounds {
    pub limits: RestoreLimits,
    pub disk_space: DiskSpacePort,
    pub stop: Arc<AtomicBool>,
}

impl Bounds {
    fn check(&self) -> Result<(), RestoreError> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(RestoreError::Stopped);
        }
        match (self.disk_space)() {
            Ok(space) if space.free_bytes < self.limits.free_margin_bytes => {
                Err(RestoreError::InsufficientDiskSpace {
                    needed_bytes: self.limits.free_margin_bytes,
                    free_bytes: space.free_bytes,
                })
            }
            Ok(_) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, "free space unreadable; the staging writes decide");
                Ok(())
            }
        }
    }
}

/// Remembers why its source failed, because `tar` hands back its own error.
struct Watched<R> {
    source: R,
    failed: Option<io::Error>,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.source.read(buf).inspect_err(|error| {
            if self.failed.is_none() {
                self.failed = Some(match SealError::of(error) {
                    Some(seal) => io::Error::new(error.kind(), seal),
                    None => io::Error::new(error.kind(), error.to_string()),
                });
            }
        })
    }
}

impl<R> Watched<R> {
    /// The refusal for a read that failed: the seal's, or the source's own.
    fn refusal(&self, tar_error: &io::Error) -> RestoreError {
        match &self.failed {
            Some(failed) => match SealError::of(failed) {
                Some(seal) => RestoreError::Seal(seal),
                None => RestoreError::SourceFailed,
            },
            None => {
                tracing::warn!(error = %tar_error, "the backup is not a tar");
                RestoreError::invalid("the backup is not a readable tar")
            }
        }
    }
}

/// Writes every member of the tar `source` under `staging`, hashing each, and reads the source
/// to its end, so a sealed source proves its final record. Each member must carry a name a
/// backup writes, once, before the manifest.
pub(super) fn extract(
    source: impl Read,
    staging: &Path,
    bounds: &Bounds,
) -> Result<Extracted, RestoreError> {
    let mut watched = Watched {
        source,
        failed: None,
    };
    let walked = walk(&mut watched, staging, bounds);
    let (landed, manifest) = match walked {
        Ok(walked) => walked,
        Err(Walk::Refused(refusal)) => return Err(refusal),
        Err(Walk::Read(error)) => return Err(watched.refusal(&error)),
    };
    if let Err(error) = io::copy(&mut watched, &mut io::sink()) {
        return Err(watched.refusal(&error));
    }
    let manifest = manifest.ok_or_else(|| RestoreError::invalid("the backup has no manifest"))?;
    let manifest: Manifest = serde_json::from_slice(&manifest)
        .map_err(|_| RestoreError::invalid("the manifest is unreadable"))?;
    Ok(Extracted { landed, manifest })
}

enum Walk {
    Refused(RestoreError),
    Read(io::Error),
}

impl From<RestoreError> for Walk {
    fn from(refusal: RestoreError) -> Walk {
        Walk::Refused(refusal)
    }
}

type Walked = (BTreeMap<String, Landed>, Option<Vec<u8>>);

fn walk(source: &mut impl Read, staging: &Path, bounds: &Bounds) -> Result<Walked, Walk> {
    let mut landed = BTreeMap::new();
    let mut manifest: Option<Vec<u8>> = None;
    let mut written = 0u64;
    let mut next_check = 0u64;
    let mut archive = tar::Archive::new(source);
    for entry in archive.entries().map_err(Walk::Read)? {
        let mut entry = entry.map_err(Walk::Read)?;
        if manifest.is_some() {
            return Err(RestoreError::invalid("a member after the manifest").into());
        }
        if entry.header().entry_type() != tar::EntryType::Regular {
            return Err(RestoreError::invalid("a member that is not a file").into());
        }
        let path = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| RestoreError::invalid("a member name that is not UTF-8"))?;
        let member = Member::parse(&path)
            .ok_or_else(|| RestoreError::invalid("a member a backup does not write"))?;
        if landed.contains_key(&path) {
            return Err(RestoreError::invalid("a member twice").into());
        }
        if landed.len() >= MAX_MEMBERS {
            return Err(RestoreError::invalid("too many members").into());
        }
        let Some(staged) = member.staged() else {
            if entry.size() > MAX_MANIFEST_BYTES {
                return Err(RestoreError::invalid("a manifest too large").into());
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).map_err(Walk::Read)?;
            manifest = Some(bytes);
            continue;
        };
        let target = staging.join(staged);
        if let Some(parent) = target.parent() {
            journal::private_subdirs(parent).map_err(|error| write_failed(&error))?;
        }
        let mut file = match journal::private_file(&target) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(RestoreError::invalid("a member twice").into());
            }
            Err(error) => return Err(write_failed(&error).into()),
        };
        let mut sha = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = vec![0u8; COPY_BYTES];
        loop {
            if written >= next_check {
                next_check = written + bounds.limits.space_check_every_bytes;
                bounds.check()?;
            }
            let read = match entry.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(Walk::Read(error)),
            };
            file.write_all(&buffer[..read])
                .map_err(|error| write_failed(&error))?;
            sha.update(&buffer[..read]);
            bytes += read as u64;
            written += read as u64;
        }
        file.sync_all().map_err(|error| write_failed(&error))?;
        drop(file);
        // A file's size shows on its volume once it is closed, so each member ends in a check.
        next_check = written + bounds.limits.space_check_every_bytes;
        bounds.check()?;
        landed.insert(
            path,
            Landed {
                staged: staged.to_owned(),
                bytes,
                sha256: hex::encode(sha.finalize()),
            },
        );
    }
    Ok((landed, manifest))
}

fn write_failed(error: &io::Error) -> RestoreError {
    tracing::error!(%error, "staging not written");
    RestoreError::Failed
}

/// The staged backup once the manifest vouched for every member.
pub(super) struct Checked {
    pub manifest: Manifest,
    /// Staging-relative paths of the members the apply moves into `var/`.
    pub members: Vec<String>,
    /// Sortie members by tar path, with the sha256 that landed.
    sorties: BTreeMap<String, Landed>,
    has_secrets: bool,
    has_config: bool,
}

impl Checked {
    /// The staged sortie members' sha256 by tar path.
    pub(super) fn sortie_hashes(&self) -> BTreeMap<String, String> {
        self.sorties
            .iter()
            .map(|(path, landed)| (path.clone(), landed.sha256.clone()))
            .collect()
    }
}

/// The manifest's format, and its member list equal to what landed, size and hash each.
pub(super) fn check_manifest(extracted: Extracted) -> Result<Checked, RestoreError> {
    let Extracted { landed, manifest } = extracted;
    if manifest.format != MANIFEST_FORMAT || manifest.version != MANIFEST_VERSION {
        return Err(RestoreError::invalid("a manifest of another format"));
    }
    let listed: BTreeMap<&str, (u64, &str)> = manifest
        .members
        .iter()
        .map(|member| (member.path.as_str(), (member.bytes, member.sha256.as_str())))
        .collect();
    if listed.len() != manifest.members.len() || listed.len() != landed.len() {
        return Err(RestoreError::invalid(
            "the manifest lists other members than the backup holds",
        ));
    }
    for (path, member) in &landed {
        match listed.get(path.as_str()) {
            Some((bytes, sha256)) if *bytes == member.bytes && *sha256 == member.sha256 => {}
            Some(_) => {
                return Err(RestoreError::invalid(
                    "a member is not what the manifest says",
                ));
            }
            None => {
                return Err(RestoreError::invalid(
                    "the manifest lists other members than the backup holds",
                ));
            }
        }
    }
    for required in ["var/gcs.db", "var/gcs-identity.key"] {
        if !landed.contains_key(required) {
            return Err(RestoreError::invalid("the database or the key is missing"));
        }
    }
    let has_secrets = landed.contains_key("var/gcs-secrets.json");
    let has_config = landed.contains_key("var/gcs-config.json");
    let mut members = Vec::new();
    let mut sorties = BTreeMap::new();
    for (path, member) in landed {
        match Member::parse(&path) {
            Some(Member::Config | Member::Manifest) | None => {}
            Some(Member::Sortie(_)) => {
                members.push(member.staged.clone());
                sorties.insert(path, member);
            }
            Some(_) => members.push(member.staged),
        }
    }
    Ok(Checked {
        manifest,
        members,
        sorties,
        has_secrets,
        has_config,
    })
}

/// `integrity_check`, then the `schema_migrations` pairs this binary does not know. Read before
/// anything migrates the copy.
pub(super) fn check_database(
    staging: &Path,
    known: &BTreeSet<(String, u32)>,
) -> Result<(), RestoreError> {
    let corrupt = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "the staged database is corrupt");
        RestoreError::BackupCorrupt
    };
    let conn = rusqlite::Connection::open_with_flags(
        staging.join(DB),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| corrupt(&error))?;
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| corrupt(&error))?;
    if check != "ok" {
        return Err(corrupt(&check));
    }
    let mut statement = conn
        .prepare("SELECT domain, version FROM schema_migrations ORDER BY domain, version")
        .map_err(|error| corrupt(&error))?;
    let recorded = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| corrupt(&error))?;
    let unknown: Vec<(String, u32)> = recorded
        .into_iter()
        .filter(|pair| !known.contains(pair))
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(RestoreError::FromNewerVersion(unknown))
    }
}

/// Folds the closed trial store's WAL into the file and leaves no WAL, lock or pid file, so
/// the apply moves one self-contained `gcs.db`. Then every staged sortie file must be one the
/// staged index names, with the same sha256.
pub(super) fn settle_database(
    staging: &Path,
    sorties: &BTreeMap<String, String>,
) -> Result<(), RestoreError> {
    let corrupt = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "the staged database did not settle");
        RestoreError::BackupCorrupt
    };
    let named = {
        let conn = rusqlite::Connection::open(staging.join(DB)).map_err(|error| corrupt(&error))?;
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))
            .map_err(|error| corrupt(&error))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(corrupt(&mode));
        }
        let mut named = BTreeMap::new();
        for sortie in ops_records::index::all(&conn).map_err(|error| corrupt(&error))? {
            let key = &sortie.row.key;
            let generation = ops_records::index::generation_dir_name(sortie.row.generation);
            for file in sortie.files {
                named.insert(
                    format!(
                        "var/{}/{}/{}/{generation}/{}",
                        ops_records::index::ARCHIVE_DIR,
                        key.device,
                        key.sortie,
                        file.path
                    ),
                    file.sha256,
                );
            }
        }
        named
    };
    for name in ["gcs.db-wal", "gcs.db-shm", "gcs.lock", "gcs.pid"] {
        journal::remove_file(&staging.join(name)).map_err(|error| write_failed(&error))?;
    }
    for (path, sha256) in sorties {
        if named.get(path) != Some(sha256) {
            return Err(RestoreError::invalid(
                "a sortie file the backup's index does not name",
            ));
        }
    }
    Ok(())
}

/// The key loads with the manifest's `gcs_id`, the secrets parse, and the config is JSON.
pub(super) fn check_var_files(staging: &Path, checked: &Checked) -> Result<(), RestoreError> {
    let identity = match GcsIdentity::load_or_create(&staging.join(KEY)) {
        Ok((identity, KeyOrigin::Loaded)) => identity,
        Ok((_, KeyOrigin::Created)) => return Err(RestoreError::BackupCorrupt),
        Err(error) => {
            tracing::warn!(%error, "the staged key does not load");
            return Err(RestoreError::BackupCorrupt);
        }
    };
    if identity.gcs_id() != checked.manifest.gcs_id {
        return Err(RestoreError::invalid(
            "the manifest names another GCS than its key",
        ));
    }
    if checked.has_secrets
        && let Err(error) = simi_secrets::Secrets::open(staging.join(SECRETS))
    {
        tracing::warn!(%error, "the staged secrets do not parse");
        return Err(RestoreError::BackupCorrupt);
    }
    if checked.has_config {
        let text = fs::read(staging.join(CONFIG)).map_err(|error| write_failed(&error))?;
        if serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&text).is_err() {
            return Err(RestoreError::BackupCorrupt);
        }
    }
    Ok(())
}

/// The staged sortie files against `var/sorties/` now, and the files the backup's index named
/// but did not hold.
pub(super) fn count_sortie_files(var: &Path, checked: &Checked) -> SortieFileCounts {
    let mut counts = SortieFileCounts {
        add: 0,
        present: 0,
        conflict: 0,
        missing: 0,
    };
    for landed in checked.sorties.values() {
        match compare(&var.join(&landed.staged), &landed.sha256) {
            Here::Absent => counts.add += 1,
            Here::Same => counts.present += 1,
            Here::Other => counts.conflict += 1,
        }
    }
    if checked.manifest.includes_sortie_archives {
        let missing = checked
            .manifest
            .sortie_files
            .iter()
            .filter(|file| !checked.sorties.contains_key(&file.path))
            .count();
        counts.missing = u32::try_from(missing).unwrap_or(u32::MAX);
    }
    counts
}

pub(super) enum Here {
    Absent,
    Same,
    Other,
}

/// Whether `path` holds a file with `sha256`. An unreadable file counts as another.
pub(super) fn compare(path: &Path, sha256: &str) -> Here {
    match fs::File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Here::Absent,
        Err(_) => Here::Other,
        Ok(mut file) => match sha256_of(&mut file) {
            Ok(found) if found == sha256 => Here::Same,
            _ => Here::Other,
        },
    }
}

pub(super) fn sha256_of(source: &mut impl Read) -> io::Result<String> {
    let mut sha = Sha256::new();
    let mut buffer = vec![0u8; COPY_BYTES];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => return Ok(hex::encode(sha.finalize())),
            Ok(read) => sha.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The staging folder of one restore. Removed when dropped unless kept for the next start.
pub(super) struct Staging {
    dir: PathBuf,
    keep: bool,
}

impl Staging {
    pub(super) fn create(dir: PathBuf) -> Result<Staging, RestoreError> {
        journal::private_dir(&dir).map_err(|error| write_failed(&error))?;
        Ok(Staging { dir, keep: false })
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep
            && let Err(error) = journal::remove_dir(&self.dir)
        {
            tracing::warn!(%error, dir = %self.dir.display(), "restore staging not removed");
        }
    }
}

#[cfg(test)]
mod own_tests {
    use super::Member;

    #[test]
    fn only_the_names_a_backup_writes_parse() {
        assert_eq!(Member::parse("var/gcs.db"), Some(Member::Db));
        assert_eq!(
            Member::parse("var/sorties/dev/sortie/g1/logs/a.bin"),
            Some(Member::Sortie("sorties/dev/sortie/g1/logs/a.bin".into()))
        );
        for refused in [
            "var/gcs.db-wal",
            "var/install-token",
            "var/../x",
            "/etc/passwd",
            "var\\gcs.db",
            "var/sorties/dev/sortie/g1",
            "var/sorties/dev/sortie/g0/a.bin",
            "var/sorties/dev/sortie/x1/a.bin",
            "var/sorties/dev/../g1/a.bin",
            "var/sorties/dev/sortie/g1/a/../../b",
            "var/sorties/dev/sortie/g1/c:a",
            "var/sorties//sortie/g1/a",
        ] {
            assert_eq!(Member::parse(refused), None, "{refused}");
        }
    }
}
