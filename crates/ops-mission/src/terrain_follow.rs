//! Terrain following (spec MIS-35): an expanded mission whose altitudes are above sea level or
//! above the ground becomes one whose altitudes are all above home, the only frame both firmwares
//! fly the same way. Survey, corridor, patrol and world capture paths pass through the same
//! function, so a terrain-following survey photographs from the same height above every point.
//!
//! **Datum.** The ground under home and under every item comes from [`Terrain`] (GLO-30, EGM2008).
//! Where a world package covers home, home stands on its lowest layer, a DTM where it has one,
//! since a roof or tree top under home would lower every flown altitude. A target above the
//! ground stands on the surface, the trees and roofs included.
//! A vehicle that takes off from a roof or another raised point then flies every altitude above
//! home higher above sea level than planned, by the takeoff point's height over that ground. A
//! check against a ceiling above sea level, such as an airspace's upper limit or an altitude cap,
//! reads the planned altitudes, so the operator gives that height as [`HomeGround`]'s
//! `above_ground_m`.
//! A plan's sea level is EGM2008 too. The altitude a vehicle reports for its home is never used:
//! barometric and GNSS altitudes drift by metres. When it is more than
//! [`HOME_AMSL_TOLERANCE_M`] from the terrain's, the result carries
//! [`PlanIssueCode::HomeAmslDisagrees`] as a warning.
//!
//! **Clearance.** Each stretch between two path points is read with the terrain's path profile.
//! Its ceiling (the highest post of every cell it crosses, in every source that covers part of
//! it) bounds the ground along the whole stretch, and the vehicle flies a straight line, so the
//! lower end is the closest it comes. Where a world package has only a DTM, the ceiling is the
//! higher of that DTM and GLO-30's surface model. Two points at one place are a climb or descent
//! in place, judged against the ground right there, by the same rule.
//! Between two terrain-following points the lower end must stay `clearance_ratio` of the requested
//! height above the ceiling at least. Where it does not, a point is added halfway, at the
//! requested height above the ground there. A stretch no longer than the terrain's resolution
//! that still dips is flown level at the requested height above its ceiling instead. Any other
//! stretch that runs into the ceiling is refused with [`PlanIssueCode::TerrainClearance`].
//!
//! **Unknown.** A mission with any altitude above sea level or above the ground is judged against
//! the ground everywhere. A point or stretch of it whose ground is unknown refuses the mission with
//! [`PlanIssueCode::TerrainUnknown`] and the reason (spec appendix C-7). It is never read as 0 m.
//! Only a mission entirely above home claims nothing about the ground: an unknown ceiling there
//! leaves its clearance unknown and is not an issue.
//!
//! **Jumps.** A jump flies back from the last point before it to its target, and an airborne
//! copter flies past a takeoff it climbs on the spot for. The `flight` module finds every such
//! stretch the path in order never has, through chains of jumps. Each is judged the same way, but
//! nothing can be added on it, so one that dips refuses the mission at the jump or takeoff. A jump
//! goes to the first waypoint added toward its target, so every lap flies the same climb.
//!
//! **Returns.** The straight return home or to a rally point is not judged here. It flies at the
//! vehicle's return altitude, so the upload judges it after reading the safety parameters, in
//! `crate::safety::rtl`, and refuses with [`PlanIssueCode::RtlBelowTerrain`].
//!
//! **Output.** Every altitude sent is a finite number above [`Followed::home`]. A position or
//! height that is not a number, or off the map, is refused with [`PlanIssueCode::ValueOutOfRange`].
//!
//! No altitude cap is applied here. The flight ceiling belongs to the mission safety profile.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use axum::Json;
use axum::extract::State;
use ops_api::Stamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use utoipa::ToSchema;

use crate::expand::{Expanded, expand_order};
use crate::flight::{Flight, Place, moves_vehicle};
use crate::plan::{MissionPlan, PlanPoint, SlotRef, StepRef};
use crate::survey::world_capture;
use crate::terrain::{Elevation, PathProfile, Terrain, TerrainRefusal};
use crate::validate::{self, Checks, IssueSeverity, MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

pub const DEFAULT_CLEARANCE_RATIO: f64 = 0.2;
/// Path samples for drawing. The ceiling, not the samples, decides clearance.
pub const DEFAULT_MAX_SPACING_M: f64 = 30.0;
pub const HOME_AMSL_TOLERANCE_M: f64 = 10.0;
/// How far above or below the terrain surface a vehicle may stand at home. The surface includes
/// trees and buildings, so a vehicle in a clearing can stand below it.
pub const HOME_ABOVE_GROUND_M: RangeInclusive<f64> = -100.0..=1000.0;
/// Halvings before every stretch still dipping is flown level. A 200 km stretch reaches GLO-30's
/// resolution in 13.
const MAX_ROUNDS: usize = 16;

/// Where home is and how high above the ground it stands. Its altitude above sea level is the
/// ground's plus `above_ground_m`.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeGround {
    pub position: PlanPoint,
    pub ground_amsl_m: f64,
    pub above_ground_m: f64,
    pub source: HomeSource,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HomeSource {
    /// The vehicle's HOME_POSITION, received `at`, reporting `reported_amsl_m`.
    VehicleHome { at: Stamp, reported_amsl_m: f64 },
    /// Where the plan takes off, before any vehicle is chosen.
    PlannedTakeoff,
}

impl HomeGround {
    pub fn amsl_m(&self) -> f64 {
        self.ground_amsl_m + self.above_ground_m
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowConfig {
    /// The share of the requested height above the ground a stretch may lose over the highest
    /// ground under it.
    pub clearance_ratio: f64,
    /// The longest gap between two path samples.
    pub max_spacing_m: f64,
}

impl Default for FollowConfig {
    fn default() -> Self {
        Self {
            clearance_ratio: DEFAULT_CLEARANCE_RATIO,
            max_spacing_m: DEFAULT_MAX_SPACING_M,
        }
    }
}

/// A mission whose altitudes are all above home.
#[derive(Debug, Clone, PartialEq)]
pub struct Followed {
    /// The home every altitude in `items` is above. Upload and arm check the vehicle's home
    /// against it before they send or arm (G4-09).
    pub home: HomeGround,
    pub items: Vec<Expanded>,
    /// The indexes in `items` of the waypoints terrain following added.
    pub added: Vec<usize>,
    /// One per stretch between consecutive path points, in flight order. A climb or descent in
    /// place has none.
    pub legs: Vec<LegClearance>,
    pub warnings: Vec<PlanIssue>,
}

/// How close one stretch comes to the highest ground under it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct LegClearance {
    /// Indexes in the followed items.
    pub from: usize,
    pub to: usize,
    pub length_m: f64,
    /// The highest ground under the stretch, above sea level. `null` when unknown.
    pub ceiling_amsl_m: Option<f64>,
    /// The lower end's height above the ceiling. `null` when the ceiling is unknown.
    pub clearance_m: Option<f64>,
    /// Both ends are above the ground, so the stretch keeps the clearance ratio.
    pub follows_terrain: bool,
}

/// The ground under home. Unknown ground is [`PlanIssueCode::HomeUnknown`], never 0 m. A position
/// off the map or a height outside [`HOME_ABOVE_GROUND_M`] is
/// [`PlanIssueCode::ValueOutOfRange`].
pub async fn home_ground(
    terrain: &Terrain,
    position: PlanPoint,
    above_ground_m: f64,
    source: HomeSource,
) -> Result<HomeGround, PlanIssue> {
    check_home(position, above_ground_m)?;
    let ground = terrain.standing_ground(&[lonlat(position)]).await;
    match grounds(ground, 1).remove(0) {
        Ok(ground_amsl_m) => Ok(HomeGround {
            position,
            ground_amsl_m,
            above_ground_m,
            source,
        }),
        Err(reason) => Err(PlanIssue::new(
            PlanIssueCode::HomeUnknown,
            None,
            None,
            json!({ "reason": reason, "point": position }),
        )),
    }
}

fn check_home(position: PlanPoint, above_ground_m: f64) -> Result<(), PlanIssue> {
    let out_of_range = |field: &str, value: f64, min: f64, max: f64| {
        let value = if value.is_finite() {
            json!(value)
        } else {
            Value::Null
        };
        Err(PlanIssue::new(
            PlanIssueCode::ValueOutOfRange,
            None,
            None,
            json!({ "field": field, "min": min, "max": max, "value": value }),
        ))
    };
    if !(-90.0..=90.0).contains(&position.lat_deg) {
        return out_of_range("home.position.lat_deg", position.lat_deg, -90.0, 90.0);
    }
    if !(-180.0..=180.0).contains(&position.lon_deg) {
        return out_of_range("home.position.lon_deg", position.lon_deg, -180.0, 180.0);
    }
    if !HOME_ABOVE_GROUND_M.contains(&above_ground_m) {
        let (min, max) = HOME_ABOVE_GROUND_M.into_inner();
        return out_of_range("home.above_ground_m", above_ground_m, min, max);
    }
    Ok(())
}

/// What an altitude is measured from, in metres.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Target {
    AboveHome(f64),
    Amsl(f64),
    AboveGround(f64),
}

/// Where a path point came from: input item `index`, or a waypoint added on the way to input
/// item `before`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Origin {
    Item(usize),
    Added { before: usize },
}

#[derive(Debug, Clone, Copy)]
struct PathPoint {
    at: LonLat,
    target: Target,
    /// The height above the ground asked for here. A stretch between two points that ask keeps
    /// the clearance ratio of it. A point flown level over a ridge keeps asking.
    keeps: Option<f64>,
    origin: Origin,
    /// Above sea level, once the ground under it is read.
    amsl_m: Option<f64>,
}

impl PathPoint {
    /// The input item this point is or leads to.
    fn item(&self) -> usize {
        match self.origin {
            Origin::Item(index) | Origin::Added { before: index } => index,
        }
    }

    fn amsl(&self) -> f64 {
        self.amsl_m.expect("read before it is judged")
    }
}

/// One stretch as judged: between path points `from` and `to`.
#[derive(Debug, Clone, Copy)]
struct Leg {
    from: usize,
    to: usize,
    length_m: f64,
    ceiling_m: Option<f64>,
    clearance_m: Option<f64>,
    follows_terrain: bool,
}

/// A stretch that dips below the clearance it must keep.
#[derive(Debug, Clone, Copy)]
struct Dip {
    from: usize,
    ceiling_m: f64,
    above_ground_m: f64,
    length_m: f64,
}

/// `items` with every altitude above home, and waypoints added where the ground rises. Refused
/// with every issue that makes that impossible.
pub async fn follow(
    items: &[Expanded],
    home: &HomeGround,
    terrain: &Terrain,
    config: &FollowConfig,
) -> Result<Followed, Vec<PlanIssue>> {
    check_home(home.position, home.above_ground_m).map_err(|issue| vec![issue])?;
    let home_amsl = home.amsl_m();
    // Any altitude above sea level or the ground: unknown ground anywhere refuses the mission.
    let grounded = items.iter().any(|expanded| {
        matches!(
            target_of(&expanded.item),
            Some(Target::Amsl(_) | Target::AboveGround(_))
        )
    });
    let mut issues = Vec::new();
    let mut path = Vec::new();
    // Items with a position that is not on the path: a region of interest.
    let mut fixed = Vec::new();
    for (index, expanded) in items.iter().enumerate() {
        let Some(target) = target_of(&expanded.item) else {
            continue;
        };
        let point = PathPoint {
            at: item_lonlat(&expanded.item),
            target,
            keeps: match target {
                Target::AboveGround(m) => Some(m),
                Target::AboveHome(_) | Target::Amsl(_) => None,
            },
            origin: Origin::Item(index),
            amsl_m: None,
        };
        if moves_vehicle(expanded.item.command) {
            path.push(point);
        } else {
            fixed.push(point);
        }
    }
    read_targets(terrain, &mut fixed, home_amsl, items, &mut issues).await;

    let mut round = 0;
    let legs = loop {
        read_targets(terrain, &mut path, home_amsl, items, &mut issues).await;
        if !issues.is_empty() {
            return Err(issues);
        }
        let profile = read_path(terrain, &path, config.max_spacing_m).await;
        let (legs, dips) = judge(&path, &profile, grounded, config, items, &mut issues);
        if !issues.is_empty() {
            return Err(issues);
        }
        if dips.is_empty() {
            break legs;
        }
        let level_all = round >= MAX_ROUNDS;
        for dip in dips.iter().rev() {
            raise(
                &mut path,
                dip,
                level_all || dip.length_m <= terrain.resolution_m(),
            );
        }
        let count = items.len()
            + path
                .iter()
                .filter(|p| matches!(p.origin, Origin::Added { .. }))
                .count();
        if count > MAX_MISSION_ITEMS {
            return Err(vec![PlanIssue::new(
                PlanIssueCode::TooManyItems,
                None,
                None,
                json!({ "count": count, "max": MAX_MISSION_ITEMS }),
            )]);
        }
        round += 1;
    };
    let issues = judge_jumps(items, &path, terrain, grounded, config).await;
    if !issues.is_empty() {
        return Err(issues);
    }

    let mut warnings = Vec::new();
    if let HomeSource::VehicleHome {
        reported_amsl_m, ..
    } = home.source
        && (reported_amsl_m - home_amsl).abs() > HOME_AMSL_TOLERANCE_M
    {
        warnings.push(PlanIssue::new(
            PlanIssueCode::HomeAmslDisagrees,
            None,
            None,
            json!({
                "vehicle_amsl_m": reported_amsl_m,
                "home_amsl_m": home_amsl,
                "tolerance_m": HOME_AMSL_TOLERANCE_M,
            }),
        ));
    }
    let mut followed = assemble(items, &path, &fixed, &legs, home);
    let not_finite: Vec<PlanIssue> = followed
        .items
        .iter()
        .filter(|expanded| target_of(&expanded.item).is_some() && !expanded.item.z.is_finite())
        .map(|expanded| {
            PlanIssue::at(
                PlanIssueCode::ValueOutOfRange,
                &expanded.from,
                json!({ "field": "alt", "value": null }),
            )
        })
        .collect();
    if !not_finite.is_empty() {
        return Err(not_finite);
    }
    followed.warnings = warnings;
    Ok(followed)
}

/// Reads the ground under every point not read yet and resolves its altitude above sea level.
async fn read_targets(
    terrain: &Terrain,
    points: &mut [PathPoint],
    home_amsl: f64,
    items: &[Expanded],
    issues: &mut Vec<PlanIssue>,
) {
    let unread: Vec<usize> = (0..points.len())
        .filter(|&n| points[n].amsl_m.is_none())
        .collect();
    let needs_ground: Vec<usize> = unread
        .iter()
        .copied()
        .filter(|&n| matches!(points[n].target, Target::AboveGround(_)))
        .collect();
    let at: Vec<LonLat> = needs_ground.iter().map(|&n| points[n].at).collect();
    let mut ground: BTreeMap<usize, Result<f64, Value>> = needs_ground
        .into_iter()
        .zip(read_ground(terrain, &at).await)
        .collect();
    for n in unread {
        let point = &mut points[n];
        let amsl = match point.target {
            Target::AboveHome(m) => Ok(home_amsl + m),
            Target::Amsl(m) => Ok(m),
            Target::AboveGround(m) => ground
                .remove(&n)
                .expect("read above")
                .map(|ground| ground + m),
        };
        match amsl {
            Ok(amsl) => point.amsl_m = Some(amsl),
            Err(reason) => issues.push(PlanIssue::at(
                PlanIssueCode::TerrainUnknown,
                &items[point.item()].from,
                json!({ "reason": reason, "point": plan_point(point.at) }),
            )),
        }
    }
}

/// What one stretch from `a` to `b` does over a ceiling.
enum Verdict {
    Clear,
    /// Between two points that keep a height above the ground, the lower end comes closer to the
    /// ceiling than the clearance ratio allows.
    Dips {
        ceiling_m: f64,
        above_ground_m: f64,
        clearance_m: f64,
    },
    /// The lower end is below the ceiling.
    IntoGround {
        clearance_m: f64,
    },
    /// The mission names the ground and the ground under the stretch is unknown.
    Unknown(Value),
}

/// `ground` is the stretch's ceiling, or for a climb or descent in place the ground there.
/// `grounded`: the mission has an altitude above sea level or the ground.
fn assess(
    a: &PathPoint,
    b: &PathPoint,
    ground: &Result<f64, Value>,
    grounded: bool,
    config: &FollowConfig,
) -> Verdict {
    let ground_m = match ground {
        Ok(ground_m) => *ground_m,
        Err(reason) if grounded => return Verdict::Unknown(reason.clone()),
        Err(_) => return Verdict::Clear,
    };
    let low = a.amsl().min(b.amsl());
    // In place there is no stretch to lose height over, only the ground to stay above.
    let required = if a.at == b.at {
        None
    } else {
        a.keeps.zip(b.keeps).map(|(ha, hb)| ha.min(hb))
    };
    match required {
        Some(above_ground_m)
            if low < ground_m + above_ground_m * (1.0 - config.clearance_ratio) =>
        {
            Verdict::Dips {
                ceiling_m: ground_m,
                above_ground_m,
                clearance_m: low - ground_m,
            }
        }
        None if low < ground_m => Verdict::IntoGround {
            clearance_m: low - ground_m,
        },
        _ => Verdict::Clear,
    }
}

/// What bounds the ground on stretch `leg` of `profile`: its ceiling, which for a stretch that
/// stays in place is the ground at its end.
fn leg_ground(profile: &PathProfile, leg: usize) -> Result<f64, Value> {
    ceiling_of(profile.legs[leg].ceiling)
}

fn ceiling_of(elevation: Elevation) -> Result<f64, Value> {
    match elevation {
        Elevation::Known { amsl_m, .. } => Ok(amsl_m),
        Elevation::Unknown { reason } => Err(json!(reason)),
    }
}

fn clearance_issue(step: &StepRef, at: LonLat, clearance_m: f64) -> PlanIssue {
    PlanIssue::at(
        PlanIssueCode::TerrainClearance,
        step,
        json!({ "point": plan_point(at), "clearance_m": clearance_m }),
    )
}

fn unknown_issue(step: &StepRef, at: LonLat, reason: &Value) -> PlanIssue {
    PlanIssue::at(
        PlanIssueCode::TerrainUnknown,
        step,
        json!({ "reason": reason, "point": plan_point(at) }),
    )
}

/// Every stretch's clearance, and the stretches that dip.
fn judge(
    path: &[PathPoint],
    profile: &Result<PathProfile, Value>,
    grounded: bool,
    config: &FollowConfig,
    items: &[Expanded],
    issues: &mut Vec<PlanIssue>,
) -> (Vec<Leg>, Vec<Dip>) {
    let mut legs = Vec::new();
    let mut dips = Vec::new();
    for from in 0..path.len().saturating_sub(1) {
        let (a, b) = (&path[from], &path[from + 1]);
        let in_place = a.at == b.at;
        let (length_m, ground) = match profile {
            Ok(profile) => (profile.legs[from].length_m, leg_ground(profile, from)),
            Err(reason) => (0.0, Err(reason.clone())),
        };
        let step = &items[a.item()].from;
        match assess(a, b, &ground, grounded, config) {
            Verdict::Clear => {}
            Verdict::Dips {
                ceiling_m,
                above_ground_m,
                ..
            } => dips.push(Dip {
                from,
                ceiling_m,
                above_ground_m,
                length_m,
            }),
            Verdict::IntoGround { clearance_m } => {
                issues.push(clearance_issue(step, a.at, clearance_m));
            }
            Verdict::Unknown(reason) => issues.push(unknown_issue(step, a.at, &reason)),
        }
        if in_place {
            continue;
        }
        legs.push(Leg {
            from,
            to: from + 1,
            length_m,
            ceiling_m: ground.as_ref().ok().copied(),
            clearance_m: ground
                .as_ref()
                .ok()
                .map(|ceiling| a.amsl().min(b.amsl()) - ceiling),
            follows_terrain: a.keeps.is_some() && b.keeps.is_some(),
        });
    }
    (legs, dips)
}

/// Every stretch of [`Flight`] between two items that the path in order never had: a jump back,
/// or past a takeoff an airborne copter climbs on the spot for. It ends at the first point added
/// toward its far end. Nothing can be added on it, so one that dips or whose ground is unknown
/// refuses the mission at the jump or takeoff it passes. `crate::safety::rtl` judges returns.
async fn judge_jumps(
    items: &[Expanded],
    path: &[PathPoint],
    terrain: &Terrain,
    grounded: bool,
    config: &FollowConfig,
) -> Vec<PlanIssue> {
    let mut issues = Vec::new();
    for leg in Flight::of(items).legs {
        let (Place::Item(from_item), Place::Item(to_item)) = (leg.from, leg.to) else {
            continue;
        };
        let (Some(from), Some(to)) = (
            path.iter()
                .position(|p| p.origin == Origin::Item(from_item)),
            path.iter().position(|p| p.item() == to_item),
        ) else {
            continue;
        };
        if to == from + 1 {
            continue;
        }
        let expanded = &items[leg.via.unwrap_or(from_item)];
        let (a, b) = (&path[from], &path[to]);
        let ground = match terrain.path(&[a.at, b.at], config.max_spacing_m).await {
            Ok(profile) => leg_ground(&profile, 0),
            Err(refusal) => Err(refusal_reason(refusal)),
        };
        match assess(a, b, &ground, grounded, config) {
            Verdict::Clear => {}
            Verdict::Dips { clearance_m, .. } | Verdict::IntoGround { clearance_m } => {
                issues.push(clearance_issue(&expanded.from, a.at, clearance_m));
            }
            Verdict::Unknown(reason) => issues.push(unknown_issue(&expanded.from, a.at, &reason)),
        }
    }
    issues
}

/// Adds a waypoint halfway along a dipping stretch, at the requested height above the ground
/// there. With `level`, flies the stretch at the requested height above its ceiling instead: an
/// added end is raised there, and a planned item gets a climb or descent in place beside it, so
/// the item itself keeps its height.
fn raise(path: &mut Vec<PathPoint>, dip: &Dip, level: bool) {
    let (from, to) = (dip.from, dip.from + 1);
    let before = path[to].item();
    let added = |at: LonLat, target: Target, amsl_m: Option<f64>| PathPoint {
        at,
        target,
        keeps: Some(dip.above_ground_m),
        origin: Origin::Added { before },
        amsl_m,
    };
    if !level {
        let (a, b) = (path[from].at, path[to].at);
        let mid = LonLat {
            lon: (a.lon + b.lon) / 2.0,
            lat: (a.lat + b.lat) / 2.0,
        };
        let point = added(mid, Target::AboveGround(dip.above_ground_m), None);
        path.insert(to, point);
        return;
    }
    let top = dip.ceiling_m + dip.above_ground_m;
    let mut beside = Vec::new();
    for n in [from, to] {
        if path[n].amsl() >= top {
            continue;
        }
        match path[n].origin {
            Origin::Added { .. } => {
                path[n].target = Target::Amsl(top);
                path[n].amsl_m = Some(top);
            }
            Origin::Item(_) => beside.push(added(path[n].at, Target::Amsl(top), Some(top))),
        }
    }
    path.splice(to..to, beside);
}

/// The output: added waypoints right before the item they lead to, every altitude above home,
/// and jumps renumbered to the start of the flight toward their target.
fn assemble(
    items: &[Expanded],
    path: &[PathPoint],
    fixed: &[PathPoint],
    legs: &[Leg],
    home: &HomeGround,
) -> Followed {
    let home_amsl = home.amsl_m();
    let mut added_before: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut amsl_of_item: BTreeMap<usize, f64> = BTreeMap::new();
    for (n, p) in path.iter().enumerate() {
        match p.origin {
            Origin::Added { before } => added_before.entry(before).or_default().push(n),
            Origin::Item(index) => {
                amsl_of_item.insert(index, p.amsl());
            }
        }
    }
    for p in fixed {
        amsl_of_item.insert(p.item(), p.amsl());
    }
    let mut out = Vec::with_capacity(items.len() + path.len());
    let mut added = Vec::new();
    let mut item_at = Vec::with_capacity(items.len());
    // Where the flight toward each item starts: its first added waypoint, or the item itself.
    let mut toward = Vec::with_capacity(items.len());
    let mut point_at = vec![0; path.len()];
    for (index, expanded) in items.iter().enumerate() {
        toward.push(out.len());
        for &n in added_before.get(&index).into_iter().flatten() {
            point_at[n] = out.len();
            added.push(out.len());
            out.push(Expanded {
                item: added_waypoint(path[n].at, path[n].amsl() - home_amsl),
                from: expanded.from.clone(),
                patrol: None,
            });
        }
        item_at.push(out.len());
        let mut item = expanded.item;
        if let Some(target) = target_of(&item)
            && !matches!(target, Target::AboveHome(_))
        {
            item.frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
            item.z = (amsl_of_item[&index] - home_amsl) as f32;
        }
        out.push(Expanded {
            item,
            from: expanded.from.clone(),
            patrol: expanded.patrol.clone(),
        });
    }
    for (n, p) in path.iter().enumerate() {
        if let Origin::Item(index) = p.origin {
            point_at[n] = item_at[index];
        }
    }
    for expanded in &mut out {
        if expanded.item.command == MavCmd::MAV_CMD_DO_JUMP
            && let Some(to) = toward.get(expanded.item.params[0] as usize)
        {
            expanded.item.params[0] = *to as f32;
        }
    }
    Followed {
        home: home.clone(),
        items: out,
        added,
        legs: legs
            .iter()
            .map(|leg| LegClearance {
                from: point_at[leg.from],
                to: point_at[leg.to],
                length_m: leg.length_m,
                ceiling_amsl_m: leg.ceiling_m,
                clearance_m: leg.clearance_m,
                follows_terrain: leg.follows_terrain,
            })
            .collect(),
        warnings: Vec::new(),
    }
}

/// The surface under targets above the ground: over trees, above the trees.
async fn read_ground(terrain: &Terrain, points: &[LonLat]) -> Vec<Result<f64, Value>> {
    if points.is_empty() {
        return Vec::new();
    }
    grounds(terrain.elevations(points).await, points.len())
}

fn grounds(read: Result<Vec<Elevation>, TerrainRefusal>, count: usize) -> Vec<Result<f64, Value>> {
    match read {
        Ok(elevations) => elevations
            .into_iter()
            .map(|elevation| match elevation {
                Elevation::Known { amsl_m, .. } => Ok(amsl_m),
                Elevation::Unknown { reason } => Err(json!(reason)),
            })
            .collect(),
        Err(refusal) => vec![Err(refusal_reason(refusal)); count],
    }
}

async fn read_path(
    terrain: &Terrain,
    path: &[PathPoint],
    max_spacing_m: f64,
) -> Result<PathProfile, Value> {
    if path.len() < 2 {
        return Ok(PathProfile {
            samples: Vec::new(),
            legs: Vec::new(),
        });
    }
    let points: Vec<LonLat> = path.iter().map(|p| p.at).collect();
    terrain
        .path(&points, max_spacing_m)
        .await
        .map_err(refusal_reason)
}

fn refusal_reason(refusal: TerrainRefusal) -> Value {
    match refusal {
        TerrainRefusal::TooManyTiles { .. } => json!("area_too_large"),
        TerrainRefusal::PathTooLong { .. } => json!("path_too_long"),
    }
}

fn target_of(item: &WireItem) -> Option<Target> {
    let z = f64::from(item.z);
    match item.frame {
        MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT => Some(Target::AboveHome(z)),
        MavFrame::MAV_FRAME_GLOBAL => Some(Target::Amsl(z)),
        MavFrame::MAV_FRAME_GLOBAL_TERRAIN_ALT => Some(Target::AboveGround(z)),
        _ => None,
    }
}

fn added_waypoint(at: LonLat, above_home_m: f64) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
        command: MavCmd::MAV_CMD_NAV_WAYPOINT,
        current: 0,
        autocontinue: 1,
        // NaN heading follows the path, as on every planned waypoint.
        params: [0.0, 0.0, 0.0, f32::NAN],
        x: (at.lat * 1e7).round_ties_even() as i32,
        y: (at.lon * 1e7).round_ties_even() as i32,
        z: above_home_m as f32,
    }
}

pub(crate) fn item_lonlat(item: &WireItem) -> LonLat {
    LonLat {
        lon: f64::from(item.y) / 1e7,
        lat: f64::from(item.x) / 1e7,
    }
}

fn lonlat(p: PlanPoint) -> LonLat {
    LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    }
}

fn plan_point(p: LonLat) -> PlanPoint {
    PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FollowPreviewRequest {
    pub plan: MissionPlan,
    /// The lane to fly. `null` for a plan without lanes.
    pub lane_id: Option<String>,
    /// Where the vehicle takes off. Left out, the plan's first position, on the ground.
    pub home: Option<PreviewHome>,
}

#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PreviewHome {
    pub position: PlanPoint,
    /// How high above the ground the vehicle stands, a rooftop for one.
    pub above_ground_m: f64,
}

/// The home the preview assumed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct AssumedHome {
    pub position: PlanPoint,
    pub ground_amsl_m: f64,
    pub above_ground_m: f64,
}

/// One item as the vehicle would receive it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PreviewItem {
    /// MAV_CMD.
    pub command: u32,
    pub slot: SlotRef,
    pub step_index: usize,
    /// `null` for an item without a position.
    pub at: Option<PlanPoint>,
    pub above_home_m: Option<f64>,
    /// Added by terrain following.
    pub added: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FollowPreview {
    Followed {
        home: AssumedHome,
        items: Vec<PreviewItem>,
        legs: Vec<LegClearance>,
        warnings: Vec<PlanIssue>,
    },
    Rejected {
        issues: Vec<PlanIssue>,
    },
}

/// The lane as terrain following would send it, for the altitude graph.
pub async fn preview(terrain: &Terrain, request: FollowPreviewRequest) -> FollowPreview {
    let rejected = |issues| FollowPreview::Rejected { issues };
    let plan = &request.plan;
    let lane_id = request.lane_id.as_deref();
    let order = plan.flight_order(lane_id.and_then(|id| plan.lane(id)));
    let (launch, above_ground_m) = match request.home {
        Some(home) => {
            if let Err(issue) = check_home(home.position, home.above_ground_m) {
                return rejected(vec![issue]);
            }
            (home.position, home.above_ground_m)
        }
        None => {
            let first = expand_order(&order, None, None)
                .into_iter()
                .find(|expanded| {
                    moves_vehicle(expanded.item.command)
                        && expanded.item.command != MavCmd::MAV_CMD_NAV_TAKEOFF
                });
            match first {
                Some(first) => (plan_point(item_lonlat(&first.item)), 0.0),
                None => {
                    return rejected(vec![PlanIssue::new(
                        PlanIssueCode::HomeUnknown,
                        None,
                        None,
                        json!({ "reason": "no_position" }),
                    )]);
                }
            }
        }
    };
    let checks = Checks {
        launch: Some(launch),
        ..Checks::default()
    };
    let issues = validate::for_lane(plan, lane_id, &checks);
    if issues
        .iter()
        .any(|issue| issue.severity == IssueSeverity::Error)
    {
        return rejected(issues);
    }
    let items = expand_order(&order, Some(launch), None);
    let home = match home_ground(terrain, launch, above_ground_m, HomeSource::PlannedTakeoff).await
    {
        Ok(home) => home,
        Err(issue) => return rejected(vec![issue]),
    };
    match follow(
        &items,
        &home,
        terrain,
        &world_capture::follow_config(&order),
    )
    .await
    {
        Ok(followed) => FollowPreview::Followed {
            home: AssumedHome {
                position: home.position,
                ground_amsl_m: home.ground_amsl_m,
                above_ground_m: home.above_ground_m,
            },
            items: followed
                .items
                .iter()
                .enumerate()
                .map(|(n, expanded)| preview_item(expanded, followed.added.contains(&n)))
                .collect(),
            legs: followed.legs,
            warnings: followed.warnings,
        },
        Err(issues) => rejected(issues),
    }
}

#[expect(deprecated, reason = "DO_SET_ROI is what expand sends")]
fn preview_item(expanded: &Expanded, added: bool) -> PreviewItem {
    let positioned = target_of(&expanded.item).is_some()
        // MAV_ROI_LOCATION in the mission frame, as a relative region of interest is sent.
        || (expanded.item.command == MavCmd::MAV_CMD_DO_SET_ROI && expanded.item.params[0] == 3.0);
    PreviewItem {
        command: expanded.item.command as u32,
        slot: expanded.from.slot.clone(),
        step_index: expanded.from.index,
        at: positioned.then(|| plan_point(item_lonlat(&expanded.item))),
        above_home_m: positioned.then_some(f64::from(expanded.item.z)),
        added,
    }
}

/// `POST /missions/terrain-follow/preview`, for `/api/ops/v1`.
pub fn routes(terrain: Terrain) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(terrain_follow_preview),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the plan"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(terrain)
}

/// Every altitude of one lane made relative to home, the points terrain following adds, and how
/// close each stretch comes to the ground. A plan that cannot be followed is `rejected` with its
/// issues.
#[utoipa::path(
    post,
    path = "/missions/terrain-follow/preview",
    request_body = FollowPreviewRequest,
    responses((status = 200, body = FollowPreview))
)]
async fn terrain_follow_preview(
    State(terrain): State<Terrain>,
    Json(body): Json<FollowPreviewRequest>,
) -> Json<FollowPreview> {
    Json(preview(&terrain, body).await)
}

#[cfg(test)]
mod tests;
