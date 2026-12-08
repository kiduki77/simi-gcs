//! `var/gcs-secrets.json`: one JSON object keyed by `secret://<kind>/<name>`, readable only by
//! the GCS account. Entries this crate does not own are kept as they are. Every change writes
//! a private temporary file and renames it over the old one, so a crash leaves the old file
//! or the new one, never half of either.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use utoipa::ToSchema;

/// A secret value from a request or the file. It never prints and never serializes.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// What a response may say about a stored password: that it exists, which change it is, and
/// when it was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct PasswordInfo {
    /// 1 for the first password, one more for each change.
    pub version: u32,
    pub updated_at: i64,
}

pub(crate) struct SecretFile {
    path: PathBuf,
    entries: Map<String, Value>,
}

impl SecretFile {
    /// A missing file is empty. A file that is not a JSON object is an error, so a damaged
    /// file is never overwritten with less.
    pub(crate) fn load(path: PathBuf) -> io::Result<SecretFile> {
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
        Ok(SecretFile { path, entries })
    }

    pub(crate) fn password(&self, key: &str) -> Option<Secret> {
        self.entries
            .get(key)?
            .get("password")?
            .as_str()
            .map(|password| Secret(password.to_owned()))
    }

    pub(crate) fn info(&self, key: &str) -> Option<PasswordInfo> {
        let entry = self.entries.get(key)?;
        entry.get("password")?.as_str()?;
        Some(PasswordInfo {
            version: entry
                .get("version")
                .and_then(Value::as_u64)
                .and_then(|version| u32::try_from(version).ok())
                .unwrap_or(1),
            updated_at: entry.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    pub(crate) fn keys_with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries
            .keys()
            .map(String::as_str)
            .filter(move |key| key.starts_with(prefix))
    }

    pub(crate) fn set_password(
        &mut self,
        key: &str,
        password: &Secret,
        now: i64,
    ) -> io::Result<()> {
        let version = self
            .info(key)
            .map_or(1, |info| info.version.saturating_add(1));
        let mut entries = self.entries.clone();
        entries.insert(
            key.to_owned(),
            json!({ "password": password.expose(), "version": version, "updated_at": now }),
        );
        self.replace(entries)
    }

    /// Removes `keys`; keys that are not there are skipped.
    pub(crate) fn remove(&mut self, keys: &[String]) -> io::Result<()> {
        if !keys.iter().any(|key| self.entries.contains_key(key)) {
            return Ok(());
        }
        let mut entries = self.entries.clone();
        for key in keys {
            entries.remove(key);
        }
        self.replace(entries)
    }

    /// The entries as they are, for `restore` when a change elsewhere fails.
    pub(crate) fn snapshot(&self) -> Map<String, Value> {
        self.entries.clone()
    }

    pub(crate) fn restore(&mut self, entries: Map<String, Value>) -> io::Result<()> {
        if entries == self.entries {
            return Ok(());
        }
        self.replace(entries)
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

    #[test]
    fn keeps_entries_it_does_not_own_and_counts_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        fs::write(&path, r#"{"secret://vworld/key": {"value": "abc"}}"#).unwrap();
        let mut file = SecretFile::load(path.clone()).unwrap();
        let key = "secret://rtk/one";
        file.set_password(key, &Secret("first".into()), 10).unwrap();
        file.set_password(key, &Secret("second".into()), 20)
            .unwrap();
        assert_eq!(
            file.info(key),
            Some(PasswordInfo {
                version: 2,
                updated_at: 20
            })
        );
        let reread = SecretFile::load(path.clone()).unwrap();
        assert_eq!(reread.password(key), Some(Secret("second".into())));
        assert_eq!(reread.entries["secret://vworld/key"]["value"], "abc");
        file.remove(&[key.to_owned()]).unwrap();
        assert_eq!(SecretFile::load(path.clone()).unwrap().info(key), None);
        assert!(!path.with_extension("json.staging").exists());
        assert_private(&path);
    }

    #[test]
    fn a_damaged_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs-secrets.json");
        fs::write(&path, "not json").unwrap();
        assert!(SecretFile::load(path).is_err());
    }

    #[test]
    fn debug_hides_the_value() {
        assert_eq!(
            format!("{:?}", Secret("hunter2".into())),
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
