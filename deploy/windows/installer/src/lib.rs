//! The Windows release builder (G8-04): stages the install tree from a hash-verified cache,
//! writes `release_manifest.json`, signs our binaries and builds the MSI.

mod msi;
mod payload;
mod pe;
mod stage;

use std::fmt;
use std::path::PathBuf;

pub use msi::build;
pub use stage::{sha256_file, stage};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    Release,
    #[default]
    Ci,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Profile::Release => "release",
            Profile::Ci => "ci",
        }
    }
}

/// The pin texts the server compiles in, and the predictor model table.
#[derive(Debug, Clone, Default)]
pub struct Pins {
    /// `deploy/windows/mediamtx.version`.
    pub mediamtx: String,
    /// `deploy/windows/colmap.version`.
    pub colmap: String,
    /// `deploy/windows/predictor.version`.
    pub predictor: String,
    /// `crates/capture-quality/predictor@1.toml`.
    pub models: String,
}

impl Pins {
    /// The pins of this checkout, as the server compiles them in.
    pub fn shipped() -> Pins {
        Pins {
            mediamtx: include_str!("../../mediamtx.version").to_owned(),
            colmap: include_str!("../../colmap.version").to_owned(),
            predictor: include_str!("../../predictor.version").to_owned(),
            models: include_str!("../../../../crates/capture-quality/predictor@1.toml").to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Mediamtx,
    Colmap,
    Onnxruntime,
    Cuda,
    Cudnn,
}

impl Component {
    fn name(self) -> &'static str {
        match self {
            Component::Mediamtx => "mediamtx",
            Component::Colmap => "colmap",
            Component::Onnxruntime => "onnxruntime",
            Component::Cuda => "cuda",
            Component::Cudnn => "cudnn",
        }
    }
}

/// One copy out of an archive. A `from` ending in `/` copies every file under it to the
/// directory `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extract {
    pub from: String,
    pub to: String,
}

/// Where the sha256 an archive must have comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveHash {
    /// The archive's name on a comment line of its component's pin file.
    PinLine(String),
    /// `sha256` in `payload.toml`, for archives no pin file names (NVIDIA).
    Sha256(String),
}

#[derive(Debug, Clone)]
pub struct Archive {
    pub component: Component,
    /// The file name in the cache.
    pub file: String,
    pub extract: Vec<Extract>,
    /// Archive paths that are never staged.
    pub exclude: Vec<String>,
    /// Patterns of archive paths that are never staged, such as test programs.
    pub skip: Vec<String>,
    pub url: String,
    /// The SPDX id or name of the license the archive ships under.
    pub license: String,
    pub version: Option<String>,
    pub hash: ArchiveHash,
}

/// `payload.toml`.
#[derive(Debug, Clone, Default)]
pub struct Payload {
    pub archives: Vec<Archive>,
}

impl Payload {
    pub fn parse(text: &str) -> Result<Payload, BuildError> {
        payload::parse(text)
    }

    /// The `payload.toml` of this checkout.
    pub fn shipped() -> Result<Payload, BuildError> {
        Payload::parse(include_str!("../payload.toml"))
    }

    /// The sha256 `archive` must have.
    pub fn expected_sha256<'a>(archive: &'a Archive, pins: &'a Pins) -> Option<&'a str> {
        match &archive.hash {
            ArchiveHash::Sha256(sha256) => Some(sha256),
            ArchiveHash::PinLine(name) => {
                let pin = match archive.component {
                    Component::Mediamtx => &pins.mediamtx,
                    Component::Colmap => &pins.colmap,
                    Component::Onnxruntime => &pins.predictor,
                    Component::Cuda | Component::Cudnn => return None,
                };
                payload::archive_pin(pin, name)
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub profile: Profile,
    pub version: String,
    /// `simi-gcs.exe`, `simi-gcs-shell.exe` and `simi-predictor.exe`.
    pub bins: PathBuf,
    /// The built `web/apps/gcs/dist/`.
    pub web: PathBuf,
    pub cache: PathBuf,
    pub vc_redist: PathBuf,
    /// The files the `[models]` table of [`Pins::models`] names, as `<name>.onnx`.
    pub models: Option<PathBuf>,
    pub out: PathBuf,
    pub pins: Pins,
    pub payload: Payload,
    /// The commit the binaries were built from; empty reads as `unknown`.
    pub build_sha: String,
    /// More files for the tree, by staged path, such as license texts no archive carries.
    pub extra: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone)]
pub struct Signing {
    pub thumbprint: String,
    pub timestamp_url: Option<String>,
}

/// The install tree, with `release_manifest.json` at its root.
#[derive(Debug, Clone)]
pub struct Staged {
    pub tree: PathBuf,
}

/// `simi-gcs-<version>-x64/` and the signed tree it was built from.
#[derive(Debug, Clone)]
pub struct Release {
    pub dir: PathBuf,
    pub msi: PathBuf,
    pub cabs: Vec<PathBuf>,
    pub tree: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    ArchiveMissing {
        file: String,
    },
    ArchiveMismatch {
        file: String,
    },
    PinMismatch {
        path: String,
    },
    PythonPayload {
        path: String,
    },
    ModelsMissing,
    ModelMismatch {
        file: String,
    },
    UnsignedRelease,
    UnresolvedImport {
        exe: String,
        dll: String,
    },
    FileTooLarge {
        path: String,
        bytes: u64,
    },
    ReservedPath {
        path: String,
    },
    BadVersion {
        version: String,
    },
    /// Two sources stage the same path.
    DuplicatePath {
        path: String,
    },
    BadPayload {
        detail: String,
    },
    /// `wix`, `signtool` or `curl.exe` could not run or failed.
    ToolFailed {
        tool: String,
        detail: String,
    },
    Io {
        path: String,
        detail: String,
    },
}

impl BuildError {
    /// The code `error: <code> <params>` prints.
    pub fn code(&self) -> &'static str {
        match self {
            BuildError::ArchiveMissing { .. } => "archive_missing",
            BuildError::ArchiveMismatch { .. } => "archive_mismatch",
            BuildError::PinMismatch { .. } => "pin_mismatch",
            BuildError::PythonPayload { .. } => "python_payload",
            BuildError::ModelsMissing => "models_missing",
            BuildError::ModelMismatch { .. } => "model_mismatch",
            BuildError::UnsignedRelease => "unsigned_release",
            BuildError::UnresolvedImport { .. } => "unresolved_import",
            BuildError::FileTooLarge { .. } => "file_too_large",
            BuildError::ReservedPath { .. } => "reserved_path",
            BuildError::BadVersion { .. } => "bad_version",
            BuildError::DuplicatePath { .. } => "duplicate_path",
            BuildError::BadPayload { .. } => "bad_payload",
            BuildError::ToolFailed { .. } => "tool_failed",
            BuildError::Io { .. } => "io",
        }
    }

    fn io(path: &std::path::Path, error: impl fmt::Display) -> BuildError {
        BuildError::Io {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    }
}

/// `<code> <params>`, as `error:` prints it.
impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())?;
        match self {
            BuildError::ArchiveMissing { file }
            | BuildError::ArchiveMismatch { file }
            | BuildError::ModelMismatch { file } => write!(f, " file={file}"),
            BuildError::PinMismatch { path }
            | BuildError::PythonPayload { path }
            | BuildError::ReservedPath { path }
            | BuildError::DuplicatePath { path } => write!(f, " path={path}"),
            BuildError::ModelsMissing | BuildError::UnsignedRelease => Ok(()),
            BuildError::UnresolvedImport { exe, dll } => write!(f, " exe={exe} dll={dll}"),
            BuildError::FileTooLarge { path, bytes } => write!(f, " path={path} bytes={bytes}"),
            BuildError::BadVersion { version } => write!(f, " version={version}"),
            BuildError::BadPayload { detail } => write!(f, " detail={detail}"),
            BuildError::ToolFailed { tool, detail } => write!(f, " tool={tool} detail={detail}"),
            BuildError::Io { path, detail } => write!(f, " path={path} detail={detail}"),
        }
    }
}

impl std::error::Error for BuildError {}

/// `X.Y.Z` with the bounds of an MSI ProductVersion.
fn check_version(version: &str) -> Result<(), BuildError> {
    let parts: Vec<&str> = version.split('.').collect();
    let bounded = |part: &str, max: u32| {
        !part.is_empty()
            && part.len() <= 5
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && part.parse::<u32>().is_ok_and(|value| value <= max)
    };
    match parts.as_slice() {
        [major, minor, build]
            if bounded(major, 255) && bounded(minor, 255) && bounded(build, 65_535) =>
        {
            Ok(())
        }
        _ => Err(BuildError::BadVersion {
            version: version.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_fit_an_msi() {
        for good in ["0.0.0", "1.2.3", "255.255.65535"] {
            assert_eq!(check_version(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "256.0.0",
            "1.256.0",
            "1.0.65536",
            "+1.0.0",
            "a.b.c",
        ] {
            assert!(check_version(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn shipped_payload_parses() {
        let payload = Payload::shipped().expect("payload.toml parses");
        let pins = Pins::shipped();
        for archive in &payload.archives {
            assert!(
                Payload::expected_sha256(archive, &pins).is_some(),
                "{} has a sha256",
                archive.file
            );
        }
    }
}
