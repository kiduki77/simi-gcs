//! The Windows release builder (G8-04): stages the install tree from a hash-verified cache,
//! writes `release_manifest.json`, signs our binaries and builds the MSI.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    Release,
    #[default]
    Ci,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Mediamtx,
    Colmap,
    Onnxruntime,
    Cuda,
    Cudnn,
}

/// One copy out of an archive. A `from` ending in `/` copies every file under it to the
/// directory `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extract {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone)]
pub struct Archive {
    pub component: Component,
    /// The file name in the cache.
    pub file: String,
    pub extract: Vec<Extract>,
    /// Archive paths that are never staged.
    pub exclude: Vec<String>,
}

/// `payload.toml`.
#[derive(Debug, Clone, Default)]
pub struct Payload {
    pub archives: Vec<Archive>,
}

impl Payload {
    pub fn parse(text: &str) -> Result<Payload, BuildError> {
        todo!("G8-04: parse payload.toml ({} bytes)", text.len())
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
    ArchiveMissing { file: String },
    ArchiveMismatch { file: String },
    PinMismatch { path: String },
    PythonPayload { path: String },
    ModelsMissing,
    ModelMismatch { file: String },
    UnsignedRelease,
    UnresolvedImport { exe: String, dll: String },
    FileTooLarge { path: String, bytes: u64 },
    ReservedPath { path: String },
    BadVersion { version: String },
}

impl BuildError {
    /// The code `error: <code> <params>` prints.
    pub fn code(&self) -> &'static str {
        todo!("G8-04: error codes for {self:?}")
    }
}

/// Stages the tree under `inputs.out`, unsigned.
pub fn stage(inputs: &Inputs) -> Result<Staged, BuildError> {
    todo!("G8-04: stage into {}", inputs.out.display())
}

/// Stages, signs our binaries, builds the MSI and its cabs, inscribes the cab signatures and
/// signs the MSI.
pub fn build(inputs: &Inputs, signing: Option<&Signing>) -> Result<Release, BuildError> {
    todo!(
        "G8-04: build into {} (signed: {})",
        inputs.out.display(),
        signing.is_some()
    )
}
