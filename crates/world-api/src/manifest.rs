//! `manifest.json`, the table of contents of a Universal World Package, version 1.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Digest as _;
use simi_wire::ContentHash;
use utoipa::ToSchema;

pub const FORMAT: &str = "simi-world";
pub const VERSION: u32 = 1;
/// Where an embedded artifact's bytes sit in the archive, followed by their sha256 in hex.
pub const BLOB_PREFIX: &str = "blobs/sha256/";

/// sha256 of a manifest's canonical JSON, as [`ContentHash`] computes it over the parsed text.
pub type WorldPackageId = ContentHash;

/// sha256 of a file's bytes, lowercase hex on the wire.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, ToSchema)]
#[schema(value_type = String, pattern = "^[0-9a-f]{64}$")]
pub struct Sha256([u8; 32]);

impl Sha256 {
    pub fn of(bytes: &[u8]) -> Sha256 {
        Sha256(sha2::Sha256::digest(bytes).into())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Sha256 {
        Sha256(bytes)
    }

    /// `blobs/sha256/<hex>`, where an embedded artifact with this hash must be stored.
    pub fn blob_path(&self) -> String {
        format!("{BLOB_PREFIX}{self}")
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({self})")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not 64 lowercase hex digits")]
pub struct BadSha256;

impl FromStr for Sha256 {
    type Err = BadSha256;

    fn from_str(text: &str) -> Result<Sha256, BadSha256> {
        if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(BadSha256);
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| BadSha256)?;
        Ok(Sha256(bytes))
    }
}

impl Serialize for Sha256 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Sha256, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldPackageManifest {
    /// Always [`FORMAT`].
    pub format: String,
    /// Always [`VERSION`].
    pub version: u32,
    pub world: WorldRef,
    pub profile: PackageProfile,
    pub frame: WorldFrame,
    /// The area the world covers, a ring of at least three points.
    pub extent: Vec<GeoPoint>,
    pub artifacts: Vec<Artifact>,
    /// What every engine, weight file and data source in the package is licensed under. For the
    /// review before delivery; nothing is refused for what it says.
    pub licenses: Vec<LicenseInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldRef {
    pub world_id: String,
    pub version: u32,
}

/// Which artifacts the package embeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PackageProfile {
    /// Everything.
    Full,
    /// EGM2008 terrain, obstacles, buildings, roads and ortho imagery for a field GCS. The rest is
    /// listed as external.
    Gcs,
    /// The layers one simulator exporter declares it needs.
    Engine { kind: String },
}

/// One geographic origin and a local east-north-up frame in metres at scale 1. Every layer maps
/// into it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldFrame {
    pub origin: GeoOrigin,
    pub axes: Axes,
    pub unit: Unit,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeoOrigin {
    pub lat: f64,
    pub lon: f64,
    pub h_ellipsoid_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Axes {
    Enu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Metre,
}

/// WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeoPoint {
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// Unique in the package.
    pub id: String,
    pub kind: ArtifactKind,
    /// The version of this kind's payload format.
    pub schema: u32,
    pub sha256: Sha256,
    pub size: u64,
    pub storage: Storage,
    /// `None` for artifacts with no place, such as reports.
    #[serde(default)]
    pub crs: Option<LayerCrs>,
    #[serde(default)]
    pub produced_by: Option<StepRun>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// The `TileIndex` artifact that splits this one into tiles.
    #[serde(default)]
    pub tiles: Option<String>,
}

/// What an artifact is. A reader skips kinds it does not know, which all read as
/// [`ArtifactKind::Unknown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ArtifactKind {
    CaptureSet,
    CaptureRecords,
    CameraCalibration,
    SfmModel,
    Alignment,
    /// Bare-earth terrain.
    Dtm,
    /// Top of trees and buildings.
    Dsm,
    Ortho,
    SensorMesh,
    CollisionMesh,
    Gaussian {
        engine: String,
    },
    SurfaceClass,
    Roughness,
    Semantic,
    Obstacles,
    Edits,
    Buildings,
    Roads,
    TileIndex,
    AccuracyReport,
    FidelityReport,
    BenchmarkReport,
    Scenario,
    Provenance,
    /// A kind this reader does not know. Never written.
    #[serde(other)]
    Unknown,
}

impl ArtifactKind {
    /// The `type` name as written in the manifest.
    pub fn name(&self) -> &'static str {
        match self {
            ArtifactKind::CaptureSet => "capture_set",
            ArtifactKind::CaptureRecords => "capture_records",
            ArtifactKind::CameraCalibration => "camera_calibration",
            ArtifactKind::SfmModel => "sfm_model",
            ArtifactKind::Alignment => "alignment",
            ArtifactKind::Dtm => "dtm",
            ArtifactKind::Dsm => "dsm",
            ArtifactKind::Ortho => "ortho",
            ArtifactKind::SensorMesh => "sensor_mesh",
            ArtifactKind::CollisionMesh => "collision_mesh",
            ArtifactKind::Gaussian { .. } => "gaussian",
            ArtifactKind::SurfaceClass => "surface_class",
            ArtifactKind::Roughness => "roughness",
            ArtifactKind::Semantic => "semantic",
            ArtifactKind::Obstacles => "obstacles",
            ArtifactKind::Edits => "edits",
            ArtifactKind::Buildings => "buildings",
            ArtifactKind::Roads => "roads",
            ArtifactKind::TileIndex => "tile_index",
            ArtifactKind::AccuracyReport => "accuracy_report",
            ArtifactKind::FidelityReport => "fidelity_report",
            ArtifactKind::BenchmarkReport => "benchmark_report",
            ArtifactKind::Scenario => "scenario",
            ArtifactKind::Provenance => "provenance",
            ArtifactKind::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Storage {
    /// In the archive at `path`, which is always `blobs/sha256/<sha256>`.
    Embedded { path: String },
    /// Not in this package. Only its hash and size travel.
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LayerCrs {
    pub horizontal: Crs,
    pub vertical: VerticalDatum,
    /// From the layer's own coordinates into the [`WorldFrame`], when they are not already in it.
    #[serde(default)]
    pub to_frame: Option<Sim3>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Crs {
    pub epsg: u32,
}

impl Crs {
    pub const WGS84: Crs = Crs { epsg: 4326 };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerticalDatum {
    /// Height above the WGS84 ellipsoid.
    Ellipsoid,
    /// Orthometric height over the EGM2008 geoid, which MAVLink calls AMSL.
    Egm2008,
    /// Orthometric height over the Korean geoid KNGeoid18.
    KnGeoid18,
}

/// A similarity transform: scale, then rotation, then translation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Sim3 {
    pub scale: f64,
    /// Unit quaternion `[x, y, z, w]`.
    pub rotation_xyzw: [f64; 4],
    pub translation_m: [f64; 3],
}

/// The pipeline step that made an artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StepRun {
    pub step: String,
    pub engine: EngineRef,
    #[serde(default)]
    pub params_sha256: Option<Sha256>,
    /// The processing mode, such as `standard`.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EngineRef {
    pub id: String,
    pub version: String,
    /// The container image the engine ran in.
    #[serde(default)]
    pub image_digest: Option<String>,
    pub license: LicenseInfo,
}

/// Information only. No reader refuses a package for its licenses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LicenseInfo {
    /// An SPDX identifier where there is one.
    pub code: String,
    /// The license of the model weights, when it differs from the code's.
    #[serde(default)]
    pub weights: Option<String>,
    pub source_url: String,
    /// `YYYY-MM-DD`, when someone last read the license text.
    pub checked_at: String,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("manifest is not strict JSON")]
    NotJson,
    #[error("manifest does not have the version 1 shape: {0}")]
    Shape(String),
    #[error("format is not simi-world")]
    NotWorldPackage,
    #[error("version {0} is not supported")]
    UnsupportedVersion(u64),
    #[error("extent is not a ring of at least three WGS84 points")]
    BadExtent,
    #[error("artifact id {0:?} appears more than once")]
    DuplicateArtifact(String),
    #[error("embedded artifact {0:?} is not stored at blobs/sha256/<its sha256>")]
    BadBlobPath(String),
    #[error("artifacts {0:?} and {1:?} share a sha256 but not a size")]
    SizeConflict(String, String),
    #[error("artifact {artifact:?} refers to {missing:?}, which is not in the package")]
    UnknownReference { artifact: String, missing: String },
    #[error("manifest has no canonical JSON form")]
    NotCanonical,
}

impl ManifestError {
    /// A stable name for an API to report.
    pub fn reason(&self) -> &'static str {
        match self {
            ManifestError::NotJson => "manifest_not_json",
            ManifestError::Shape(_) => "manifest_shape",
            ManifestError::NotWorldPackage => "not_world_package",
            ManifestError::UnsupportedVersion(_) => "version_unsupported",
            ManifestError::BadExtent => "bad_extent",
            ManifestError::DuplicateArtifact(_) => "duplicate_artifact",
            ManifestError::BadBlobPath(_) => "bad_blob_path",
            ManifestError::SizeConflict(..) => "size_conflict",
            ManifestError::UnknownReference { .. } => "unknown_reference",
            ManifestError::NotCanonical => "manifest_not_canonical",
        }
    }
}

/// Parses and checks `manifest.json`, and computes the package id over the text as written, so a
/// kind this reader does not know still counts toward it.
pub fn read_manifest(
    bytes: &[u8],
) -> Result<(WorldPackageId, WorldPackageManifest), ManifestError> {
    let value = simi_wire::strict_text::parse(bytes).map_err(|_| ManifestError::NotJson)?;
    if value.get("format").and_then(|format| format.as_str()) != Some(FORMAT) {
        return Err(ManifestError::NotWorldPackage);
    }
    match value.get("version").and_then(serde_json::Value::as_u64) {
        Some(version) if version == u64::from(VERSION) => {}
        Some(version) => return Err(ManifestError::UnsupportedVersion(version)),
        None => return Err(ManifestError::Shape("version is not a whole number".into())),
    }
    let id = ContentHash::of_value(&value).map_err(|_| ManifestError::NotCanonical)?;
    let manifest: WorldPackageManifest =
        serde_json::from_value(value).map_err(|error| ManifestError::Shape(error.to_string()))?;
    check(&manifest)?;
    Ok((id, manifest))
}

fn check(manifest: &WorldPackageManifest) -> Result<(), ManifestError> {
    let valid_point =
        |p: &GeoPoint| (-90.0..=90.0).contains(&p.lat) && (-180.0..=180.0).contains(&p.lon);
    if manifest.extent.len() < 3 || !manifest.extent.iter().all(valid_point) {
        return Err(ManifestError::BadExtent);
    }
    let mut ids = BTreeSet::new();
    for artifact in &manifest.artifacts {
        if !ids.insert(artifact.id.as_str()) {
            return Err(ManifestError::DuplicateArtifact(artifact.id.clone()));
        }
    }
    let mut sizes: BTreeMap<Sha256, &Artifact> = BTreeMap::new();
    for artifact in &manifest.artifacts {
        if let Storage::Embedded { path } = &artifact.storage {
            if *path != artifact.sha256.blob_path() {
                return Err(ManifestError::BadBlobPath(artifact.id.clone()));
            }
            let first = *sizes.entry(artifact.sha256).or_insert(artifact);
            if first.size != artifact.size {
                return Err(ManifestError::SizeConflict(
                    first.id.clone(),
                    artifact.id.clone(),
                ));
            }
        }
        for reference in artifact.depends_on.iter().chain(&artifact.tiles) {
            if !ids.contains(reference.as_str()) {
                return Err(ManifestError::UnknownReference {
                    artifact: artifact.id.clone(),
                    missing: reference.clone(),
                });
            }
        }
    }
    Ok(())
}
