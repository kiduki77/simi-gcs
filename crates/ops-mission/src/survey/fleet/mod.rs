//! Automatic survey (spec MIS-12): one to four vehicles share one area, ported from the old
//! fleet survey engine (`fleet_survey_planner.py` and its helpers) and compared with its output
//! (`parity/fixtures/survey/fleet_run.json`).
//!
//! Altitude and spacing come from the target GSD. Every heading and every cut of the lines
//! between the vehicles is searched; the fastest candidates get transit layers and slopes and are
//! checked for separation, then for photo coverage. When the line spacing is narrower than the
//! horizontal minimum, two vehicles' survey stretches are separated in time instead. The result
//! is a checked plan or a refusal with its reason, never half a plan, and the same input gives
//! the same result.
//!
//! [`check_input`] makes every refusal the input alone decides, before any terrain is read
//! (the old engine refused a 300 km home only after 90 s of terrain preparation, issue #436).

mod allocation;
mod cells;
mod clash;
mod coverage;
mod cross;
pub(crate) mod dynamics;
pub(crate) mod geom;
mod layers;
mod lines;
mod planner;
mod route_times;
mod spiral;
mod terrain;
mod zones;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use simi_geo::{LonLat, in_area};
use utoipa::ToSchema;

use self::allocation::MAX_VEHICLES;
use self::clash::TimeMargin;
use self::dynamics::FlightDynamics;
use self::geom::{Frame, Poly, Region, Xy, difference, dist, overlaps, union, valid_ring};
use self::layers::transit_layers;
pub use self::terrain::SurveyTerrain;
use super::Overlap;
use crate::plan::{PlanPoint, SurveyBasis, SurveyCamera};
use crate::separation::{DEFAULT_HORIZONTAL_MINIMUM_M, DEFAULT_VERTICAL_MINIMUM_M};

pub const ENGINE_VERSION: &str = "fleet-survey/1";

/// Smallest gap between two homes. Vehicles take off side by side and the pad order separates
/// them above; 5 m was fine in the field (old measurement, 2026-10-27).
const HOME_PAD_MIN_M: f64 = 5.0;
/// Farthest a home may be from the area. 5 km is 8 minutes one way at 10 m/s; farther is a
/// mistake (an old simulator home 300 km away made a 910 minute plan).
const HOME_MAX_FROM_AREA_M: f64 = 5000.0;
/// Pieces left after cutting the avoid zones out that are smaller than this are dropped: strips
/// between roads are nothing to survey.
const MIN_SURVEY_PIECE_M2: f64 = 2_000.0;
/// Points one ring may have.
pub const MAX_RING_POINTS: usize = 200;
/// Avoid zones one request may carry.
pub const MAX_AVOID_ZONES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FleetObjective {
    Fastest,
    /// Within 10 % of the fastest, the plan whose vehicles stay farthest apart.
    MaxSeparation,
}

/// The route engine is the same; the judgement differs. A search sweeps once; ortho and 3D need
/// several views of every point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FleetPurpose {
    Ortho,
    /// A second grid square to the first, inside each vehicle's block.
    Model3d,
    /// Video: one sweep over every point is enough.
    Search,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FleetPattern {
    /// Parallel lines.
    Parallel,
    /// An IAMSAR expanding square from the datum.
    ExpandingSquare { datum: PlanPoint },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetVehicle {
    /// 1 to 40 characters.
    pub name: String,
    pub home: PlanPoint,
}

/// A request for an automatic survey run: `POST /missions/survey/runs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetSurveyRequest {
    /// The polygon ring as drawn, not closed, 3 to 200 points.
    pub area: Vec<PlanPoint>,
    /// One to four. Each vehicle takes off from and lands at its home.
    pub vehicles: Vec<FleetVehicle>,
    /// The camera every vehicle carries (old issue #504: the mounted camera decides).
    pub camera: SurveyCamera,
    pub overlap: Overlap,
    pub target_gsd_m_per_px: f64,
    /// The altitude the GSD asks for must fall in `min_alt_m..=max_alt_m`; transit layers fit
    /// under `max_alt_m`.
    pub min_alt_m: f64,
    pub max_alt_m: f64,
    /// -90 is nadir, down to -30.
    pub gimbal_pitch_deg: f64,
    /// 2 to 15 m/s. The plan puts a speed change before the survey so the vehicles fly it.
    pub cruise_speed_ms: f64,
    pub objective: FleetObjective,
    pub purpose: FleetPurpose,
    pub pattern: FleetPattern,
    /// 3 to 60 minutes. Left out, flight time is not limited.
    pub battery_minutes: Option<f64>,
    /// Places flown over less where it can be helped, not forbidden (a geofence forbids). The
    /// operator approved each one.
    #[serde(default)]
    pub avoid_zones: Vec<Vec<PlanPoint>>,
}

/// Why no plan came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FleetRejectionCode {
    /// A field is out of its range (`field`, `value`, `min`, `max`).
    SurveyRequestInvalid,
    SurveyVehicleCount,
    SurveyHomesTooClose,
    SurveyHomeTooFar,
    SurveyAreaInvalid,
    /// An avoid zone is not a simple polygon (`zone`).
    SurveyZoneInvalid,
    SurveyAreaAllExcluded,
    SurveyAltitudeOutOfRange,
    SurveyCameraInvalid,
    SurveyTransitLayersShort,
    SurveyNoAllocation,
    SurveyNoFeasiblePlan,
    SurveyBoundaryTimeGapShort,
    SurveyBatteryExceeded,
    SurveyTerrainIncomplete,
    SurveyTerrainClearance,
    SurveyTerrainCeiling,
    SurveyCrossPassItems,
    SurveyCrossPassConflict,
}

/// A refusal and the facts that explain it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetRejection {
    pub code: FleetRejectionCode,
    #[schema(value_type = Object)]
    pub params: Map<String, Value>,
}

impl FleetRejection {
    fn new(code: FleetRejectionCode, params: Value) -> FleetRejection {
        FleetRejection {
            code,
            params: match params {
                Value::Object(map) => map,
                _ => Map::new(),
            },
        }
    }
}

/// A point of a vehicle's flight, altitude above its home.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct FleetFlightPoint {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_m: f64,
}

/// One vehicle's share.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetVehiclePlan {
    pub index: usize,
    pub name: String,
    /// The sweep lines it flies, from 1. An expanding square puts the spiral piece (from the
    /// inside, 1) in both.
    pub first_line: usize,
    pub last_line: usize,
    pub cells: usize,
    /// Its transit layer above its home.
    pub layer_m: f64,
    /// Whether it leaves and rejoins the layer on a slope rather than straight up and down.
    pub slope_in: bool,
    pub slope_out: bool,
    pub flight_s: f64,
    pub survey_length_m: f64,
    /// Length flown inside avoid zones.
    pub soft_zone_m: f64,
    /// The survey stretch at the survey altitude.
    pub survey_route: Vec<PlanPoint>,
    /// Home to home, altitudes above this vehicle's home.
    pub flight_path: Vec<FleetFlightPoint>,
    /// The line end nearest its home.
    pub rally: PlanPoint,
    /// Its home's ground above the first vehicle's home's ground; 0 without terrain.
    pub home_offset_m: f64,
    /// What the survey was planned to achieve. `null` for a search or an expanding square.
    pub basis: Option<SurveyBasis>,
}

/// The closest two vehicles come.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetApproach {
    pub a: String,
    pub b: String,
    pub horizontal_m: f64,
    pub vertical_m: f64,
    pub at: PlanPoint,
    pub conflict: bool,
}

/// Two vehicles whose survey stretches come within the horizontal minimum, separated in time.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetBoundaryTiming {
    /// Index of the vehicle that passes first.
    pub first: usize,
    pub second: usize,
    /// The gap left at worst: flight times off by 30 % and launches 120 s apart.
    pub worst_gap_s: i64,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetCoverage {
    /// Area samples seen by at least one photo.
    pub seen_once_pct: f64,
    /// Area samples seen by at least five photos.
    pub multi_view_pct: f64,
    pub photos: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetChecks {
    /// Each pair of vehicles' closest approach, closest first.
    pub approaches: Vec<FleetApproach>,
    pub boundary_timings: Vec<FleetBoundaryTiming>,
    pub coverage: FleetCoverage,
    /// Survey route length more than 1 m outside the area.
    pub outside_area_m: f64,
    pub soft_zone_m: f64,
    /// The least horizontal gap between two vehicles' paths outside 50 m of the homes. `null`
    /// for one vehicle.
    pub horizontal_margin_m: Option<f64>,
}

/// Why the plan was not checked against the ground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FleetTerrainGap {
    /// No source had heights for the whole window.
    NoData,
    /// The window needs more terrain tiles than one request may read.
    TooLarge,
}

/// Whether the plan was checked against the ground. Unchecked is never reported as clear: the
/// plan then assumes flat ground and says so.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FleetTerrainCheck {
    Checked {
        source: String,
        surface_kind: String,
        min_clearance_m: f64,
    },
    NotChecked {
        reason: FleetTerrainGap,
    },
}

/// A checked automatic survey plan.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FleetSurveyPlan {
    pub engine_version: String,
    /// SHA-256 of the engine version, the request and the terrain window.
    pub input_hash: String,
    pub sweep_deg: f64,
    pub alt_m: f64,
    pub line_spacing_m: f64,
    pub trigger_distance_m: f64,
    pub gsd_m_per_px: f64,
    pub line_count: usize,
    pub makespan_s: f64,
    /// The fastest plan that passed every check, before the separation objective chose.
    pub fastest_feasible_s: f64,
    pub launch_order: Vec<usize>,
    pub landing_order: Vec<usize>,
    pub candidates_considered: usize,
    /// The operator must launch every vehicle within `launch_spread_s` of the first.
    pub time_separated_boundary: bool,
    pub launch_spread_s: f64,
    /// The speed the times assume; the plan sets it before the survey (PX4's default 5 m/s took
    /// twice as long as a 10 m/s plan).
    pub cruise_speed_ms: f64,
    pub terrain: FleetTerrainCheck,
    pub vehicles: Vec<FleetVehiclePlan>,
    pub checks: FleetChecks,
}

/// Where a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurveyRunStage {
    /// Refusals the input alone decides.
    Input,
    Terrain,
    /// Headings searched, of all headings.
    Search,
    /// Candidates checked for separation, of the candidates kept.
    Check,
    Coverage,
}

/// What a running plan reads to stop and reports progress to. Shared by the worker threads.
pub struct Control {
    cancelled: Arc<AtomicBool>,
    progress: Box<dyn Fn(SurveyRunStage, usize, usize) + Send + Sync>,
}

impl Control {
    pub fn new(
        cancelled: Arc<AtomicBool>,
        progress: impl Fn(SurveyRunStage, usize, usize) + Send + Sync + 'static,
    ) -> Control {
        Control {
            cancelled,
            progress: Box::new(progress),
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn progress(&self, stage: SurveyRunStage, done: usize, total: usize) {
        (self.progress)(stage, done, total);
    }
}

/// The camera footprint and spacing the request resolves to (old `SurveyPlanInputs`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanInputs {
    pub(crate) altitude_m: f64,
    pub(crate) line_spacing_m: f64,
    pub(crate) trigger_distance_m: f64,
    pub(crate) achieved_gsd_m_per_px: f64,
    pub(crate) footprint_across_m: f64,
    pub(crate) footprint_along_m: f64,
    pub(crate) footprint_ahead_m: f64,
}

/// A request that passed the input checks, on the survey plane.
pub struct CheckedRequest {
    pub(crate) request: FleetSurveyRequest,
    pub(crate) names: Vec<String>,
    pub(crate) frame: Frame,
    pub(crate) area: Poly,
    pub(crate) homes: Vec<Xy>,
    pub(crate) zone_polys: Vec<Poly>,
    /// The area less the avoid zones, `None` when no zone cuts it.
    pub(crate) survey_area: Option<Region>,
    pub(crate) inputs: PlanInputs,
    pub(crate) layers_all: Vec<f64>,
    /// Survey stretches of neighbours are separated in time.
    pub(crate) boundary: bool,
    pub(crate) dynamics: FlightDynamics,
    pub(crate) weight_s_per_m: f64,
    pub(crate) h_min: f64,
    pub(crate) v_min: f64,
    pub(crate) time_margin: TimeMargin,
}

impl CheckedRequest {
    /// The lon/lat box the terrain window must cover: area, homes and zones, 300 m around
    /// (old `fleet_survey_terrain.survey_bounds`).
    pub fn terrain_bounds(&self) -> simi_geo::raster::Bounds {
        const MARGIN_M: f64 = 300.0;
        const M_PER_DEG: f64 = 111_320.0;
        let r = &self.request;
        let points = r
            .area
            .iter()
            .chain(r.vehicles.iter().map(|v| &v.home))
            .chain(r.avoid_zones.iter().flatten());
        let (mut west, mut south) = (f64::INFINITY, f64::INFINITY);
        let (mut east, mut north) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for p in points {
            west = west.min(p.lon_deg);
            east = east.max(p.lon_deg);
            south = south.min(p.lat_deg);
            north = north.max(p.lat_deg);
        }
        let lat_mid = (south + north) / 2.0;
        let dlat = MARGIN_M / M_PER_DEG;
        let dlon = MARGIN_M / (M_PER_DEG * lat_mid.to_radians().cos());
        simi_geo::raster::Bounds {
            south: south - dlat,
            west: west - dlon,
            north: north + dlat,
            east: east + dlon,
        }
    }

    fn survey_region(&self) -> Region {
        self.survey_area
            .clone()
            .unwrap_or_else(|| Region::single(self.area.clone()))
    }
}

fn lonlat(p: &PlanPoint) -> LonLat {
    LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    }
}

pub(crate) fn plan_point(p: LonLat) -> PlanPoint {
    PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

fn out_of_range(field: &str, value: &Value, min: f64, max: f64) -> FleetRejection {
    FleetRejection::new(
        FleetRejectionCode::SurveyRequestInvalid,
        json!({ "field": field, "value": value, "min": min, "max": max }),
    )
}

/// Ranges the old route's request model enforced, and positions inside the area UTM-K judges.
fn check_fields(r: &FleetSurveyRequest) -> Result<(), FleetRejection> {
    let ranged = |field: &str, value: f64, min: f64, max: f64| {
        if (min..=max).contains(&value) {
            Ok(())
        } else {
            Err(out_of_range(field, &json!(value), min, max))
        }
    };
    let count = |field: &str, n: usize, min: usize, max: usize| {
        if (min..=max).contains(&n) {
            Ok(())
        } else {
            Err(out_of_range(field, &json!(n), min as f64, max as f64))
        }
    };
    count("area", r.area.len(), 3, MAX_RING_POINTS)?;
    count("avoid_zones", r.avoid_zones.len(), 0, MAX_AVOID_ZONES)?;
    for zone in &r.avoid_zones {
        count("avoid_zones", zone.len(), 3, MAX_RING_POINTS)?;
    }
    for v in &r.vehicles {
        count("name", v.name.chars().count(), 1, 40)?;
    }
    ranged("cruise_speed_ms", r.cruise_speed_ms, 2.0, 15.0)?;
    ranged("gimbal_pitch_deg", r.gimbal_pitch_deg, -90.0, -30.0)?;
    if let Some(minutes) = r.battery_minutes {
        ranged("battery_minutes", minutes, 3.0, 60.0)?;
    }
    for (field, value) in [
        ("target_gsd_m_per_px", r.target_gsd_m_per_px),
        ("min_alt_m", r.min_alt_m),
        ("max_alt_m", r.max_alt_m),
    ] {
        if !(value > 0.0 && value.is_finite()) {
            return Err(out_of_range(field, &json!(value), 0.0, f64::MAX));
        }
    }
    let points = r
        .area
        .iter()
        .chain(r.vehicles.iter().map(|v| &v.home))
        .chain(r.avoid_zones.iter().flatten())
        .chain(match &r.pattern {
            FleetPattern::Parallel => None,
            FleetPattern::ExpandingSquare { datum } => Some(datum),
        });
    for p in points {
        if !in_area(lonlat(p)) {
            return Err(FleetRejection::new(
                FleetRejectionCode::SurveyRequestInvalid,
                json!({ "field": "position", "lat_deg": p.lat_deg, "lon_deg": p.lon_deg }),
            ));
        }
    }
    Ok(())
}

/// The old `reject_bad_homes`: fleet size and homes alone.
fn check_homes(r: &FleetSurveyRequest) -> Result<(), FleetRejection> {
    let n = r.vehicles.len();
    if !(1..=MAX_VEHICLES).contains(&n) {
        return Err(FleetRejection::new(
            FleetRejectionCode::SurveyVehicleCount,
            json!({ "count": n, "max": MAX_VEHICLES }),
        ));
    }
    let homes: Vec<Xy> = r
        .vehicles
        .iter()
        .map(|v| simi_geo::to_utmk(lonlat(&v.home)))
        .collect();
    for i in 0..n {
        for j in i + 1..n {
            let d = dist(homes[i], homes[j]);
            if d < HOME_PAD_MIN_M - 0.1 {
                return Err(FleetRejection::new(
                    FleetRejectionCode::SurveyHomesTooClose,
                    json!({
                        "a": r.vehicles[i].name,
                        "b": r.vehicles[j].name,
                        "distance_m": geom::py_round(d, 1),
                        "needed_m": HOME_PAD_MIN_M,
                    }),
                ));
            }
        }
    }
    let area = Poly::simple(
        r.area
            .iter()
            .map(|p| simi_geo::to_utmk(lonlat(p)))
            .collect(),
    );
    for (v, &home) in r.vehicles.iter().zip(&homes) {
        let away = area.distance_to(home);
        if away > HOME_MAX_FROM_AREA_M {
            return Err(FleetRejection::new(
                FleetRejectionCode::SurveyHomeTooFar,
                json!({
                    "vehicle": v.name,
                    "distance_km": geom::py_round(away / 1000.0, 1),
                    "max_km": HOME_MAX_FROM_AREA_M / 1000.0,
                }),
            ));
        }
    }
    Ok(())
}

fn altitude_for_gsd(camera: &SurveyCamera, gsd: f64) -> Option<f64> {
    if gsd <= 0.0
        || camera.focal_length_mm <= 0.0
        || camera.sensor_width_mm <= 0.0
        || camera.image_width_px == 0
    {
        return None;
    }
    Some(gsd * camera.focal_length_mm * f64::from(camera.image_width_px) / camera.sensor_width_mm)
}

/// The old `build_survey_plan_inputs`: altitude from the GSD, leaned for an oblique gimbal, then
/// spacing and footprint. `Err(true)` when the altitude is out of range, `Err(false)` for a bad
/// camera.
fn plan_inputs(r: &FleetSurveyRequest) -> Result<PlanInputs, bool> {
    if r.min_alt_m <= 0.0 || r.max_alt_m < r.min_alt_m {
        return Err(false);
    }
    let cam = &r.camera;
    let mut altitude = altitude_for_gsd(cam, r.target_gsd_m_per_px).ok_or(false)?;
    // The ground strip of a tilted camera that keeps the altitude and the target GSD: pinhole,
    // flat ground (old `oblique_camera_footprint.py`).
    let oblique = (r.gimbal_pitch_deg != -90.0).then(|| {
        let tilt = (90.0 + r.gimbal_pitch_deg).to_radians();
        let half_v = (cam.sensor_height_mm / (2.0 * cam.focal_length_mm)).atan();
        let h = altitude * tilt.cos();
        let near = tilt - half_v;
        let far = (tilt.cos() * half_v.cos()).acos();
        let across =
            h * cam.sensor_width_mm / cam.focal_length_mm * (tilt.cos() + tilt.sin() * near.tan());
        (
            h,
            across,
            h * (far.tan() - near.tan()),
            h * (far.tan() + near.tan()) / 2.0,
        )
    });
    if let Some((h, ..)) = oblique {
        altitude = h;
    }
    if !(r.min_alt_m..=r.max_alt_m).contains(&altitude) {
        return Err(true);
    }
    let front = r.overlap.front;
    let side = r.overlap.side;
    if cam.sensor_height_mm <= 0.0
        || cam.image_height_px == 0
        || !(0.0..1.0).contains(&front)
        || !(0.0..1.0).contains(&side)
        || altitude <= 0.0
    {
        return Err(false);
    }
    let across = cam.sensor_width_mm * altitude / cam.focal_length_mm;
    let along = cam.sensor_height_mm * altitude / cam.focal_length_mm;
    Ok(match oblique {
        Some((_, o_across, o_along, o_ahead)) => PlanInputs {
            altitude_m: altitude,
            line_spacing_m: o_across * (1.0 - side),
            trigger_distance_m: o_along * (1.0 - front),
            achieved_gsd_m_per_px: r.target_gsd_m_per_px,
            footprint_across_m: o_across,
            footprint_along_m: o_along,
            footprint_ahead_m: o_ahead,
        },
        None => PlanInputs {
            altitude_m: altitude,
            line_spacing_m: across * (1.0 - side),
            trigger_distance_m: along * (1.0 - front),
            achieved_gsd_m_per_px: across / f64::from(cam.image_width_px),
            footprint_across_m: across,
            footprint_along_m: along,
            footprint_ahead_m: 0.0,
        },
    })
}

/// Every refusal the input alone decides, in the old engine's order, before any terrain is read.
pub fn check_input(request: FleetSurveyRequest) -> Result<CheckedRequest, FleetRejection> {
    check_fields(&request)?;
    check_homes(&request)?;
    let frame = Frame::new(lonlat(&request.area[0]));
    let area = Poly::simple(request.area.iter().map(|p| frame.xy(lonlat(p))).collect());
    if !valid_ring(&area.outer) || area.area() < 1.0 {
        return Err(FleetRejection::new(
            FleetRejectionCode::SurveyAreaInvalid,
            json!({}),
        ));
    }
    let homes: Vec<Xy> = request
        .vehicles
        .iter()
        .map(|v| frame.xy(lonlat(&v.home)))
        .collect();
    let mut zone_polys = Vec::new();
    for (i, zone) in request.avoid_zones.iter().enumerate() {
        let poly = Poly::simple(zone.iter().map(|p| frame.xy(lonlat(p))).collect());
        if !valid_ring(&poly.outer) {
            return Err(FleetRejection::new(
                FleetRejectionCode::SurveyZoneInvalid,
                json!({ "zone": i }),
            ));
        }
        zone_polys.push(poly);
    }
    let survey_area = survey_area(&area, &zone_polys)?;
    let inputs = plan_inputs(&request).map_err(|altitude| {
        if altitude {
            FleetRejection::new(
                FleetRejectionCode::SurveyAltitudeOutOfRange,
                json!({
                    "required_m": altitude_for_gsd(&request.camera, request.target_gsd_m_per_px)
                        .map(|m| geom::py_round(m, 1)),
                    "min_m": request.min_alt_m,
                    "max_m": request.max_alt_m,
                }),
            )
        } else {
            FleetRejection::new(FleetRejectionCode::SurveyCameraInvalid, json!({}))
        }
    })?;
    let n = homes.len();
    let layers_all = transit_layers(inputs.altitude_m, request.max_alt_m);
    if layers_all.len() < n {
        return Err(FleetRejection::new(
            FleetRejectionCode::SurveyTransitLayersShort,
            json!({
                "needed": n,
                "available": layers_all.len(),
                "altitude_m": geom::py_round(inputs.altitude_m, 1),
                "max_m": request.max_alt_m,
            }),
        ));
    }
    let h_min = DEFAULT_HORIZONTAL_MINIMUM_M;
    let zones_kept = zone_polys.iter().any(|z| z.area() > 1.0);
    Ok(CheckedRequest {
        names: request.vehicles.iter().map(|v| v.name.clone()).collect(),
        dynamics: FlightDynamics::cruising(request.cruise_speed_ms),
        weight_s_per_m: if zones_kept {
            zones::DEFAULT_WEIGHT_S_PER_M
        } else {
            0.0
        },
        boundary: n >= 2 && inputs.line_spacing_m < h_min,
        request,
        frame,
        area,
        homes,
        zone_polys,
        survey_area,
        inputs,
        layers_all,
        h_min,
        v_min: DEFAULT_VERTICAL_MINIMUM_M,
        time_margin: TimeMargin::default(),
    })
}

/// The area less the avoid zones: survey lines are not drawn over roads and buildings; pieces
/// are joined by transit. `Ok(None)` when no zone cuts the area.
fn survey_area(area: &Poly, zones: &[Poly]) -> Result<Option<Region>, FleetRejection> {
    let whole = Region::single(area.clone());
    let cutting: Vec<Poly> = zones
        .iter()
        .filter(|z| overlaps(z, &whole))
        .cloned()
        .collect();
    if cutting.is_empty() {
        return Ok(None);
    }
    let cut = difference(&whole, &union(&cutting));
    let pieces: Vec<Poly> = cut
        .polys
        .into_iter()
        .filter(|p| p.area() >= MIN_SURVEY_PIECE_M2)
        .collect();
    if pieces.is_empty() {
        return Err(FleetRejection::new(
            FleetRejectionCode::SurveyAreaAllExcluded,
            json!({}),
        ));
    }
    Ok(Some(Region { polys: pieces }))
}

/// Plans a checked request. `None` when cancelled.
pub fn plan(
    checked: &CheckedRequest,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
    control: &Control,
) -> Option<Result<FleetSurveyPlan, FleetRejection>> {
    planner::plan(checked, terrain, control)
}

#[cfg(test)]
pub(crate) mod tests;
