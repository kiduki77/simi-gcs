//! Per-photo capture records (REC-28): `captures.jsonl` and `calibration/<name>.json` of a sortie
//! in a `simi-sortie-archive` v2.

use serde::{Deserialize, Serialize};

use crate::archive::ManifestSortie;

/// What a join of one sortie produces: one record per photo, in `seq` order, and the calibration
/// file of each camera a record names, in name order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSet {
    pub records: Vec<CaptureRecord>,
    pub calibrations: Vec<CalibrationFile>,
}

/// One line of `captures.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureRecord {
    pub image: ImageRef,
    pub sortie: ManifestSortie,
    pub seq: u32,
    pub trigger: TriggerSource,
    pub time: Option<CaptureTime>,
    pub position: Option<MeasuredPosition>,
    pub attitude: Option<MeasuredAttitude>,
    pub camera: Option<CameraRef>,
    pub exposure: Exposure,
    pub motion: Motion,
    pub profile: Option<CaptureProfileTag>,
    pub plan_point: Option<PlanPointRef>,
    pub confidence: CaptureConfidence,
}

/// The photo: its sortie file path and that file's sha256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRef {
    pub name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriggerSource {
    CameraFeedback { fc_seq: u32 },
    CompanionLog { fc_seq: Option<u32> },
    ExifOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureTime {
    pub utc_ns: i64,
    pub source: TimeSource,
    pub sigma_ms: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeSource {
    GnssPps,
    CompanionNtp,
    SystemTimeAnchor,
    ExifClock,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredPosition {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub h_ellipsoid_m: f64,
    pub alt_amsl_m: f64,
    pub sigma_h_m: f32,
    pub sigma_v_m: f32,
    pub fix: PositionFix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionFix {
    RtkFixed,
    RtkFloat,
    Dgps,
    Gnss3d,
    Degraded,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredAttitude {
    /// body to NED, `[w, x, y, z]`.
    pub vehicle_q: [f64; 4],
    pub gimbal: Option<GimbalQ>,
    pub sigma_deg: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GimbalQ {
    /// gimbal to `frame`, `[w, x, y, z]`.
    pub q: [f64; 4],
    pub frame: GimbalFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GimbalFrame {
    Body,
    Earth,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraRef {
    pub part_id: String,
    pub revision: u32,
    pub serial: Option<String>,
    /// `<part_id>@<revision>`, the name of its `calibration/<name>.json`.
    pub calibration: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exposure {
    pub shutter_s: Option<f64>,
    pub iso: Option<u32>,
    pub aperture: Option<f64>,
    pub focus_m: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Motion {
    pub speed_mps: Option<f64>,
    pub est_blur_px: Option<f64>,
    pub distance_m: Option<f64>,
    pub distance_basis: Option<DistanceBasis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceBasis {
    Focus,
    AboveHome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureProfileTag {
    Nadir,
    Oblique,
    Orbit,
    Facade,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanPointRef {
    pub upload_id: Option<i64>,
    pub mission_seq: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfidence {
    /// The version of the confidence table the scores come from.
    pub table: u32,
    pub pose: f32,
    pub time: f32,
    pub image: f32,
    pub overall: f32,
    pub reasons: Vec<ConfidenceReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceReason {
    RtkFloat,
    NoRtk,
    PositionMissing,
    SigmaFromTable,
    PoseGap,
    AttitudeMissing,
    GimbalMissing,
    GeoidOutOfCoverage,
    TimeFromAnchor,
    TimeFromExif,
    TimeUnknown,
    SpeedUnknown,
    BlurHigh,
    BlurUnknown,
    HighIso,
    ExifUnreadable,
    CameraUnknown,
    CameraAmbiguous,
}

/// `calibration/<name>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationFile {
    pub name: String,
    pub part_id: String,
    pub revision: u32,
    pub basis: CalibrationBasis,
    pub model: CameraModel,
    pub image_width_px: u32,
    pub image_height_px: u32,
    pub fx_px: f64,
    pub fy_px: f64,
    pub cx_px: f64,
    pub cy_px: f64,
    pub k: [f64; 3],
    pub p: [f64; 2],
    pub shutter: ShutterKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationBasis {
    CatalogNominal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraModel {
    Pinhole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutterKind {
    Global,
    Mechanical,
    Rolling,
}
