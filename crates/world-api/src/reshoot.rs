//! Reshoot requests. A field GCS (G6-20) or Studio (S2-31) writes one and only G4-34 turns it into
//! a mission. A request is always a proposal: it carries no field that says it may fly.

use std::collections::HashSet;
use std::fmt;
use std::ops::RangeInclusive;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use simi_geo::{LonLat, PolygonError, ValidPolygon, to_utmk};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::capture::CaptureTargets;
use crate::manifest::WorldRef;

/// The largest request body [`parse`] reads.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;
/// Targets in one request. A mission flies at most about 150 views (750 items), so 100 targets is
/// already more than one approval can take.
pub const MAX_TARGETS: usize = 100;
pub const MAX_VIEWS: usize = 16;
pub const MAX_STRIPS: usize = 8;
pub const REGION_VERTICES: RangeInclusive<usize> = 3..=64;
pub const MAX_STRIP_M: f64 = 300.0;
pub const STRIP_SPACING_M: RangeInclusive<f64> = 0.5..=100.0;
/// The plan check's gimbal range.
pub const GIMBAL_PITCH_DEG: RangeInclusive<f64> = -90.0..=45.0;
pub const H_ELLIPSOID_M: RangeInclusive<f64> = -1_000.0..=20_000.0;
/// The lowest flight height a request may ask: 5 m is the closest a capture flies over the
/// terrain, and the takeoff climbs to it, which the plan check allows up to 500 m.
pub const ALT_LOW_M: RangeInclusive<f64> = 5.0..=500.0;
pub const ALT_HIGH_MAX_M: f64 = 20_000.0;
/// Length of an id, a label or a name, in characters.
pub const MAX_ID_CHARS: usize = 64;
const MAX_LABEL_CHARS: usize = 100;
const MAX_SORTIES: usize = 1_000;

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
#[schema(as = ReshootGeoPoint)]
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

impl ParseError {
    fn new(field: impl Into<String>, reason: &str) -> ParseError {
        ParseError {
            field: field.into(),
            reason: reason.to_owned(),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

impl std::error::Error for ParseError {}

/// Reads a request body: at most [`MAX_REQUEST_BYTES`], no unknown field, and every value
/// [`check`] accepts.
pub fn parse(bytes: &[u8]) -> Result<ReshootRequest, ParseError> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(ParseError::new("body", "too_large"));
    }
    let request: ReshootRequest = serde_json::from_slice(bytes).map_err(|error| {
        let text = error.to_string();
        match text
            .strip_prefix("unknown field `")
            .and_then(|rest| rest.split_once('`'))
        {
            Some((field, _)) => ParseError::new(field, "unknown_field"),
            None if error.is_data() => ParseError::new("body", "invalid_value"),
            None => ParseError::new("body", "not_json"),
        }
    })?;
    check(&request)?;
    Ok(request)
}

/// The value checks [`parse`] runs, for a request that arrives already typed.
pub fn check(request: &ReshootRequest) -> Result<(), ParseError> {
    id("capture", request.capture.as_str())?;
    if let Some(world) = &request.world {
        label("world.world_id", &world.world_id, MAX_ID_CHARS)?;
    }
    if request.created_at < 0 {
        return Err(ParseError::new("created_at", "out_of_range"));
    }
    source(&request.source)?;
    budget(&request.budget)?;
    basis(&request.basis)?;
    if !(1..=MAX_TARGETS).contains(&request.targets.len()) {
        return Err(ParseError::new("targets", "count"));
    }
    let mut ids = HashSet::new();
    for (n, target) in request.targets.iter().enumerate() {
        let path = format!("targets[{n}]");
        reshoot_target(&path, target)?;
        if !ids.insert(target.id.as_str()) {
            return Err(ParseError::new(format!("{path}.id"), "duplicate"));
        }
    }
    Ok(())
}

fn id(field: &str, text: &str) -> Result<(), ParseError> {
    let ok = (1..=MAX_ID_CHARS).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    ok.then_some(())
        .ok_or_else(|| ParseError::new(field, "invalid_id"))
}

fn label(field: &str, text: &str, max_chars: usize) -> Result<(), ParseError> {
    if text.trim().is_empty() {
        return Err(ParseError::new(field, "empty"));
    }
    if text.chars().count() > max_chars {
        return Err(ParseError::new(field, "too_long"));
    }
    if text.chars().any(char::is_control) {
        return Err(ParseError::new(field, "control_characters"));
    }
    Ok(())
}

fn within(field: &str, value: f64, range: &RangeInclusive<f64>) -> Result<(), ParseError> {
    range
        .contains(&value)
        .then_some(())
        .ok_or_else(|| ParseError::new(field, "out_of_range"))
}

fn positive(field: &str, value: f64) -> Result<(), ParseError> {
    (value.is_finite() && value > 0.0)
        .then_some(())
        .ok_or_else(|| ParseError::new(field, "out_of_range"))
}

fn source(source: &RequestSource) -> Result<(), ParseError> {
    match source {
        RequestSource::GcsField { gcs, sorties } => {
            label("source.gcs", gcs, MAX_ID_CHARS)?;
            if sorties.len() > MAX_SORTIES {
                return Err(ParseError::new("source.sorties", "count"));
            }
            for (n, sortie) in sorties.iter().enumerate() {
                label(&format!("source.sorties[{n}]"), sortie, MAX_ID_CHARS)?;
            }
            Ok(())
        }
        RequestSource::Studio { studio } => label("source.studio", studio, MAX_ID_CHARS),
        RequestSource::InFlight { sysid } => (1..=250)
            .contains(sysid)
            .then_some(())
            .ok_or_else(|| ParseError::new("source.sysid", "out_of_range")),
    }
}

fn budget(budget: &ReshootBudget) -> Result<(), ParseError> {
    if budget.max_images == 0 {
        return Err(ParseError::new("budget.max_images", "out_of_range"));
    }
    positive("budget.max_path_m", budget.max_path_m)?;
    positive("budget.max_time_s", budget.max_time_s)?;
    let (low, high) = budget.alt_agl_m;
    within("budget.alt_agl_m", low, &ALT_LOW_M)?;
    within("budget.alt_agl_m", high, &(low..=ALT_HIGH_MAX_M))
}

fn basis(basis: &ReshootBasis) -> Result<(), ParseError> {
    let camera = &basis.camera;
    label("basis.camera.label", &camera.label, MAX_LABEL_CHARS)?;
    positive("basis.camera.sensor_width_mm", camera.sensor_width_mm)?;
    positive("basis.camera.sensor_height_mm", camera.sensor_height_mm)?;
    positive("basis.camera.focal_length_mm", camera.focal_length_mm)?;
    if camera.image_width_px == 0 {
        return Err(ParseError::new(
            "basis.camera.image_width_px",
            "out_of_range",
        ));
    }
    if camera.image_height_px == 0 {
        return Err(ParseError::new(
            "basis.camera.image_height_px",
            "out_of_range",
        ));
    }
    within(
        "basis.exposure.shutter_max_s",
        basis.exposure.shutter_max_s,
        &(1e-6..=1.0),
    )?;
    if basis.exposure.iso_max == 0 {
        return Err(ParseError::new("basis.exposure.iso_max", "out_of_range"));
    }
    let targets = &basis.targets;
    positive("basis.targets.gsd_m_per_px", targets.gsd_m_per_px)?;
    open_fraction("basis.targets.front_overlap", targets.front_overlap)?;
    open_fraction("basis.targets.side_overlap", targets.side_overlap)?;
    if targets.min_views == 0 {
        return Err(ParseError::new("basis.targets.min_views", "out_of_range"));
    }
    stereo("basis.targets.stereo_angle_deg", targets.stereo_angle_deg)
}

fn open_fraction(field: &str, value: f64) -> Result<(), ParseError> {
    (value > 0.0 && value < 1.0)
        .then_some(())
        .ok_or_else(|| ParseError::new(field, "out_of_range"))
}

fn stereo(field: &str, (low, high): (f64, f64)) -> Result<(), ParseError> {
    within(field, low, &(0.0..=180.0))?;
    within(field, high, &(low..=180.0))
}

fn reshoot_target(path: &str, target: &ReshootTarget) -> Result<(), ParseError> {
    id(&format!("{path}.id"), target.id.as_str())?;
    region(&format!("{path}.region"), &target.region)?;
    point3(&format!("{path}.centroid"), &target.centroid)?;
    within(
        &format!("{path}.confidence"),
        target.confidence,
        &(0.0..=1.0),
    )?;
    if target.min_new_views == 0 {
        return Err(ParseError::new(
            format!("{path}.min_new_views"),
            "out_of_range",
        ));
    }
    stereo(&format!("{path}.stereo_angle_deg"), target.stereo_angle_deg)?;
    if target.views.len() > MAX_VIEWS {
        return Err(ParseError::new(format!("{path}.views"), "count"));
    }
    for (n, view) in target.views.iter().enumerate() {
        let path = format!("{path}.views[{n}]");
        point3(&format!("{path}.position"), &view.position)?;
        within(
            &format!("{path}.look.heading_deg"),
            view.look.heading_deg,
            &(0.0..=360.0),
        )?;
        within(
            &format!("{path}.look.pitch_deg"),
            view.look.pitch_deg,
            &GIMBAL_PITCH_DEG,
        )?;
        positive(&format!("{path}.gsd_m_per_px"), view.gsd_m_per_px)?;
    }
    if target.strips.len() > MAX_STRIPS {
        return Err(ParseError::new(format!("{path}.strips"), "count"));
    }
    for (n, strip) in target.strips.iter().enumerate() {
        let path = format!("{path}.strips[{n}]");
        point3(&format!("{path}.start"), &strip.start)?;
        point3(&format!("{path}.end"), &strip.end)?;
        within(
            &format!("{path}.gimbal_pitch_deg"),
            strip.gimbal_pitch_deg,
            &GIMBAL_PITCH_DEG,
        )?;
        within(
            &format!("{path}.spacing_m"),
            strip.spacing_m,
            &STRIP_SPACING_M,
        )?;
        let length = strip_length_m(strip)
            .ok_or_else(|| ParseError::new(format!("{path}.end"), "out_of_area"))?;
        if !(length > 0.0 && length <= MAX_STRIP_M) {
            return Err(ParseError::new(format!("{path}.end"), "length"));
        }
    }
    Ok(())
}

fn point3(field: &str, p: &GeoPoint3) -> Result<(), ParseError> {
    within(&format!("{field}.lat"), p.lat, &(-90.0..=90.0))?;
    within(&format!("{field}.lon"), p.lon, &(-180.0..=180.0))?;
    within(
        &format!("{field}.h_ellipsoid_m"),
        p.h_ellipsoid_m,
        &H_ELLIPSOID_M,
    )
}

/// A simple polygon of 3 to 64 vertices on the plane fences and captures are planned on.
fn region(field: &str, ring: &[GeoPoint]) -> Result<(), ParseError> {
    if !REGION_VERTICES.contains(&ring.len()) {
        return Err(ParseError::new(field, "vertices"));
    }
    let ring = ring
        .iter()
        .map(|p| LonLat {
            lon: p.lon,
            lat: p.lat,
        })
        .collect();
    ValidPolygon::from_ring(ring).map_err(|error| {
        let reason = match error {
            PolygonError::SelfIntersecting => "self_intersecting",
            PolygonError::RepeatedVertex(_) => "repeated_vertex",
            PolygonError::NonFinite | PolygonError::OutOfRange(_) => "out_of_area",
            _ => "not_a_simple_polygon",
        };
        ParseError::new(field, reason)
    })?;
    Ok(())
}

fn strip_length_m(strip: &StripRequest) -> Option<f64> {
    let [a, b] = [strip.start, strip.end].map(|p| LonLat {
        lon: p.lon,
        lat: p.lat,
    });
    if !(simi_geo::in_area(a) && simi_geo::in_area(b)) {
        return None;
    }
    let (a, b) = (to_utmk(a), to_utmk(b));
    Some((b.x - a.x).hypot(b.y - a.y))
}
