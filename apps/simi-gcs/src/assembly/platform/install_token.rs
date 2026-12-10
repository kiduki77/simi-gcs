//! Where the install token is and whether only this account can read it. The value is never
//! read here and never sent.

use std::io;
use std::path::Path;

use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InstallTokenState {
    /// No file. The server writes one at start while no admin exists.
    Absent,
    /// Only this account, SYSTEM, and Administrators can read it.
    Private,
    /// Others can read it; `exposed_to` says who.
    Exposed,
    /// Its permissions could not be read.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct InstallTokenReport {
    /// Relative to the GCS root, `var/install-token`, so it does not carry the Windows account
    /// name to a screen or to the assistant's provider.
    pub path: String,
    pub state: InstallTokenState,
    /// Who else can read it: SDDL trustees on Windows (`BU`, `AU`, `WD`, ...), `group` and
    /// `others` on Linux. Empty unless `state` is `exposed`.
    pub exposed_to: Vec<String>,
}

/// `path` is the token's place, `var/install-token` under the GCS root.
pub fn inspect(path: &Path) -> InstallTokenReport {
    let shown = format!(
        "var/{}",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let (state, exposed_to) = match path.try_exists() {
        Ok(false) => (InstallTokenState::Absent, Vec::new()),
        Ok(true) => match readers_besides_owner(path) {
            Ok(others) if others.is_empty() => (InstallTokenState::Private, others),
            Ok(others) => (InstallTokenState::Exposed, others),
            Err(error) => {
                tracing::warn!(%error, "the install token's permissions could not be read");
                (InstallTokenState::Unreadable, Vec::new())
            }
        },
        Err(error) => {
            tracing::warn!(%error, "the install token could not be looked up");
            (InstallTokenState::Unreadable, Vec::new())
        }
    };
    InstallTokenReport {
        path: shown,
        state,
        exposed_to,
    }
}

#[cfg(unix)]
fn readers_besides_owner(path: &Path) -> io::Result<Vec<String>> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    let mut others = Vec::new();
    if mode & 0o070 != 0 {
        others.push("group".to_owned());
    }
    if mode & 0o007 != 0 {
        others.push("others".to_owned());
    }
    Ok(others)
}

/// `icacls /save` writes the DACL as SDDL, which names trustees the same in every language.
#[cfg(windows)]
fn readers_besides_owner(path: &Path) -> io::Result<Vec<String>> {
    let dir = tempfile::tempdir()?;
    let saved = dir.path().join("acl");
    let output = std::process::Command::new("icacls")
        .arg(path)
        .arg("/save")
        .arg(&saved)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "icacls exited with {}",
            output.status
        )));
    }
    let bytes = std::fs::read(&saved)?;
    let utf16: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(public_readers(&String::from_utf16_lossy(&utf16)))
}

/// Trustees that stand for people other than this account and the machine's admins.
#[cfg_attr(not(windows), allow(dead_code))]
const PUBLIC_TRUSTEES: &[&str] = &[
    "WD",
    "AU",
    "BU",
    "IU",
    "AN",
    "BG",
    "NU",
    "S-1-1-0",
    "S-1-5-11",
    "S-1-5-32-545",
];

/// The allow entries of the DACL whose trustee is public. No DACL lets everyone in.
#[cfg_attr(not(windows), allow(dead_code))]
fn public_readers(sddl: &str) -> Vec<String> {
    let Some(dacl) = sddl.split("D:").nth(1) else {
        return vec!["WD".to_owned()];
    };
    if dacl.starts_with("NO_ACCESS_CONTROL") {
        return vec!["WD".to_owned()];
    }
    let dacl = dacl.split("S:").next().unwrap_or(dacl);
    let mut readers: Vec<String> = dacl
        .split('(')
        .skip(1)
        .filter_map(|ace| {
            let fields: Vec<&str> = ace.split(')').next()?.split(';').collect();
            let (kind, trustee) = (*fields.first()?, *fields.last()?);
            (kind == "A" && PUBLIC_TRUSTEES.contains(&trustee)).then(|| trustee.to_owned())
        })
        .collect();
    readers.sort();
    readers.dedup();
    readers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_public_readers() {
        assert!(public_readers("x\nD:PAI(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)\n").is_empty());
        assert_eq!(
            public_readers("x\nD:AI(A;ID;FA;;;SY)(A;ID;0x1200a9;;;BU)(A;ID;FA;;;AU)(D;;FA;;;WD)"),
            ["AU", "BU"]
        );
        assert_eq!(public_readers("x\nD:NO_ACCESS_CONTROL"), ["WD"]);
    }

    #[test]
    fn a_token_the_server_wrote_is_private_and_a_missing_one_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-token");
        assert_eq!(inspect(&path).state, InstallTokenState::Absent);
        assert!(crate::install_token::ensure(&path).unwrap());
        let report = inspect(&path);
        assert_eq!(report.state, InstallTokenState::Private, "{report:?}");
        assert_eq!(report.path, "var/install-token");
    }

    #[cfg(unix)]
    #[test]
    fn a_world_readable_token_is_exposed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-token");
        std::fs::write(&path, "x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let report = inspect(&path);
        assert_eq!(report.state, InstallTokenState::Exposed);
        assert_eq!(report.exposed_to, ["group", "others"]);
    }

    /// A file made the ordinary way under the temp dir inherits a DACL that lets the user's
    /// own groups in; under `var/` it inherits `BU`. Either way the server's own file is the
    /// private one, so this only checks the report is consistent.
    #[cfg(windows)]
    #[test]
    fn an_ordinary_file_reports_its_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-token");
        std::fs::write(&path, "x").unwrap();
        let report = inspect(&path);
        assert_ne!(report.state, InstallTokenState::Unreadable);
        assert_eq!(
            report.state == InstallTokenState::Exposed,
            !report.exposed_to.is_empty()
        );
    }
}
