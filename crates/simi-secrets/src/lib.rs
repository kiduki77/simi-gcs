//! `var/gcs-secrets.json`: one JSON object keyed by `secret://<kind>/<name>`, readable only by
//! the GCS account. Each entry is `{ "value", "version", "updated_at" }`.
//!
//! The process holds the file through one [`Secrets`], opened once at start and cloned to every
//! domain that keeps a secret. Its copy of the entries is the only one, so two domains never
//! overwrite each other's keys. Opening the same file a second time while the first is alive is
//! refused. Every change writes a private temporary file and renames it over the old one, so a
//! crash leaves the old file or the new one, never half of either.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, MutexGuard};
use utoipa::ToSchema;

/// A secret value from a request or the file. It never prints and never serializes.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Secret {
        Secret(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// What a response may say about a stored secret: that it exists, which change it is, and when
/// it was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct SecretInfo {
    /// 1 for the first value, one more for each change.
    pub version: u32,
    /// Unix milliseconds.
    pub updated_at: i64,
}

/// The process's one handle on the secrets file. Cheap to clone.
#[derive(Clone)]
pub struct Secrets {
    file: Arc<Mutex<SecretFile>>,
}

impl Secrets {
    /// Reads `path`. A missing file is empty. A file that is not a JSON object is an error, so a
    /// damaged file is never overwritten with less. The parent directory must exist.
    pub fn open(path: PathBuf) -> io::Result<Secrets> {
        let claim = Claim::take(&path)?;
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is not a JSON object: {error}", path.display()),
                )
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Map::new(),
            Err(error) => return Err(error),
        };
        Ok(Secrets {
            file: Arc::new(Mutex::new(SecretFile {
                path,
                entries,
                _claim: claim,
            })),
        })
    }

    /// The file, held until the guard drops. Hold it across a change that must agree with
    /// another store, so the two change in one order.
    pub async fn lock(&self) -> MutexGuard<'_, SecretFile> {
        self.file.lock().await
    }
}

pub struct SecretFile {
    path: PathBuf,
    entries: Map<String, Value>,
    _claim: Claim,
}

impl SecretFile {
    pub fn get(&self, key: &str) -> Option<Secret> {
        self.entries
            .get(key)?
            .get("value")?
            .as_str()
            .map(|value| Secret(value.to_owned()))
    }

    pub fn info(&self, key: &str) -> Option<SecretInfo> {
        let entry = self.entries.get(key)?;
        entry.get("value")?.as_str()?;
        Some(SecretInfo {
            version: entry
                .get("version")
                .and_then(Value::as_u64)
                .and_then(|version| u32::try_from(version).ok())
                .unwrap_or(1),
            updated_at: entry.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    pub fn keys_with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries
            .keys()
            .map(String::as_str)
            .filter(move |key| key.starts_with(prefix))
    }

    /// Stores `value` under `key` at `now` (Unix milliseconds) and returns its info.
    pub fn set(&mut self, key: &str, value: &Secret, now: i64) -> io::Result<SecretInfo> {
        let version = self
            .info(key)
            .map_or(1, |info| info.version.saturating_add(1));
        let mut entries = self.entries.clone();
        entries.insert(
            key.to_owned(),
            json!({ "value": value.expose(), "version": version, "updated_at": now }),
        );
        self.replace(entries)?;
        Ok(SecretInfo {
            version,
            updated_at: now,
        })
    }

    /// Removes `keys`; keys that are not there are skipped.
    pub fn remove(&mut self, keys: &[String]) -> io::Result<()> {
        if !keys.iter().any(|key| self.entries.contains_key(key)) {
            return Ok(());
        }
        let mut entries = self.entries.clone();
        for key in keys {
            entries.remove(key);
        }
        self.replace(entries)
    }

    /// The entries as they are, for [`SecretFile::restore`] when a change elsewhere fails.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot(self.entries.clone())
    }

    pub fn restore(&mut self, snapshot: Snapshot) -> io::Result<()> {
        if snapshot.0 == self.entries {
            return Ok(());
        }
        self.replace(snapshot.0)
    }

    fn replace(&mut self, entries: Map<String, Value>) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&entries).map_err(io::Error::other)?;
        let staging = self.path.with_extension("json.staging");
        match fs::remove_file(&staging) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let written = create_private(&staging).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
        if let Err(error) = written.and_then(|()| fs::rename(&staging, &self.path)) {
            let _ = fs::remove_file(&staging);
            return Err(error);
        }
        self.entries = entries;
        Ok(())
    }
}

/// Every entry of the file at one moment. Opaque, so values do not leave this crate this way.
pub struct Snapshot(Map<String, Value>);

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Snapshot(<redacted>)")
    }
}

/// The files open in this process, by canonical path. A [`Claim`] is released when the last
/// clone of its [`Secrets`] drops.
static OPEN: StdMutex<Option<HashSet<PathBuf>>> = StdMutex::new(None);

struct Claim(PathBuf);

impl Claim {
    fn take(path: &Path) -> io::Result<Claim> {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a secrets path names a file")
        })?;
        let canonical = fs::canonicalize(parent)?.join(name);
        let mut open = OPEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !open
            .get_or_insert_with(HashSet::new)
            .insert(canonical.clone())
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is already open in this process; share its Secrets",
                    path.display()
                ),
            ));
        }
        Ok(Claim(canonical))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut open = OPEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(open) = open.as_mut() {
            open.remove(&self.0);
        }
    }
}

#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Drops the ACL inherited from `var/` and grants only the owner, SYSTEM, and Administrators,
/// by SID so a localized Windows reads it the same, while the file is still empty.
#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<File> {
    const OWNER_RIGHTS: &str = "*S-1-3-4:F";
    const SYSTEM: &str = "*S-1-5-18:F";
    const ADMINISTRATORS: &str = "*S-1-5-32-544:F";
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args([
            "/inheritance:r",
            "/grant:r",
            OWNER_RIGHTS,
            SYSTEM,
            ADMINISTRATORS,
        ])
        .output();
    match output {
        Ok(output) if output.status.success() => Ok(file),
        failed => {
            drop(file);
            let _ = fs::remove_file(path);
            Err(io::Error::other(format!(
                "icacls could not make {} private: {:?}",
                path.display(),
                failed.map(|output| output.status)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_entries_it_does_not_own_and_counts_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        fs::write(&path, r#"{"secret://other/x": {"value": "abc"}}"#).unwrap();
        let secrets = Secrets::open(path.clone()).unwrap();
        let key = "secret://rtk/one";
        {
            let mut file = secrets.lock().await;
            file.set(key, &Secret::new("first".into()), 10).unwrap();
            let info = file.set(key, &Secret::new("second".into()), 20).unwrap();
            assert_eq!(
                info,
                SecretInfo {
                    version: 2,
                    updated_at: 20
                }
            );
        }
        drop(secrets);
        let reread = Secrets::open(path.clone()).unwrap();
        let mut file = reread.lock().await;
        assert_eq!(file.get(key), Some(Secret::new("second".into())));
        assert_eq!(
            file.get("secret://other/x"),
            Some(Secret::new("abc".into()))
        );
        assert_eq!(
            file.keys_with_prefix("secret://rtk/").collect::<Vec<_>>(),
            [key]
        );
        let before = file.snapshot();
        file.remove(&[key.to_owned()]).unwrap();
        assert_eq!(file.info(key), None);
        file.restore(before).unwrap();
        assert_eq!(file.info(key).unwrap().version, 2);
        assert!(!path.with_extension("json.staging").exists());
        assert_private(&path);
    }

    #[test]
    fn one_handle_per_file_per_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        let first = Secrets::open(path.clone()).unwrap();
        let second = Secrets::open(dir.path().join(".").join("gcs-secrets.json"));
        assert_eq!(
            second.err().map(|error| error.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        let clone = first.clone();
        drop(first);
        assert!(
            Secrets::open(path.clone()).is_err(),
            "a clone still holds it"
        );
        drop(clone);
        assert!(Secrets::open(path).is_ok());
    }

    #[test]
    fn a_damaged_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        fs::write(&path, "not json").unwrap();
        assert!(Secrets::open(path).is_err());
    }

    #[test]
    fn debug_hides_the_value() {
        assert_eq!(
            format!("{:?}", Secret::new("hunter2".into())),
            "Secret(<redacted>)"
        );
    }

    #[cfg(unix)]
    fn assert_private(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// The DACL in SDDL is protected (`P`) and names no Users (`BU`), Authenticated Users
    /// (`AU`), or Everyone (`WD`).
    #[cfg(windows)]
    fn assert_private(path: &Path) {
        let saved = path.with_extension("acl");
        let status = std::process::Command::new("icacls")
            .arg(path)
            .arg("/save")
            .arg(&saved)
            .status()
            .unwrap();
        assert!(status.success());
        let utf16: Vec<u16> = fs::read(&saved)
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let sddl = String::from_utf16_lossy(&utf16);
        let dacl = sddl.split("D:").nth(1).expect("a DACL");
        let (flags, aces) = dacl.split_once('(').expect("an entry");
        assert!(flags.contains('P'), "{sddl}");
        for public in [";BU)", ";AU)", ";WD)"] {
            assert!(!aces.contains(public), "{sddl}");
        }
    }
}
