//! Reshoot requests. A field GCS (G6-20) or Studio (S2-31) writes one and only G4-34 turns it into
//! a mission. A request is always a proposal: it carries no field that says it may fly.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::capture::CaptureTargets;
use crate::manifest::WorldRef;

/// The largest request body [`parse`] reads.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;

/// Chosen by whoever makes the request. Written as a lowercase hyphenated UUID.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(transparent)]
#[schema(value_type = String, pattern = "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")]
pub struct ReshootRequestId(Uuid);

impl ReshootRequestId {
    pub fn from_uuid(uuid: Uuid) -> ReshootRequestId {
        ReshootRequestId(uuid)
    }

    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl fmt::Display for ReshootRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl FromStr for ReshootRequestId {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<ReshootRequestId, uuid::Error> {
        Uuid::parse_str(text).map(ReshootRequestId)
    }
}

/// One target of a request: 1 to 64 of `[A-Za-z0-9_.-]`, case-sensitive.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(transparent)]
pub struct TargetId(String);

impl TargetId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The photo set a request was made from: 1 to 64 of `[A-Za-z0-9_.-]`, case-sensitive.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(transparent)]
pub struct CaptureSetId(String);

impl CaptureSetId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootRequest {
    pub id: ReshootRequestId,
    pub world: Option<WorldRef>,
    pub capture: CaptureSetId,
    pub round: u16,
    /// Unix milliseconds.
    pub created_at: i64,
    pub source: RequestSource,
    /// The analysis stages that actually ran.
    pub analysis: Vec<AnalysisStage>,
    pub budget: ReshootBudget,
    pub basis: ReshootBasis,
    pub targets: Vec<ReshootTarget>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestSource {
    GcsField { gcs: String, sorties: Vec<String> },
    Studio { studio: String },
    InFlight { sysid: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisStage {
    Geometry,
    PreviewSfm,
    Predictor,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootBudget {
    pub max_images: u32,
    pub max_path_m: f64,
    pub max_time_s: f64,
    /// Lowest and highest flight height above the ground, metres.
    pub alt_agl_m: (f64, f64),
}

/// What every view is planned with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootBasis {
    pub camera: ReshootCamera,
    pub exposure: ReshootExposure,
    pub targets: CaptureTargets,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootCamera {
    pub label: String,
    pub sensor_width_mm: f64,
    pub sensor_height_mm: f64,
    pub focal_length_mm: f64,
    pub image_width_px: u32,
    pub image_height_px: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootExposure {
    pub shutter_max_s: f64,
    pub iso_max: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootTarget {
    pub id: TargetId,
    /// A simple polygon ring, not closed.
    pub region: Vec<GeoPoint>,
    pub centroid: GeoPoint3,
    pub reason: ReshootReason,
    /// 0 to 1.
    pub confidence: f64,
    pub min_new_views: u8,
    pub stereo_angle_deg: (f64, f64),
    pub views: Vec<ViewRequest>,
    pub strips: Vec<StripRequest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReshootReason {
    Gap,
    FewViews { have: u8 },
    NarrowBaseline,
    HighReprojection,
    LowGsd,
    Blur,
    Occlusion,
    Facade,
    ThinStructure,
    PoseUncertain,
    LowTexture,
    PredictedLowQuality,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeoPoint {
    pub lat: f64,
    pub lon: f64,
}

/// A position whose height is above the WGS84 ellipsoid.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeoPoint3 {
    pub lat: f64,
    pub lon: f64,
    pub h_ellipsoid_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewRequest {
    pub position: GeoPoint3,
    pub look: Look,
    pub gsd_m_per_px: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Look {
    /// Degrees clockwise from true north.
    pub heading_deg: f64,
    /// −90 looks down, 0 ahead.
    pub pitch_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StripRequest {
    pub start: GeoPoint3,
    pub end: GeoPoint3,
    pub gimbal_pitch_deg: f64,
    pub spacing_m: f64,
}

/// Why a request was refused: the field, as a path such as `targets[1].id`, and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub field: String,
    pub reason: String,
}

/// Reads a request body: at most [`MAX_REQUEST_BYTES`], no unknown field, and every value
/// [`check`] accepts.
pub fn parse(_bytes: &[u8]) -> Result<ReshootRequest, ParseError> {
    todo!("G4-34: parse a reshoot request")
}

/// The value checks [`parse`] runs, for a request that arrives already typed.
pub fn check(_request: &ReshootRequest) -> Result<(), ParseError> {
    todo!("G4-34: check a reshoot request")
}
