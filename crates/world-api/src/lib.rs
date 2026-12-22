//! The Universal World Package (UWP), version 1: the one format a reconstructed world leaves the
//! world engine in. Every simulator exporter and the field GCS read it and nothing else. This crate
//! owns the format; Studio uses it by tag. `FORMAT.md` describes the file.
//!
//! - [`manifest`]: `manifest.json` and its checks.
//! - [`package`]: the `.simiworld` archive, read with [`verify`] and written with [`write`].
//! - [`capture`]: the capture targets planning and analysis share.
//! - [`reshoot`]: reshoot requests, the proposals G4-34 turns into missions.

pub mod capture;
pub mod manifest;
pub mod package;
pub mod reshoot;

pub use capture::CaptureTargets;
pub use manifest::{
    Artifact, ArtifactKind, Crs, LayerCrs, LicenseInfo, ManifestError, PackageProfile, Sha256,
    Storage, VerticalDatum, WorldPackageId, WorldPackageManifest, WorldRef, read_manifest,
};
pub use package::{BlobSink, Discard, PackageError, VerifiedPackage, verify, write};
pub use reshoot::ReshootRequestId;
