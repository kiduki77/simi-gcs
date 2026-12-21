//! World capture (spec MIS-34): one site photographed so Studio can rebuild it as a simulation
//! world. A capture profile becomes passes: a nadir grid, and for the five-direction profile four
//! oblique grids, one per camera heading. Each pass is a back-and-forth grid whose altitude keeps
//! the target GSD, whose line spacing keeps the side overlap and whose photo distance keeps the
//! front overlap.
//!
//! **Obliques.** An oblique pass flies its lines along the camera heading. The camera looks that
//! way on every line: the gimbal faces ahead on the lines flown toward the heading and back on the
//! lines flown away from it, while the nose follows the path. Its altitude and ground band are the
//! old GCS's oblique footprint (`oblique_camera_footprint.py`, compared with its output in
//! `parity/fixtures/survey/oblique_footprint.json`): the altitude keeps the slant range of the
//! nadir altitude, and the band is where the photo is no coarser than a nadir photo's edge.
//!
//! **Coverage.** A pass flies every line whose band reaches the site, and each line runs until
//! the band has passed the whole site under it, plus one photo distance, so the site's edges get
//! as many photos as its middle.
//!
//! **Trigger.** The intent's trigger is the camera's: `distance` fires every so many metres, and
//! `m` is the closest two photos may be; `time` fires every `s` seconds, and each pass flies at
//! the speed that spaces its photos as the front overlap needs, at most [`MAX_SPEED_MPS`].
//!
//! **Buildings.** The building ring profile ([`super::structure`]) flies rings and facade passes
//! around buildings instead of grids. One intent flies either one grid profile or building rings
//! for one or more buildings; combining them is G4-33.
//!
//! The plan's quality report ([`super::capture_quality`]) and the capture manifest
//! ([`super::capture_manifest`]) come with the passes.

use std::ops::RangeInclusive;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use ops_api::FixType;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, ValidPolygon, to_utmk};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;
use world_api::CaptureTargets;

use super::capture_manifest::{CaptureManifest, intent_digest};
use super::capture_quality::{self, CaptureQuality, Photo, QualityGrid};
use super::structure::{self, StructureCapture};
use super::{MAX_PHOTOS, area_polygon, issue, out_of_range, plan_point, positive};
use crate::buildings::BuildingData;
use crate::http::blocking;
use crate::plan::{
    AltitudeFrame, MissionIntent, MissionItem, PhotoTrigger, PlanAltitude, PlanPoint, PlanStep,
    StepRef, SurveyCamera,
};
use crate::terrain::{Elevation, Terrain, TerrainRefusal};
use crate::terrain_follow::{DEFAULT_CLEARANCE_RATIO, DEFAULT_MAX_SPACING_M, FollowConfig};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

/// The fastest a time-triggered pass flies. Slower only adds overlap.
pub const MAX_SPEED_MPS: f64 = 15.0;
/// The oblique gimbal pitches this build plans, degrees below the horizon as negative numbers.
pub const OBLIQUE_PITCH_DEG: RangeInclusive<f64> = -80.0..=-20.0;
/// A terrain-following capture may only ask for more clearance than the default, never less.
const CLEARANCE_RATIO: RangeInclusive<f64> = DEFAULT_CLEARANCE_RATIO..=0.9;
const MAX_SPACING_M: RangeInclusive<f64> = 1.0..=DEFAULT_MAX_SPACING_M;
const NADIR_PITCH_DEG: f64 = -90.0;
/// Lines whose offsets differ by projection noise count once.
const LINE_COUNT_EPS: f64 = 1e-9;

/// What the operator asks of one site.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldCaptureIntent {
    /// The site's polygon ring as drawn, not closed.
    pub site: Vec<PlanPoint>,
    /// One grid profile, or one building ring profile per building. Combinations come with G4-33.
    pub profiles: Vec<CaptureProfile>,
    pub altitude: AltitudeMode,
    pub camera: SurveyCamera,
    pub trigger: CaptureTrigger,
    pub exposure: ExposureHint,
    pub targets: CaptureTargets,
    /// Ground check points marked on the site, recorded with the sortie for Studio's accuracy
    /// report.
    pub ground_checks: Vec<PlanPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CaptureProfile {
    /// One nadir grid.
    Nadir(GridSpec),
    /// The nadir grid and four oblique grids, the camera `pitch_deg` below the horizon and facing
    /// each of `headings` (degrees clockwise from true north).
    FiveDirOblique {
        grid: GridSpec,
        pitch_deg: f64,
        headings: [f64; 4],
    },
    /// Rings around one building at several heights, and facade passes on chosen walls (MIS-39).
    BuildingOrbit(StructureCapture),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GridSpec {
    /// Line heading, degrees clockwise from true north.
    pub angle_deg: f64,
}

/// What the altitudes are measured from. Both keep the target GSD over the ground the altitude
/// is measured from: home for `fixed`, the ground under each point for `terrain_follow`, which
/// upload makes relative to home (G4-19).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AltitudeMode {
    Fixed,
    /// `clearance_ratio` at least 0.2 and `max_spacing_m` at most 30: never less clearance than
    /// a survey gets.
    TerrainFollow(FollowConfig),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CaptureTrigger {
    /// The camera fires by distance, never closer than `m` metres.
    Distance { m: f64 },
    /// The camera fires every `s` seconds.
    Time { s: f64 },
}

/// The exposure the camera is told to keep, recorded for Studio.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExposureHint {
    /// The longest shutter, seconds.
    pub shutter_max_s: f64,
    pub iso_max: u32,
}

/// A world capture step of a plan: the intent, and the passes planned for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldCaptureStep {
    pub intent: WorldCaptureIntent,
    /// `null` until planned; passes planned for another intent are stale.
    pub path: Option<CapturePath>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CapturePath {
    /// The intent the planner was given.
    pub planned_for: WorldCaptureIntent,
    /// In flight order.
    pub passes: Vec<CapturePass>,
    pub manifest: CaptureManifest,
}

/// One grid of one camera direction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CapturePass {
    pub view: PassView,
    pub alt: PlanAltitude,
    pub gimbal_pitch_deg: f64,
    pub photo: PhotoTrigger,
    /// Set for a time trigger: the ground speed that spaces the photos.
    pub speed_mps: Option<f64>,
    pub line_spacing_m: f64,
    /// In flight order, back and forth.
    pub lines: Vec<CaptureLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PassView {
    Nadir,
    /// The camera faces `heading_deg`, clockwise from true north.
    Oblique {
        heading_deg: f64,
    },
    /// A wall ring of the `building`th building profile, from the lowest.
    Ring {
        building: u32,
        ring: u32,
    },
    /// The top ring of a building, looking down at its roof edge.
    RoofRing {
        building: u32,
    },
    /// One row of a facade pass, from the lowest.
    Facade {
        building: u32,
        facade: u32,
        row: u32,
    },
    /// No photos: a climb or descent in place above a ring or facade pass's start or end, or the
    /// way between them above the roofs.
    Transit,
}

/// One line, flown from `from` to `to` with the gimbal `gimbal_yaw_deg` from the nose.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureLine {
    pub from: PlanPoint,
    pub to: PlanPoint,
    pub gimbal_yaw_deg: f64,
    /// The heading the nose keeps on the line, degrees clockwise from true north. `null` follows
    /// the path.
    #[serde(default)]
    pub nose_deg: Option<f64>,
}

impl WorldCaptureStep {
    /// The planned passes, if they were planned for the intent as it is now.
    pub fn current_passes(&self) -> Option<&[CapturePass]> {
        self.current_path().map(|path| path.passes.as_slice())
    }

    pub fn current_path(&self) -> Option<&CapturePath> {
        self.path
            .as_ref()
            .filter(|path| path.planned_for == self.intent)
    }
}

impl CapturePass {
    pub fn waypoints(&self) -> impl Iterator<Item = PlanPoint> + '_ {
        self.lines.iter().flat_map(|line| [line.from, line.to])
    }
}

/// `POST /missions/world-capture`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorldCaptureRequest {
    pub intent: WorldCaptureIntent,
    /// Where the vehicle takes off. A `fixed` altitude is above the ground there. Left out, the
    /// first waypoint.
    pub home: Option<PlanPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WorldCaptureResult {
    Planned(Box<PlannedWorldCapture>),
    Rejected { issues: Vec<PlanIssue> },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlannedWorldCapture {
    /// Ready to put in a plan as `MissionIntent::WorldCapture`. Its manifest carries the quality
    /// report.
    pub step: WorldCaptureStep,
    /// Where each photo is taken, every pass in flight order.
    pub photos: Vec<PlanPoint>,
    /// The home a `fixed` altitude is above. `null` when following the terrain, and for
    /// building rings, which fly above sea level.
    pub home: Option<PlanPoint>,
}

/// What world capture plans over: the terrain, and the buildings kept on this PC.
#[derive(Clone)]
pub struct CaptureWorld {
    pub terrain: Terrain,
    pub buildings: Arc<dyn BuildingData>,
}

/// The ground band one photo counts, along the camera's heading from the vehicle: from `near_m`
/// to `far_m` ahead (negative is behind), `across_m` wide at its narrowest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Band {
    pub near_m: f64,
    pub far_m: f64,
    pub across_m: f64,
}

impl Band {
    pub(crate) fn along_m(&self) -> f64 {
        self.far_m - self.near_m
    }
}

/// An oblique photo, as the old `oblique_footprint` gives it: the altitude that keeps the nadir
/// altitude's slant range, and the band counted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObliqueFootprint {
    pub altitude_m: f64,
    pub across_m: f64,
    pub along_m: f64,
    pub ahead_m: f64,
}

/// The altitude at which a nadir photo has `gsd_m_per_px` (old `altitude_for_gsd`).
pub fn altitude_for_gsd(camera: &SurveyCamera, gsd_m_per_px: f64) -> f64 {
    gsd_m_per_px * camera.focal_length_mm * f64::from(camera.image_width_px)
        / camera.sensor_width_mm
}

/// The old `oblique_footprint`, operation for operation.
pub fn oblique_footprint(
    camera: &SurveyCamera,
    nadir_altitude_m: f64,
    gimbal_pitch_deg: f64,
) -> ObliqueFootprint {
    let tilt = (90.0 + gimbal_pitch_deg).to_radians();
    let half_v = (camera.sensor_height_mm / (2.0 * camera.focal_length_mm)).atan();
    let h = nadir_altitude_m * tilt.cos();
    let near = tilt - half_v;
    let far = (tilt.cos() * half_v.cos()).acos();
    let across = h * camera.sensor_width_mm / camera.focal_length_mm
        * (tilt.cos() + tilt.sin() * near.tan());
    ObliqueFootprint {
        altitude_m: h,
        across_m: across,
        along_m: h * (far.tan() - near.tan()),
        ahead_m: h * (far.tan() + near.tan()) / 2.0,
    }
}

/// One pass on UTM-K, before it becomes plan points.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PassPlan {
    pub view: PassView,
    pub alt_m: f64,
    pub pitch_deg: f64,
    pub band: Band,
    pub line_spacing_m: f64,
    pub photo_distance_m: f64,
    pub speed_mps: Option<f64>,
    pub lines: Vec<PassLine>,
    /// Each line's offset across the pass axis, in line order.
    pub offsets: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PassLine {
    pub from: Utmk,
    pub to: Utmk,
    pub gimbal_yaw_deg: f64,
}

/// One photo of a pass, with the camera's heading and which line or turn it is on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PassPhoto {
    pub at: Utmk,
    pub camera_heading_deg: f64,
    pub pitch_deg: f64,
    /// The line, when the photo is on one rather than on a turn.
    pub line: Option<usize>,
}

/// The intent's profiles: one grid, or building rings only.
enum Profiles<'a> {
    Grid(&'a CaptureProfile),
    Buildings(Vec<&'a StructureCapture>),
}

fn profiles(intent: &WorldCaptureIntent) -> Result<Profiles<'_>, PlanIssue> {
    let buildings = structure::structures(&intent.profiles);
    match intent.profiles.as_slice() {
        [profile] if buildings.is_empty() => Ok(Profiles::Grid(profile)),
        profiles if !profiles.is_empty() && buildings.len() == profiles.len() => {
            Ok(Profiles::Buildings(buildings))
        }
        profiles => Err(issue(
            PlanIssueCode::CaptureProfilesUnsupported,
            json!({ "count": profiles.len() }),
        )),
    }
}

/// Every check of the intent that needs no terrain and no profile.
fn check_intent(intent: &WorldCaptureIntent) -> Result<ValidPolygon, PlanIssue> {
    let polygon = area_polygon(&intent.site, None)?;
    check_camera(&intent.camera)?;
    check_targets(&intent.targets)?;
    check_exposure(&intent.exposure)?;
    if let AltitudeMode::TerrainFollow(config) = intent.altitude {
        within("clearance_ratio", config.clearance_ratio, &CLEARANCE_RATIO)?;
        within("max_spacing_m", config.max_spacing_m, &MAX_SPACING_M)?;
    }
    match intent.trigger {
        CaptureTrigger::Distance { m } => positive("trigger_distance_m", m)?,
        CaptureTrigger::Time { s } => positive("trigger_interval_s", s)?,
    };
    for (n, point) in intent.ground_checks.iter().enumerate() {
        if !(point.lat_deg.is_finite() && point.lon_deg.is_finite())
            || !simi_geo::in_area(lonlat(*point))
        {
            return Err(issue(
                PlanIssueCode::InvalidPosition,
                json!({ "ground_check": n }),
            ));
        }
    }
    Ok(polygon)
}

/// Every check of a grid intent that needs no terrain, then the passes.
pub(crate) fn plan_passes(
    intent: &WorldCaptureIntent,
) -> Result<(ValidPolygon, Vec<PassPlan>), PlanIssue> {
    let polygon = check_intent(intent)?;
    let Profiles::Grid(profile) = profiles(intent)? else {
        return Err(issue(
            PlanIssueCode::CaptureProfilesUnsupported,
            json!({ "count": intent.profiles.len() }),
        ));
    };
    let camera = &intent.camera;
    let targets = &intent.targets;
    let nadir_alt = altitude_for_gsd(camera, targets.gsd_m_per_px);
    let nadir = |angle_deg: f64| {
        let along = camera.sensor_height_mm * nadir_alt / camera.focal_length_mm;
        let band = Band {
            near_m: -along / 2.0,
            far_m: along / 2.0,
            across_m: camera.sensor_width_mm * nadir_alt / camera.focal_length_mm,
        };
        (PassView::Nadir, angle_deg, nadir_alt, NADIR_PITCH_DEG, band)
    };
    let views = match profile {
        CaptureProfile::Nadir(grid) => {
            finite("angle_deg", grid.angle_deg)?;
            vec![nadir(grid.angle_deg)]
        }
        CaptureProfile::BuildingOrbit(_) => {
            return Err(issue(
                PlanIssueCode::CaptureProfilesUnsupported,
                json!({ "count": intent.profiles.len() }),
            ));
        }
        CaptureProfile::FiveDirOblique {
            grid,
            pitch_deg,
            headings,
        } => {
            finite("angle_deg", grid.angle_deg)?;
            within("pitch_deg", *pitch_deg, &OBLIQUE_PITCH_DEG)?;
            let mut views = vec![nadir(grid.angle_deg)];
            for heading in headings {
                finite("heading_deg", *heading)?;
                let footprint = oblique_footprint(camera, nadir_alt, *pitch_deg);
                let band = Band {
                    near_m: footprint.ahead_m - footprint.along_m / 2.0,
                    far_m: footprint.ahead_m + footprint.along_m / 2.0,
                    across_m: footprint.across_m,
                };
                views.push((
                    PassView::Oblique {
                        heading_deg: heading.rem_euclid(360.0),
                    },
                    *heading,
                    footprint.altitude_m,
                    *pitch_deg,
                    band,
                ));
            }
            views
        }
    };

    let mut passes = Vec::with_capacity(views.len());
    for (n, (view, axis_deg, alt_m, pitch_deg, band)) in views.into_iter().enumerate() {
        let line_spacing_m = band.across_m * (1.0 - targets.side_overlap);
        let needed_m = band.along_m() * (1.0 - targets.front_overlap);
        let (speed_mps, photo_distance_m) = match intent.trigger {
            CaptureTrigger::Distance { m } if needed_m < m => {
                return Err(issue(
                    PlanIssueCode::CaptureTriggerTooFast,
                    json!({ "pass": n, "photo_distance_m": needed_m, "min_distance_m": m }),
                ));
            }
            CaptureTrigger::Distance { .. } => (None, needed_m),
            CaptureTrigger::Time { s } => {
                let speed = (needed_m / s).min(MAX_SPEED_MPS);
                (Some(speed), speed * s)
            }
        };
        let (lines, offsets) = pass_lines(
            &polygon,
            axis_deg,
            band,
            line_spacing_m,
            photo_distance_m,
            view,
        )?;
        passes.push(PassPlan {
            view,
            alt_m,
            pitch_deg,
            band,
            line_spacing_m,
            photo_distance_m,
            speed_mps,
            lines,
            offsets,
        });
    }
    let items: usize = passes.iter().map(|pass| pass.lines.len() * 3 + 3).sum();
    if items > MAX_MISSION_ITEMS {
        return Err(issue(
            PlanIssueCode::SurveyTooLarge,
            json!({ "count": items, "max": MAX_MISSION_ITEMS }),
        ));
    }
    let photos: f64 = passes
        .iter()
        .map(|pass| (route_length(pass) / pass.photo_distance_m).floor() + 1.0)
        .sum();
    if photos > MAX_PHOTOS as f64 {
        return Err(issue(
            PlanIssueCode::SurveyTooManyPhotos,
            json!({ "count": photos, "max": MAX_PHOTOS }),
        ));
    }
    Ok((polygon, passes))
}

fn check_camera(camera: &SurveyCamera) -> Result<(), PlanIssue> {
    positive("focal_length_mm", camera.focal_length_mm)?;
    positive("sensor_width_mm", camera.sensor_width_mm)?;
    positive("sensor_height_mm", camera.sensor_height_mm)?;
    positive("image_width_px", f64::from(camera.image_width_px))?;
    positive("image_height_px", f64::from(camera.image_height_px))?;
    Ok(())
}

fn check_targets(targets: &CaptureTargets) -> Result<(), PlanIssue> {
    positive("gsd_m_per_px", targets.gsd_m_per_px)?;
    open_fraction("front_overlap", targets.front_overlap)?;
    open_fraction("side_overlap", targets.side_overlap)?;
    if targets.min_views == 0 {
        return Err(out_of_range("min_views", 0.0, 1.0, f64::from(u8::MAX)));
    }
    let (low, high) = targets.stereo_angle_deg;
    within("stereo_angle_min_deg", low, &(0.0..=180.0))?;
    within("stereo_angle_max_deg", high, &(low..=180.0))?;
    Ok(())
}

fn check_exposure(exposure: &ExposureHint) -> Result<(), PlanIssue> {
    within("shutter_max_s", exposure.shutter_max_s, &(1e-6..=1.0))?;
    if exposure.iso_max == 0 {
        return Err(out_of_range("iso_max", 0.0, 1.0, f64::from(u32::MAX)));
    }
    Ok(())
}

fn open_fraction(field: &str, value: f64) -> Result<f64, PlanIssue> {
    if value > 0.0 && value < 1.0 {
        Ok(value)
    } else {
        Err(out_of_range(field, value, 0.0, 1.0))
    }
}

fn within(field: &str, value: f64, range: &RangeInclusive<f64>) -> Result<f64, PlanIssue> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(out_of_range(field, value, *range.start(), *range.end()))
    }
}

fn finite(field: &str, value: f64) -> Result<f64, PlanIssue> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(out_of_range(field, value, f64::MIN, f64::MAX))
    }
}

fn lonlat(p: PlanPoint) -> LonLat {
    LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    }
}

/// The lines of one pass along `axis_deg`, `spacing_m` apart and centred on the site, each long
/// enough for `band` to pass the site under it, flown back and forth. A nadir camera faces the
/// nose; an oblique one faces `axis_deg` on every line.
fn pass_lines(
    polygon: &ValidPolygon,
    axis_deg: f64,
    band: Band,
    spacing_m: f64,
    photo_distance_m: f64,
    view: PassView,
) -> Result<(Vec<PassLine>, Vec<f64>), PlanIssue> {
    let theta = axis_deg.to_radians();
    let (sin_t, cos_t) = (theta.sin(), theta.cos());
    let along = |p: Utmk| p.x * sin_t + p.y * cos_t;
    let across = |p: Utmk| p.x * cos_t - p.y * sin_t;
    let point = |u: f64, v: f64| Utmk {
        x: u * sin_t + v * cos_t,
        y: u * cos_t - v * sin_t,
    };
    let plane = polygon.plane();
    let (vmin, vmax) = plane
        .iter()
        .map(|p| across(*p))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    let half = band.across_m / 2.0;
    let centre = (vmin + vmax) / 2.0;
    let reach = (vmax - vmin) / 2.0 + half;
    let per_side = ((reach / spacing_m - LINE_COUNT_EPS).ceil() as usize).saturating_sub(1);
    if per_side.saturating_mul(2).saturating_mul(3) > MAX_MISSION_ITEMS {
        return Err(issue(
            PlanIssueCode::SurveyTooLarge,
            json!({ "count": per_side.saturating_mul(6), "max": MAX_MISSION_ITEMS }),
        ));
    }
    let mut lines = Vec::new();
    let mut offsets = Vec::new();
    for k in -(per_side as i64)..=(per_side as i64) {
        let v = centre + k as f64 * spacing_m;
        let Some((u_lo, u_hi)) = strip_extent(plane, &along, &across, v - half, v + half) else {
            continue;
        };
        // Vehicle positions from which the band sees the strip from end to end, and one photo
        // distance before, since the first photo comes one distance after the line starts.
        let start = u_lo - band.far_m - photo_distance_m;
        let end = u_hi - band.near_m + photo_distance_m;
        let forward = lines.len() % 2 == 0;
        let (from, to) = if forward { (start, end) } else { (end, start) };
        let gimbal_yaw_deg = match (view, forward) {
            (PassView::Oblique { .. }, false) => 180.0,
            _ => 0.0,
        };
        lines.push(PassLine {
            from: point(from, v),
            to: point(to, v),
            gimbal_yaw_deg,
        });
        offsets.push(v);
    }
    if lines.is_empty() {
        return Err(issue(PlanIssueCode::SurveyZeroCoverage, json!({})));
    }
    Ok((lines, offsets))
}

/// The along-axis extent of the polygon's part between the across-axis offsets `lo` and `hi`.
fn strip_extent(
    ring: &[Utmk],
    along: &impl Fn(Utmk) -> f64,
    across: &impl Fn(Utmk) -> f64,
    lo: f64,
    hi: f64,
) -> Option<(f64, f64)> {
    let mut extent: Option<(f64, f64)> = None;
    for (n, &p) in ring.iter().enumerate() {
        let q = ring[(n + 1) % ring.len()];
        let (vp, vq) = (across(p), across(q));
        let dv = vq - vp;
        let (t0, t1) = if dv == 0.0 {
            if !(lo..=hi).contains(&vp) {
                continue;
            }
            (0.0, 1.0)
        } else {
            let (ta, tb) = ((lo - vp) / dv, (hi - vp) / dv);
            (ta.min(tb).max(0.0), ta.max(tb).min(1.0))
        };
        if t0 > t1 {
            continue;
        }
        let (up, uq) = (along(p), along(q));
        for t in [t0, t1] {
            let u = up + t * (uq - up);
            extent = Some(match extent {
                None => (u, u),
                Some((a, b)) => (a.min(u), b.max(u)),
            });
        }
    }
    extent
}

fn route(pass: &PassPlan) -> Vec<(Utmk, Utmk, f64, Option<usize>)> {
    let mut legs = Vec::new();
    for (n, line) in pass.lines.iter().enumerate() {
        if n > 0 {
            let before = &pass.lines[n - 1];
            legs.push((before.to, line.from, before.gimbal_yaw_deg, None));
        }
        legs.push((line.from, line.to, line.gimbal_yaw_deg, Some(n)));
    }
    legs
}

fn route_length(pass: &PassPlan) -> f64 {
    route(pass)
        .iter()
        .map(|(a, b, ..)| (b.x - a.x).hypot(b.y - a.y))
        .sum()
}

/// Where the pass photographs: the first one photo distance after its first line starts, then
/// every photo distance along the path, turns included, until its last line ends. The camera's
/// heading is the leg's, the nose following the path, plus the gimbal's yaw.
pub(crate) fn pass_photos(pass: &PassPlan) -> Vec<PassPhoto> {
    let mut photos = Vec::new();
    let mut walked = 0.0;
    let mut next_at = pass.photo_distance_m;
    for (a, b, yaw, line) in route(pass) {
        let length = (b.x - a.x).hypot(b.y - a.y);
        if length == 0.0 {
            continue;
        }
        let nose = (b.x - a.x).atan2(b.y - a.y).to_degrees();
        while next_at <= walked + length + 1e-9 {
            let t = (next_at - walked) / length;
            photos.push(PassPhoto {
                at: Utmk {
                    x: a.x + t * (b.x - a.x),
                    y: a.y + t * (b.y - a.y),
                },
                camera_heading_deg: (nose + yaw).rem_euclid(360.0),
                pitch_deg: pass.pitch_deg,
                line,
            });
            next_at += pass.photo_distance_m;
        }
        walked += length;
    }
    photos
}

/// The ground under every point the quality report and the photo altitudes need, or the first
/// point without one (spec appendix C-7: unknown is never 0 m).
pub(crate) async fn grounds(terrain: &Terrain, points: Vec<Utmk>) -> Result<Vec<f64>, PlanIssue> {
    let lonlats: Vec<LonLat> = points.iter().map(|p| simi_geo::from_utmk(*p)).collect();
    let refused = |reason: Value, at: Option<LonLat>| {
        let mut params = json!({ "reason": reason });
        if let Some(at) = at {
            params["point"] = json!(PlanPoint {
                lat_deg: at.lat,
                lon_deg: at.lon
            });
        }
        issue(PlanIssueCode::TerrainUnknown, params)
    };
    let elevations = terrain.elevations(&lonlats).await.map_err(|refusal| {
        refused(
            match refusal {
                TerrainRefusal::TooManyTiles { .. } => json!("area_too_large"),
                TerrainRefusal::PathTooLong { .. } => json!("path_too_long"),
            },
            None,
        )
    })?;
    elevations
        .into_iter()
        .zip(lonlats)
        .map(|(elevation, at)| match elevation {
            Elevation::Known { amsl_m, .. } => Ok(amsl_m),
            Elevation::Unknown { reason } => Err(refused(json!(reason), Some(at))),
        })
        .collect()
}

/// Plans the passes, judges their photos against the ground or the walls, and builds the step a
/// plan stores.
pub async fn plan_world_capture(
    world: &CaptureWorld,
    request: WorldCaptureRequest,
) -> Result<PlannedWorldCapture, PlanIssue> {
    check_intent(&request.intent)?;
    if let Profiles::Buildings(captures) = profiles(&request.intent)? {
        let intent = &request.intent;
        let planned =
            structure::plan_structures(&world.terrain, world.buildings.as_ref(), intent, &captures)
                .await?;
        return Ok(planned_step(
            intent.clone(),
            planned.passes,
            planned.photos,
            planned.quality,
            None,
        ));
    }
    let terrain = &world.terrain;
    let intent = request.intent;
    let planned = {
        let intent = intent.clone();
        blocking(move || {
            plan_passes(&intent).map(|(polygon, passes)| {
                let photos: Vec<Vec<PassPhoto>> = passes.iter().map(pass_photos).collect();
                let grid = QualityGrid::over(&polygon);
                (polygon, passes, photos, grid)
            })
        })
        .await?
    };
    let (polygon, passes, photos, grid) = planned;
    let first = passes
        .first()
        .and_then(|pass| pass.lines.first())
        .map(|line| line.from)
        .unwrap_or_else(|| polygon.plane()[0]);
    let home = match intent.altitude {
        AltitudeMode::Fixed => Some(request.home.map_or(first, |home| to_utmk(lonlat(home)))),
        AltitudeMode::TerrainFollow(_) => None,
    };
    let follows = matches!(intent.altitude, AltitudeMode::TerrainFollow(_));
    let flat: Vec<&PassPhoto> = photos.iter().flatten().collect();
    let mut needed: Vec<Utmk> = grid.points().collect();
    needed.extend(home);
    if follows {
        needed.extend(flat.iter().map(|photo| photo.at));
    }
    let heights = grounds(terrain, needed).await?;
    let (sample_heights, rest) = heights.split_at(grid.len());
    let (home_ground, photo_grounds) = match home {
        Some(_) => (Some(rest[0]), &rest[1..]),
        None => (None, rest),
    };
    let mut quality_photos = Vec::with_capacity(flat.len());
    let mut photo_at = 0;
    for (pass, pass_photos) in passes.iter().zip(&photos) {
        for photo in pass_photos {
            let ground = match home_ground {
                Some(home) => home,
                None => photo_grounds[photo_at],
            };
            photo_at += 1;
            quality_photos.push(Photo {
                at: photo.at,
                amsl_m: ground + pass.alt_m,
                heading_deg: photo.camera_heading_deg,
                pitch_deg: photo.pitch_deg,
            });
        }
    }
    let quality: CaptureQuality = {
        let grid = grid.with_ground(sample_heights.to_vec());
        let camera = intent.camera.clone();
        let targets = intent.targets;
        let overlaps: Vec<(f64, f64)> = passes
            .iter()
            .zip(&photos)
            .map(|(pass, photos)| capture_quality::pass_overlap(pass, photos))
            .collect();
        blocking(move || {
            capture_quality::assess(&grid, &quality_photos, &camera, &targets, &overlaps)
        })
        .await
    };

    let frame = match intent.altitude {
        AltitudeMode::Fixed => AltitudeFrame::Relative,
        AltitudeMode::TerrainFollow(_) => AltitudeFrame::Terrain,
    };
    let plan_passes: Vec<CapturePass> = passes
        .iter()
        .map(|pass| CapturePass {
            view: pass.view,
            alt: PlanAltitude {
                m: pass.alt_m,
                frame,
            },
            gimbal_pitch_deg: pass.pitch_deg,
            photo: match intent.trigger {
                CaptureTrigger::Distance { .. } => PhotoTrigger::Distance {
                    m: pass.photo_distance_m,
                },
                CaptureTrigger::Time { s } => PhotoTrigger::Time { s },
            },
            speed_mps: pass.speed_mps,
            line_spacing_m: pass.line_spacing_m,
            lines: pass
                .lines
                .iter()
                .map(|line| CaptureLine {
                    from: plan_point(line.from),
                    to: plan_point(line.to),
                    gimbal_yaw_deg: line.gimbal_yaw_deg,
                    nose_deg: None,
                })
                .collect(),
        })
        .collect();
    Ok(planned_step(
        intent,
        plan_passes,
        flat.iter().map(|photo| plan_point(photo.at)).collect(),
        quality,
        home.map(plan_point),
    ))
}

/// The plan step for the passes, with the manifest that carries their report.
fn planned_step(
    intent: WorldCaptureIntent,
    passes: Vec<CapturePass>,
    photos: Vec<PlanPoint>,
    quality: CaptureQuality,
    home: Option<PlanPoint>,
) -> PlannedWorldCapture {
    let manifest = CaptureManifest {
        intent_digest: intent_digest(&intent),
        camera: intent.camera.clone(),
        trigger: intent.trigger,
        exposure: intent.exposure,
        expected_photos: quality.expected_photos,
        ground_checks: intent.ground_checks.clone(),
        rtk_expected: true,
        quality,
    };
    PlannedWorldCapture {
        photos,
        home,
        step: WorldCaptureStep {
            path: Some(CapturePath {
                planned_for: intent.clone(),
                passes,
                manifest,
            }),
            intent,
        },
    }
}

/// The steps of a flight that are world captures planned for their intent, in flight order.
fn captures<'a>(
    order: &'a [(StepRef, &'a PlanStep)],
) -> impl Iterator<Item = &'a WorldCaptureStep> + 'a {
    order.iter().filter_map(|(_, step)| match &step.item {
        MissionItem::Intent {
            intent: MissionIntent::WorldCapture(capture),
        } => Some(capture.as_ref()),
        _ => None,
    })
}

/// The manifests a flight carries, one per world capture it flies, in flight order.
pub(crate) fn manifests(order: &[(StepRef, &PlanStep)]) -> Vec<CaptureManifest> {
    captures(order)
        .filter_map(|capture| capture.current_path())
        .map(|path| path.manifest.clone())
        .collect()
}

/// The warnings an upload of a flight carrying `capture` gives on a vehicle whose fix is
/// `gps_fix` (MIS-34). They never refuse: without RTK the world is less accurate, not unsafe.
pub(crate) fn upload_warnings(
    capture: &[CaptureManifest],
    gps_fix: Option<FixType>,
) -> Vec<PlanIssue> {
    let mut warnings = Vec::new();
    if capture.iter().any(|manifest| manifest.rtk_expected) && gps_fix != Some(FixType::RtkFixed) {
        warnings.push(PlanIssue::new(
            PlanIssueCode::WorldAccuracyLow,
            None,
            None,
            json!({ "fix": fix_name(gps_fix) }),
        ));
    }
    if !capture.is_empty() {
        warnings.push(PlanIssue::new(
            PlanIssueCode::CaptureCapabilityUnchecked,
            None,
            None,
            json!({}),
        ));
    }
    warnings
}

fn fix_name(fix: Option<FixType>) -> &'static str {
    match fix {
        None => "unknown",
        Some(FixType::NoGps) => "no_gps",
        Some(FixType::NoFix) => "no_fix",
        Some(FixType::Fix2d) => "fix_2d",
        Some(FixType::Fix3d) => "fix_3d",
        Some(FixType::Dgps) => "dgps",
        Some(FixType::RtkFloat) => "rtk_float",
        Some(FixType::RtkFixed) => "rtk_fixed",
        Some(FixType::Static) => "static",
        Some(FixType::Ppp) => "ppp",
        Some(FixType::Other(_)) => "other",
    }
}

/// How terrain following treats a flight: the default, or the strictest a terrain-following world
/// capture in it asks. Never less clearance or coarser samples than the default.
pub(crate) fn follow_config(order: &[(StepRef, &PlanStep)]) -> FollowConfig {
    captures(order).fold(FollowConfig::default(), |config, capture| {
        match capture.intent.altitude {
            AltitudeMode::TerrainFollow(asked) => FollowConfig {
                clearance_ratio: config.clearance_ratio.max(asked.clearance_ratio),
                max_spacing_m: config.max_spacing_m.min(asked.max_spacing_m),
            },
            AltitudeMode::Fixed => config,
        }
    })
}

/// `POST /missions/world-capture`, for `/api/ops/v1`.
pub fn routes(world: CaptureWorld) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(world_capture),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the site"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(world)
}

/// Plans a world capture of one site: its passes, its photo points, the quality report, and the
/// plan step that flies them with its capture manifest. Building rings are judged against the
/// buildings kept on this PC. Reshoots do not come in here (G4-34).
#[utoipa::path(
    post,
    path = "/missions/world-capture",
    request_body = WorldCaptureRequest,
    responses((status = 200, body = WorldCaptureResult))
)]
async fn world_capture(
    State(world): State<CaptureWorld>,
    Json(body): Json<WorldCaptureRequest>,
) -> Json<WorldCaptureResult> {
    Json(match plan_world_capture(&world, body).await {
        Ok(planned) => WorldCaptureResult::Planned(Box::new(planned)),
        Err(issue) => WorldCaptureResult::Rejected {
            issues: vec![issue],
        },
    })
}

#[cfg(test)]
mod tests;
