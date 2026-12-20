//! What a restore leaves on disk between the request and the next start, and the file moves
//! both sides share. `var/restore/pending.json` is the journal: the phase it names is where a
//! start that finds it resumes.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{RestoreSource, SortieFileCounts};

pub(super) const RESTORE_DIR: &str = "restore";
pub(super) const PENDING: &str = "pending.json";
pub(super) const LAST: &str = "last.json";
pub(super) const DB: &str = "gcs.db";
pub(super) const KEY: &str = "gcs-identity.key";
pub(super) const SECRETS: &str = "gcs-secrets.json";
pub(super) const CONFIG: &str = "gcs-config.json";

/// What a restore replaces in `var/`, in the order it moves. The sortie cache is rebuilt from
/// the restored index.
pub(super) const LIVE_SET: [&str; 8] = [
    "gcs.db-wal",
    "gcs.db-shm",
    DB,
    KEY,
    SECRETS,
    "sortie-cache.db-wal",
    "sortie-cache.db-shm",
    ops_records::cache::CACHE_FILE,
];
/// What a rollback takes out of `var/` before the replaced set returns: the restored database
/// with whatever WAL the verify left, the key and the secrets.
pub(super) const RESTORED_SET: [&str; 5] = ["gcs.db-wal", "gcs.db-shm", DB, KEY, SECRETS];

pub(super) fn staged_dir(var: &Path, restore_id: &str) -> PathBuf {
    var.join(RESTORE_DIR).join(format!("staged-{restore_id}"))
}

pub(super) fn previous_dir(var: &Path, restore_id: &str) -> PathBuf {
    var.join(RESTORE_DIR).join(format!("previous-{restore_id}"))
}

pub(super) fn failed_dir(var: &Path, restore_id: &str) -> PathBuf {
    var.join(RESTORE_DIR).join(format!("failed-{restore_id}"))
}

/// Where a start resumes. Each phase is written before its first move, and every move in it
/// skips what is already done, so a crash anywhere resumes in the same direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// The request staged and checked the backup. Nothing in `var/` moved.
    Staged,
    /// The replaced set goes to `previous-<id>/`.
    MovingLiveOut,
    /// The staged set and the added sortie files go into `var/`.
    MovingRestoredIn,
    /// The restored set opens and takes the replay floors and revocations it cannot know.
    Verifying,
    /// The restored set leaves `var/` for `failed-<id>/`.
    MovingRestoredOut,
    /// The replaced set returns from `previous-<id>/`.
    MovingLiveBack,
}

/// Why an apply rolled back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Failure {
    pub step: String,
    pub error: String,
}

/// `var/restore/pending.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    pub restore_id: String,
    pub phase: Phase,
    /// The audit name of who asked.
    pub actor: String,
    pub source: RestoreSource,
    pub run_id: i64,
    pub gcs_id: String,
    pub snapshot_at_ms: i64,
    /// Staging-relative paths the apply moves into `var/`, which has the same layout.
    pub members: Vec<String>,
    /// Fixed when the apply first runs: the names of [`LIVE_SET`] that were in `var/`.
    #[serde(default)]
    pub replaced: Vec<String>,
    /// Fixed when the apply first runs: the sortie members absent from `var/` then. A rollback
    /// removes only these.
    #[serde(default)]
    pub added: Vec<String>,
    /// Fixed when the apply first runs: `var/sorties/.restored` was absent then.
    #[serde(default)]
    pub marker_added: bool,
    #[serde(default)]
    pub sortie_files: Option<SortieFileCounts>,
    /// Set when the apply turns back.
    #[serde(default)]
    pub failure: Option<Failure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Applied,
    RolledBack,
}

/// `var/restore/last.json`: how the newest restore ended.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Last {
    pub restore_id: String,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sortie_files: Option<SortieFileCounts>,
    pub at_ms: i64,
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Writes `value` beside `path` and renames it over `path`, durably.
pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let partial = path.with_extension("json.partial");
    {
        let mut file = File::create(&partial)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    rename(&partial, path)?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

#[cfg(unix)]
pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(super) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// `fs::rename`, tried again a few times on Windows, where a virus scanner can hold a file it
/// just saw for a moment.
pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Err(error)
                if cfg!(windows)
                    && error.kind() == io::ErrorKind::PermissionDenied
                    && tries < 20 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// Moves `from` to `to` unless `from` is gone. On Unix the moved file becomes 0600 when it lands
/// in a private folder.
pub(super) fn move_if_there(from: &Path, to: &Path, private: bool) -> io::Result<bool> {
    if !exists(from)? {
        return Ok(false);
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    rename(from, to)?;
    if private {
        make_private_file(to)?;
    }
    Ok(true)
}

pub(super) fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub(super) fn remove_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes the empty folders between `file` and `root`, deepest first.
pub(super) fn prune_empty_parents(file: &Path, root: &Path) {
    let mut dir = file.parent();
    while let Some(current) = dir.filter(|current| current.starts_with(root) && *current != root) {
        if fs::remove_dir(current).is_err() {
            return;
        }
        dir = current.parent();
    }
}

/// Makes `dir` and its missing parents below it, readable only by this account. A folder that
/// is already there keeps its permissions.
pub(super) fn private_dir(dir: &Path) -> io::Result<()> {
    if exists(dir)? {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    create_private_dir(dir)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Protects the folder's DACL and grants its owner, SYSTEM and Administrators, inherited by
/// every file and folder made in it, so a file made there is private from its first byte.
#[cfg(windows)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    const INHERITED: [&str; 3] = [
        "*S-1-3-4:(OI)(CI)F",
        "*S-1-5-18:(OI)(CI)F",
        "*S-1-5-32-544:(OI)(CI)F",
    ];
    fs::create_dir(dir)?;
    let output = std::process::Command::new("icacls")
        .arg(dir)
        .args(["/inheritance:r", "/grant:r"])
        .args(INHERITED)
        .output();
    match output {
        Ok(output) if output.status.success() => Ok(()),
        failed => {
            let _ = fs::remove_dir(dir);
            Err(io::Error::other(format!(
                "icacls could not make {} private: {failed:?}",
                dir.display()
            )))
        }
    }
}

/// A folder inside a private folder. It inherits the parent's protection on Windows.
pub(super) fn private_subdirs(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// A new file in a private folder.
pub(super) fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(unix)]
pub(super) fn make_private_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub(super) fn make_private_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The lock a store takes on `var/gcs.lock`, taken the same way, so no `simi-gcs` opens `var/`
/// while files move.
pub(super) struct VarLock(File);

impl VarLock {
    /// `None` when another holder has it.
    pub(super) fn take(var: &Path) -> io::Result<Option<VarLock>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(var.join("gcs.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(VarLock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for VarLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod own_tests {
    use super::*;
    use crate::assembly::platform::install_token::{InstallTokenState, inspect};

    /// A file made in a private folder, also in a folder below it, is private from its first
    /// byte: 0600 under 0700 on Unix, a protected DACL inherited from the folder on Windows.
    #[test]
    fn files_in_a_private_folder_are_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("restore").join("staged-x");
        private_dir(&dir).unwrap();
        let nested = dir.join("sorties").join("dev").join("g1");
        private_subdirs(&nested).unwrap();
        for path in [dir.join(KEY), nested.join("a.bin")] {
            private_file(&path)
                .unwrap()
                .write_all(b"key material")
                .unwrap();
            let report = inspect(&path);
            assert_eq!(report.state, InstallTokenState::Private, "{report:?}");
        }
        private_dir(&dir).unwrap();
    }

    #[test]
    fn a_move_skips_what_already_moved() {
        let root = tempfile::tempdir().unwrap();
        let (from, to) = (root.path().join("a"), root.path().join("b").join("a"));
        fs::write(&from, b"x").unwrap();
        assert!(move_if_there(&from, &to, false).unwrap());
        assert!(!move_if_there(&from, &to, false).unwrap());
        assert_eq!(fs::read(&to).unwrap(), b"x");
    }
}
