//! `RtlLeavesFence`: every straight return judged against every fence that can turn on (G4-37,
//! spec appendix C-7).
//!
//! Prepare builds a [`ReturnFences`] from the values it read and the fence items: the stage's
//! planned fence, or the vehicle's own, downloaded. Only [`fence_model`]'s allowlist makes a
//! model; every case it does not cover is [`Unjudged`] and keeps `rtl_fence_not_judged`.
//!
//! A return starts anywhere on a flown leg and goes straight to a target, so the returns of one
//! leg toward one target sweep the triangle of the leg's ends and the target. Each triangle must
//! stay inside the legal area, the inclusions combined as the firmware combines them less the
//! exclusions, by [`RTL_FENCE_MARGIN_M`]; home-centred limits are judged at its corners, which
//! hold its farthest points. Geometry is in metres east and north of home on the equirectangular
//! projection at home, which is affine in latitude and longitude, so the firmware's planar polygon
//! test holds in it.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::single::SingleFloatOverlay;
use ops_api::Sysid;
use serde_json::json;
use simi_mavlink::fence_codec::MIN_FENCE_VERTICES;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd};
use simi_mavlink::{FenceKind, FencePolygon, Firmware, FirmwareVersion, Vertex, WireItem};

use crate::flight::{Flight, Place, Step};
use crate::plan::{FenceAction, PlanPoint, SafetyProfile, StepRef};
use crate::terrain_follow::{Followed, HomeSource};
use crate::validate::{PlanIssue, PlanIssueCode};

use super::params::{AP_FENCE_POLYGON_BIT, Layout, int_of};
use super::rtl::MAX_RETURN_LINES;
use super::{ReadSet, ReturnTarget, SafetyPlan, SafetyVehicle, SafetyWarning, TargetKind, judge};

/// The band a return keeps from every fence: the A-6 breach-clear band and the G2-17 upload band,
/// for GNSS and path tracking.
pub const RTL_FENCE_MARGIN_M: f64 = 3.0;
/// The most edges the legal area may have after the boolean operations. A fence another tool
/// stored beyond ArduPilot's 60 items still fits.
pub const MAX_FENCE_EDGES: usize = 1_000;
/// The most edges the fence items may have before the boolean operations, which bounds their work.
const MAX_ITEM_EDGES: usize = 10 * MAX_FENCE_EDGES;
/// A circle item as a polygon: the sagitta is 0.12 % of the radius.
const CIRCLE_SIDES: usize = 64;
const EARTH_RADIUS_M: f64 = 6_371_008.8;
const M_PER_DEG: f64 = EARTH_RADIUS_M * PI / 180.0;

/// ArduPilot `FENCE_TYPE` bits a return can breach (H1). The altitude bit caps the return
/// instead (L4a).
const AP_CIRCLE_BIT: i64 = 0b0010;
const AP_FLOOR_BIT: i64 = 0b1000;
const AP_RETURN_BITS: i64 = 0b1110;
/// ArduCopter `FENCE_ACTION` that end a return: RTL or land, land, SmartRTL or RTL or land, brake
/// or land, SmartRTL or land.
const AP_BREACH_ACTIONS: [i64; 5] = [1, 2, 3, 4, 5];
/// ArduPilot `FENCE_OPTIONS` bit1: inclusions are united, from 4.6.
const AP_UNION_BIT: i64 = 0b10;
/// ArduPilot 4.7 `FENCE_ALT_MIN_TP` above home, the frame the floor is judged in.
const AP_FLOOR_ABOVE_HOME: i64 = 1;
/// PX4 `GF_ACTION` that only report a breach (H3), and those that end a return: hold, return,
/// terminate, land.
const PX4_REPORT_ACTIONS: [i64; 2] = [0, 1];
const PX4_BREACH_ACTIONS: [i64; 4] = [2, 3, 4, 5];

const V4_6: FirmwareVersion = FirmwareVersion {
    major: 4,
    minor: 6,
    patch: 0,
};
const V4_7: FirmwareVersion = FirmwareVersion {
    major: 4,
    minor: 7,
    patch: 0,
};

/// One fence item set as the vehicle stores it, or as an upload of the planned fences leaves it.
#[derive(Debug, Clone, PartialEq)]
pub struct FenceSet {
    pub shapes: Result<Vec<FenceShape>, UnknownFenceItems>,
    pub hash: FenceHash,
}

/// The 64-character lowercase hex of the G2-17 `SetHash` of a fence item set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FenceHash(String);

impl FenceHash {
    pub fn parse(hex: &str) -> Option<FenceHash> {
        let valid = hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        valid.then(|| FenceHash(hex.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FenceShape {
    Polygon(FencePolygon),
    Circle {
        kind: FenceKind,
        centre: Vertex,
        radius_m: f32,
    },
}

/// The wire holds an item that is neither a vertex of a whole polygon nor a circle.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownFenceItems;

/// What can cut a return of the mission, as prepare found it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReturnFences {
    /// No fence can act on a return.
    Never,
    Judgeable(FenceModel),
    Unjudgeable(Unjudged),
}

/// Every fence that can act on a return, in the firmware's own terms.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FenceModel {
    pub radius: Option<Radius>,
    pub area: Option<Area>,
    pub floor: Option<Floor>,
    /// PX4 `GF_MAX_VER_DIST`, above home.
    pub ceiling_m: Option<f64>,
}

/// A horizontal distance limit around home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Radius {
    pub m: f64,
    pub kind: RadiusKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RadiusKind {
    /// ArduPilot `FENCE_RADIUS`.
    Circle,
    /// PX4 `GF_MAX_HOR_DIST`.
    MaxDistance,
}

/// Inclusion and exclusion polygons and circle items.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Area {
    pub shapes: Vec<FenceShape>,
    /// Inclusions are united (ArduPilot 4.6+ `FENCE_OPTIONS` bit1), otherwise intersected.
    pub union: bool,
}

/// ArduPilot's minimum altitude fence, above home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Floor {
    pub alt_min_m: f64,
    /// The lowest a return goes with the floor on: the `RTL_ALT_FINAL` hover (4.6+), or the
    /// ground it lands on (4.5).
    pub lowest_m: f64,
    /// The lowest is the ground at home, so a return to any other target is not judged.
    pub home_only: bool,
}

/// Why a fence that can act is not judged. Each keeps `rtl_fence_not_judged`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Unjudged {
    VehicleFenceUnreadable,
    UnknownFenceItems,
    UnknownAction {
        value: i64,
    },
    FloorFrame {
        value: i64,
    },
    /// A 4.5 landing away from home descends through the floor onto ground not known here.
    FloorGroundUnknown,
    /// A parameter the model needs was not read.
    ParamMissing {
        name: &'static str,
    },
    HomeUnknown,
    /// A step whose path is not a straight leg: an unknown command or an orbit.
    PathUnknown,
    FenceTooLarge,
    TooManyReturns,
}

/// The fence shapes of a downloaded fence item set: polygon vertex runs as G2-17 writes them, and
/// circle items with the radius in param1.
pub fn read_shapes(wire: &[MISSION_ITEM_INT_DATA]) -> Result<Vec<FenceShape>, UnknownFenceItems> {
    use MavCmd::*;
    let mut shapes = Vec::new();
    let mut rest = wire;
    while let Some(first) = rest.first() {
        let centre = Vertex {
            lat_e7: first.x,
            lon_e7: first.y,
        };
        let circle = |kind| {
            let radius_m = first.param1;
            (radius_m.is_finite() && radius_m > 0.0)
                .then_some(FenceShape::Circle {
                    kind,
                    centre,
                    radius_m,
                })
                .ok_or(UnknownFenceItems)
        };
        let (shape, len) = match first.command {
            MAV_CMD_NAV_FENCE_CIRCLE_INCLUSION => (circle(FenceKind::Inclusion)?, 1),
            MAV_CMD_NAV_FENCE_CIRCLE_EXCLUSION => (circle(FenceKind::Exclusion)?, 1),
            MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION
            | MAV_CMD_NAV_FENCE_POLYGON_VERTEX_EXCLUSION => {
                let kind = if first.command == MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION {
                    FenceKind::Inclusion
                } else {
                    FenceKind::Exclusion
                };
                let count = first.param1;
                let whole = count.fract() == 0.0 && count >= MIN_FENCE_VERTICES as f32;
                let run = rest
                    .get(..count as usize)
                    .filter(|_| whole)
                    .ok_or(UnknownFenceItems)?;
                if run
                    .iter()
                    .any(|item| item.command != first.command || item.param1 != count)
                {
                    return Err(UnknownFenceItems);
                }
                let vertices = run
                    .iter()
                    .map(|item| Vertex {
                        lat_e7: item.x,
                        lon_e7: item.y,
                    })
                    .collect();
                (
                    FenceShape::Polygon(FencePolygon { kind, vertices }),
                    run.len(),
                )
            }
            _ => return Err(UnknownFenceItems),
        };
        shapes.push(shape);
        rest = &rest[len..];
    }
    Ok(shapes)
}

/// What prepare reads to model the fences, besides the fence items.
pub(crate) struct FenceInputs<'a> {
    pub firmware: Firmware,
    pub version: FirmwareVersion,
    pub layout: &'a Layout,
    pub read: &'a ReadSet,
    pub profile: &'a SafetyProfile,
}

/// How a fence that can act on a return depends on the fence items.
enum Acts {
    Yes,
    /// PX4 with no stage and no distance limit: only a fence the vehicle holds can (H4).
    IfOnboardItems,
}

/// The fences that can act on a mission's returns, and the hash of the fence items judged when
/// they were downloaded. `planned` is the stage's fence; without one, the vehicle's is downloaded
/// once when it can act.
pub(crate) async fn return_fences(
    vehicle: &dyn SafetyVehicle,
    sysid: Sysid,
    inputs: &FenceInputs<'_>,
    planned: Option<&FenceSet>,
) -> (ReturnFences, Option<FenceHash>) {
    let parts = match fence_model(inputs, planned.is_some()) {
        Ok(Some(parts)) => parts,
        Ok(None) => return (ReturnFences::Never, None),
        Err(unjudged) => return (ReturnFences::Unjudgeable(unjudged), None),
    };
    let (shapes, judged) = match (planned, parts.items) {
        (Some(set), _) => (Some(set.shapes.clone()), None),
        (None, false) => (None, None),
        (None, true) => match vehicle.download_fence(sysid).await {
            Ok(set) => (Some(set.shapes), Some(set.hash)),
            Err(_) => {
                let unjudged = Unjudged::VehicleFenceUnreadable;
                return (ReturnFences::Unjudgeable(unjudged), None);
            }
        },
    };
    let area = match shapes {
        None => None,
        Some(Err(UnknownFenceItems)) => {
            return (
                ReturnFences::Unjudgeable(Unjudged::UnknownFenceItems),
                judged,
            );
        }
        // A stage counts as a polygon fence even before it holds a shape.
        Some(Ok(shapes)) if shapes.is_empty() && planned.is_none() => None,
        Some(Ok(shapes)) => Some(Area {
            shapes,
            union: parts.union,
        }),
    };
    if area.is_none() && matches!(parts.acts, Acts::IfOnboardItems) {
        return (ReturnFences::Never, judged);
    }
    let model = FenceModel {
        radius: parts.radius,
        area,
        floor: parts.floor,
        ceiling_m: parts.ceiling_m,
    };
    (ReturnFences::Judgeable(model), judged)
}

/// The model's parts that the parameters give, and whether the fence items act.
struct Parts {
    acts: Acts,
    /// The polygon and circle items act.
    items: bool,
    union: bool,
    radius: Option<Radius>,
    floor: Option<Floor>,
    ceiling_m: Option<f64>,
}

/// The allowlist: `Ok(None)` when no fence can act on a return, `Err` for a case the model does
/// not cover.
fn fence_model(inputs: &FenceInputs<'_>, staged: bool) -> Result<Option<Parts>, Unjudged> {
    let read = inputs.read;
    let profile = inputs.profile;
    let int = |name| int_of(read, name);
    let real = |name: &str| read.value(name).map(judge::number);
    let missing = |name| Unjudged::ParamMissing { name };
    let breach_action =
        |name: &'static str, never: &[i64], acting: &[i64]| match profile.fence_action {
            Some(action) => Ok(action != FenceAction::Report),
            None => match int(name) {
                Some(value) if never.contains(&value) => Ok(false),
                Some(value) if acting.contains(&value) => Ok(true),
                Some(value) => Err(Unjudged::UnknownAction { value }),
                None => Err(missing(name)),
            },
        };
    match inputs.firmware {
        Firmware::ArduPilot => {
            if judge::fence_stays_off(read, profile) {
                return Ok(None);
            }
            let stage_polygon = if staged {
                i64::from(AP_FENCE_POLYGON_BIT)
            } else {
                0
            };
            let bits = int("FENCE_TYPE").ok_or(missing("FENCE_TYPE"))? | stage_polygon;
            if bits & AP_RETURN_BITS == 0
                || !breach_action("FENCE_ACTION", &[0], &AP_BREACH_ACTIONS)?
            {
                return Ok(None);
            }
            let radius = if bits & AP_CIRCLE_BIT != 0 {
                let m = real("FENCE_RADIUS").ok_or(missing("FENCE_RADIUS"))?;
                Some(Radius {
                    m,
                    kind: RadiusKind::Circle,
                })
            } else {
                None
            };
            let floor = if bits & AP_FLOOR_BIT != 0 {
                ardupilot_floor(inputs)?
            } else {
                None
            };
            Ok(Some(Parts {
                acts: Acts::Yes,
                items: bits & i64::from(AP_FENCE_POLYGON_BIT) != 0,
                union: inputs.version >= V4_6
                    && int("FENCE_OPTIONS").is_some_and(|bits| bits & AP_UNION_BIT != 0),
                radius,
                floor,
                ceiling_m: None,
            }))
        }
        Firmware::Px4 => {
            if !breach_action("GF_ACTION", &PX4_REPORT_ACTIONS, &PX4_BREACH_ACTIONS)? {
                return Ok(None);
            }
            // 0 or below, or not listed, is no limit.
            let limit = |name| real(name).filter(|limit| *limit > 0.0);
            let radius = limit("GF_MAX_HOR_DIST").map(|m| Radius {
                m,
                kind: RadiusKind::MaxDistance,
            });
            let ceiling_m = limit("GF_MAX_VER_DIST");
            let acts = if staged || radius.is_some() || ceiling_m.is_some() {
                Acts::Yes
            } else {
                Acts::IfOnboardItems
            };
            Ok(Some(Parts {
                acts,
                items: true,
                union: false,
                radius,
                floor: None,
                ceiling_m,
            }))
        }
    }
}

/// ArduCopter's floor during a return. 4.6 and 4.7 turn it off while landing, so it is met only
/// at the `RTL_ALT_FINAL` hover; 4.5 never does, so every landing descends through it.
fn ardupilot_floor(inputs: &FenceInputs<'_>) -> Result<Option<Floor>, Unjudged> {
    let read = inputs.read;
    let alt_min_m =
        read.value("FENCE_ALT_MIN")
            .map(judge::number)
            .ok_or(Unjudged::ParamMissing {
                name: "FENCE_ALT_MIN",
            })?;
    match int_of(read, "FENCE_ALT_MIN_TP") {
        Some(AP_FLOOR_ABOVE_HOME) => {}
        Some(value) => return Err(Unjudged::FloorFrame { value }),
        None if inputs.version >= V4_7 => {
            return Err(Unjudged::ParamMissing {
                name: "FENCE_ALT_MIN_TP",
            });
        }
        None => {}
    }
    if inputs.version < V4_6 {
        return Ok(Some(Floor {
            alt_min_m,
            lowest_m: 0.0,
            home_only: true,
        }));
    }
    let final_m = judge::rtl_alt_final_m(inputs.layout, read).ok_or(Unjudged::ParamMissing {
        name: "RTL_ALT_FINAL",
    })?;
    Ok((final_m > 0.0).then_some(Floor {
        alt_min_m,
        lowest_m: final_m,
        home_only: false,
    }))
}

/// Judges every return of `followed` against the fences `plan` holds. Inside every acting fence
/// drops `rtl_fence_not_judged` from `plan`; a return that leaves one is `rtl_leaves_fence`. A
/// case the model does not cover keeps the warning.
pub fn judge_return_fences(
    followed: &Followed,
    plan: &mut SafetyPlan,
) -> Result<(), Vec<PlanIssue>> {
    let ReturnFences::Judgeable(model) = &plan.fences else {
        return Ok(());
    };
    match judge(followed, &plan.effective.targets.candidates, model) {
        Verdict::Inside => {
            plan.warnings
                .retain(|warning| *warning != SafetyWarning::RtlFenceNotJudged);
            plan.fences_settled = true;
            Ok(())
        }
        Verdict::Unjudged(why) => {
            plan.fences = ReturnFences::Unjudgeable(why);
            Ok(())
        }
        Verdict::Leaves(issues) => Err(issues),
    }
}

enum Verdict {
    Inside,
    Unjudged(Unjudged),
    Leaves(Vec<PlanIssue>),
}

/// A point in metres east (`x`) and north (`y`) of home.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Xy {
    x: f64,
    y: f64,
}

/// The equirectangular projection at home.
struct Frame {
    home: PlanPoint,
    lon_scale: f64,
}

impl Frame {
    fn at(home: PlanPoint) -> Frame {
        Frame {
            home,
            lon_scale: home.lat_deg.to_radians().cos(),
        }
    }

    fn xy(&self, lat_deg: f64, lon_deg: f64) -> Xy {
        Xy {
            x: (lon_deg - self.home.lon_deg) * self.lon_scale * M_PER_DEG,
            y: (lat_deg - self.home.lat_deg) * M_PER_DEG,
        }
    }

    fn vertex(&self, vertex: Vertex) -> Xy {
        self.xy(
            f64::from(vertex.lat_e7) / 1e7,
            f64::from(vertex.lon_e7) / 1e7,
        )
    }

    fn item(&self, item: &WireItem) -> Xy {
        self.xy(f64::from(item.x) / 1e7, f64::from(item.y) / 1e7)
    }

    /// A circle item as a polygon, built at the centre's own longitude scale: inscribed for an
    /// inclusion and circumscribed for an exclusion, so it can only refuse more.
    fn circle(&self, kind: FenceKind, centre: Vertex, radius_m: f32) -> Vec<Xy> {
        let half_side = PI / CIRCLE_SIDES as f64;
        let radius_m = match kind {
            FenceKind::Inclusion => f64::from(radius_m),
            FenceKind::Exclusion => f64::from(radius_m) / half_side.cos(),
        };
        let lat = f64::from(centre.lat_e7) / 1e7;
        let lon = f64::from(centre.lon_e7) / 1e7;
        let lon_scale = lat.to_radians().cos();
        (0..CIRCLE_SIDES)
            .map(|k| {
                let angle = 2.0 * half_side * k as f64;
                let north_m = radius_m * angle.sin();
                let east_m = radius_m * angle.cos();
                self.xy(
                    lat + north_m / M_PER_DEG,
                    lon + east_m / (M_PER_DEG * lon_scale),
                )
            })
            .collect()
    }
}

/// Where returns may begin: a point, or every point of a flown leg from `a` to `b`.
struct Sweep {
    a: Xy,
    b: Xy,
    /// The higher end, above home.
    alt_m: f64,
    at: PlanPoint,
    /// The step the vehicle flies there. `None` for a rally point on its way home.
    step: Option<StepRef>,
}

struct Goal {
    at: Xy,
    plan_at: PlanPoint,
    name: String,
    return_alt_m: f64,
    home: bool,
}

/// One sweep toward one goal, its issues naming goal `named`.
struct Line {
    sweep: usize,
    goal: usize,
    named: usize,
}

fn judge(followed: &Followed, targets: &[ReturnTarget], model: &FenceModel) -> Verdict {
    if matches!(followed.home.source, HomeSource::PlannedTakeoff) {
        return Verdict::Unjudged(Unjudged::HomeUnknown);
    }
    let frame = Frame::at(followed.home.position);
    let Some(mut sweeps) = path_sweeps(followed, &frame) else {
        return Verdict::Unjudged(Unjudged::PathUnknown);
    };
    let goals: Vec<Goal> = targets
        .iter()
        .map(|target| {
            let (plan_at, name) = match target.kind {
                TargetKind::Home => (followed.home.position, "home".to_owned()),
                TargetKind::Rally { index } => (target.at, format!("rally[{index}]")),
                TargetKind::MissionLanding { step } => (target.at, format!("landing[{step}]")),
            };
            Goal {
                at: frame.xy(plan_at.lat_deg, plan_at.lon_deg),
                plan_at,
                name,
                return_alt_m: target.return_alt_m,
                home: target.kind == TargetKind::Home,
            }
        })
        .collect();

    let mut lines = Vec::new();
    for (goal, to) in goals.iter().enumerate() {
        for (sweep, from) in sweeps.iter().enumerate() {
            if from.a != to.at || from.b != to.at {
                lines.push(Line {
                    sweep,
                    goal,
                    named: goal,
                });
            }
        }
    }
    let home_goal = goals.iter().position(|goal| goal.home);
    for (named, target) in targets.iter().enumerate() {
        if let (TargetKind::Rally { .. }, Some(goal)) = (target.kind, home_goal) {
            let at = goals[named].at;
            sweeps.push(Sweep {
                a: at,
                b: at,
                alt_m: target.return_alt_m,
                at: goals[named].plan_at,
                step: None,
            });
            lines.push(Line {
                sweep: sweeps.len() - 1,
                goal,
                named,
            });
        }
    }
    if lines.len() > MAX_RETURN_LINES {
        return Verdict::Unjudged(Unjudged::TooManyReturns);
    }

    let mut unjudged = None;
    let legal = match &model.area {
        Some(area) => match Legal::of(area, &frame) {
            Ok(legal) => Some(legal),
            Err(why) => {
                unjudged = Some(why);
                None
            }
        },
        None => None,
    };
    let mut found: BTreeMap<(Option<StepRef>, usize, &'static str), PlanIssue> = BTreeMap::new();
    let mut leaves = |step: Option<&StepRef>, named: usize, fence: &'static str, at: PlanPoint| {
        found
            .entry((step.cloned(), named, fence))
            .or_insert_with(|| {
                let (slot, index) = match step {
                    Some(step) => (Some(step.slot.clone()), Some(step.index)),
                    None => (None, None),
                };
                let params = json!({ "point": at, "target": goals[named].name, "fence": fence });
                PlanIssue::new(PlanIssueCode::RtlLeavesFence, slot, index, params)
            });
    };
    for line in &lines {
        let sweep = &sweeps[line.sweep];
        let goal = &goals[line.goal];
        let corners = [sweep.a, sweep.b, goal.at];
        let step = sweep.step.as_ref();
        if let Some(radius) = model.radius {
            let farthest = corners.iter().map(|p| p.x.hypot(p.y)).fold(0.0, f64::max);
            if radius.m - farthest < RTL_FENCE_MARGIN_M {
                let fence = match radius.kind {
                    RadiusKind::Circle => "circle",
                    RadiusKind::MaxDistance => "max_distance",
                };
                leaves(step, line.named, fence, sweep.at);
            }
        }
        if let Some(ceiling_m) = model.ceiling_m {
            // Neither firmware descends to return, so the highest is a start or the return
            // altitude.
            if ceiling_m - sweep.alt_m.max(goal.return_alt_m) < RTL_FENCE_MARGIN_M {
                leaves(step, line.named, "max_height", sweep.at);
            }
        }
        if let Some(legal) = &legal
            && legal.leaves(corners)
        {
            leaves(step, line.named, "area", sweep.at);
        }
    }
    if let Some(floor) = model.floor {
        if floor.home_only && goals.iter().any(|goal| !goal.home) {
            unjudged.get_or_insert(Unjudged::FloorGroundUnknown);
        } else if floor.lowest_m - floor.alt_min_m < RTL_FENCE_MARGIN_M {
            for (named, goal) in goals.iter().enumerate() {
                leaves(None, named, "floor", goal.plan_at);
            }
        }
    }
    if !found.is_empty() {
        return Verdict::Leaves(found.into_values().collect());
    }
    match unjudged {
        Some(why) => Verdict::Unjudged(why),
        None => Verdict::Inside,
    }
}

/// Every place a return may begin: each point the vehicle flies to and each leg between them. A
/// leg belongs to the step the vehicle flies it for: the item ahead, the jump or takeoff that
/// makes it, or the return to launch. `None` when a step's path is not a straight leg.
fn path_sweeps(followed: &Followed, frame: &Frame) -> Option<Vec<Sweep>> {
    let items = &followed.items;
    let flight = Flight::of(items);
    let orbits = items.iter().any(|expanded| orbits(&expanded.item));
    if orbits || flight.steps.contains(&Step::Unknown) {
        return None;
    }
    let home = frame.xy(
        followed.home.position.lat_deg,
        followed.home.position.lon_deg,
    );
    let place = |place: Place| match place {
        Place::Home => (home, 0.0, followed.home.position),
        Place::Item(index) => {
            let item = &items[index].item;
            let at = PlanPoint {
                lat_deg: f64::from(item.x) / 1e7,
                lon_deg: f64::from(item.y) / 1e7,
            };
            (frame.item(item), f64::from(item.z), at)
        }
    };
    let mut sweeps = Vec::new();
    for (index, step) in flight.steps.iter().enumerate() {
        if matches!(step, Step::Fly | Step::Takeoff) {
            let (at, alt_m, plan_at) = place(Place::Item(index));
            sweeps.push(Sweep {
                a: at,
                b: at,
                alt_m,
                at: plan_at,
                step: Some(items[index].from.clone()),
            });
        }
    }
    for leg in &flight.legs {
        let owner = match (leg.from, leg.to) {
            (Place::Home, Place::Home) => continue,
            (_, Place::Item(to)) => leg.via.unwrap_or(to),
            (Place::Item(from), Place::Home) => leg
                .via
                .or_else(|| {
                    (from + 1..flight.steps.len()).find(|&i| flight.steps[i] == Step::Return)
                })
                .unwrap_or(from),
        };
        let (a, a_alt, plan_at) = place(leg.from);
        let (b, b_alt, _) = place(leg.to);
        // A return to launch flies home at the altitude it left at.
        let b_alt = if leg.to == Place::Home { a_alt } else { b_alt };
        sweeps.push(Sweep {
            a,
            b,
            alt_m: a_alt.max(b_alt),
            at: plan_at,
            step: Some(items[owner].from.clone()),
        });
    }
    Some(sweeps)
}

/// A positioned orbit with a radius: returns may start anywhere on it. Multicopters hold position
/// on a timed or unlimited loiter, whose radius the plan does not set.
fn orbits(item: &WireItem) -> bool {
    let placed = (item.x, item.y) != (0, 0);
    let radius = match item.command {
        MavCmd::MAV_CMD_NAV_LOITER_TURNS => item.params[2],
        MavCmd::MAV_CMD_NAV_LOITER_TO_ALT => item.params[1],
        _ => return false,
    };
    placed && radius != 0.0
}

type Shapes = Vec<Vec<Vec<[f64; 2]>>>;

/// The legal area's boundary, after the boolean operations. Even-odd inside its contours, or
/// outside them when there is no inclusion.
struct Legal {
    contours: Vec<Vec<Xy>>,
    outside: bool,
}

impl Legal {
    fn of(area: &Area, frame: &Frame) -> Result<Legal, Unjudged> {
        let item_edges: usize = area
            .shapes
            .iter()
            .map(|shape| match shape {
                FenceShape::Polygon(polygon) => polygon.vertices.len(),
                FenceShape::Circle { .. } => CIRCLE_SIDES,
            })
            .sum();
        if item_edges > MAX_ITEM_EDGES {
            return Err(Unjudged::FenceTooLarge);
        }
        let mut keep_in: Option<Shapes> = None;
        let mut keep_out: Option<Shapes> = None;
        let in_rule = if area.union {
            OverlayRule::Union
        } else {
            OverlayRule::Intersect
        };
        for shape in &area.shapes {
            let (kind, ring) = match shape {
                FenceShape::Polygon(polygon) => (
                    polygon.kind,
                    polygon
                        .vertices
                        .iter()
                        .map(|&vertex| frame.vertex(vertex))
                        .collect(),
                ),
                FenceShape::Circle {
                    kind,
                    centre,
                    radius_m,
                } => (*kind, frame.circle(*kind, *centre, *radius_m)),
            };
            let ring: Vec<[f64; 2]> = ring.iter().map(|p: &Xy| [p.x, p.y]).collect();
            match kind {
                FenceKind::Inclusion => keep_in = Some(combine(keep_in, &ring, in_rule)),
                FenceKind::Exclusion => {
                    keep_out = Some(combine(keep_out, &ring, OverlayRule::Union));
                }
            }
        }
        let (shapes, outside) = match (keep_in, keep_out) {
            (Some(keep_in), Some(keep_out)) => (
                keep_in.overlay(&keep_out, OverlayRule::Difference, FillRule::EvenOdd),
                false,
            ),
            (Some(keep_in), None) => (keep_in, false),
            (None, keep_out) => (keep_out.unwrap_or_default(), true),
        };
        let contours: Vec<Vec<Xy>> = shapes
            .into_iter()
            .flatten()
            .map(|contour| contour.into_iter().map(|[x, y]| Xy { x, y }).collect())
            .collect();
        if contours.iter().map(Vec::len).sum::<usize>() > MAX_FENCE_EDGES {
            return Err(Unjudged::FenceTooLarge);
        }
        Ok(Legal { contours, outside })
    }

    /// Whether some part of the triangle is outside the area or within the margin of its edge.
    /// No edge comes within the margin of a triangle wholly on one side of it.
    fn leaves(&self, triangle: [Xy; 3]) -> bool {
        if !self.inside(triangle[0]) {
            return true;
        }
        let lo_x = triangle.iter().map(|p| p.x).fold(f64::INFINITY, f64::min) - RTL_FENCE_MARGIN_M;
        let hi_x = triangle
            .iter()
            .map(|p| p.x)
            .fold(f64::NEG_INFINITY, f64::max)
            + RTL_FENCE_MARGIN_M;
        let lo_y = triangle.iter().map(|p| p.y).fold(f64::INFINITY, f64::min) - RTL_FENCE_MARGIN_M;
        let hi_y = triangle
            .iter()
            .map(|p| p.y)
            .fold(f64::NEG_INFINITY, f64::max)
            + RTL_FENCE_MARGIN_M;
        self.edges().any(|(p, q)| {
            let apart = (p.x < lo_x && q.x < lo_x)
                || (p.x > hi_x && q.x > hi_x)
                || (p.y < lo_y && q.y < lo_y)
                || (p.y > hi_y && q.y > hi_y);
            !apart && segment_triangle(p, q, triangle) < RTL_FENCE_MARGIN_M
        })
    }

    fn inside(&self, p: Xy) -> bool {
        let crossings = self
            .edges()
            .filter(|(a, b)| {
                (a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x)
            })
            .count();
        (crossings % 2 == 1) != self.outside
    }

    fn edges(&self) -> impl Iterator<Item = (Xy, Xy)> + '_ {
        self.contours.iter().flat_map(|ring| {
            ring.iter()
                .zip(ring.iter().cycle().skip(1))
                .map(|(a, b)| (*a, *b))
        })
    }
}

/// `ring` united or intersected with `acc`, each read even-odd as the firmware reads a polygon.
fn combine(acc: Option<Shapes>, ring: &[[f64; 2]], rule: OverlayRule) -> Shapes {
    match acc {
        None => ring.overlay(&[[0.0; 2]; 0], OverlayRule::Subject, FillRule::EvenOdd),
        Some(acc) => acc.overlay(&ring, rule, FillRule::EvenOdd),
    }
}

/// Twice the signed area of `a`, `b`, `c`: positive when they turn left.
fn cross(a: Xy, b: Xy, c: Xy) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn point_segment(p: Xy, a: Xy, b: Xy) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

fn segment_segment(a: Xy, b: Xy, c: Xy, d: Xy) -> f64 {
    let proper = cross(a, b, c) * cross(a, b, d) < 0.0 && cross(c, d, a) * cross(c, d, b) < 0.0;
    if proper {
        return 0.0;
    }
    point_segment(a, c, d)
        .min(point_segment(b, c, d))
        .min(point_segment(c, a, b))
        .min(point_segment(d, a, b))
}

fn segment_triangle(p: Xy, q: Xy, [a, b, c]: [Xy; 3]) -> f64 {
    let turns = [cross(a, b, p), cross(b, c, p), cross(c, a, p)];
    let flat = cross(a, b, c) == 0.0;
    if !flat && (turns.iter().all(|t| *t >= 0.0) || turns.iter().all(|t| *t <= 0.0)) {
        return 0.0;
    }
    segment_segment(p, q, a, b)
        .min(segment_segment(p, q, b, c))
        .min(segment_segment(p, q, c, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xy(x: f64, y: f64) -> Xy {
        Xy { x, y }
    }

    #[test]
    fn segment_inside_triangle_is_no_distance_away() {
        let triangle = [xy(0.0, 0.0), xy(10.0, 0.0), xy(0.0, 10.0)];
        assert_eq!(segment_triangle(xy(1.0, 1.0), xy(2.0, 2.0), triangle), 0.0);
        assert_eq!(segment_triangle(xy(-5.0, 1.0), xy(5.0, 1.0), triangle), 0.0);
        let apart = segment_triangle(xy(20.0, 0.0), xy(20.0, 10.0), triangle);
        assert!((apart - 10.0).abs() < 1e-9, "{apart}");
    }

    #[test]
    fn degenerate_triangle_is_its_segment() {
        let line = [xy(0.0, 0.0), xy(0.0, 0.0), xy(0.0, 100.0)];
        let beside = segment_triangle(xy(2.0, -50.0), xy(2.0, 200.0), line);
        assert!((beside - 2.0).abs() < 1e-9, "{beside}");
        let beyond = segment_triangle(xy(0.0, 150.0), xy(0.0, 160.0), line);
        assert!((beyond - 50.0).abs() < 1e-9, "{beyond}");
    }

    #[test]
    fn circles_err_on_the_refusing_side() {
        let frame = Frame::at(PlanPoint {
            lat_deg: 37.5,
            lon_deg: 127.44,
        });
        let centre = Vertex {
            lat_e7: 375_000_000,
            lon_e7: 1_274_400_000,
        };
        let distances = |kind| {
            let ring = frame.circle(kind, centre, 100.0);
            let near = (0..ring.len())
                .map(|k| point_segment(xy(0.0, 0.0), ring[k], ring[(k + 1) % ring.len()]))
                .fold(f64::INFINITY, f64::min);
            let far = ring.iter().map(|p| p.x.hypot(p.y)).fold(0.0, f64::max);
            (near, far)
        };
        let (near, far) = distances(FenceKind::Inclusion);
        assert!(
            near < 100.0 && far <= 100.0 + 1e-6,
            "inscribed: {near} {far}"
        );
        let (near, _) = distances(FenceKind::Exclusion);
        assert!(near >= 100.0 - 1e-6, "circumscribed: {near}");
    }

    #[test]
    fn unknown_items_and_bad_circles_are_refused() {
        let item = |command, param1| MISSION_ITEM_INT_DATA {
            command,
            param1,
            x: 375_000_000,
            y: 1_274_400_000,
            ..MISSION_ITEM_INT_DATA::DEFAULT
        };
        let circle = MavCmd::MAV_CMD_NAV_FENCE_CIRCLE_EXCLUSION;
        assert!(read_shapes(&[item(circle, 30.0)]).is_ok());
        assert_eq!(read_shapes(&[item(circle, 0.0)]), Err(UnknownFenceItems));
        assert_eq!(
            read_shapes(&[item(circle, f32::NAN)]),
            Err(UnknownFenceItems)
        );
        let vertex = MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_EXCLUSION;
        assert_eq!(
            read_shapes(&[item(vertex, 2.0), item(vertex, 2.0)]),
            Err(UnknownFenceItems),
            "a polygon of two vertices"
        );
        assert_eq!(read_shapes(&[]), Ok(Vec::new()));
    }
}
