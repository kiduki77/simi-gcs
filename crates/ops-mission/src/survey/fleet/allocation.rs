//! Cutting one set of lines between the vehicles so the last one home lands earliest (old
//! `survey_block_allocation.py`). Every cut into contiguous blocks and every block-to-vehicle
//! permutation is tried; equal areas do not finish together. The exhaustive search is why the
//! fleet is capped. Headings run in parallel on the run's rayon pool and the merged sort is total,
//! so the answer does not depend on which heading finished first.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use rayon::prelude::*;

use super::cells::{AreaPaths, BlockRoute, BlockRoutes, Sweep, block_plan};
use super::dynamics::{FlightDynamics, path_time, vertical_seconds};
use super::geom::{Poly, Region, Xy, py_round};
use super::lines::{Lines, sweep_directions, sweep_lines};
use super::route_times::BlockRouteTimer;
use super::zones::SoftZones;
use super::{Control, SurveyRunStage};

/// The exhaustive allocation grows with the factorial of the fleet (4 vehicles 24 orders, 5
/// vehicles 120, times every cut).
pub(crate) const MAX_VEHICLES: usize = 4;
pub(crate) const TOP_PER_DIRECTION: usize = 400;
/// Times this close are equal; the first route found wins, whatever the order of additions.
const TIE_S: f64 = 1e-9;

pub(crate) struct SearchSpace<'a> {
    pub(crate) area: &'a Poly,
    pub(crate) homes: &'a [Xy],
    pub(crate) spacing_m: f64,
    pub(crate) survey_alt_m: f64,
    pub(crate) dynamics: FlightDynamics,
    pub(crate) sweeps: Vec<Option<Sweep>>,
    pub(crate) soft_zones: &'a [Poly],
    pub(crate) soft_weight_s_per_m: f64,
    /// The area less the avoid zones, when they cut it.
    pub(crate) survey: Option<&'a Region>,
}

/// One allocation: blocks of lines `[lo, hi)` and which block each vehicle flies.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Candidate {
    pub(crate) makespan_s: f64,
    pub(crate) total_s: f64,
    pub(crate) theta_deg: f64,
    pub(crate) sweep_rank: usize,
    pub(crate) blocks: Vec<(usize, usize)>,
    pub(crate) perm: Vec<usize>,
    pub(crate) sweep: Option<Sweep>,
}

impl Candidate {
    /// The order the old dataclass sorted by; the sweep itself is not compared.
    pub(crate) fn order(&self, other: &Candidate) -> Ordering {
        self.makespan_s
            .total_cmp(&other.makespan_s)
            .then(self.total_s.total_cmp(&other.total_s))
            .then(self.theta_deg.total_cmp(&other.theta_deg))
            .then(self.sweep_rank.cmp(&other.sweep_rank))
            .then(self.blocks.cmp(&other.blocks))
            .then(self.perm.cmp(&other.perm))
    }

    /// The block vehicle `d` flies.
    pub(crate) fn block_of(&self, d: usize) -> (usize, usize) {
        self.blocks[self.perm[d]]
    }
}

/// A block route's key: heading, sweep, block and vehicle.
pub(crate) type BlockKey = (u64, Option<Sweep>, usize, usize, usize);

pub(crate) fn block_key(
    theta: f64,
    sweep: Option<Sweep>,
    block: (usize, usize),
    d: usize,
) -> BlockKey {
    (theta.to_bits(), sweep, block.0, block.1, d)
}

pub(crate) type Routes = HashMap<BlockKey, (f64, BlockRoute)>;

/// A block's routes and the time of each.
type TimedBlock = (BlockRoutes, Vec<f64>);

struct DirectionSearch<'s, 'a> {
    space: &'s SearchSpace<'a>,
    theta: f64,
    paths: &'s AreaPaths,
    lines: Lines,
    zones: &'s SoftZones,
    timer: BlockRouteTimer<'s>,
    blocks: HashMap<(Option<Sweep>, usize, usize), TimedBlock>,
    best: HashMap<BlockKey, Option<(f64, BlockRoute)>>,
    vertical: f64,
}

impl DirectionSearch<'_, '_> {
    fn block(&mut self, sweep: Option<Sweep>, lo: usize, hi: usize) {
        if self.blocks.contains_key(&(sweep, lo, hi)) {
            return;
        }
        let plan = block_plan(&self.lines, lo, hi, self.paths, sweep);
        let (mut times, exposure) = self.timer.times(&plan);
        if !self.zones.empty() && self.space.soft_weight_s_per_m > 0.0 {
            for (t, e) in times.iter_mut().zip(&exposure) {
                *t += self.space.soft_weight_s_per_m * e;
            }
        }
        self.blocks.insert((sweep, lo, hi), (plan, times));
    }

    fn best(&mut self, sweep: Option<Sweep>, lo: usize, hi: usize, d: usize) -> Option<f64> {
        let key = block_key(self.theta, sweep, (lo, hi), d);
        if let Some(found) = self.best.get(&key) {
            return found.as_ref().map(|f| f.0);
        }
        self.block(sweep, lo, hi);
        let (plan, survey_s) = &self.blocks[&(sweep, lo, hi)];
        let dyn_ = &self.space.dynamics;
        let home = self.space.homes[d];
        let found = if plan.len() > 0 {
            let out: Vec<f64> = plan
                .variants
                .iter()
                .map(|v| path_time(dyn_, &[home, v.points[0]]))
                .collect();
            let back: Vec<f64> = plan
                .variants
                .iter()
                .map(|v| path_time(dyn_, &[*v.points.last().expect("points"), home]))
                .collect();
            let t: Vec<f64> = plan
                .picks
                .iter()
                .zip(survey_s)
                .map(|(row, s)| s + out[row[0]] + back[row[row.len() - 1]] + self.vertical)
                .collect();
            let min = t.iter().copied().fold(f64::INFINITY, f64::min);
            let i = t
                .iter()
                .position(|v| *v <= min + TIE_S)
                .expect("the minimum is in the list");
            Some((t[i], plan.route(i, self.paths)))
        } else {
            None
        };
        let time = found.as_ref().map(|f| f.0);
        self.best.insert(key, found);
        time
    }

    fn run(mut self, control: &Control) -> (Vec<Candidate>, Routes) {
        let n = self.space.homes.len();
        let count = self.lines.len();
        let mut out: Vec<Candidate> = Vec::new();
        if count >= n {
            let sweeps = self.space.sweeps.clone();
            for (rank, sweep) in sweeps.into_iter().enumerate() {
                for cuts in combinations(count, n - 1) {
                    if control.cancelled() {
                        return (Vec::new(), HashMap::new());
                    }
                    let mut bounds = vec![0];
                    bounds.extend(cuts);
                    bounds.push(count);
                    let blocks: Vec<(usize, usize)> =
                        bounds.windows(2).map(|w| (w[0], w[1])).collect();
                    for perm in permutations(n) {
                        let mut times = Vec::with_capacity(n);
                        for d in 0..n {
                            let (lo, hi) = blocks[perm[d]];
                            match self.best(sweep, lo, hi, d) {
                                Some(t) => times.push(t),
                                None => break,
                            }
                        }
                        if times.len() == n {
                            let max = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                            let sum: f64 = times.iter().fold(0.0, |a, b| a + b);
                            out.push(Candidate {
                                makespan_s: py_round(max, 3),
                                total_s: py_round(sum, 3),
                                theta_deg: self.theta,
                                sweep_rank: rank,
                                blocks: blocks.clone(),
                                perm,
                                sweep,
                            });
                        }
                    }
                }
            }
        }
        out.sort_by(Candidate::order);
        out.truncate(TOP_PER_DIRECTION);
        let mut routes: Routes = HashMap::new();
        for c in &out {
            for d in 0..n {
                let key = block_key(self.theta, c.sweep, c.block_of(d), d);
                if let Some(Some(found)) = self.best.get(&key) {
                    routes.insert(key, found.clone());
                }
            }
        }
        (out, routes)
    }
}

fn search_direction(
    space: &SearchSpace<'_>,
    theta: f64,
    control: &Control,
) -> (Vec<Candidate>, Routes) {
    let paths = AreaPaths::new(space.area.clone());
    let region;
    let survey = match space.survey {
        Some(s) => s,
        None => {
            region = Region::single(space.area.clone());
            &region
        }
    };
    let lines = sweep_lines(survey, theta, space.spacing_m);
    let zones = SoftZones::new(space.soft_zones);
    let search = DirectionSearch {
        space,
        theta,
        paths: &paths,
        lines,
        zones: &zones,
        timer: BlockRouteTimer::new(space.dynamics, &paths, &zones),
        blocks: HashMap::new(),
        best: HashMap::new(),
        vertical: vertical_seconds(&space.dynamics, space.survey_alt_m),
    };
    search.run(control)
}

/// The best allocations over every heading, and the routes they fly. `None` when cancelled.
pub(crate) fn search(
    space: &SearchSpace<'_>,
    control: &Control,
) -> Option<(Vec<Candidate>, Routes)> {
    let thetas = sweep_directions(&[space.area.outer.as_slice()]);
    let total = thetas.len();
    let done = AtomicUsize::new(0);
    let results: Vec<(Vec<Candidate>, Routes)> = thetas
        .par_iter()
        .map(|&theta| {
            if control.cancelled() {
                return (Vec::new(), HashMap::new());
            }
            let found = search_direction(space, theta, control);
            let finished = done.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            control.progress(SurveyRunStage::Search, finished, total);
            found
        })
        .collect();
    if control.cancelled() {
        return None;
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut routes: Routes = HashMap::new();
    for (found, found_routes) in results {
        candidates.extend(found);
        routes.extend(found_routes);
    }
    candidates.sort_by(Candidate::order);
    candidates.truncate(TOP_PER_DIRECTION);
    Some((candidates, routes))
}

/// `itertools.combinations(range(1, count), k)`, in its order.
fn combinations(count: usize, k: usize) -> Vec<Vec<usize>> {
    let items: Vec<usize> = (1..count).collect();
    let mut out = Vec::new();
    let mut current = Vec::new();
    fn walk(
        items: &[usize],
        k: usize,
        start: usize,
        current: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
    ) {
        if current.len() == k {
            out.push(current.clone());
            return;
        }
        for i in start..items.len() {
            current.push(items[i]);
            walk(items, k, i + 1, current, out);
            current.pop();
        }
    }
    walk(&items, k, 0, &mut current, &mut out);
    out
}

/// `itertools.permutations(range(n))`, in its order.
pub(crate) fn permutations(n: usize) -> Vec<Vec<usize>> {
    permutations_of(&(0..n).collect::<Vec<_>>(), n)
}

/// `itertools.permutations(items, k)`, in its order.
pub(crate) fn permutations_of<T: Clone>(items: &[T], k: usize) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut used = vec![false; items.len()];
    fn walk<T: Clone>(
        items: &[T],
        k: usize,
        current: &mut Vec<usize>,
        used: &mut [bool],
        out: &mut Vec<Vec<T>>,
    ) {
        if current.len() == k {
            out.push(current.iter().map(|&i| items[i].clone()).collect());
            return;
        }
        for i in 0..items.len() {
            if !used[i] {
                used[i] = true;
                current.push(i);
                walk(items, k, current, used, out);
                current.pop();
                used[i] = false;
            }
        }
    }
    walk(items, k, &mut current, &mut used, &mut out);
    out
}
