//! The search, the checks and the finished plan, step for step as the old `plan_fleet_survey`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::allocation::{
    Candidate, Routes, SearchSpace, block_key, permutations, permutations_of, search,
};
use super::cells::{Sweep, cells_of};
use super::clash::{
    Approach, BoundaryTiming, NearMiss, boundary_timing, clash_facts, has_clash, leg_approach,
    near_miss,
};
use super::coverage::{Footprint, MIN_MULTI_VIEW, MIN_SEEN_ONCE, PhotoCoverage, photo_coverage};
use super::cross::{block_region, cross_pass};
use super::dynamics::{FlightDynamics, Xyz, path_time, profile_time, profile_timestamps};
use super::geom::{Frame, Poly, Region, Xy, cmp_xy, dist, lines_distance, py_round, xy};
use super::layers::{
    SLOPE_OPTIONS, Slopes, VERTICAL, flight_profile, landing_order, launch_order, survey_span,
};
use super::lines::sweep_lines;
use super::spiral::{expanding_square, split_by_length};
use super::terrain::{SurveyTerrain, path_clearance};
use super::zones::SoftZones;
use super::{
    CheckedRequest, Control, ENGINE_VERSION, FleetApproach, FleetBoundaryTiming, FleetChecks,
    FleetCoverage, FleetFlightPoint, FleetObjective, FleetPattern, FleetPurpose, FleetRejection,
    FleetRejectionCode, FleetSurveyPlan, FleetTerrainCheck, FleetTerrainGap, FleetVehiclePlan,
    SurveyRunStage, plan_point,
};
use crate::plan::{Georeferencing, SurveyBasis};
use crate::separation::SeparationMinimum;
use crate::validate::MAX_MISSION_ITEMS;

mod finish;

use finish::{
    coverage_shortfall, finish, horizontal_margin, nearest, no_plan_facts, separation_detail,
    separation_detail_with,
};

const CHECKED_CANDIDATES: usize = 400;
const CHECKED_COMBOS: usize = 40;
const SEPARATION_SLACK: f64 = 0.10;
/// Candidates re-measured to explain a separation refusal, fastest first. Measuring all made the
/// refusal seconds late.
const NEAR_MISS_CANDIDATES: usize = 100;
/// Homes within this radius cannot be separated horizontally; the pad order does that. Left out
/// of the horizontal margin.
const HOME_ZONE_M: f64 = 50.0;
const LANE_OVERHEAD_ITEMS: usize = 6;
const MIN_TERRAIN_CLEARANCE_M: f64 = 15.0;
/// The line spacing flown is rounded narrower than asked, so block edges drift; 2 m let a 3D
/// second grid come to 29.2 m of a neighbour.
const CROSS_PASS_MARGIN_M: f64 = 4.0;

/// The stages a candidate can reach, nearest first.
const STAGES: [&str; 4] = ["items", "separation", "boundary_time", "coverage"];

/// Layers and slopes chosen for each vehicle's route.
#[derive(Debug, Clone, PartialEq)]
struct Choice {
    routes: Vec<Vec<Xy>>,
    layers: Vec<f64>,
    slopes: Vec<Slopes>,
}

enum Blocked {
    Space(Vec<Choice>),
    Time(Option<f64>),
    /// Every remaining combination is slower than a plan already chosen.
    Pruned,
}

struct Found {
    makespan: f64,
    total: f64,
    choice: Choice,
    approaches: Vec<Approach>,
    timings: Vec<BoundaryTiming>,
}

/// Memos shared by every candidate: the same route, entry and exit cost the same.
struct ZoneCost<'a> {
    zones: &'a SoftZones,
    weight: f64,
    speed: f64,
    survey_memo: HashMap<Vec<(u64, u64)>, (f64, f64)>,
    folded_memo: HashMap<FoldedKey, Vec<Folded>>,
}

impl ZoneCost<'_> {
    fn transit(&self, a: Xy, b: Xy) -> Vec<Xy> {
        self.zones.transit(a, b, self.weight, self.speed)
    }
}

fn bits(p: Xy) -> (u64, u64) {
    (p.x.to_bits(), p.y.to_bits())
}

/// A route by the bits of its points.
type RouteKey = Vec<(u64, u64)>;
/// A vehicle and the entry and exit of its route.
type FoldedKey = (usize, (u64, u64), (u64, u64));
/// One layer and slope of a folded route: layer, slopes, seconds, metres inside zones.
type Folded = (f64, Slopes, f64, f64);
/// A split: heading bits, sweep, blocks.
type SplitKey = (u64, Option<Sweep>, Vec<(usize, usize)>);

fn route_key(route: &[Xy]) -> RouteKey {
    route.iter().copied().map(bits).collect()
}

/// Per split (heading, sweep, cut), the farthest stage its best candidate reached.
#[derive(Default)]
struct Rejections {
    reached: Vec<(SplitKey, usize)>,
    misses: Vec<Vec<Choice>>,
}

impl Rejections {
    fn note(&mut self, cand: &Candidate, stage: &str) {
        let index = STAGES
            .iter()
            .position(|s| *s == stage)
            .expect("known stage");
        let key = (cand.theta_deg.to_bits(), cand.sweep, cand.blocks.clone());
        match self.reached.iter_mut().find(|(k, _)| *k == key) {
            Some((_, reached)) => *reached = (*reached).max(index),
            None => self.reached.push((key, index)),
        }
    }

    fn counts(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for (_, i) in &self.reached {
            counts[*i] += 1;
        }
        counts
    }
}

struct Ctx<'a> {
    c: &'a CheckedRequest,
    survey: Region,
    zones: SoftZones,
}

impl Ctx<'_> {
    fn dyn_(&self) -> &FlightDynamics {
        &self.c.dynamics
    }

    fn alt(&self) -> f64 {
        self.c.inputs.altitude_m
    }

    fn n(&self) -> usize {
        self.c.homes.len()
    }

    fn profile(&self, choice: &Choice, d: usize, cost: &ZoneCost<'_>) -> Vec<Xyz> {
        flight_profile(
            self.c.homes[d],
            &choice.routes[d],
            choice.layers[d],
            self.alt(),
            self.dyn_(),
            choice.slopes[d],
            &|a, b| cost.transit(a, b),
        )
    }

    fn coverage_trigger(&self) -> f64 {
        let inputs = &self.c.inputs;
        // Search is video: frames are counted along the whole sweep.
        if self.c.request.purpose == FleetPurpose::Search {
            inputs.footprint_along_m / 10.0
        } else {
            inputs.trigger_distance_m
        }
    }

    fn footprint(&self) -> Footprint {
        let inputs = &self.c.inputs;
        Footprint {
            trigger_distance_m: self.coverage_trigger(),
            across_m: inputs.footprint_across_m,
            along_m: inputs.footprint_along_m,
            ahead_m: inputs.footprint_ahead_m,
            frame_at_turns: self.c.request.purpose == FleetPurpose::Search,
        }
    }

    fn enough(&self, cover: &PhotoCoverage) -> bool {
        if self.c.request.purpose == FleetPurpose::Search {
            cover.swept()
        } else {
            cover.ok()
        }
    }

    fn lead_in_m(&self) -> f64 {
        let inputs = &self.c.inputs;
        let near_edge = inputs.footprint_ahead_m - inputs.footprint_along_m / 2.0;
        0.0f64.max(near_edge + self.coverage_trigger())
    }

    /// A line meeting the edge at a slant leaves a triangle unseen at one corner of the frame's
    /// near edge; lead in until both corners start outside the area.
    fn lead_in_from_edge(&self, route: &[Xy]) -> Vec<Xy> {
        let inputs = &self.c.inputs;
        let lead = self.lead_in_m();
        if inputs.footprint_ahead_m <= 0.0 || route.len() < 2 {
            return route.to_vec();
        }
        let (p0, p1) = (route[0], route[1]);
        let length = (p1.x - p0.x).hypot(p1.y - p0.y);
        let (ux, uy) = ((p1.x - p0.x) / length, (p1.y - p0.y) / length);
        let near = inputs.footprint_ahead_m - inputs.footprint_along_m / 2.0;
        let half = inputs.footprint_across_m / 2.0;
        for extra in 0..=(inputs.footprint_across_m.ceil() as i64) {
            let back = lead + extra as f64 - near;
            let outside = [1.0, -1.0].iter().all(|&s| {
                let e = xy(
                    p0.x - ux * back + s * half * -uy,
                    p0.y - uy * back + s * half * ux,
                );
                !self.survey.contains(e)
            });
            if outside {
                return lead_in(route, lead + extra as f64);
            }
        }
        lead_in(route, lead)
    }
}

fn lead_in(route: &[Xy], lead_m: f64) -> Vec<Xy> {
    if lead_m <= 0.0 || route.len() < 2 {
        return route.to_vec();
    }
    let (p0, p1) = (route[0], route[1]);
    let length = (p1.x - p0.x).hypot(p1.y - p0.y);
    let mut out = vec![xy(
        p0.x - (p1.x - p0.x) / length * lead_m,
        p0.y - (p1.y - p0.y) / length * lead_m,
    )];
    out.extend_from_slice(&route[1..]);
    out
}

fn too_many_items(routes: &[Vec<Xy>]) -> bool {
    routes
        .iter()
        .any(|r| r.len() + 4 + LANE_OVERHEAD_ITEMS > MAX_MISSION_ITEMS)
}

fn reject(code: FleetRejectionCode, params: Value) -> FleetRejection {
    FleetRejection::new(code, params)
}

/// The coverage of a set of routes, by the sorted routes: coverage only adds the photos along each
/// route, so a candidate that differs only in who flies which block is not measured again.
struct CoverageMemo {
    entries: Vec<(Vec<RouteKey>, PhotoCoverage)>,
}

impl CoverageMemo {
    fn covered(&mut self, ctx: &Ctx<'_>, routes: &[Vec<Xy>]) -> PhotoCoverage {
        let mut sorted: Vec<&Vec<Xy>> = routes.iter().collect();
        sorted.sort_by(|a, b| {
            for (p, q) in a.iter().zip(b.iter()) {
                let o = cmp_xy(p, q);
                if o.is_ne() {
                    return o;
                }
            }
            a.len().cmp(&b.len())
        });
        let key: Vec<Vec<(u64, u64)>> = sorted.iter().map(|r| route_key(r)).collect();
        if let Some((_, found)) = self.entries.iter().find(|(k, _)| *k == key) {
            return found.clone();
        }
        let slices: Vec<&[Xy]> = sorted.iter().map(|r| r.as_slice()).collect();
        let found = photo_coverage(&ctx.survey, &slices, &ctx.footprint());
        self.entries.push((key, found.clone()));
        found
    }
}

pub(super) fn plan(
    c: &CheckedRequest,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
    control: &Control,
) -> Option<Result<FleetSurveyPlan, FleetRejection>> {
    let ctx = Ctx {
        c,
        survey: c.survey_region(),
        zones: SoftZones::new(&c.zone_polys),
    };
    let n = ctx.n();
    let spacing = c.inputs.line_spacing_m;
    let cost = ZoneCost {
        zones: &ctx.zones,
        weight: c.weight_s_per_m,
        speed: c.dynamics.cruise_speed_ms,
        survey_memo: HashMap::new(),
        folded_memo: HashMap::new(),
    };
    if let FleetPattern::ExpandingSquare { datum } = &c.request.pattern {
        let center = c.frame.xy(simi_geo::LonLat {
            lon: datum.lon_deg,
            lat: datum.lat_deg,
        });
        return plan_expanding_square(&ctx, center, cost, terrain, control);
    }
    let space = SearchSpace {
        area: &c.area,
        homes: &c.homes,
        spacing_m: spacing,
        survey_alt_m: ctx.alt(),
        dynamics: c.dynamics,
        sweeps: if c.boundary {
            vec![Some(Sweep::Ascending), Some(Sweep::Descending)]
        } else {
            vec![None]
        },
        soft_zones: &c.zone_polys,
        soft_weight_s_per_m: c.weight_s_per_m,
        survey: c.survey_area.as_ref(),
    };
    let (candidates, routes) = search(&space, control)?;
    if candidates.is_empty() {
        return Some(Err(reject(
            FleetRejectionCode::SurveyNoAllocation,
            json!({ "vehicles": n, "boundary_ordered": c.boundary }),
        )));
    }
    plan_parallel(&ctx, &candidates, &routes, cost, terrain, control)
}

fn plan_parallel(
    ctx: &Ctx<'_>,
    candidates: &[Candidate],
    routes: &Routes,
    mut cost: ZoneCost<'_>,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
    control: &Control,
) -> Option<Result<FleetSurveyPlan, FleetRejection>> {
    let c = ctx.c;
    let n = ctx.n();
    let alt = ctx.alt();
    let spacing = c.inputs.line_spacing_m;
    let max_separation = c.request.objective == FleetObjective::MaxSeparation;
    let slack = if max_separation {
        1.0 + SEPARATION_SLACK
    } else {
        1.0
    };
    let slope_saving = alt / c.dynamics.climb_speed_ms + alt / c.dynamics.descent_speed_ms;
    let mut feasible: Vec<(f64, f64, &Candidate, Found)> = Vec::new();
    let mut tally = Rejections::default();
    let mut best_gap: Option<f64> = None;
    let mut best: Option<(f64, f64)> = None;
    let mut memo = CoverageMemo {
        entries: Vec::new(),
    };
    let checked = &candidates[..candidates.len().min(CHECKED_CANDIDATES)];
    let mut examined = 0;
    for (rank, cand) in checked.iter().enumerate() {
        if control.cancelled() {
            return None;
        }
        control.progress(SurveyRunStage::Check, rank + 1, checked.len());
        if let Some((b, _)) = best
            && cand.makespan_s - slope_saving > b * slack
        {
            break;
        }
        examined += 1;
        let cand_routes: Vec<Vec<Xy>> = (0..n)
            .map(|d| {
                let key = block_key(cand.theta_deg, cand.sweep, cand.block_of(d), d);
                ctx.lead_in_from_edge(&routes[&key].1.points)
            })
            .collect();
        if too_many_items(&cand_routes) {
            tally.note(cand, "items");
            continue;
        }
        match first_safe_combo(ctx, &cand_routes, best, slack, &mut cost) {
            Err(Blocked::Time(gap)) => {
                tally.note(cand, "boundary_time");
                if let Some(g) = gap
                    && best_gap.is_none_or(|b| g > b)
                {
                    best_gap = Some(g);
                }
            }
            Err(Blocked::Space(choices)) => {
                tally.note(cand, "separation");
                tally.misses.push(choices);
            }
            // A faster plan that passed coverage exists; not a refusal.
            Err(Blocked::Pruned) => {}
            Ok(found) => {
                tally.note(cand, "coverage");
                let key = (found.makespan, found.total);
                let improves = best.is_none_or(|b| key < b);
                let routes = found.choice.routes.clone();
                feasible.push((found.makespan, found.total, cand, found));
                // A plan short of coverage as the bar would cut every slower candidate.
                if improves && ctx.enough(&memo.covered(ctx, &routes)) {
                    best = Some(key);
                }
            }
        }
    }
    control.progress(SurveyRunStage::Coverage, 0, 1);
    let mut by_time: Vec<usize> = (0..feasible.len()).collect();
    by_time.sort_by(|&a, &b| {
        (feasible[a].0, feasible[a].1)
            .partial_cmp(&(feasible[b].0, feasible[b].1))
            .expect("finite times")
    });
    let fastest = by_time
        .iter()
        .copied()
        .find(|&i| ctx.enough(&memo.covered(ctx, &feasible[i].3.choice.routes)));
    let counts = tally.counts();
    let Some(fastest) = fastest else {
        if feasible.is_empty() && counts[2] > 0 {
            // Even with space-blocked candidates in the mix this reason leads: the operator's
            // remedy (fewer vehicles, a coarser GSD) is the same.
            return Some(Err(reject(
                FleetRejectionCode::SurveyBoundaryTimeGapShort,
                json!({
                    "checked": examined,
                    "line_spacing_m": py_round(spacing, 1),
                    "best_gap_s": best_gap.map(|g| py_round(g, 0) as i64),
                    "min_gap_s": c.time_margin.min_gap_s,
                    "launch_spread_s": c.time_margin.launch_spread_s,
                }),
            )));
        }
        let mut detail = separation_detail(ctx, &tally.misses, &cost);
        if !feasible.is_empty() {
            // With a separated plan the shortfall is coverage; the other splits' clashes ride along.
            let mut best_cover: Option<&PhotoCoverage> = None;
            for (_, cover) in &memo.entries {
                if best_cover.is_none_or(|b| {
                    (cover.seen_once, cover.multi_view) > (b.seen_once, b.multi_view)
                }) {
                    best_cover = Some(cover);
                }
            }
            if let Some(cover) = best_cover {
                detail.extend(coverage_shortfall(cover, &c.frame));
            }
        }
        return Some(Err(reject(
            FleetRejectionCode::SurveyNoFeasiblePlan,
            no_plan_facts(counts, n, examined, c.boundary, detail),
        )));
    };
    let mut pick = fastest;
    if max_separation && n >= 2 {
        let limit = feasible[fastest].0 * slack;
        let mut pool: Vec<(f64, f64, usize)> = by_time
            .iter()
            .copied()
            .filter(|&i| feasible[i].0 <= limit)
            .map(|i| {
                let margin = horizontal_margin(&feasible[i].3.choice.routes, &c.homes);
                (-py_round(margin, 1), feasible[i].0, i)
            })
            .collect();
        pool.sort_by(|a, b| (a.0, a.1).partial_cmp(&(b.0, b.1)).expect("finite"));
        pick = pool
            .iter()
            .map(|p| p.2)
            .find(|&i| ctx.enough(&memo.covered(ctx, &feasible[i].3.choice.routes)))
            .expect("the fastest is in the pool and passed");
    }
    let fastest_s = feasible[fastest].0;
    let (_, _, cand, found) = feasible.swap_remove(pick);
    let cand = cand.clone();
    let cover = memo.covered(ctx, &found.choice.routes);
    let (choice, approaches, timings) = if c.request.purpose == FleetPurpose::Model3d {
        // A crossed grid ends elsewhere, so separation is judged again.
        match cross_passes(ctx, &cand, &found.choice, &mut cost) {
            Ok(crossed) => crossed,
            Err(rejection) => return Some(Err(rejection)),
        }
    } else {
        (found.choice, found.approaches, found.timings)
    };
    let lines = sweep_lines(&ctx.survey, cand.theta_deg, spacing);
    let line_info: Vec<(usize, usize, usize, Xy)> = (0..n)
        .map(|d| {
            let (lo, hi) = cand.block_of(d);
            let ends: Vec<Xy> = lines[lo..hi]
                .iter()
                .flatten()
                .flat_map(|s| [s.a, s.b])
                .collect();
            (
                lo + 1,
                hi,
                cells_of(&lines, lo, hi).len(),
                nearest(&ends, c.homes[d]),
            )
        })
        .collect();
    Some(finish(
        ctx,
        &cost,
        &choice,
        &approaches,
        &timings,
        &cover,
        &line_info,
        cand.theta_deg,
        lines.len(),
        fastest_s,
        candidates.len(),
        terrain,
    ))
}

fn plan_expanding_square(
    ctx: &Ctx<'_>,
    center: Xy,
    mut cost: ZoneCost<'_>,
    terrain: Result<&SurveyTerrain, FleetTerrainGap>,
    control: &Control,
) -> Option<Result<FleetSurveyPlan, FleetRejection>> {
    let c = ctx.c;
    let n = ctx.n();
    let spacing = c.inputs.line_spacing_m;
    let (minx, miny, maxx, maxy) = ctx.survey.bounds();
    let half = (center.x - minx)
        .max(maxx - center.x)
        .max(center.y - miny)
        .max(maxy - center.y);
    let spiral = expanding_square(center, spacing, half);
    let mut parts = split_by_length(&spiral, n);
    // The outer pieces start where an inner one ended looking ahead, so only the innermost leads in.
    parts[0] = lead_in(&parts[0], ctx.lead_in_m());
    let boundary = n >= 2;
    if too_many_items(&parts) {
        return Some(Err(reject(
            FleetRejectionCode::SurveyNoFeasiblePlan,
            no_plan_facts(
                [1, 0, 0, 0],
                n,
                0,
                boundary,
                Map::from_iter([("reason".to_owned(), json!("items"))]),
            ),
        )));
    }
    let perms = permutations(n);
    let checked = perms.len();
    let mut found_best: Option<Found> = None;
    let mut best_gap: Option<f64> = None;
    let mut misses: Vec<Vec<Choice>> = Vec::new();
    let boundary_ctx = BoundaryCtx { boundary };
    for perm in &perms {
        if control.cancelled() {
            return None;
        }
        let routes: Vec<Vec<Xy>> = perm.iter().map(|&p| parts[p].clone()).collect();
        match first_safe_combo_with(ctx, &routes, None, 1.0, &mut cost, boundary_ctx) {
            Err(blocked) => match blocked {
                Blocked::Time(gap) => {
                    if let Some(g) = gap
                        && best_gap.is_none_or(|b| g > b)
                    {
                        best_gap = Some(g);
                    }
                    misses.push(Vec::new());
                }
                Blocked::Space(choices) => misses.push(choices),
                Blocked::Pruned => misses.push(Vec::new()),
            },
            Ok(found) => {
                if found_best
                    .as_ref()
                    .is_none_or(|b| (found.makespan, found.total) < (b.makespan, b.total))
                {
                    found_best = Some(found);
                }
            }
        }
    }
    let Some(found) = found_best else {
        if let Some(gap) = best_gap {
            return Some(Err(reject(
                FleetRejectionCode::SurveyBoundaryTimeGapShort,
                json!({
                    "checked": checked,
                    "line_spacing_m": py_round(spacing, 1),
                    "best_gap_s": py_round(gap, 0) as i64,
                    "min_gap_s": c.time_margin.min_gap_s,
                    "launch_spread_s": c.time_margin.launch_spread_s,
                }),
            )));
        }
        let detail = separation_detail_with(ctx, &misses, &cost, boundary);
        return Some(Err(reject(
            FleetRejectionCode::SurveyNoFeasiblePlan,
            no_plan_facts([0, 1, 0, 0], n, checked, boundary, detail),
        )));
    };
    let order = perms
        .iter()
        .find(|perm| (0..n).all(|d| found.choice.routes[d] == parts[perm[d]]))
        .expect("the routes are a permutation of the pieces")
        .clone();
    let slices: Vec<&[Xy]> = found.choice.routes.iter().map(Vec::as_slice).collect();
    let cover = photo_coverage(&ctx.survey, &slices, &ctx.footprint());
    if !ctx.enough(&cover) {
        return Some(Err(reject(
            FleetRejectionCode::SurveyNoFeasiblePlan,
            no_plan_facts(
                [0, 0, 0, 1],
                n,
                checked,
                boundary,
                coverage_shortfall(&cover, &c.frame),
            ),
        )));
    }
    // A spiral has no line numbers; the piece number (from the inside, 1) stands in.
    let line_info: Vec<(usize, usize, usize, Xy)> = (0..n)
        .map(|d| {
            (
                order[d] + 1,
                order[d] + 1,
                1,
                nearest(&found.choice.routes[d], c.homes[d]),
            )
        })
        .collect();
    Some(finish(
        ctx,
        &cost,
        &found.choice,
        &found.approaches,
        &found.timings,
        &cover,
        &line_info,
        0.0,
        spiral.len() - 1,
        found.makespan,
        checked,
        terrain,
    ))
}

#[derive(Clone, Copy)]
struct BoundaryCtx {
    boundary: bool,
}

fn first_safe_combo(
    ctx: &Ctx<'_>,
    routes: &[Vec<Xy>],
    best: Option<(f64, f64)>,
    slack: f64,
    cost: &mut ZoneCost<'_>,
) -> Result<Found, Blocked> {
    let boundary = BoundaryCtx {
        boundary: ctx.c.boundary,
    };
    first_safe_combo_with(ctx, routes, best, slack, cost, boundary)
}

/// The fastest layer and slope combination that keeps separation. Survey stretches stop at both
/// ends, so their time does not depend on layer or slope: each route is folded to its entry and
/// exit, timed per layer and slope, and corrected.
fn first_safe_combo_with(
    ctx: &Ctx<'_>,
    routes: &[Vec<Xy>],
    best: Option<(f64, f64)>,
    slack: f64,
    cost: &mut ZoneCost<'_>,
    boundary: BoundaryCtx,
) -> Result<Found, Blocked> {
    let c = ctx.c;
    let n = routes.len();
    let dyn_ = c.dynamics;
    let alt = ctx.alt();
    let layers_all = &c.layers_all;
    let mut per: HashMap<(usize, u64, Slopes), f64> = HashMap::new();
    let mut exposure: HashMap<(usize, u64, Slopes), f64> = HashMap::new();
    for d in 0..n {
        let (entry, exit) = (routes[d][0], routes[d][routes[d].len() - 1]);
        let rkey = route_key(&routes[d]);
        if !cost.survey_memo.contains_key(&rkey) {
            let value = (
                path_time(&dyn_, &routes[d]) - path_time(&dyn_, &[entry, exit]),
                cost.zones.exposure(&routes[d]),
            );
            cost.survey_memo.insert(rkey.clone(), value);
        }
        let (correction, survey_exposure) = cost.survey_memo[&rkey];
        let fkey = (d, bits(entry), bits(exit));
        if !cost.folded_memo.contains_key(&fkey) {
            let mut folded_at = Vec::new();
            for &h in layers_all {
                for slopes in SLOPE_OPTIONS {
                    let folded = flight_profile(
                        c.homes[d],
                        &[entry, exit],
                        h,
                        alt,
                        &dyn_,
                        slopes,
                        &|a, b| cost.transit(a, b),
                    );
                    let flat: Vec<Xy> = folded.iter().map(|q| q.p).collect();
                    folded_at.push((
                        h,
                        slopes,
                        profile_time(&dyn_, &folded),
                        cost.zones.exposure(&flat) - cost.zones.segment_exposure(entry, exit),
                    ));
                }
            }
            cost.folded_memo.insert(fkey, folded_at);
        }
        for &(h, slopes, folded_s, folded_exposure) in &cost.folded_memo[&fkey] {
            per.insert((d, h.to_bits(), slopes), folded_s + correction);
            exposure.insert((d, h.to_bits(), slopes), folded_exposure + survey_exposure);
        }
    }
    let mut combos: Vec<(f64, f64, Vec<f64>, Vec<Slopes>)> = Vec::new();
    for layers in permutations_of(layers_all, n) {
        let fastest: Vec<Slopes> = layers
            .iter()
            .enumerate()
            .map(|(d, h)| {
                let mut best_s = SLOPE_OPTIONS[0];
                for s in &SLOPE_OPTIONS[1..] {
                    if per[&(d, h.to_bits(), *s)] < per[&(d, h.to_bits(), best_s)] {
                        best_s = *s;
                    }
                }
                best_s
            })
            .collect();
        let vertical = vec![VERTICAL; n];
        let options = if fastest == vertical {
            vec![fastest]
        } else {
            vec![fastest, vertical]
        };
        for slopes in options {
            let ts: Vec<f64> = (0..n)
                .map(|d| per[&(d, layers[d].to_bits(), slopes[d])])
                .collect();
            // The sum, not the longest: cutting one vehicle's share sends another far around.
            let zone = cost.weight
                * (0..n)
                    .map(|d| exposure[&(d, layers[d].to_bits(), slopes[d])])
                    .fold(0.0, |a, b| a + b);
            let max = ts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let sum = ts.iter().fold(0.0, |a, b| a + b);
            combos.push((
                py_round(max + zone, 3),
                py_round(sum, 3),
                layers.clone(),
                slopes,
            ));
        }
    }
    combos.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then_with(|| {
                for (x, y) in a.2.iter().zip(&b.2) {
                    let o = x.total_cmp(y);
                    if o.is_ne() {
                        return o;
                    }
                }
                std::cmp::Ordering::Equal
            })
            .then_with(|| a.3.cmp(&b.3))
    });
    let mut time_blocked: Option<Option<f64>> = None;
    let mut space_blocked: Vec<Choice> = Vec::new();
    for (makespan, total, layers, slopes) in combos.into_iter().take(CHECKED_COMBOS) {
        if let Some((b, _)) = best
            && makespan > b * slack
        {
            // The rest are slower than a plan already chosen; separation did not drop them.
            return Err(Blocked::Pruned);
        }
        let choice = Choice {
            routes: routes.to_vec(),
            layers,
            slopes,
        };
        match separation(ctx, &choice, cost, boundary.boundary) {
            Ok((approaches, timings)) => {
                return Ok(Found {
                    makespan,
                    total,
                    choice,
                    approaches,
                    timings,
                });
            }
            Err(Blocked::Time(gap)) => {
                // The old `verdict.gap_s or -inf`: a gap of exactly 0 counts as none.
                let g = gap.filter(|g| *g != 0.0).unwrap_or(f64::NEG_INFINITY);
                let replace = match time_blocked {
                    None | Some(None) => true,
                    Some(Some(held)) => g > held,
                };
                if replace {
                    time_blocked = Some(gap);
                }
            }
            Err(Blocked::Space(_)) => space_blocked.push(choice),
            Err(Blocked::Pruned) => {}
        }
    }
    Err(match time_blocked {
        Some(gap) => Blocked::Time(gap),
        None => Blocked::Space(space_blocked),
    })
}

/// Separation of one choice: clashes first, then each pair's legs. Takeoff columns are the pad
/// order's, but a stretch below its own layer must not pass another vehicle's column, whose time
/// no order sets.
fn separation(
    ctx: &Ctx<'_>,
    choice: &Choice,
    cost: &ZoneCost<'_>,
    boundary: bool,
) -> Result<(Vec<Approach>, Vec<BoundaryTiming>), Blocked> {
    let c = ctx.c;
    let n = choice.routes.len();
    let alt = ctx.alt();
    let profiles: Vec<Vec<Xyz>> = (0..n).map(|d| ctx.profile(choice, d, cost)).collect();
    if has_clash(
        &profiles,
        &choice.layers,
        &c.homes,
        alt,
        c.h_min,
        c.v_min,
        boundary,
    ) {
        return Err(Blocked::Space(Vec::new()));
    }
    let spans: Vec<(usize, usize)> = profiles
        .iter()
        .map(|p| {
            let (first, last) = survey_span(p, alt);
            (first - 1, last + 1)
        })
        .collect();
    let parts: Vec<[Vec<Xyz>; 3]> = profiles
        .iter()
        .zip(&spans)
        .map(|(p, &(first, last))| {
            [
                p[..=first].to_vec(),
                p[first..=last].to_vec(),
                p[last..].to_vec(),
            ]
        })
        .collect();
    let mut stamps: HashMap<usize, Vec<f64>> = HashMap::new();
    let minimum = SeparationMinimum {
        horizontal_m: c.h_min,
        vertical_m: c.v_min,
    };
    let mut timings: Vec<BoundaryTiming> = Vec::new();
    let mut kept: Vec<((usize, usize), Approach)> = Vec::new();
    for i in 0..n {
        for j in i + 1..n {
            for pa in 0..3 {
                for pb in 0..3 {
                    let found: Vec<Approach> = if boundary && pa == 1 && pb == 1 {
                        for d in [i, j] {
                            stamps
                                .entry(d)
                                .or_insert_with(|| profile_timestamps(&c.dynamics, &profiles[d]));
                        }
                        if let Some(timing) = boundary_timing(
                            i,
                            &profiles[i],
                            &stamps[&i],
                            spans[i],
                            j,
                            &profiles[j],
                            &stamps[&j],
                            spans[j],
                            c.h_min,
                            c.v_min,
                            c.time_margin,
                        ) {
                            if !timing.ok {
                                return Err(Blocked::Time(Some(timing.worst_gap_s)));
                            }
                            timings.push(timing);
                        }
                        vec![survey_approach(&profiles, &spans, i, j, &c.frame, c.h_min)]
                    } else {
                        let found: Vec<Approach> =
                            leg_approach(i, &parts[i][pa], j, &parts[j][pb], &c.frame, minimum)
                                .into_iter()
                                .collect();
                        if found.iter().any(|a| a.conflict) {
                            return Err(Blocked::Space(Vec::new()));
                        }
                        found
                    };
                    for a in found {
                        match kept.iter_mut().find(|(k, _)| *k == (i, j)) {
                            Some((_, held)) => {
                                if (a.horizontal_m, a.vertical_m)
                                    < (held.horizontal_m, held.vertical_m)
                                {
                                    *held = a;
                                }
                            }
                            None => kept.push(((i, j), a)),
                        }
                    }
                }
            }
        }
    }
    let mut approaches: Vec<Approach> = kept.into_iter().map(|(_, a)| a).collect();
    approaches.sort_by(|a, b| {
        (a.horizontal_m, a.vertical_m)
            .partial_cmp(&(b.horizontal_m, b.vertical_m))
            .expect("finite")
    });
    Ok((approaches, timings))
}

fn survey_approach(
    profiles: &[Vec<Xyz>],
    spans: &[(usize, usize)],
    i: usize,
    j: usize,
    frame: &Frame,
    h_min: f64,
) -> Approach {
    let run = |d: usize| -> Vec<Xy> {
        profiles[d][spans[d].0 + 1..spans[d].1]
            .iter()
            .map(|q| q.p)
            .collect()
    };
    let (horizontal, near_a, near_b) = super::geom::line_distance(&run(i), &run(j));
    let at = frame.lonlat(xy((near_a.x + near_b.x) / 2.0, (near_a.y + near_b.y) / 2.0));
    Approach {
        a: i,
        b: j,
        horizontal_m: horizontal,
        vertical_m: 0.0,
        at,
        conflict: horizontal < h_min,
    }
}

fn cross_passes(
    ctx: &Ctx<'_>,
    cand: &Candidate,
    choice: &Choice,
    cost: &mut ZoneCost<'_>,
) -> Result<(Choice, Vec<Approach>, Vec<BoundaryTiming>), FleetRejection> {
    let c = ctx.c;
    let spacing = c.inputs.line_spacing_m;
    let lines = sweep_lines(&ctx.survey, cand.theta_deg, spacing);
    let inset =
        (c.h_min + CROSS_PASS_MARGIN_M - spacing / 2.0).max(c.h_min / 2.0 + CROSS_PASS_MARGIN_M);
    let routes: Vec<Vec<Xy>> = choice
        .routes
        .iter()
        .enumerate()
        .map(|(d, first)| {
            let (lo, hi) = cand.block_of(d);
            let region = block_region(&lines, lo, hi, spacing, &ctx.survey);
            cross_pass(first, &region, cand.theta_deg, spacing, c.homes[d], inset)
                .unwrap_or_else(|| first.clone())
        })
        .collect();
    if too_many_items(&routes) {
        return Err(reject(
            FleetRejectionCode::SurveyCrossPassItems,
            json!({ "max_items": MAX_MISSION_ITEMS }),
        ));
    }
    match first_safe_combo(ctx, &routes, None, 1.0, cost) {
        Ok(found) => Ok((found.choice, found.approaches, found.timings)),
        Err(_) => Err(reject(
            FleetRejectionCode::SurveyCrossPassConflict,
            json!({}),
        )),
    }
}
