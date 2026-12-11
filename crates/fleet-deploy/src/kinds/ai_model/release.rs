//! The `.dxrelease` bundle and `model.onnx` blob a vehicle downloads,
//! derived once per model from its `.dxmodel` under
//! `<releases>/<model_sha256>/`.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedRelease {
    pub release_digest: String,
    pub release_sha256: String,
    pub release_size: u64,
    /// `<releases>/<model_sha256>/<release_digest>.dxrelease`.
    pub release_path: PathBuf,
    pub blob_sha256: String,
    pub blob_size: u64,
    /// `<releases>/<model_sha256>/model.onnx`.
    pub blob_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeriveError {
    /// The package is not a `.dxmodel` a release can be made from.
    Package {
        problem: String,
    },
    /// A file already at `path` holds other bytes. Nothing was replaced.
    Conflict {
        path: PathBuf,
    },
    Io(String),
}

/// Derives the release of the `.dxmodel` at `package`, or reuses the one
/// already derived. Blocking; reads the whole package.
pub fn derive_release(
    releases: &Path,
    model_sha256: &str,
    package: &Path,
) -> Result<DerivedRelease, DeriveError> {
    let _ = (releases, model_sha256, package);
    todo!("G5-26: derive the release bundle and blob")
}
