//! Structure capture (spec MIS-39): rings around each building at several heights, and on chosen
//! walls a facade pass, so the world Studio rebuilds has walls as well as ground. A building ring
//! profile is one world capture profile (G4-08); combining it with the grid profiles is G4-33.
//!
//! **Rings.** A ring is the outline grown by `standoff_m` with round corners, flown with the nose
//! toward the wall it passes and the gimbal straight ahead: every waypoint names its heading, which
//! the firmware support table must fly (PX4 does; ArduPilot ignores it and is refused). The wall,
//! from the lowest ground under the outline to the roof above its highest, is cut into bands one
//! photo tall at the standoff, each sharing `vertical_overlap` with the next. A ring looks
//! level at its band's middle, or from higher with the gimbal down where the ground under the ring
//! keeps it up. The top ring looks down at `top_pitch_deg` toward the roof edge. Rings fly from the
//! lowest up.
//!
//! **Facades.** A facade pass flies rows along one wall at its own standoff, one row a band, from
//! the lowest up, back and forth, the nose toward the wall and the gimbal level. Off unless asked.
//!
//! **Transits.** Each ring set and each facade pass starts and ends above its start or end point,
//! at one height for the whole capture: [`ROOF_CLEARANCE_M`] over the highest roof of its
//! buildings at least, and no lower than any top ring. The vehicle moves between them level at
//! that height, so it never crosses a building it captures low.
//!
//! **Clearance.** Every stretch the capture flies, transits included, is judged against every
//! building it knows: each target, and each neighbour from the kept building data. A stretch
//! closer than its standoff to an outline, or inside one, below that building's roof plus
//! [`ROOF_CLEARANCE_M`], refuses the plan with `structure_clearance_violation`. So does a stretch
//! whose low end is less than [`MIN_AGL_M`] over the terrain's ceiling under it (MIS-35), and a
//! neighbour of unknown height counts as infinitely tall. Neighbours come from the building data
//! (G4-20, MIS-29); when it cannot name every building around the capture, nothing is planned. A
//! data building whose outline keeps within [`SAME_OUTLINE_M`] of a target's all round is that
//! target, and its roof counts when it is higher than the request's.
//! The stretch into the capture from the step before it is the plan check's.
//!
//! **Quality.** Walls are sampled on every outline edge and up to the roof. A photo counts a wall
//! sample in front of the wall, inside the image and no coarser than the ground rule allows
//! ([`super::capture_quality`]); nothing hides anything. Roofs are sampled as ground at roof
//! height. The photos of the other profiles flown with the rings count on walls and roofs too.

use std::ops::RangeInclusive;

use i_overlay::mesh::float::outline::offset::OutlineOffset;
use i_overlay::mesh::float::style::{LineJoin, OutlineStyle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, ValidPolygon, to_utmk};
use utoipa::ToSchema;

use super::capture_quality::{
    CaptureQuality, Lens, OVERLAP_TOLERANCE, Photo, ProfileViews, QualityGrid, RingStat, Seen,
    SurfaceKind, SurfaceStat, seen_by, spread,
};
use super::profiles::ProfileTag;
use super::world_capture::{
    CaptureLine, CapturePass, CaptureTrigger, MAX_SPEED_MPS, OBLIQUE_PITCH_DEG, PassView,
    WorldCaptureIntent, altitude_for_gsd, grounds,
};
use super::{issue, out_of_range, plan_point};
use crate::buildings::{Building, BuildingData, BuildingSource, MAX_HEIGHT_M, buildings_near};
use crate::plan::{AltitudeFrame, PhotoTrigger, PlanAltitude, PlanPoint, SurveyCamera};
use crate::terrain::{Elevation, Terrain, TerrainRefusal};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

/// How far a ring or facade pass may stand off its wall.
pub const STANDOFF_M: RangeInclusive<f64> = 5.0..=200.0;
/// The least a ring, row or transit flies over the terrain's ceiling under it.
pub const MIN_AGL_M: f64 = 5.0;
/// Over a roof by at least this, a stretch is clear of that building whatever its distance.
pub const ROOF_CLEARANCE_M: f64 = 10.0;
/// The chord angle of a ring's round corners.
const CORNER_STEP_RAD: f64 = 20.0 * std::f64::consts::PI / 180.0;
/// Rounding the clearance check forgives.
const CLEARANCE_TOLERANCE_M: f64 = 0.05;
/// A facade wall's ends must lie this close to the outline.
const WALL_ON_OUTLINE_M: f64 = 1.0;
/// A data outline this close to a target's all round is the target, drawn or surveyed apart.
const SAME_OUTLINE_M: f64 = 1.0;
const MIN_WALL_M: f64 = 1.0;
/// Wall samples around one outline and up one wall, at most; never closer than the minimum.
const WALL_SAMPLES_AROUND: f64 = 400.0;
const WALL_SAMPLES_UP: f64 = 40.0;
const MIN_SAMPLE_M: f64 = 0.5;
/// Terrain path samples along a capture stretch.
const PATH_SPACING_M: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StructureCapture {
    pub building: Building,
    pub rings: RingSpec,
    /// Facade passes; none unless listed.
    #[serde(default)]
    pub facades: Vec<FacadePass>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RingSpec {
    /// From the outline to the ring: 5 to 200 m, and no farther than a level photo keeps the
    /// target GSD.
    pub standoff_m: f64,
    /// Of one ring's band of wall with the next, above 0 and below 1.
    pub vertical_overlap: f64,
    /// The top ring's gimbal toward the roof edge, −80 to −20.
    pub top_pitch_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FacadePass {
    /// The wall's two ends, on the outline.
    pub wall: [PlanPoint; 2],
    /// From the wall to the rows, as for rings.
    pub standoff_m: f64,
}

/// The passes of a capture of buildings, each pass's photos, and what judges their walls and
/// roofs.
pub(crate) struct StructurePlan {
    pub passes: Vec<CapturePass>,
    pub photos: Vec<Vec<Photo>>,
    pub judge: WallJudge,
}

/// The walls and roofs of the targets, and what the report needs of each pass.
pub(crate) struct WallJudge {
    walls: Vec<Walls>,
    report: Vec<Reported>,
    lens: Lens,
    targets: world_api::CaptureTargets,
}

/// One target, checked, on UTM-K.
struct Target {
    footprint: ValidPolygon,
    height_m: f64,
    rings: RingSpec,
    /// The ring, counter-clockwise, not closed.
    ring: Vec<Utmk>,
    facades: Vec<FacadeLine>,
}

struct FacadeLine {
    from: Utmk,
    to: Utmk,
    /// Toward the wall, degrees clockwise from north.
    nose_deg: f64,
    standoff_m: f64,
}

/// What the terrain says around one target.
struct Ground {
    /// The lowest and highest ground under the outline.
    base_lo: f64,
    base_hi: f64,
    /// The highest ceiling under the ring, and under each facade's rows.
    ring_ceiling: f64,
    facade_ceilings: Vec<f64>,
}

/// A building the clearance check keeps away from.
struct Obstacle {
    footprint: ValidPolygon,
    /// `INFINITY` when the data has no height for it.
    roof_amsl: f64,
    what: Value,
}

/// A waypoint in flight order, and the standoff of the pass it belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RoutePoint {
    at: Utmk,
    amsl: f64,
    standoff_m: f64,
    building: usize,
}

/// Photo spacing at one standoff: the wall one photo covers and how far apart photos are.
#[derive(Debug, Clone, Copy)]
struct Spacing {
    width_m: f64,
    band_m: f64,
    photo_distance_m: f64,
    speed_mps: Option<f64>,
}

/// How a pass's photos are spaced, and what they are for in the report.
struct Planned {
    pass: CapturePass,
    building: usize,
    standoff_m: f64,
    photo_distance_m: Option<f64>,
    front_overlap: f64,
    role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    Transit,
    Ring {
        ring: u32,
        band: (f64, f64),
        vertical_overlap: Option<f64>,
    },
    RoofRing,
    FacadeRow {
        vertical_overlap: Option<f64>,
    },
}

/// The profiles of a world capture, when they are all building rings.
pub(crate) fn structures<'a>(
    profiles: impl IntoIterator<Item = &'a super::world_capture::CaptureProfile>,
) -> Vec<&'a StructureCapture> {
    profiles
        .into_iter()
        .filter_map(|profile| match profile {
            super::world_capture::CaptureProfile::BuildingOrbit(capture) => Some(capture),
            _ => None,
        })
        .collect()
}

/// Plans the rings and facade passes of every building and checks their clearance. The intent's
/// camera, targets and trigger are already checked.
pub(crate) async fn plan_structures(
    terrain: &Terrain,
    data: &dyn BuildingData,
    intent: &WorldCaptureIntent,
    captures: &[&StructureCapture],
) -> Result<StructurePlan, PlanIssue> {
    let max_standoff = altitude_for_gsd(&intent.camera, intent.targets.gsd_m_per_px);
    let targets: Vec<Target> = captures
        .iter()
        .enumerate()
        .map(|(n, capture)| target(n, capture, &intent.camera, max_standoff))
        .collect::<Result<_, _>>()?;

    let everywhere: Vec<Utmk> = targets
        .iter()
        .flat_map(|t| {
            t.ring
                .iter()
                .copied()
                .chain(t.facades.iter().flat_map(|f| [f.from, f.to]))
        })
        .collect();
    let margin = targets
        .iter()
        .flat_map(|t| {
            std::iter::once(t.rings.standoff_m).chain(t.facades.iter().map(|f| f.standoff_m))
        })
        .fold(0.0, f64::max)
        + 1.0;
    let known = buildings_near(&everywhere, margin, data)
        .await
        .map_err(|error| {
            tracing::error!(?error, "building data for structure capture");
            clearance(json!({ "reason": "buildings_unknown" }))
        })?;
    if !known.complete {
        return Err(clearance(
            json!({ "reason": "buildings_unknown", "source": known.source }),
        ));
    }
    let mut roofs_m: Vec<f64> = targets.iter().map(|t| t.height_m).collect();
    let mut neighbours: Vec<(ValidPolygon, Option<f64>, BuildingSource)> = Vec::new();
    let data_buildings = known
        .buildings
        .into_iter()
        .map(|b| (b.footprint, Some(b.height.m), b.source))
        .chain(
            known
                .unknown_height
                .into_iter()
                .map(|b| (b.footprint, None, b.source)),
        );
    for (footprint, height, source) in data_buildings {
        let Ok(polygon) = polygon_of(&footprint) else {
            continue;
        };
        match targets
            .iter()
            .position(|t| same_outline(&t.footprint, &polygon))
        {
            // The request's height stands in for a height the data lacks.
            Some(n) => roofs_m[n] = roofs_m[n].max(height.unwrap_or(f64::NEG_INFINITY)),
            None => neighbours.push((polygon, height, source)),
        }
    }

    let grounds_of = read_grounds(terrain, &targets, &neighbours).await?;
    let (target_grounds, neighbour_roofs) = grounds_of;

    let safe = targets
        .iter()
        .zip(&target_grounds)
        .zip(&roofs_m)
        .map(|((t, g), roof_m)| top_ring(t, g).0.max(g.base_hi + roof_m + ROOF_CLEARANCE_M))
        .fold(f64::NEG_INFINITY, f64::max);
    let mut planned: Vec<Planned> = Vec::new();
    for (n, (t, ground)) in targets.iter().zip(&target_grounds).enumerate() {
        plan_target(
            n,
            t,
            ground,
            safe,
            &intent.camera,
            intent.trigger,
            &intent.targets,
            &mut planned,
        )?;
    }

    let items: usize = planned.iter().map(|p| p.pass.lines.len() + 4).sum();
    if items > MAX_MISSION_ITEMS {
        return Err(issue(
            PlanIssueCode::SurveyTooLarge,
            json!({ "count": items, "max": MAX_MISSION_ITEMS }),
        ));
    }

    let route = route(&planned);
    let mut obstacles: Vec<Obstacle> = targets
        .iter()
        .zip(&target_grounds)
        .zip(&roofs_m)
        .enumerate()
        .map(|(n, ((t, g), roof_m))| Obstacle {
            footprint: t.footprint.clone(),
            roof_amsl: g.base_hi + roof_m,
            what: json!({ "reason": "target", "target": n }),
        })
        .collect();
    obstacles.extend(neighbours.into_iter().zip(neighbour_roofs).map(
        |((footprint, height, source), roof)| Obstacle {
            footprint,
            roof_amsl: roof,
            what: match height {
                Some(_) => json!({ "reason": "neighbour", "neighbour": source }),
                None => json!({ "reason": "neighbour_height_unknown", "neighbour": source }),
            },
        },
    ));
    let ceilings = leg_ceilings(terrain, &route).await?;
    check_clearance(&route, &obstacles, &ceilings)?;

    let photos: Vec<Vec<Photo>> = planned.iter().map(pass_photos).collect();
    let judge = WallJudge {
        walls: targets
            .iter()
            .zip(&target_grounds)
            .map(|(t, g)| Walls::of(t, g))
            .collect(),
        report: planned
            .iter()
            .map(|p| Reported {
                building: p.building,
                front_overlap: p.front_overlap,
                role: p.role,
                ring_vertical_target: targets[p.building].rings.vertical_overlap,
            })
            .collect(),
        lens: Lens::new(&intent.camera, &intent.targets),
        targets: intent.targets,
    };
    Ok(StructurePlan {
        passes: planned.into_iter().map(|p| p.pass).collect(),
        photos,
        judge,
    })
}

fn clearance(params: Value) -> PlanIssue {
    issue(PlanIssueCode::StructureClearanceViolation, params)
}

fn polygon_of(footprint: &[PlanPoint]) -> Result<ValidPolygon, simi_geo::PolygonError> {
    ValidPolygon::from_ring(
        footprint
            .iter()
            .map(|p| LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            })
            .collect(),
    )
}

/// Whether a data building is the target itself: every point of each outline lies within
/// [`SAME_OUTLINE_M`] of the other's. A building around or beside the target is a neighbour.
fn same_outline(target: &ValidPolygon, data: &ValidPolygon) -> bool {
    let near = |from: &ValidPolygon, to: &ValidPolygon| {
        let ring = from.plane();
        ring.iter().zip(ring.iter().cycle().skip(1)).all(|(a, b)| {
            let steps = ((b.x - a.x).hypot(b.y - a.y) / SAME_OUTLINE_M)
                .ceil()
                .max(1.0);
            (0..steps as usize).all(|k| {
                let t = k as f64 / steps;
                let at = Utmk {
                    x: a.x + t * (b.x - a.x),
                    y: a.y + t * (b.y - a.y),
                };
                to.boundary_distance(at) <= SAME_OUTLINE_M
            })
        })
    };
    target.covers(centre(data.plane()))
        && data.covers(centre(target.plane()))
        && near(target, data)
        && near(data, target)
}

fn centre(ring: &[Utmk]) -> Utmk {
    crate::buildings::centroid(ring)
}

/// Checks one capture and lays out its ring and facade lines.
fn target(
    n: usize,
    capture: &StructureCapture,
    camera: &SurveyCamera,
    max_standoff: f64,
) -> Result<Target, PlanIssue> {
    let building = &capture.building;
    let footprint = polygon_of(&building.footprint).map_err(|_| {
        issue(
            PlanIssueCode::SurveyAreaInvalid,
            json!({ "reason": "building_footprint", "target": n }),
        )
    })?;
    let height_m = building.height.m;
    if !(height_m > 0.0 && height_m <= MAX_HEIGHT_M) {
        return Err(out_of_range("height_m", height_m, 0.0, MAX_HEIGHT_M));
    }
    let rings = capture.rings;
    standoff(rings.standoff_m, max_standoff)?;
    if !(rings.vertical_overlap > 0.0 && rings.vertical_overlap < 1.0) {
        return Err(out_of_range(
            "vertical_overlap",
            rings.vertical_overlap,
            0.0,
            1.0,
        ));
    }
    if !OBLIQUE_PITCH_DEG.contains(&rings.top_pitch_deg) {
        return Err(out_of_range(
            "top_pitch_deg",
            rings.top_pitch_deg,
            *OBLIQUE_PITCH_DEG.start(),
            *OBLIQUE_PITCH_DEG.end(),
        ));
    }
    let ring = ring_of(&footprint, rings.standoff_m);
    let facades = capture
        .facades
        .iter()
        .map(|facade| {
            standoff(facade.standoff_m, max_standoff)?;
            let extend = spacing(camera, facade.standoff_m, 0.0).width_m / 2.0;
            facade_line(&footprint, facade, extend)
        })
        .collect::<Result<_, _>>()?;
    Ok(Target {
        footprint,
        height_m,
        rings,
        ring,
        facades,
    })
}

fn standoff(value: f64, max_standoff: f64) -> Result<(), PlanIssue> {
    let max = STANDOFF_M.end().min(max_standoff);
    if (*STANDOFF_M.start()..=max).contains(&value) {
        Ok(())
    } else {
        Err(out_of_range("standoff_m", value, *STANDOFF_M.start(), max))
    }
}

/// The outline grown by `standoff_m`, counter-clockwise. The corners' chords never come inside
/// the standoff: the arc is drawn a little wider.
fn ring_of(footprint: &ValidPolygon, standoff_m: f64) -> Vec<Utmk> {
    let plane = footprint.plane();
    let origin = plane[0];
    let mut contour: Vec<[f64; 2]> = plane
        .iter()
        .map(|p| [p.x - origin.x, p.y - origin.y])
        .collect();
    if twice_area(&contour) < 0.0 {
        contour.reverse();
    }
    let radius = standoff_m / (CORNER_STEP_RAD / 2.0).cos();
    let style = OutlineStyle::new(radius).line_join(LineJoin::Round(CORNER_STEP_RAD));
    let shapes = vec![contour].outline(&style);
    let mut outer = shapes
        .into_iter()
        .flat_map(|shape| shape.into_iter().next())
        .max_by(|a, b| twice_area(a).abs().total_cmp(&twice_area(b).abs()))
        .expect("a valid polygon grows into one shape");
    if twice_area(&outer) < 0.0 {
        outer.reverse();
    }
    outer
        .into_iter()
        .map(|[x, y]| Utmk {
            x: x + origin.x,
            y: y + origin.y,
        })
        .collect()
}

fn twice_area(ring: &[[f64; 2]]) -> f64 {
    (0..ring.len())
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum()
}

/// The facade's row line: the wall moved out by its standoff and stretched half a photo each way.
fn facade_line(
    footprint: &ValidPolygon,
    facade: &FacadePass,
    extend: f64,
) -> Result<FacadeLine, PlanIssue> {
    let [a, b] = facade.wall.map(|p| {
        to_utmk(LonLat {
            lon: p.lon_deg,
            lat: p.lat_deg,
        })
    });
    for end in [a, b] {
        let off = footprint.boundary_distance(end);
        if off.is_nan() || off > WALL_ON_OUTLINE_M {
            return Err(out_of_range(
                "wall_off_outline_m",
                off,
                0.0,
                WALL_ON_OUTLINE_M,
            ));
        }
    }
    let length = (b.x - a.x).hypot(b.y - a.y);
    if length.is_nan() || length < MIN_WALL_M {
        return Err(out_of_range("wall_m", length, MIN_WALL_M, f64::MAX));
    }
    let t = ((b.x - a.x) / length, (b.y - a.y) / length);
    let left = (-t.1, t.0);
    let mid = Utmk {
        x: (a.x + b.x) / 2.0 + left.0 * 0.5,
        y: (a.y + b.y) / 2.0 + left.1 * 0.5,
    };
    let out = if footprint.covers(mid) {
        (-left.0, -left.1)
    } else {
        left
    };
    let s = facade.standoff_m;
    Ok(FacadeLine {
        from: Utmk {
            x: a.x + out.0 * s - t.0 * extend,
            y: a.y + out.1 * s - t.1 * extend,
        },
        to: Utmk {
            x: b.x + out.0 * s + t.0 * extend,
            y: b.y + out.1 * s + t.1 * extend,
        },
        nose_deg: bearing(-out.0, -out.1),
        standoff_m: s,
    })
}

/// Degrees clockwise from north, 0 to 360, never −0.
fn bearing(dx: f64, dy: f64) -> f64 {
    dx.atan2(dy).to_degrees().rem_euclid(360.0) + 0.0
}

/// The wall one level photo covers at `standoff_m`, and the photo distance for `front_overlap`.
fn spacing(camera: &SurveyCamera, standoff_m: f64, front_overlap: f64) -> Spacing {
    let width_m = standoff_m * camera.sensor_width_mm / camera.focal_length_mm;
    let band_m = standoff_m * camera.sensor_height_mm / camera.focal_length_mm;
    Spacing {
        width_m,
        band_m,
        photo_distance_m: width_m * (1.0 - front_overlap),
        speed_mps: None,
    }
}

/// The photo distance the trigger gives for `needed_m`, or the refusal of a camera too slow.
fn triggered(
    mut spacing: Spacing,
    trigger: CaptureTrigger,
    pass: usize,
) -> Result<Spacing, PlanIssue> {
    let needed_m = spacing.photo_distance_m;
    match trigger {
        CaptureTrigger::Distance { m } if needed_m < m => Err(issue(
            PlanIssueCode::CaptureTriggerTooFast,
            json!({ "pass": pass, "photo_distance_m": needed_m, "min_distance_m": m }),
        )),
        CaptureTrigger::Distance { .. } => Ok(spacing),
        CaptureTrigger::Time { s } => {
            let speed = (needed_m / s).min(MAX_SPEED_MPS);
            spacing.speed_mps = Some(speed);
            spacing.photo_distance_m = speed * s;
            Ok(spacing)
        }
    }
}

/// The middles of bands `band_m` tall covering `lo..hi`, each sharing at least `overlap` of
/// itself with the next, and the share they keep. One band covers a wall no taller than it.
fn bands(lo: f64, hi: f64, band_m: f64, overlap: f64) -> (Vec<f64>, Option<f64>) {
    let span = hi - lo;
    if span <= band_m {
        return (vec![lo + span / 2.0], None);
    }
    let step = band_m * (1.0 - overlap);
    let count = ((span - band_m) / step - 1e-9).ceil() as usize + 1;
    let step = (span - band_m) / (count - 1) as f64;
    (
        (0..count)
            .map(|k| lo + band_m / 2.0 + k as f64 * step)
            .collect(),
        Some(1.0 - step / band_m),
    )
}

/// The altitude a band's photo is taken from, over the ground's floor, and the gimbal pitch
/// that looks at the band's middle from `standoff_m` away.
fn looking_at(middle: f64, floor: f64, standoff_m: f64) -> (f64, f64) {
    let alt = middle.max(floor);
    let pitch = if alt > middle {
        -(alt - middle).atan2(standoff_m).to_degrees()
    } else {
        0.0
    };
    (alt, pitch)
}

fn amsl(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Amsl,
    }
}

fn transit(at: Utmk, alt: f64, pitch: f64, building: usize, standoff_m: f64) -> Planned {
    let point = plan_point(at);
    Planned {
        pass: CapturePass {
            view: PassView::Transit,
            alt: amsl(alt),
            gimbal_pitch_deg: pitch,
            photo: PhotoTrigger::Off,
            speed_mps: None,
            line_spacing_m: 0.0,
            lines: vec![CaptureLine {
                from: point,
                to: point,
                gimbal_yaw_deg: 0.0,
                nose_deg: None,
            }],
        },
        building,
        standoff_m,
        photo_distance_m: None,
        front_overlap: 1.0,
        role: Role::Transit,
    }
}

fn photo(trigger: CaptureTrigger, spacing: Spacing) -> PhotoTrigger {
    match trigger {
        CaptureTrigger::Distance { .. } => PhotoTrigger::Distance {
            m: spacing.photo_distance_m,
        },
        CaptureTrigger::Time { s } => PhotoTrigger::Time { s },
    }
}

/// The top ring's altitude and gimbal pitch: `top_pitch_deg` down to the roof edge from the
/// standoff, or steeper where the ground under the ring keeps it higher.
fn top_ring(t: &Target, ground: &Ground) -> (f64, f64) {
    let roof = ground.base_hi + t.height_m;
    let standoff_m = t.rings.standoff_m;
    let tilt = t.rings.top_pitch_deg.abs().to_radians();
    let alt = (roof + standoff_m * tilt.tan()).max(ground.ring_ceiling + MIN_AGL_M);
    (alt, -(alt - roof).atan2(standoff_m).to_degrees())
}

/// One target's passes in flight order: in at `safe` above the ring's start, the rings from the
/// lowest, out at `safe` above it, then each facade the same way.
#[expect(
    clippy::too_many_arguments,
    reason = "one target's whole planning context"
)]
fn plan_target(
    n: usize,
    t: &Target,
    ground: &Ground,
    safe: f64,
    camera: &SurveyCamera,
    trigger: CaptureTrigger,
    targets: &world_api::CaptureTargets,
    planned: &mut Vec<Planned>,
) -> Result<(), PlanIssue> {
    let building = u32::try_from(n).unwrap_or(u32::MAX);
    let roof = ground.base_hi + t.height_m;
    let standoff_m = t.rings.standoff_m;
    let ring_spacing = triggered(
        spacing(camera, standoff_m, targets.front_overlap),
        trigger,
        planned.len() + 1,
    )?;
    let floor = ground.ring_ceiling + MIN_AGL_M;
    let (middles, vertical_overlap) = bands(
        ground.base_lo,
        roof,
        ring_spacing.band_m,
        t.rings.vertical_overlap,
    );
    let (top_alt, top_pitch) = top_ring(t, ground);

    let lines: Vec<CaptureLine> = (0..t.ring.len())
        .map(|i| {
            let (a, b) = (t.ring[i], t.ring[(i + 1) % t.ring.len()]);
            CaptureLine {
                from: plan_point(a),
                to: plan_point(b),
                gimbal_yaw_deg: 0.0,
                nose_deg: Some(bearing(-(b.y - a.y), b.x - a.x)),
            }
        })
        .collect();
    let first_pitch = looking_at(middles[0], floor, standoff_m).1;
    planned.push(transit(t.ring[0], safe, first_pitch, n, standoff_m));
    let ring_pass = |view: PassView, alt: f64, pitch: f64| CapturePass {
        view,
        alt: amsl(alt),
        gimbal_pitch_deg: pitch,
        photo: photo(trigger, ring_spacing),
        speed_mps: ring_spacing.speed_mps,
        line_spacing_m: 0.0,
        lines: lines.clone(),
    };
    let front_overlap = 1.0 - ring_spacing.photo_distance_m / ring_spacing.width_m;
    for (k, middle) in middles.iter().enumerate() {
        let (alt, pitch) = looking_at(*middle, floor, standoff_m);
        let ring = u32::try_from(k).unwrap_or(u32::MAX);
        planned.push(Planned {
            pass: ring_pass(PassView::Ring { building, ring }, alt, pitch),
            building: n,
            standoff_m,
            photo_distance_m: Some(ring_spacing.photo_distance_m),
            front_overlap,
            role: Role::Ring {
                ring,
                band: (
                    middle - ring_spacing.band_m / 2.0,
                    middle + ring_spacing.band_m / 2.0,
                ),
                vertical_overlap,
            },
        });
    }
    planned.push(Planned {
        pass: ring_pass(PassView::RoofRing { building }, top_alt, top_pitch),
        building: n,
        standoff_m,
        photo_distance_m: Some(ring_spacing.photo_distance_m),
        front_overlap,
        role: Role::RoofRing,
    });
    if safe > top_alt {
        planned.push(transit(t.ring[0], safe, top_pitch, n, standoff_m));
    }

    for (f, (facade, ceiling)) in t.facades.iter().zip(&ground.facade_ceilings).enumerate() {
        let facade_index = u32::try_from(f).unwrap_or(u32::MAX);
        let row_spacing = triggered(
            spacing(camera, facade.standoff_m, targets.front_overlap),
            trigger,
            planned.len() + 1,
        )?;
        let floor = ceiling + MIN_AGL_M;
        let (middles, vertical_overlap) = bands(
            ground.base_lo,
            roof,
            row_spacing.band_m,
            t.rings.vertical_overlap,
        );
        let first_pitch = looking_at(middles[0], floor, facade.standoff_m).1;
        planned.push(transit(
            facade.from,
            safe,
            first_pitch,
            n,
            facade.standoff_m,
        ));
        let front_overlap = 1.0 - row_spacing.photo_distance_m / row_spacing.width_m;
        let mut last = facade.from;
        for (row, middle) in middles.iter().enumerate() {
            let (alt, pitch) = looking_at(*middle, floor, facade.standoff_m);
            let (from, to) = if row % 2 == 0 {
                (facade.from, facade.to)
            } else {
                (facade.to, facade.from)
            };
            last = to;
            planned.push(Planned {
                pass: CapturePass {
                    view: PassView::Facade {
                        building,
                        facade: facade_index,
                        row: u32::try_from(row).unwrap_or(u32::MAX),
                    },
                    alt: amsl(alt),
                    gimbal_pitch_deg: pitch,
                    photo: photo(trigger, row_spacing),
                    speed_mps: row_spacing.speed_mps,
                    line_spacing_m: 0.0,
                    lines: vec![CaptureLine {
                        from: plan_point(from),
                        to: plan_point(to),
                        gimbal_yaw_deg: 0.0,
                        nose_deg: Some(facade.nose_deg),
                    }],
                },
                building: n,
                standoff_m: facade.standoff_m,
                photo_distance_m: Some(row_spacing.photo_distance_m),
                front_overlap,
                role: Role::FacadeRow { vertical_overlap },
            });
        }
        let pitch = planned.last().map_or(0.0, |p| p.pass.gimbal_pitch_deg);
        planned.push(transit(last, safe, pitch, n, facade.standoff_m));
    }
    Ok(())
}

/// Every waypoint the passes fly, in order, a waypoint at the same place and height as the one
/// before it counted once.
fn route(planned: &[Planned]) -> Vec<RoutePoint> {
    let mut route: Vec<RoutePoint> = Vec::new();
    for p in planned {
        for line in &p.pass.lines {
            for point in [line.from, line.to] {
                let next = RoutePoint {
                    at: to_utmk(LonLat {
                        lon: point.lon_deg,
                        lat: point.lat_deg,
                    }),
                    amsl: p.pass.alt.m,
                    standoff_m: p.standoff_m,
                    building: p.building,
                };
                if route
                    .last()
                    .is_none_or(|last| last.at != next.at || last.amsl != next.amsl)
                {
                    route.push(next);
                }
            }
        }
    }
    route
}

/// The ground under each target and the roof of each neighbour, `INFINITY` when unknown.
async fn read_grounds(
    terrain: &Terrain,
    targets: &[Target],
    neighbours: &[(ValidPolygon, Option<f64>, BuildingSource)],
) -> Result<(Vec<Ground>, Vec<f64>), PlanIssue> {
    let mut points: Vec<Utmk> = Vec::new();
    for t in targets {
        points.extend(t.footprint.plane().iter().copied());
        points.push(centre(t.footprint.plane()));
    }
    let heights = grounds(terrain, points).await?;
    let mut at = 0;
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        let count = t.footprint.plane().len() + 1;
        let under = &heights[at..at + count];
        at += count;
        let mut closed = t.ring.clone();
        closed.push(t.ring[0]);
        let ring_ceiling = highest_ceiling(terrain, &closed).await?;
        let mut facade_ceilings = Vec::with_capacity(t.facades.len());
        for facade in &t.facades {
            facade_ceilings.push(highest_ceiling(terrain, &[facade.from, facade.to]).await?);
        }
        out.push(Ground {
            base_lo: under.iter().copied().fold(f64::INFINITY, f64::min),
            base_hi: under.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            ring_ceiling,
            facade_ceilings,
        });
    }

    let mut roofs = Vec::with_capacity(neighbours.len());
    let lonlats: Vec<LonLat> = neighbours
        .iter()
        .flat_map(|(footprint, ..)| footprint.ring().iter().copied())
        .collect();
    let elevations = terrain.elevations(&lonlats).await.unwrap_or_else(|_| {
        vec![
            Elevation::Unknown {
                reason: crate::terrain::UnknownElevation::Offline
            };
            lonlats.len()
        ]
    });
    let mut at = 0;
    for (footprint, height, _) in neighbours {
        let count = footprint.ring().len();
        let under = &elevations[at..at + count];
        at += count;
        let base: Option<f64> = under.iter().try_fold(f64::NEG_INFINITY, |hi, e| match e {
            Elevation::Known { amsl_m, .. } => Some(hi.max(*amsl_m)),
            Elevation::Unknown { .. } => None,
        });
        roofs.push(match (base, height) {
            (Some(base), Some(height)) => base + height,
            _ => f64::INFINITY,
        });
    }
    Ok((out, roofs))
}

fn terrain_unknown(reason: &Value, at: Option<LonLat>) -> PlanIssue {
    let mut params = json!({ "reason": reason });
    if let Some(at) = at {
        params["point"] = json!(PlanPoint {
            lat_deg: at.lat,
            lon_deg: at.lon,
        });
    }
    issue(PlanIssueCode::TerrainUnknown, params)
}

fn refusal(refusal: TerrainRefusal) -> PlanIssue {
    terrain_unknown(
        &match refusal {
            TerrainRefusal::TooManyTiles { .. } => json!("area_too_large"),
            TerrainRefusal::PathTooLong { .. } => json!("path_too_long"),
        },
        None,
    )
}

/// The ceiling of each stretch between consecutive points.
async fn ceilings(terrain: &Terrain, points: &[Utmk]) -> Result<Vec<f64>, PlanIssue> {
    let lonlats: Vec<LonLat> = points.iter().map(|p| simi_geo::from_utmk(*p)).collect();
    let profile = terrain
        .path(&lonlats, PATH_SPACING_M)
        .await
        .map_err(refusal)?;
    profile
        .legs
        .iter()
        .zip(lonlats.windows(2))
        .map(|(leg, ends)| match leg.ceiling {
            Elevation::Known { amsl_m, .. } => Ok(amsl_m),
            Elevation::Unknown { reason } => Err(terrain_unknown(&json!(reason), Some(ends[0]))),
        })
        .collect()
}

async fn highest_ceiling(terrain: &Terrain, points: &[Utmk]) -> Result<f64, PlanIssue> {
    Ok(ceilings(terrain, points)
        .await?
        .into_iter()
        .fold(f64::NEG_INFINITY, f64::max))
}

async fn leg_ceilings(terrain: &Terrain, route: &[RoutePoint]) -> Result<Vec<f64>, PlanIssue> {
    let points: Vec<Utmk> = route.iter().map(|p| p.at).collect();
    if points.len() < 2 {
        return Ok(Vec::new());
    }
    ceilings(terrain, &points).await
}

/// Judges a route of points above sea level the way building rings are judged: every stretch
/// keeps [`MIN_AGL_M`] over the terrain's ceiling, and stays [`STANDOFF_M`]'s least standoff away
/// from every building the data names below its roof plus [`ROOF_CLEARANCE_M`]. Refused with
/// [`PlanIssueCode::StructureClearanceViolation`]: `reason` `terrain`, `neighbour`,
/// `neighbour_height_unknown`, or `buildings_unknown` when the data cannot name every building
/// around the route (G4-34).
pub(crate) async fn route_clearance(
    terrain: &Terrain,
    data: &dyn BuildingData,
    route: &[(Utmk, f64)],
) -> Result<(), PlanIssue> {
    let standoff_m = *STANDOFF_M.start();
    let points: Vec<Utmk> = route.iter().map(|(at, _)| *at).collect();
    let known = buildings_near(&points, standoff_m + 1.0, data)
        .await
        .map_err(|error| {
            tracing::error!(?error, "building data for a route");
            clearance(json!({ "reason": "buildings_unknown" }))
        })?;
    if !known.complete {
        return Err(clearance(
            json!({ "reason": "buildings_unknown", "source": known.source }),
        ));
    }
    let neighbours: Vec<(ValidPolygon, Option<f64>, BuildingSource)> = known
        .buildings
        .into_iter()
        .map(|b| (b.footprint, Some(b.height.m), b.source))
        .chain(
            known
                .unknown_height
                .into_iter()
                .map(|b| (b.footprint, None, b.source)),
        )
        .filter_map(|(footprint, height, source)| {
            Some((polygon_of(&footprint).ok()?, height, source))
        })
        .collect();
    let (_, roofs) = read_grounds(terrain, &[], &neighbours).await?;
    let obstacles: Vec<Obstacle> = neighbours
        .into_iter()
        .zip(roofs)
        .map(|((footprint, height, source), roof_amsl)| Obstacle {
            footprint,
            roof_amsl,
            what: match height {
                Some(_) => json!({ "reason": "neighbour", "neighbour": source }),
                None => json!({ "reason": "neighbour_height_unknown", "neighbour": source }),
            },
        })
        .collect();
    let route: Vec<RoutePoint> = route
        .iter()
        .map(|&(at, amsl)| RoutePoint {
            at,
            amsl,
            standoff_m,
            building: 0,
        })
        .collect();
    let ceilings = leg_ceilings(terrain, &route).await?;
    check_clearance(&route, &obstacles, &ceilings)
}

/// Refuses the first stretch that comes inside a standoff below a roof, or too near the terrain.
fn check_clearance(
    route: &[RoutePoint],
    obstacles: &[Obstacle],
    ceilings: &[f64],
) -> Result<(), PlanIssue> {
    for (n, pair) in route.windows(2).enumerate() {
        let (a, b) = (pair[0], pair[1]);
        let low = a.amsl.min(b.amsl);
        let above_ceiling = low - ceilings[n];
        if above_ceiling < MIN_AGL_M - CLEARANCE_TOLERANCE_M {
            return Err(clearance(json!({
                "reason": "terrain", "target": b.building, "point": plan_point(b.at),
                "clearance_m": above_ceiling, "min_m": MIN_AGL_M,
            })));
        }
        let height_at = |t: f64| a.amsl + t * (b.amsl - a.amsl);
        let required = b.standoff_m - CLEARANCE_TOLERANCE_M;
        for obstacle in obstacles {
            let spans = obstacle
                .footprint
                .near_spans(a.at, b.at, required)
                .union(&obstacle.footprint.inside_spans(a.at, b.at));
            let below = spans.intervals().iter().find(|(t0, t1)| {
                height_at(*t0).min(height_at(*t1)) < obstacle.roof_amsl + ROOF_CLEARANCE_M
            });
            if let Some((t0, _)) = below {
                let point = Utmk {
                    x: a.at.x + t0 * (b.at.x - a.at.x),
                    y: a.at.y + t0 * (b.at.y - a.at.y),
                };
                let mut params = obstacle.what.clone();
                params["capture"] = json!(b.building);
                params["point"] = json!(plan_point(point));
                params["standoff_m"] = json!(b.standoff_m);
                return Err(clearance(params));
            }
        }
    }
    Ok(())
}

/// Where a pass photographs: one photo distance after it starts, then every photo distance along
/// its lines until the last ends. The camera faces the nose.
fn pass_photos(planned: &Planned) -> Vec<Photo> {
    let Some(step) = planned.photo_distance_m else {
        return Vec::new();
    };
    let pass = &planned.pass;
    let mut photos = Vec::new();
    let mut walked = 0.0;
    let mut next_at = step;
    for line in &pass.lines {
        let [a, b] = [line.from, line.to].map(|p| {
            to_utmk(LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            })
        });
        let length = (b.x - a.x).hypot(b.y - a.y);
        if length == 0.0 {
            continue;
        }
        let heading = line
            .nose_deg
            .unwrap_or_else(|| bearing(b.x - a.x, b.y - a.y))
            + line.gimbal_yaw_deg;
        while next_at <= walked + length + 1e-9 {
            let t = (next_at - walked) / length;
            photos.push(Photo {
                at: Utmk {
                    x: a.x + t * (b.x - a.x),
                    y: a.y + t * (b.y - a.y),
                },
                amsl_m: pass.alt.m,
                heading_deg: heading.rem_euclid(360.0),
                pitch_deg: pass.gimbal_pitch_deg,
                profile: ProfileTag::BuildingOrbit,
            });
            next_at += step;
        }
        walked += length;
    }
    photos
}

/// One target's wall and roof samples.
struct Walls {
    /// Position, height above sea level, and the outward normal.
    samples: Vec<(Utmk, f64, [f64; 2])>,
    roof: QualityGrid,
}

impl Walls {
    fn of(t: &Target, g: &Ground) -> Walls {
        let mut plane: Vec<Utmk> = t.footprint.plane().to_vec();
        let ccw: Vec<[f64; 2]> = plane
            .iter()
            .map(|p| [p.x - plane[0].x, p.y - plane[0].y])
            .collect();
        if twice_area(&ccw) < 0.0 {
            plane.reverse();
        }
        let perimeter: f64 = (0..plane.len())
            .map(|i| {
                let (a, b) = (plane[i], plane[(i + 1) % plane.len()]);
                (b.x - a.x).hypot(b.y - a.y)
            })
            .sum();
        let roof = g.base_hi + t.height_m;
        let across = (perimeter / WALL_SAMPLES_AROUND).max(MIN_SAMPLE_M);
        let rise = roof - g.base_lo;
        let up = (rise / WALL_SAMPLES_UP).max(MIN_SAMPLE_M);
        let levels = (rise / up).ceil().max(1.0) as usize;
        let mut samples = Vec::new();
        for i in 0..plane.len() {
            let (a, b) = (plane[i], plane[(i + 1) % plane.len()]);
            let length = (b.x - a.x).hypot(b.y - a.y);
            if length == 0.0 {
                continue;
            }
            let normal = [(b.y - a.y) / length, -(b.x - a.x) / length];
            let count = (length / across).ceil().max(1.0) as usize;
            for k in 0..count {
                let s = (k as f64 + 0.5) / count as f64;
                let at = Utmk {
                    x: a.x + s * (b.x - a.x),
                    y: a.y + s * (b.y - a.y),
                };
                for level in 0..levels {
                    let z = g.base_lo + (level as f64 + 0.5) * rise / levels as f64;
                    samples.push((at, z, normal));
                }
            }
        }
        let grid = QualityGrid::over(&t.footprint);
        let len = grid.len();
        Walls {
            samples,
            roof: grid.with_ground(vec![roof; len]),
        }
    }

    /// For each wall sample, the photos of `photos` that see it and the finest GSD it gets.
    fn views<'a>(
        &self,
        photos: impl Iterator<Item = &'a Photo> + Clone,
        lens: &Lens,
    ) -> (Vec<u32>, Vec<f64>) {
        let mut views = vec![0u32; self.samples.len()];
        let mut finest = vec![f64::INFINITY; self.samples.len()];
        for photo in photos {
            for (i, (at, z, normal)) in self.samples.iter().enumerate() {
                let d = [at.x - photo.at.x, at.y - photo.at.y, z - photo.amsl_m];
                if d[0] * normal[0] + d[1] * normal[1] >= 0.0 {
                    continue;
                }
                if d[0].abs() > lens.range_max || d[1].abs() > lens.range_max {
                    continue;
                }
                if let Some(gsd) = lens.gsd_at(photo, d) {
                    views[i] += 1;
                    finest[i] = finest[i].min(gsd);
                }
            }
        }
        (views, finest)
    }
}

/// What the report needs of one pass.
struct Reported {
    building: usize,
    front_overlap: f64,
    role: Role,
    ring_vertical_target: f64,
}

impl WallJudge {
    /// The roof and wall report of `own`, each pass's photos as flown, and `others`, the photos of
    /// the other profiles. `profiles` are every profile the capture flies.
    pub(crate) fn assess(
        &self,
        own: &[Vec<Photo>],
        others: &[Photo],
        profiles: &[ProfileTag],
    ) -> CaptureQuality {
        let (report, lens, targets) = (&self.report, &self.lens, &self.targets);
        let every: Vec<Photo> = own.iter().flatten().chain(others).copied().collect();
        let mut wall_views = Vec::new();
        let mut wall_finest = Vec::new();
        let mut wall_profiles = Vec::new();
        let mut roof_views = Vec::new();
        let mut roof_finest = Vec::new();
        let mut roof_profiles = Vec::new();
        let mut rings = Vec::new();
        let mut meets = true;
        for (b, w) in self.walls.iter().enumerate() {
            let Seen {
                views,
                finest,
                profiles: by_profile,
            } = seen_by(w.samples.len(), &every, profiles, |photos| {
                w.views(photos.iter(), lens)
            });
            let roof = seen_by(w.roof.len(), &every, profiles, |photos| {
                super::capture_quality::views(&w.roof, photos, lens)
            });
            roof_views.extend(roof.views);
            roof_finest.extend(roof.finest);
            add_up(&mut roof_profiles, roof.profiles);
            add_up(&mut wall_profiles, by_profile);
            for (pass, own) in own.iter().enumerate() {
                let r = &report[pass];
                let Role::Ring {
                    ring,
                    band,
                    vertical_overlap,
                } = r.role
                else {
                    continue;
                };
                if r.building != b {
                    continue;
                }
                let in_band: Vec<usize> = (0..w.samples.len())
                    .filter(|&i| (band.0..=band.1).contains(&w.samples[i].1))
                    .collect();
                let (_, own_finest) = w.views(own.iter(), lens);
                let band_finest: Vec<f64> = in_band.iter().map(|&i| own_finest[i]).collect();
                let gsd_m_per_px = spread(&band_finest);
                let min_views = in_band.iter().map(|&i| views[i]).min().unwrap_or(0);
                meets &= gsd_m_per_px.is_some_and(|(_, median, _)| median <= targets.gsd_m_per_px)
                    && vertical_overlap
                        .is_none_or(|o| o >= r.ring_vertical_target - OVERLAP_TOLERANCE);
                rings.push(RingStat {
                    building: u32::try_from(b).unwrap_or(u32::MAX),
                    ring,
                    gsd_m_per_px,
                    front_overlap: r.front_overlap,
                    vertical_overlap,
                    min_views,
                });
            }
            wall_views.extend(views);
            wall_finest.extend(finest);
        }
        let lowest = |pick: &dyn Fn(&Reported) -> Option<f64>, none: f64| {
            report
                .iter()
                .filter_map(pick)
                .min_by(f64::total_cmp)
                .unwrap_or(none)
        };
        let wall_front = lowest(
            &|r| {
                matches!(r.role, Role::Ring { .. } | Role::FacadeRow { .. })
                    .then_some(r.front_overlap)
            },
            0.0,
        );
        let wall_side = lowest(
            &|r| match r.role {
                Role::Ring {
                    vertical_overlap, ..
                }
                | Role::FacadeRow { vertical_overlap } => vertical_overlap,
                _ => None,
            },
            1.0,
        );
        let roof_front = lowest(
            &|r| (r.role == Role::RoofRing).then_some(r.front_overlap),
            0.0,
        );
        let facade = SurfaceStat {
            kind: SurfaceKind::Facade,
            gsd_m_per_px: spread(&wall_finest),
            front_overlap: wall_front,
            side_overlap: wall_side,
            min_views: wall_views.iter().copied().min().unwrap_or(0),
            profiles: wall_profiles,
        };
        meets &= facade.min_views >= u32::from(targets.min_views)
            && wall_front >= targets.front_overlap - OVERLAP_TOLERANCE;
        CaptureQuality {
            surfaces: vec![
                SurfaceStat {
                    kind: SurfaceKind::Roof,
                    gsd_m_per_px: spread(&roof_finest),
                    front_overlap: roof_front,
                    side_overlap: 0.0,
                    min_views: roof_views.iter().copied().min().unwrap_or(0),
                    profiles: roof_profiles,
                },
                facade,
            ],
            gaps: Vec::new(),
            expected_photos: u32::try_from(every.len()).unwrap_or(u32::MAX),
            meets_targets: meets,
            rings,
        }
    }
}

/// Adds one building's tallies to the capture's, profile by profile.
fn add_up(total: &mut Vec<ProfileViews>, building: Vec<ProfileViews>) {
    if total.is_empty() {
        *total = building;
        return;
    }
    for (sum, more) in total.iter_mut().zip(building) {
        sum.samples_seen = sum.samples_seen.saturating_add(more.samples_seen);
        sum.views = sum.views.saturating_add(more.views);
    }
}
