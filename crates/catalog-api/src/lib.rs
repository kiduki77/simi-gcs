//! What other contexts may know about the parts catalog: how a part is
//! named ([`PartRef`]), what kind it is, the camera and gimbal specs that
//! survey planning, payload mounting, and the drone's `payload.camera`
//! setting read, and the [`CatalogRead`] port the `catalog` crate serves.
//!
//! A part's id never changes. Each change to its values or photo is a new
//! revision, and old revisions stay readable, so a [`PartRef`] kept in a
//! mount record or a plan always resolves to the values it was made with.
//!
//! [`PartEntry`] is a revision's content and [`CatalogSnapshot`] the
//! `.simicatalog` file Studio writes and the GCS imports.

mod entry;
mod snapshot;

use std::fmt;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

pub use entry::{MAX_NAME_CHARS, MAX_NOTE_CHARS, PartEntry, PartPhoto, PartProblem, PhotoSha256};
pub use simi_wire::ContentHash;
pub use snapshot::{
    CatalogSnapshot, MAX_PARTS, MAX_PHOTO_BYTES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_VALUES,
    PhotoProblem, SNAPSHOT_FORMAT, SNAPSHOT_VERSION, SnapshotError, SnapshotPartProblem,
};

pub type CatalogFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Reading the catalog. The `catalog` crate implements it over its tables;
/// other contexts get it from the assembly as `Arc<dyn CatalogRead>`.
pub trait CatalogRead: Send + Sync + 'static {
    /// The latest revision of every part, or of every part of `kind`,
    /// ordered by vendor and model name.
    fn parts(
        &self,
        kind: Option<PartKind>,
    ) -> CatalogFuture<'_, Result<Vec<PartSummary>, CatalogUnavailable>>;

    /// The part as it was at `part.revision`, or `None` when the catalog
    /// has no such part or revision.
    fn resolve(
        &self,
        part: PartRef,
    ) -> CatalogFuture<'_, Result<Option<PartDetail>, CatalogUnavailable>>;
}

/// The catalog tables could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("catalog storage is unavailable")]
pub struct CatalogUnavailable;

/// 1 to 100 characters of `a-z`, `0-9`, `-`, and `_`, starting with a
/// letter or digit. A part shipped in the binary has its catalog key with
/// `/` written as `__` (`sony/ilx-lr1` is `sony__ilx-lr1`), the same name
/// its photo file has, so the id fits in one URL path segment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "String", into = "String")]
#[schema(value_type = String, pattern = "^[a-z0-9][a-z0-9_-]{0,99}$", example = "sony__ilx-lr1-sel35f28z")]
pub struct PartId(String);

impl PartId {
    pub const MAX_CHARS: usize = 100;

    pub fn parse(text: &str) -> Result<PartId, InvalidPartId> {
        let mut chars = text.chars();
        let valid = text.len() <= Self::MAX_CHARS
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if valid {
            Ok(PartId(text.to_owned()))
        } else {
            Err(InvalidPartId)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PartId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for PartId {
    type Error = InvalidPartId;

    fn try_from(text: String) -> Result<PartId, InvalidPartId> {
        PartId::parse(&text)
    }
}

impl From<PartId> for String {
    fn from(id: PartId) -> String {
        id.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "a part id is 1 to 100 characters of a-z, 0-9, '-' and '_', starting with a letter or digit"
)]
pub struct InvalidPartId;

/// One revision of one part. Revisions count from 1.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub struct PartRef {
    pub id: PartId,
    pub revision: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartKind {
    Motor,
    Propeller,
    Frame,
    Battery,
    Esc,
    MiscPayload,
    Camera,
    Gimbal,
    /// A gimbal and camera sold as one unit, such as the SIYI A8 mini.
    GimbalCamera,
}

impl PartKind {
    pub const ALL: [PartKind; 9] = [
        PartKind::Motor,
        PartKind::Propeller,
        PartKind::Frame,
        PartKind::Battery,
        PartKind::Esc,
        PartKind::MiscPayload,
        PartKind::Camera,
        PartKind::Gimbal,
        PartKind::GimbalCamera,
    ];

    /// The snake case name the API and the catalog files use.
    pub fn as_str(self) -> &'static str {
        match self {
            PartKind::Motor => "motor",
            PartKind::Propeller => "propeller",
            PartKind::Frame => "frame",
            PartKind::Battery => "battery",
            PartKind::Esc => "esc",
            PartKind::MiscPayload => "misc_payload",
            PartKind::Camera => "camera",
            PartKind::Gimbal => "gimbal",
            PartKind::GimbalCamera => "gimbal_camera",
        }
    }
}

/// The kind of a part, with the specs only that kind has. A camera always
/// has a [`CameraSpec`] and a motor never does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PartSpec {
    Motor,
    Propeller,
    Frame,
    Battery,
    Esc,
    MiscPayload,
    Camera {
        camera: CameraSpec,
    },
    Gimbal {
        gimbal: GimbalSpec,
    },
    GimbalCamera {
        camera: CameraSpec,
        gimbal: GimbalSpec,
    },
}

impl PartSpec {
    pub fn kind(&self) -> PartKind {
        match self {
            PartSpec::Motor => PartKind::Motor,
            PartSpec::Propeller => PartKind::Propeller,
            PartSpec::Frame => PartKind::Frame,
            PartSpec::Battery => PartKind::Battery,
            PartSpec::Esc => PartKind::Esc,
            PartSpec::MiscPayload => PartKind::MiscPayload,
            PartSpec::Camera { .. } => PartKind::Camera,
            PartSpec::Gimbal { .. } => PartKind::Gimbal,
            PartSpec::GimbalCamera { .. } => PartKind::GimbalCamera,
        }
    }

    pub fn camera(&self) -> Option<&CameraSpec> {
        match self {
            PartSpec::Camera { camera } | PartSpec::GimbalCamera { camera, .. } => Some(camera),
            _ => None,
        }
    }

    pub fn gimbal(&self) -> Option<&GimbalSpec> {
        match self {
            PartSpec::Gimbal { gimbal } | PartSpec::GimbalCamera { gimbal, .. } => Some(gimbal),
            _ => None,
        }
    }
}

/// A camera body with its lens fixed, at 1x optical zoom. SI units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CameraSpec {
    pub sensor_width_m: f64,
    pub sensor_height_m: f64,
    pub focal_length_m: f64,
    /// The datasheet's horizontal field of view. Absent when the source
    /// gives none or the lens is a fisheye.
    pub hfov_rad: Option<f64>,
    /// Still photo size.
    pub image_width_px: u32,
    pub image_height_px: u32,
    pub shutter: Shutter,
    pub min_capture_interval_s: f64,
    pub optical_zoom_max_ratio: f64,
    /// Optical and digital zoom together.
    pub digital_zoom_max_ratio: f64,
    pub video_width_px: u32,
    pub video_height_px: u32,
    pub video_frame_rate_hz: f64,
    pub f_number: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Shutter {
    Global,
    Mechanical,
    Rolling,
}

/// A gimbal's axes and control. An axis the gimbal does not have, such as
/// roll on a two-axis gimbal, is absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GimbalSpec {
    pub roll: Option<GimbalAxis>,
    pub pitch: Option<GimbalAxis>,
    pub yaw: Option<GimbalAxis>,
    pub control_protocol: GimbalProtocol,
    pub stabilization_accuracy_rad: f64,
    pub max_payload_mass_kg: f64,
    pub power_idle_w: f64,
}

/// An axis that turns without limit is written as -pi to pi.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GimbalAxis {
    pub min_rad: f64,
    pub max_rad: f64,
    pub max_rate_rad_s: f64,
}

/// The protocol family, not the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GimbalProtocol {
    MavlinkGimbalV2,
    SiyiSdk,
    ViewproSdk,
}

/// What a part list shows: the latest revision's name and specs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PartSummary {
    pub part: PartRef,
    pub vendor: String,
    pub model_name: String,
    pub spec: PartSpec,
    /// Whether `GET /parts/{id}/photo?revision=` has a photo for this
    /// revision.
    pub has_photo: bool,
    /// The binary ships content for this part that no revision has, held
    /// back because the latest revision was imported. An admin import wins
    /// over shipped data, so seeding never writes over it.
    pub shipped_update_available: bool,
}

/// One revision in full.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PartDetail {
    #[serde(flatten)]
    pub summary: PartSummary,
    /// Where the values can be checked, the maker's page first.
    pub source_urls: Vec<String>,
    pub note: Option<String>,
    /// Every value by name, each `{ value, basis, evidence? }` as the
    /// catalog file has it, including those `spec` carries.
    #[schema(value_type = Object)]
    pub items: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_id_takes_one_path_segment_of_lowercase_ascii() {
        for valid in ["sony__ilx-lr1-sel35f28z", "a", "0-x", &"a".repeat(100)] {
            assert!(PartId::parse(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "Sony",
            "sony/ilx",
            "-sony",
            "_sony",
            "..",
            "a b",
            "카메라",
            &"a".repeat(101),
        ] {
            assert_eq!(PartId::parse(invalid), Err(InvalidPartId), "{invalid}");
        }
    }

    #[test]
    fn part_spec_is_tagged_by_kind() {
        let json = serde_json::to_value(PartSpec::Motor).unwrap();
        assert_eq!(json, serde_json::json!({ "kind": "motor" }));
        for kind in PartKind::ALL {
            let text = serde_json::to_value(kind).unwrap();
            assert_eq!(text, kind.as_str());
        }
    }
}
