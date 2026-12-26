//! The MSI (G8-04) creates `var/` and starts the service; the server writes
//! `var/install-token` on its first start, before it binds HTTP.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// 256 bits, 64 hex characters. Accounts refuses fewer than 32.
const TOKEN_BYTES: usize = 32;

/// Writes a fresh token to `path` unless a file is already there, readable
/// only by this account, SYSTEM, and Administrators. Returns whether it
/// wrote one. The token is complete before it appears under `path`: it is
/// written to a private temporary file and hard-linked into place, which
/// fails rather than replace a file that appeared in the meantime.
pub fn ensure(path: &Path) -> io::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    let staging = path.with_extension("staging");
    match fs::remove_file(&staging) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = create_private(&staging)?;
    file.write_all(hex::encode(bytes).as_bytes())?;
    file.sync_all()?;
    drop(file);
    let linked = fs::hard_link(&staging, path);
    fs::remove_file(&staging)?;
    match linked {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Drops the inherited ACL of `var/` (which lets every local user read) and
/// grants only the file's owner, SYSTEM, and Administrators, by SID so that
/// a localized Windows reads it the same. The file is still empty then.
#[cfg(windows)]
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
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
                "icacls could not make {} private: {failed:?}",
                path.display()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_private_token_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-token");
        assert!(ensure(&path).unwrap());
        let token = fs::read_to_string(&path).unwrap();
        assert_eq!(token.len(), 2 * TOKEN_BYTES);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!ensure(&path).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        assert_private(&path);
    }

    #[cfg(unix)]
    fn assert_private(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// The DACL in SDDL, which names trustees by SID or alias whatever the
    /// Windows language: protected (`P`, nothing inherited), with SYSTEM
    /// (`SY`) and no entry for Users (`BU`), Authenticated Users (`AU`), or
    /// Everyone (`WD`).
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
        let trustees: Vec<&str> = aces
            .split('(')
            .filter_map(|ace| ace.split(')').next()?.rsplit(';').next())
            .collect();
        assert!(trustees.contains(&"SY"), "{sddl}");
        for public in ["BU", "AU", "WD"] {
            assert!(!trustees.contains(&public), "{sddl}");
        }
    }
}
