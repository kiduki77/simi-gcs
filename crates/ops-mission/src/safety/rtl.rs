//! `RtlBelowTerrain`: the straight returns from every point of the flown path, sampled at the
//! terrain's resolution, toward every return target, against the highest ground under them.
//!
//! A return starts at each point the vehicle flies to and at samples between them no farther apart
//! than a terrain cell is wide, so no cell fits between two neighbouring returns (design L8). The
//! stretch a return to launch flies home is sampled too (L9). Each start goes straight to every
//! candidate target, and a rally point goes on home (L3, L14).
//!
//! Altitudes are above sea level inside; issues give them above home. A target's `return_alt_m`
//! is above home, before the firmware lowers it near the target: ArduPilot's cone and
//! `FENCE_ALT_MAX` (appendix R-A7), PX4's cone (L11). ArduPilot never descends to return; PX4 may,
//! toward a destination far below its start (L11f). A PX4 mission landing's destination is the
//! lower of where it lands and home (L10a).
//!
//! [`returns`] builds the starts, goals and lines; the altitude limit check (`crate::altitude`)
//! judges the same geometry at the highest altitude the vehicle may fly it.

use std::collections::BTreeMap;

use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use simi_geo::LonLat;

use crate::flight::{Flight, Place, Step};
use crate::plan::{AltitudeFrame, PlanAltitude, PlanPoint, StepRef};
use crate::terrain::{Elevation, MAX_PATH_CELLS, MAX_PATH_SAMPLES, Terrain, TerrainRefusal};
use crate::terrain_follow::{Followed, HomeSource, item_lonlat};
use crate::validate::{PlanIssue, PlanIssueCode};

use super::{EffectiveSafety, Px4Cone, RTL_CLEARANCE_M, ReturnModel, ReturnTarget, TargetKind};

/// The most straight returns one check reads.
pub const MAX_RETURN_LINES: usize = 20_000;
/// The most terrain cells one check reads.
pub const MAX_RETURN_CELLS: usize = 2_000_000;

/// ArduPilot's `RTL_MIN_CONE_SLOPE`: a flatter cone is off.
const MIN_CONE_SLOPE: f64 = 0.5;
const EARTH_RADIUS_M: f64 = 6_371_008.8;
/// The cells counted here are estimates; the terrain's own walk may count a few more.
const CALL_CELLS: usize = MAX_PATH_CELLS / 20 * 19;
/// Terrain calls read side by side. Each decodes on a blocking thread.
pub(crate) const CALLS_AT_ONCE: usize = 4;

/// Where a return may begin.
pub(crate) struct Start {
    pub at: LonLat,
    pub amsl_m: f64,
    /// The step the vehicle flies there. `None` for a rally point on its way home.
    pub step: Option<StepRef>,
}

/// A place a return goes to, one per candidate target, in the candidates' order.
pub(crate) struct Goal {
    pub at: LonLat,
    pub name: String,
    pub return_alt_m: f64,
    /// A mission landing's own altitude (L10a). `None` for every other target.
    pub landing: Option<PlanAltitude>,
}

/// One straight return, by index: from a start to a goal, its issues naming goal `named`.
pub(crate) struct Line {
    pub start: usize,
    pub goal: usize,
    pub named: usize,
}

/// Every straight return a flown path allows. The path's own starts come first, in
/// [`path_starts`] order; a rally point's start on its way home has no step.
pub(crate) struct Returns {
    pub starts: Vec<Start>,
    pub goals: Vec<Goal>,
    pub lines: Vec<Line>,
}

/// Each start goes straight to every candidate target, and a rally point goes on home (L3, L14).
pub(crate) fn returns(
    followed: &Followed,
    effective: &EffectiveSafety,
    resolution_m: f64,
) -> Returns {
    let home = &followed.home;
    let home_amsl = home.amsl_m();
    let candidates = &effective.targets.candidates;
    let goals: Vec<Goal> = candidates
        .iter()
        .map(|target| {
            let (at, name) = match target.kind {
                TargetKind::Home => (lonlat(home.position), "home".to_owned()),
                TargetKind::Rally { index } => (lonlat(target.at), format!("rally[{index}]")),
                TargetKind::MissionLanding { step } => {
                    (lonlat(target.at), format!("landing[{step}]"))
                }
            };
            Goal {
                at,
                name,
                return_alt_m: target.return_alt_m,
                landing: target.landing,
            }
        })
        .collect();

    let mut starts = path_starts(followed, resolution_m);
    let mut lines = Vec::new();
    for (goal, to) in goals.iter().enumerate() {
        for (start, from) in starts.iter().enumerate() {
            if from.at != to.at {
                lines.push(Line {
                    start,
                    goal,
                    named: goal,
                });
            }
        }
    }
    let home_goal = candidates
        .iter()
        .position(|target| target.kind == TargetKind::Home);
    for (named, target) in candidates.iter().enumerate() {
        if let (TargetKind::Rally { .. }, Some(goal)) = (target.kind, home_goal) {
            starts.push(Start {
                at: goals[named].at,
                amsl_m: home_amsl + target.return_alt_m,
                step: None,
            });
            lines.push(Line {
                start: starts.len() - 1,
                goal,
                named,
            });
        }
    }
    Returns {
        starts,
        goals,
        lines,
    }
}

/// `Ok` with warnings, or `Err` with every error.
pub async fn judge_returns(
    followed: &Followed,
    effective: &EffectiveSafety,
    terrain: &Terrain,
) -> Result<Vec<PlanIssue>, Vec<PlanIssue>> {
    let home = &followed.home;
    if matches!(home.source, HomeSource::PlannedTakeoff) {
        return Err(vec![PlanIssue::new(
            PlanIssueCode::HomeUnknown,
            None,
            None,
            json!({ "reason": "planned_takeoff", "point": home.position }),
        )]);
    }
    let home_amsl = home.amsl_m();
    let resolution_m = terrain.resolution_m();
    let candidates = &effective.targets.candidates;
    // A PX4 mission landing's destination, or why the ground it lands on is unknown, by goal.
    let dests: Vec<Option<Result<f64, Value>>> = landing_amsl(candidates, home_amsl, terrain)
        .await
        .into_iter()
        .map(|landing| landing.map(|amsl| amsl.map(|amsl_m| amsl_m.min(home_amsl))))
        .collect();
    let Returns {
        starts,
        goals,
        lines,
    } = returns(followed, effective, resolution_m);

    let ends: Vec<(LonLat, LonLat)> = lines
        .iter()
        .map(|line| (starts[line.start].at, goals[line.goal].at))
        .collect();
    let cells = ends.iter().fold(0usize, |sum, &(a, b)| {
        sum.saturating_add(cells_between(a, b, resolution_m))
    });
    if lines.len() > MAX_RETURN_LINES || cells > MAX_RETURN_CELLS {
        return Err(vec![PlanIssue::new(
            PlanIssueCode::TerrainUnknown,
            None,
            None,
            json!({
                "reason": "rtl_check_too_large",
                "lines": lines.len(),
                "cells": cells,
                "max_lines": MAX_RETURN_LINES,
                "max_cells": MAX_RETURN_CELLS,
            }),
        )]);
    }

    let ceilings = ceilings(terrain, &ends, resolution_m).await;
    // One issue per step, target and code: the lowest clearance, or the first unknown.
    let mut found: BTreeMap<(Option<StepRef>, usize, PlanIssueCode), (f64, PlanIssue)> =
        BTreeMap::new();
    for ((line, (from, to)), ceiling) in lines.iter().zip(ends).zip(ceilings) {
        let start = &starts[line.start];
        let goal = &goals[line.goal];
        let (ceiling, dest_amsl_m) = match dests[line.goal].clone().transpose() {
            Ok(dest_amsl_m) => (ceiling, dest_amsl_m),
            Err(reason) => (Err(reason), None),
        };
        let issue = |code, params| {
            let (slot, index) = match &start.step {
                Some(step) => (Some(step.slot.clone()), Some(step.index)),
                None => (None, None),
            };
            PlanIssue::new(code, slot, index, params)
        };
        let target = &goals[line.named].name;
        let point = plan_point(from);
        match ceiling {
            Err(reason) => {
                let key = (
                    start.step.clone(),
                    line.named,
                    PlanIssueCode::TerrainUnknown,
                );
                found.entry(key).or_insert_with(|| {
                    let params = json!({ "reason": reason, "point": point, "target": target });
                    (
                        f64::NEG_INFINITY,
                        issue(PlanIssueCode::TerrainUnknown, params),
                    )
                });
            }
            Ok(ceiling_m) => {
                let return_m = return_amsl(
                    &effective.returns,
                    home_amsl,
                    goal.return_alt_m,
                    dest_amsl_m,
                    start.amsl_m,
                    ground_m(from, to),
                );
                let clearance_m = return_m - ceiling_m;
                if clearance_m >= RTL_CLEARANCE_M {
                    continue;
                }
                let key = (
                    start.step.clone(),
                    line.named,
                    PlanIssueCode::RtlBelowTerrain,
                );
                if found
                    .get(&key)
                    .is_none_or(|(worst, _)| clearance_m < *worst)
                {
                    let params = json!({
                        "point": point,
                        "target": target,
                        "clearance_m": clearance_m,
                        "return_alt_m": return_m - home_amsl,
                    });
                    found.insert(
                        key,
                        (clearance_m, issue(PlanIssueCode::RtlBelowTerrain, params)),
                    );
                }
            }
        }
    }
    let errors: Vec<PlanIssue> = found.into_values().map(|(_, issue)| issue).collect();
    if errors.is_empty() {
        Ok(Vec::new())
    } else {
        Err(errors)
    }
}

/// Every place a return may begin: each point the vehicle flies to, and samples along every
/// stretch between them. A sample belongs to the step the vehicle flies there: the item ahead, the
/// jump or takeoff that makes the stretch, or the return to launch.
fn path_starts(followed: &Followed, resolution_m: f64) -> Vec<Start> {
    let items = &followed.items;
    let home_amsl = followed.home.amsl_m();
    let flight = Flight::of(items);
    let point = |index: usize| {
        let item = &items[index].item;
        (item_lonlat(item), home_amsl + f64::from(item.z))
    };
    let start = |at, amsl_m, index: usize| Start {
        at,
        amsl_m,
        step: Some(items[index].from.clone()),
    };
    let mut starts = Vec::new();
    for (index, step) in flight.steps.iter().enumerate() {
        if matches!(step, Step::Fly | Step::Takeoff) {
            let (at, amsl_m) = point(index);
            starts.push(start(at, amsl_m, index));
        }
    }
    for leg in &flight.legs {
        // Before the takeoff the vehicle stands at home; the takeoff point is the first start.
        let Place::Item(from) = leg.from else {
            continue;
        };
        let (a, a_amsl) = point(from);
        let (b, b_amsl, owner) = match leg.to {
            Place::Item(to) => {
                let (b, b_amsl) = point(to);
                (b, b_amsl, leg.via.unwrap_or(to))
            }
            Place::Home => {
                let rtl = leg.via.or_else(|| {
                    (from + 1..flight.steps.len()).find(|&i| flight.steps[i] == Step::Return)
                });
                (lonlat(followed.home.position), a_amsl, rtl.unwrap_or(from))
            }
        };
        let count = (ground_m(a, b) / spacing_m(a, b, resolution_m)).ceil() as usize;
        for k in 1..count {
            let t = k as f64 / count as f64;
            let at = LonLat {
                lon: a.lon + (b.lon - a.lon) * t,
                lat: a.lat + (b.lat - a.lat) * t,
            };
            starts.push(start(at, a_amsl + (b_amsl - a_amsl) * t, owner));
        }
    }
    starts
}

/// The altitude above sea level of a return toward a target `return_alt_m` above home, from a
/// start `start_amsl_m` high and `distance_m` from the target. `dest_amsl_m` is a PX4 mission
/// landing's destination; every other PX4 destination is `return_alt_m - RTL_RETURN_ALT` above
/// home.
fn return_amsl(
    model: &ReturnModel,
    home_amsl: f64,
    return_alt_m: f64,
    dest_amsl_m: Option<f64>,
    start_amsl_m: f64,
    distance_m: f64,
) -> f64 {
    let planned = home_amsl + return_alt_m;
    let lowered = match *model {
        ReturnModel::ArduPilot {
            cone_slope,
            fence_alt_max_m,
            ..
        } => {
            let cone = cone_slope
                .filter(|&slope| slope >= MIN_CONE_SLOPE)
                .map_or(f64::INFINITY, |slope| home_amsl + slope * distance_m);
            let fence = fence_alt_max_m.map_or(f64::INFINITY, |max_m| home_amsl + max_m);
            planned.min(cone).min(fence)
        }
        ReturnModel::Px4 {
            return_alt_m: r,
            cone,
            ..
        } => {
            let dest_amsl_m = dest_amsl_m.unwrap_or(planned - r);
            return px4_return_amsl(cone, r, dest_amsl_m, start_amsl_m, distance_m);
        }
    };
    lowered.max(start_amsl_m)
}

/// The altitude above sea level each mission landing lands at (L10a), by candidate: above home,
/// above sea level, or for a landing above the terrain the lowest ground under it, which is below
/// where it lands. `None` for every other target.
async fn landing_amsl(
    candidates: &[ReturnTarget],
    home_amsl: f64,
    terrain: &Terrain,
) -> Vec<Option<Result<f64, Value>>> {
    let on_terrain: Vec<LonLat> = candidates
        .iter()
        .filter(|target| {
            target
                .landing
                .is_some_and(|alt| alt.frame == AltitudeFrame::Terrain)
        })
        .map(|target| lonlat(target.at))
        .collect();
    let mut grounds = if on_terrain.is_empty() {
        Vec::new()
    } else {
        match terrain.standing_ground(&on_terrain).await {
            Ok(grounds) => grounds
                .into_iter()
                .map(|ground| match ground {
                    Elevation::Known { amsl_m, .. } => Ok(amsl_m),
                    Elevation::Unknown { reason } => Err(json!(reason)),
                })
                .collect(),
            Err(refusal) => vec![Err(refusal_reason(refusal)); on_terrain.len()],
        }
    }
    .into_iter();
    candidates
        .iter()
        .map(|target| {
            let alt = target.landing?;
            Some(match alt.frame {
                AltitudeFrame::Relative => Ok(home_amsl + alt.m),
                AltitudeFrame::Amsl => Ok(alt.m),
                AltitudeFrame::Terrain => grounds.next().expect("one ground per terrain landing"),
            })
        })
        .collect()
}

/// PX4 1.18 `computeReturnAltitude` (`navigator/rtl.cpp:601-640`): the altitude above sea level of
/// a return from a start `start_amsl_m` high and `distance_m` from a destination `dest_amsl_m`
/// high, `return_alt_m` being `RTL_RETURN_ALT`.
pub fn px4_return_amsl(
    cone: Option<Px4Cone>,
    return_alt_m: f64,
    dest_amsl_m: f64,
    start_amsl_m: f64,
    distance_m: f64,
) -> f64 {
    let max_m = dest_amsl_m + return_alt_m;
    let Some(cone) = cone else {
        return start_amsl_m.max(max_m);
    };
    let return_m = if distance_m <= cone.acc_rad_m {
        dest_amsl_m + 2.0 * distance_m
    } else {
        let within_cone = if distance_m <= cone.min_dist_m {
            let cone_m = distance_m / cone.half_angle_deg.to_radians().tan() + dest_amsl_m;
            cone_m.min(max_m)
        } else {
            max_m
        };
        within_cone.max(dest_amsl_m + 2.0 * cone.acc_rad_m)
    };
    // PX4 `math::constrain` (`Limits.hpp:110-123`). Its order matters when the start is above the
    // maximum (L11f).
    if return_m < start_amsl_m {
        start_amsl_m
    } else if return_m > max_m {
        max_m
    } else {
        return_m
    }
}

/// The highest ground under each line, or why it is unknown, read in as few terrain calls as
/// the per-call limits allow, [`CALLS_AT_ONCE`] at a time.
async fn ceilings(
    terrain: &Terrain,
    lines: &[(LonLat, LonLat)],
    resolution_m: f64,
) -> Vec<Result<f64, Value>> {
    let mut calls = vec![Call::default()];
    for (line, &(from, to)) in lines.iter().enumerate() {
        let mut call = calls.last_mut().expect("never empty");
        // Read a line that ends where the call stands backwards, so no stretch joins the two.
        let (a, b) = if call.points.last() == Some(&to) {
            (to, from)
        } else {
            (from, to)
        };
        let (points, cells) = call.cost(a, b, resolution_m);
        if call.points.len() + points > MAX_PATH_SAMPLES || call.cells + cells > CALL_CELLS {
            calls.push(Call::default());
            call = calls.last_mut().expect("just pushed");
        }
        call.push(a, b, line, resolution_m);
    }
    let mut ceilings = vec![Ok(f64::NEG_INFINITY); lines.len()];
    let mut reads = stream::iter(calls)
        .map(|call| call.read(terrain))
        .buffer_unordered(CALLS_AT_ONCE);
    while let Some(read) = reads.next().await {
        for (line, ceiling) in read {
            ceilings[line] = ceiling;
        }
    }
    ceilings
}

/// One terrain path: stretches that are lines, joined by stretches read for none.
#[derive(Default)]
struct Call {
    points: Vec<LonLat>,
    /// The line each stretch is, by index.
    legs: Vec<Option<usize>>,
    cells: usize,
}

impl Call {
    /// The points and cells the stretch from `a` to `b` adds.
    fn cost(&self, a: LonLat, b: LonLat, resolution_m: f64) -> (usize, usize) {
        let cells = cells_between(a, b, resolution_m);
        match self.points.last() {
            None => (2, cells),
            Some(&last) if last == a => (1, cells),
            Some(&last) => (2, cells + cells_between(last, a, resolution_m)),
        }
    }

    fn push(&mut self, a: LonLat, b: LonLat, line: usize, resolution_m: f64) {
        self.cells += self.cost(a, b, resolution_m).1;
        match self.points.last() {
            None => self.points.push(a),
            Some(&last) if last == a => {}
            Some(_) => {
                self.points.push(a);
                self.legs.push(None);
            }
        }
        self.points.push(b);
        self.legs.push(Some(line));
    }

    /// Each line's ceiling, by line index.
    async fn read(self, terrain: &Terrain) -> Vec<(usize, Result<f64, Value>)> {
        if self.legs.is_empty() {
            return Vec::new();
        }
        // One sample a stretch: only the ceilings are read.
        let profile = terrain.path(&self.points, f64::INFINITY).await;
        let ceiling = |n: usize| match &profile {
            Ok(profile) => match profile.legs[n].ceiling {
                Elevation::Known { amsl_m, .. } => Ok(amsl_m),
                Elevation::Unknown { reason } => Err(json!(reason)),
            },
            Err(refusal) => Err(refusal_reason(*refusal)),
        };
        self.legs
            .iter()
            .enumerate()
            .filter_map(|(n, line)| line.map(|line| (line, ceiling(n))))
            .collect()
    }
}

pub(crate) fn refusal_reason(refusal: TerrainRefusal) -> Value {
    match refusal {
        TerrainRefusal::TooManyTiles { .. } => json!("area_too_large"),
        TerrainRefusal::PathTooLong { .. } => json!("path_too_long"),
    }
}

/// The widest gap between samples on the line from `a` to `b` that no cell fits between. A cell is
/// narrower east-west than `resolution_m`, by the cosine of its latitude.
pub(crate) fn spacing_m(a: LonLat, b: LonLat, resolution_m: f64) -> f64 {
    resolution_m * a.lat.abs().max(b.lat.abs()).to_radians().cos()
}

/// About how many terrain cells the straight line from `a` to `b` crosses. A cell spans as many
/// degrees east-west as north-south, where it is `resolution_m` long.
pub(crate) fn cells_between(a: LonLat, b: LonLat, resolution_m: f64) -> usize {
    let degrees = (b.lat - a.lat).abs() + (b.lon - a.lon).abs();
    (degrees.to_radians() * EARTH_RADIUS_M / resolution_m).ceil() as usize + 2
}

/// Ground distance over a short line, on a sphere, flat at the line's mean latitude.
pub(crate) fn ground_m(a: LonLat, b: LonLat) -> f64 {
    let mean_lat = ((a.lat + b.lat) / 2.0).to_radians();
    let north = (b.lat - a.lat).to_radians();
    let east = (b.lon - a.lon).to_radians() * mean_lat.cos();
    EARTH_RADIUS_M * north.hypot(east)
}

pub(crate) fn lonlat(p: PlanPoint) -> LonLat {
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
