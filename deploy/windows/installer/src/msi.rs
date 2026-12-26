//! Signing and the MSI: our PEs, `wix build` with external cabs, the cab signatures inscribed
//! into the MSI, then the MSI itself.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::stage::{self, OURS};
use crate::{BuildError, Inputs, Profile, Release, Signing};

const WXS: &str = include_str!("../simi-gcs.wxs");
const WXL: &str = include_str!("../ko-KR.wxl");
/// `wix msi inscribe` records each cab's certificate; this adds the hash of its signature.
const CAB_HASHES: &str = include_str!("../cab-hashes.ps1");
/// `-ext` for the firewall extension, overridden by `SIMI_WIX_FIREWALL` (a path or `id/version`).
const FIREWALL_EXTENSION: &str = "WixToolset.Firewall.wixext";
/// `-ext` for the util extension (service failure actions), overridden by `SIMI_WIX_UTIL`.
const UTIL_EXTENSION: &str = "WixToolset.Util.wixext";

/// Stages, signs our binaries, builds the MSI and its cabs, inscribes the cab signatures and
/// signs the MSI.
pub fn build(inputs: &Inputs, signing: Option<&Signing>) -> Result<Release, BuildError> {
    if inputs.profile == Profile::Release
        && signing.is_none_or(|signing| signing.timestamp_url.is_none())
    {
        return Err(BuildError::UnsignedRelease);
    }
    let staged = stage::stage(inputs)?;
    let tree = staged.tree;
    if let Some(signing) = signing {
        let ours: Vec<PathBuf> = OURS.iter().map(|(_, path)| tree.join(path)).collect();
        sign(signing, &ours)?;
        stage::write_manifest(inputs, &tree, inputs.profile == Profile::Release, true)?;
    }

    let name = format!("simi-gcs-{}-x64", inputs.version);
    let dir = inputs.out.join(&name);
    let work = inputs.out.join("wix");
    for fresh in [&dir, &work] {
        match fs::remove_dir_all(fresh) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(BuildError::io(fresh, error));
            }
            _ => {}
        }
        fs::create_dir_all(fresh).map_err(|error| BuildError::io(fresh, error))?;
    }
    let wxs = work.join("simi-gcs.wxs");
    let wxl = work.join("ko-KR.wxl");
    fs::write(&wxs, WXS).map_err(|error| BuildError::io(&wxs, error))?;
    fs::write(&wxl, WXL).map_err(|error| BuildError::io(&wxl, error))?;

    let msi = dir.join(format!("{name}.msi"));
    let firewall =
        std::env::var("SIMI_WIX_FIREWALL").unwrap_or_else(|_| FIREWALL_EXTENSION.to_owned());
    let util = std::env::var("SIMI_WIX_UTIL").unwrap_or_else(|_| UTIL_EXTENSION.to_owned());
    let mut wix = Command::new(wix_program());
    wix.arg("build")
        .arg(&wxs)
        .arg("-loc")
        .arg(&wxl)
        // The extensions' own strings exist in en-US only.
        .args(["-culture", "ko-KR", "-culture", "en-US"])
        .args(["-arch", "x64", "-ext", &firewall, "-ext", &util])
        .arg("-d")
        .arg(format!("SimiVersion={}", inputs.version))
        .arg("-bindpath")
        .arg(bind_path("tree", &tree))
        .args(["-pdbtype", "none", "-intermediatefolder"])
        .arg(work.join("obj"))
        .arg("-o")
        .arg(&msi);
    run("wix", &mut wix)?;
    let mut cabs: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|error| BuildError::io(&dir, error))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("cab"))
        })
        .collect();
    cabs.sort();

    if let Some(signing) = signing {
        sign(signing, &cabs)?;
        let mut inscribe = Command::new(wix_program());
        inscribe
            .args(["msi", "inscribe"])
            .arg(&msi)
            .arg("-intermediateFolder")
            .arg(work.join("inscribe"));
        run("wix", &mut inscribe)?;
        let script = work.join("cab-hashes.ps1");
        fs::write(&script, CAB_HASHES).map_err(|error| BuildError::io(&script, error))?;
        let mut hashes = Command::new("powershell");
        hashes
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg(&msi);
        run("powershell", &mut hashes)?;
        sign(signing, std::slice::from_ref(&msi))?;
    }
    let manifest = dir.join(stage::MANIFEST);
    fs::copy(tree.join(stage::MANIFEST), &manifest)
        .map_err(|error| BuildError::io(&manifest, error))?;
    let _ = fs::remove_dir_all(&work);
    Ok(Release {
        dir,
        msi,
        cabs,
        tree,
    })
}

fn wix_program() -> OsString {
    std::env::var_os("SIMI_WIX").unwrap_or_else(|| "wix".into())
}

/// `name=<dir>\`, so `!(bindpath.name)file` names a file in `dir`.
fn bind_path(name: &str, dir: &Path) -> OsString {
    let mut value = OsString::from(format!("{name}="));
    value.push(dir);
    value.push(std::path::MAIN_SEPARATOR_STR);
    value
}

fn sign(signing: &Signing, files: &[PathBuf]) -> Result<(), BuildError> {
    if files.is_empty() {
        return Ok(());
    }
    let mut signtool = Command::new(signtool_program());
    signtool
        .args(["sign", "/sha1", &signing.thumbprint, "/fd", "SHA256"])
        .args(
            signing
                .timestamp_url
                .iter()
                .flat_map(|url| ["/tr", url.as_str(), "/td", "SHA256"]),
        )
        .args(files);
    run("signtool", &mut signtool)
}

/// `SIMI_SIGNTOOL`, else the newest Windows SDK's x64 `signtool.exe`, else `signtool` on PATH.
fn signtool_program() -> PathBuf {
    if let Some(path) = std::env::var_os("SIMI_SIGNTOOL") {
        return path.into();
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = fs::read_dir(kits)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            entry
                .ok()
                .map(|entry| entry.path().join(r"x64\signtool.exe"))
        })
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found.pop().unwrap_or_else(|| PathBuf::from("signtool"))
}

fn run(tool: &str, command: &mut Command) -> Result<(), BuildError> {
    let output = command.output().map_err(|error| BuildError::ToolFailed {
        tool: tool.to_owned(),
        detail: error.to_string(),
    })?;
    if output.status.success() {
        return Ok(());
    }
    let mut detail = String::from_utf8_lossy(&output.stdout).into_owned();
    detail.push_str(&String::from_utf8_lossy(&output.stderr));
    Err(BuildError::ToolFailed {
        tool: tool.to_owned(),
        detail: format!("{}: {}", output.status, detail.trim()),
    })
}
