//! The survey planners (spec MIS-09, MIS-10, MIS-41): back-and-forth lines over a polygon, the
//! photo points along them, the same survey split between vehicles, and passes along a corridor.
//! [`world_capture`] (MIS-34) plans nadir and oblique grids over a site for a simulation world, and
//! [`profiles`] (MIS-47) combines them with building rings in one site plan.
//! Ported from the old GCS (`area_survey_planner.py`, `corridor_survey_planner.py`,
//! `camera_spacing.py`, `survey_profiles.py`, `area_partition.py`, `survey_photo_coverage.py`) and
//! compared with its output (`parity/fixtures/survey/`, `parity/fixtures/corridor/`).
//!
//! Geometry runs on the UTM-K plane of [`simi_geo`]. Altitudes are above home
//! ([`AltitudeFrame::Relative`]), as the old planner made them.

mod area;
pub mod capture_manifest;
pub mod capture_quality;
mod corridor;
pub mod fleet;
pub mod fleet_run;
mod offset;
pub mod profiles;
mod split;
pub mod structure;
pub mod world_capture;

pub use area::{PlannedSurvey, SweepSegment, plan_area, plan_area_survey, plan_survey, sweep};
pub use corridor::{
    CorridorFrame, CorridorSurvey, PlannedCorridor, plan_corridor, plan_corridor_survey,
};
pub use split::{SplitShape, SurveyShare, split_survey};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::{PolygonError, Utmk, ValidPolygon, from_utmk};
use utoipa::ToSchema;

use crate::plan::{
    AltitudeFrame, Georeferencing, PhotoTrigger, PlanAltitude, PlanPoint, SurveyBasis,
    SurveyCamera, SurveyCapture, SurveyGeometry, SurveyIntent, SurveyPath,
};
use crate::validate::{PlanIssue, PlanIssueCode};

/// Photos one survey may take. The response carries every photo point.
pub const MAX_PHOTOS: usize = 50_000;
/// The old planner's nadir gimbal.
const NADIR_PITCH_DEG: f64 = -90.0;

/// Forward and side overlap of neighbouring photos, each in `0..1`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Overlap {
    pub front: f64,
    pub side: f64,
}

/// How high the survey flies: an altitude above home, or the altitude where the camera sees the
/// ground at `m_per_px`, which must fall inside `min_alt_m..=max_alt_m`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SurveyHeight {
    Altitude {
        alt_m: f64,
    },
    Gsd {
        m_per_px: f64,
        min_alt_m: f64,
        max_alt_m: f64,
    },
}

/// What decides the line spacing and the photo distance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SurveyPattern {
    /// Spacing given by hand. No photos when `photo_distance_m` is `null`.
    Spacing {
        alt_m: f64,
        line_spacing_m: f64,
        photo_distance_m: Option<f64>,
    },
    /// Spacing and photo distance from the camera footprint and the overlap, nadir.
    Camera {
        camera: SurveyCamera,
        overlap: Overlap,
        height: SurveyHeight,
    },
}

/// An area survey request: `POST /missions/survey/area`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AreaSurvey {
    /// Names the survey in the plan's basis.
    pub survey_id: String,
    /// The polygon ring as drawn, not closed.
    pub area: Vec<PlanPoint>,
    /// Line heading, degrees clockwise from true north.
    pub angle_deg: f64,
    pub pattern: SurveyPattern,
}

/// What the camera sees from the survey altitude.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Footprint {
    pub gsd_m_per_px: f64,
    pub across_m: f64,
    pub along_m: f64,
}

/// One stretch of a line, flown from its first point to its last: two points of an area sweep,
/// or a corridor pass with a point at each corner.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LineSegment {
    /// The line, from 1. A concave area cuts one sweep line into several segments.
    pub line: u32,
    pub points: Vec<PlanPoint>,
}

/// A planned survey: its segments in flight order and where the photos fall.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SurveyLines {
    pub alt: PlanAltitude,
    pub line_spacing_m: f64,
    /// `null` when the survey takes no photos.
    pub photo_distance_m: Option<f64>,
    /// Sweep lines that cross the area.
    pub line_total: u32,
    pub segments: Vec<LineSegment>,
    /// Where the vehicle triggers, one photo distance apart along the whole path from the first
    /// waypoint, turns included.
    pub photos: Vec<PlanPoint>,
    /// `null` when the spacing was given by hand.
    pub footprint: Option<Footprint>,
}

impl SurveyLines {
    /// The waypoints the vehicle flies: every segment's points.
    pub fn waypoints(&self) -> Vec<PlanPoint> {
        self.segments
            .iter()
            .flat_map(|segment| segment.points.iter().copied())
            .collect()
    }
}

/// The spacing, photo distance and altitude a pattern resolves to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Resolved {
    alt_m: f64,
    line_spacing_m: f64,
    photo_distance_m: Option<f64>,
    footprint: Option<Footprint>,
    /// Set when the survey was planned for a target GSD.
    basis: Option<BasisInput>,
}

#[derive(Debug, Clone, PartialEq)]
struct BasisInput {
    target_gsd_m_per_px: f64,
    overlap: Overlap,
    camera: SurveyCamera,
}

fn issue(code: PlanIssueCode, params: Value) -> PlanIssue {
    PlanIssue::new(code, None, None, params)
}

fn out_of_range(field: &str, value: f64, min: f64, max: f64) -> PlanIssue {
    issue(
        PlanIssueCode::ValueOutOfRange,
        json!({ "field": field, "value": value, "min": min, "max": max }),
    )
}

/// Refuses `value` unless it is above 0.
fn positive(field: &str, value: f64) -> Result<f64, PlanIssue> {
    if value > 0.0 && value.is_finite() {
        Ok(value)
    } else {
        Err(out_of_range(field, value, 0.0, f64::MAX))
    }
}

fn fraction(field: &str, value: f64) -> Result<f64, PlanIssue> {
    if (0.0..1.0).contains(&value) {
        Ok(value)
    } else {
        Err(out_of_range(field, value, 0.0, 1.0))
    }
}

/// The footprint, spacing and photo distance of a nadir camera at `alt_m`, checked in the old
/// `compute_camera_spacing` order.
fn camera_spacing(
    camera: &SurveyCamera,
    overlap: Overlap,
    alt_m: f64,
) -> Result<(Footprint, f64, f64), PlanIssue> {
    let focal = positive("focal_length_mm", camera.focal_length_mm)?;
    let width = positive("sensor_width_mm", camera.sensor_width_mm)?;
    let height = positive("sensor_height_mm", camera.sensor_height_mm)?;
    let px_wide = positive("image_width_px", f64::from(camera.image_width_px))?;
    positive("image_height_px", f64::from(camera.image_height_px))?;
    let front = fraction("front_overlap", overlap.front)?;
    let side = fraction("side_overlap", overlap.side)?;
    let alt_m = positive("alt_m", alt_m)?;
    let across_m = width * alt_m / focal;
    let along_m = height * alt_m / focal;
    let footprint = Footprint {
        gsd_m_per_px: across_m / px_wide,
        across_m,
        along_m,
    };
    Ok((footprint, across_m * (1.0 - side), along_m * (1.0 - front)))
}

pub(crate) fn resolve(pattern: &SurveyPattern) -> Result<Resolved, PlanIssue> {
    match pattern {
        SurveyPattern::Spacing {
            alt_m,
            line_spacing_m,
            photo_distance_m,
        } => {
            let line_spacing_m = positive("line_spacing_m", *line_spacing_m)?;
            let alt_m = positive("alt_m", *alt_m)?;
            let photo_distance_m = photo_distance_m
                .map(|m| positive("photo_distance_m", m))
                .transpose()?;
            Ok(Resolved {
                alt_m,
                line_spacing_m,
                photo_distance_m,
                footprint: None,
                basis: None,
            })
        }
        SurveyPattern::Camera {
            camera,
            overlap,
            height: SurveyHeight::Altitude { alt_m },
        } => {
            let (footprint, line_spacing_m, photo_m) = camera_spacing(camera, *overlap, *alt_m)?;
            Ok(Resolved {
                alt_m: *alt_m,
                line_spacing_m,
                photo_distance_m: Some(photo_m),
                footprint: Some(footprint),
                basis: None,
            })
        }
        SurveyPattern::Camera {
            camera,
            overlap,
            height:
                SurveyHeight::Gsd {
                    m_per_px,
                    min_alt_m,
                    max_alt_m,
                },
        } => {
            let min_alt_m = positive("min_alt_m", *min_alt_m)?;
            if max_alt_m.is_nan() || *max_alt_m < min_alt_m {
                return Err(out_of_range("max_alt_m", *max_alt_m, min_alt_m, f64::MAX));
            }
            let gsd = positive("m_per_px", *m_per_px)?;
            let focal = positive("focal_length_mm", camera.focal_length_mm)?;
            let width = positive("sensor_width_mm", camera.sensor_width_mm)?;
            let px_wide = positive("image_width_px", f64::from(camera.image_width_px))?;
            // The GSD formula solved for altitude, in the old order of operations.
            let alt_m = gsd * focal * px_wide / width;
            if !(min_alt_m..=*max_alt_m).contains(&alt_m) {
                return Err(issue(
                    PlanIssueCode::SurveyAltitudeOutOfRange,
                    json!({ "alt_m": alt_m, "min": min_alt_m, "max": max_alt_m }),
                ));
            }
            let (footprint, line_spacing_m, photo_m) = camera_spacing(camera, *overlap, alt_m)?;
            // The basis records overlaps above 0 only (old `SurveyIntent`).
            for (field, value) in [
                ("front_overlap", overlap.front),
                ("side_overlap", overlap.side),
            ] {
                if value <= 0.0 {
                    return Err(out_of_range(field, value, 0.0, 1.0));
                }
            }
            Ok(Resolved {
                alt_m,
                line_spacing_m,
                photo_distance_m: Some(photo_m),
                footprint: Some(footprint),
                basis: Some(BasisInput {
                    target_gsd_m_per_px: gsd,
                    overlap: *overlap,
                    camera: camera.clone(),
                }),
            })
        }
    }
}

/// The area as a polygon on UTM-K. `share` names the split piece the ring came from.
pub(crate) fn area_polygon(
    area: &[PlanPoint],
    share: Option<usize>,
) -> Result<ValidPolygon, PlanIssue> {
    let ring = area
        .iter()
        .map(|p| simi_geo::LonLat {
            lon: p.lon_deg,
            lat: p.lat_deg,
        })
        .collect();
    ValidPolygon::from_ring(ring).map_err(|error| {
        let mut params = json!({ "reason": polygon_reason(&error) });
        if let Some(share) = share {
            params["share"] = json!(share);
        }
        issue(PlanIssueCode::SurveyAreaInvalid, params)
    })
}

fn polygon_reason(error: &PolygonError) -> &'static str {
    match error {
        PolygonError::NotAPolygon => "not_a_polygon",
        PolygonError::HasHoles => "has_holes",
        PolygonError::NotClosed => "not_closed",
        PolygonError::TooFewVertices(_) => "too_few_vertices",
        PolygonError::TooManyVertices(_) => "too_many_vertices",
        PolygonError::NonFinite => "non_finite",
        PolygonError::OutOfRange(_) => "out_of_range",
        PolygonError::RepeatedVertex(_) => "repeated_vertex",
        PolygonError::SelfIntersecting => "self_intersecting",
        PolygonError::AreaTooSmall(_) => "area_too_small",
        PolygonError::ClearanceTooSmall(_) => "clearance_too_small",
        PolygonError::TooLarge(_) => "too_large",
        PolygonError::TooThin(_) => "too_thin",
        PolygonError::LineAsDrawn => "line_as_drawn",
    }
}

pub(crate) fn plan_point(p: Utmk) -> PlanPoint {
    let ll = from_utmk(p);
    PlanPoint {
        lat_deg: ll.lat,
        lon_deg: ll.lon,
    }
}

/// Photo positions along `route`, as the old `photo_coverage` places them: the first one photo
/// distance after the start, then every photo distance along the path, turns included.
fn photo_points(route: &[Utmk], distance_m: f64) -> Vec<Utmk> {
    let mut photos = Vec::new();
    let mut walked = 0.0;
    let mut next_at = distance_m;
    for pair in route.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let length = (b.x - a.x).hypot(b.y - a.y);
        if length == 0.0 {
            continue;
        }
        while next_at <= walked + length + 1e-9 {
            let t = (next_at - walked) / length;
            photos.push(Utmk {
                x: a.x + t * (b.x - a.x),
                y: a.y + t * (b.y - a.y),
            });
            next_at += distance_m;
        }
        walked += length;
    }
    photos
}

fn route_length(route: &[Utmk]) -> f64 {
    route
        .windows(2)
        .map(|pair| (pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y))
        .sum()
}

/// The survey step a plan stores for these lines: geometry, capture, the planned path, and the
/// basis when the survey was planned for a target GSD.
pub(crate) fn intent_of(
    area: &[PlanPoint],
    angle_deg: f64,
    lines: &SurveyLines,
    basis: Option<SurveyBasis>,
) -> SurveyIntent {
    let geometry = SurveyGeometry {
        area: area.to_vec(),
        alt: lines.alt,
        line_spacing_m: lines.line_spacing_m,
        angle_deg,
    };
    SurveyIntent {
        path: Some(SurveyPath {
            planned_for: geometry.clone(),
            waypoints: lines.waypoints(),
        }),
        geometry,
        capture: SurveyCapture {
            photo: match lines.photo_distance_m {
                Some(m) => PhotoTrigger::Distance { m },
                None => PhotoTrigger::Off,
            },
            video: false,
        },
        basis,
    }
}

fn basis_of(survey_id: &str, resolved: &Resolved, lines: &SurveyLines) -> Option<SurveyBasis> {
    let input = resolved.basis.as_ref()?;
    Some(SurveyBasis {
        survey_id: survey_id.to_owned(),
        target_gsd_m_per_px: input.target_gsd_m_per_px,
        front_overlap: input.overlap.front,
        side_overlap: input.overlap.side,
        gimbal_pitch_deg: NADIR_PITCH_DEG,
        trigger_distance_m: resolved.photo_distance_m?,
        line_first: 1,
        line_last: lines.line_total,
        line_total: lines.line_total,
        georeferencing: Georeferencing::Gcp,
        camera: Some(input.camera.clone()),
    })
}

fn relative(alt_m: f64) -> PlanAltitude {
    PlanAltitude {
        m: alt_m,
        frame: AltitudeFrame::Relative,
    }
}
