//! The route that covers one vehicle's block of lines: boustrophedon cells and their order (old
//! `survey_cell_routes.py`). A plain zigzag over a concave area flies across its notches, so the
//! block is cut into cells, the cell order and entry are searched exhaustively when small
//! (Bähnemann et al. FSR 2019, a GTSP), and moves between cells take the shortest path inside the
//! area on its visibility graph. A sweep makes every vehicle fly the same way, so neighbours cross
//! the shared boundary line at different times.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use super::geom::{Poly, Xy, dist};
use super::lines::{Lines, Stretch};

/// Exhaustive cell order and entry up to this many cells (4! x 4^4 = 6144 routes); greedy past it.
const MAX_PERMUTED_CELLS: usize = 4;
const INSIDE_TOLERANCE_M: f64 = 0.5;

/// Which way every vehicle sweeps its block, when the boundary lines are separated in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Sweep {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BlockRoute {
    pub(crate) points: Vec<Xy>,
    pub(crate) first_line: usize,
    pub(crate) last_line: usize,
}

type Key = (u64, u64, u64, u64);

fn key(a: Xy, b: Xy) -> Key {
    (a.x.to_bits(), a.y.to_bits(), b.x.to_bits(), b.y.to_bits())
}

/// Shortest paths inside a polygon grown by half a metre.
/// For each vertex, the vertices it sees and how far they are.
type Graph = Vec<Vec<(usize, f64)>>;

pub(crate) struct AreaPaths {
    area: Poly,
    verts: Vec<Xy>,
    graph: RefCell<Option<Graph>>,
    memo: RefCell<HashMap<Key, Vec<Xy>>>,
}

#[derive(PartialEq)]
struct Queued(f64, usize);

impl Eq for Queued {}

impl Ord for Queued {
    // Python's heapq pops the smallest (distance, index) first.
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl AreaPaths {
    pub(crate) fn new(area: Poly) -> AreaPaths {
        let verts = area.outer.clone();
        AreaPaths {
            area,
            verts,
            graph: RefCell::new(None),
            memo: RefCell::new(HashMap::new()),
        }
    }

    fn visible(&self, a: Xy, b: Xy) -> bool {
        a == b || self.area.buffer_covers(a, b, INSIDE_TOLERANCE_M)
    }

    fn with_graph<T>(&self, f: impl FnOnce(&[Vec<(usize, f64)>]) -> T) -> T {
        let mut slot = self.graph.borrow_mut();
        let graph = slot.get_or_insert_with(|| {
            let n = self.verts.len();
            let mut graph = vec![Vec::new(); n];
            for i in 0..n {
                for j in i + 1..n {
                    if self.visible(self.verts[i], self.verts[j]) {
                        let d = dist(self.verts[i], self.verts[j]);
                        graph[i].push((j, d));
                        graph[j].push((i, d));
                    }
                }
            }
            graph
        });
        f(graph)
    }

    /// The shortest path from `a` to `b` inside the area. A straight line when there is none: its
    /// length then counts as flight outside the area and the checks catch it.
    pub(crate) fn path(&self, a: Xy, b: Xy) -> Vec<Xy> {
        let k = key(a, b);
        if let Some(found) = self.memo.borrow().get(&k) {
            return found.clone();
        }
        let found = self.shortest(a, b);
        self.memo.borrow_mut().insert(k, found.clone());
        found
    }

    fn shortest(&self, a: Xy, b: Xy) -> Vec<Xy> {
        if self.visible(a, b) {
            return vec![a, b];
        }
        let verts = &self.verts;
        let n = verts.len();
        let ends: Vec<Option<f64>> = (0..n)
            .map(|i| self.visible(verts[i], b).then(|| dist(verts[i], b)))
            .collect();
        let starts: Vec<bool> = (0..n).map(|i| self.visible(a, verts[i])).collect();
        self.with_graph(|graph| {
            let mut best_dist: Vec<Option<f64>> = vec![None; n];
            let mut prev: Vec<Option<usize>> = vec![None; n];
            let mut queue = BinaryHeap::new();
            for i in 0..n {
                if starts[i] {
                    let d = dist(a, verts[i]);
                    best_dist[i] = Some(d);
                    prev[i] = None;
                    queue.push(Queued(d, i));
                }
            }
            let (mut best, mut best_end) = (f64::INFINITY, None);
            while let Some(Queued(d, i)) = queue.pop() {
                if d > best_dist[i].unwrap_or(f64::INFINITY) || d >= best {
                    continue;
                }
                if let Some(end) = ends[i]
                    && d + end < best
                {
                    best = d + end;
                    best_end = Some(i);
                }
                for &(j, w) in &graph[i] {
                    if d + w < best_dist[j].unwrap_or(f64::INFINITY) {
                        best_dist[j] = Some(d + w);
                        prev[j] = Some(i);
                        queue.push(Queued(d + w, j));
                    }
                }
            }
            let Some(end) = best_end else {
                return vec![a, b];
            };
            let mut chain = vec![verts[end]];
            let mut node = prev[end];
            while let Some(i) = node {
                chain.push(verts[i]);
                node = prev[i];
            }
            chain.reverse();
            let mut out = vec![a];
            out.extend(chain);
            out.push(b);
            out
        })
    }
}

/// Lines `lo..hi` cut into cells: runs of stretches each joined to exactly one on the next line.
pub(crate) fn cells_of(lines: &Lines, lo: usize, hi: usize) -> Vec<Vec<Stretch>> {
    let mut cells: Vec<Vec<Stretch>> = Vec::new();
    let mut open_cells: Vec<usize> = Vec::new();
    for segs in &lines[lo..hi] {
        let mut next_open = Vec::new();
        for seg in segs {
            let hits: Vec<usize> = open_cells
                .iter()
                .copied()
                .filter(|&ci| {
                    let last = cells[ci].last().expect("cells are never empty");
                    last.ua < seg.ub && seg.ua < last.ub
                })
                .collect();
            let mut joined = false;
            if hits.len() == 1 {
                let last = *cells[hits[0]].last().expect("cells are never empty");
                let back = segs
                    .iter()
                    .filter(|q| last.ua < q.ub && q.ua < last.ub)
                    .count();
                joined = back == 1;
            }
            if joined {
                cells[hits[0]].push(*seg);
                next_open.push(hits[0]);
            } else {
                cells.push(vec![*seg]);
                next_open.push(cells.len() - 1);
            }
        }
        open_cells = next_open;
    }
    cells
}

/// The four ways to fly one cell: from either end line, entering either end of the stretch.
fn cell_variants(cell: &[Stretch], paths: &AreaPaths) -> Vec<BlockRoute> {
    let reversed: Vec<Stretch> = cell.iter().rev().copied().collect();
    let mut out = Vec::new();
    for order in [cell, reversed.as_slice()] {
        for flip in [false, true] {
            let mut pts: Vec<Xy> = Vec::new();
            let mut forward = !flip;
            for seg in order {
                let (a, b) = if forward {
                    (seg.a, seg.b)
                } else {
                    (seg.b, seg.a)
                };
                match pts.last() {
                    Some(&last) => pts.extend(paths.path(last, a).into_iter().skip(1)),
                    None => pts.push(a),
                }
                pts.push(b);
                forward = !forward;
            }
            out.push(BlockRoute {
                points: pts,
                first_line: order[0].line,
                last_line: order[order.len() - 1].line,
            });
        }
    }
    out
}

/// Every candidate route over one block. Points are joined only for the route picked.
pub(crate) struct BlockRoutes {
    /// Cell number times four plus the variant.
    pub(crate) variants: Vec<BlockRoute>,
    /// For each route, the variant flown in each cell, in flight order.
    pub(crate) picks: Vec<Vec<usize>>,
}

impl BlockRoutes {
    pub(crate) fn len(&self) -> usize {
        self.picks.len()
    }

    pub(crate) fn route(&self, index: usize, paths: &AreaPaths) -> BlockRoute {
        let chosen: Vec<&BlockRoute> = self.picks[index]
            .iter()
            .map(|&v| &self.variants[v])
            .collect();
        let mut pts = chosen[0].points.clone();
        for v in &chosen[1..] {
            let last = *pts.last().expect("routes have points");
            pts.extend(paths.path(last, v.points[0]).into_iter().skip(1));
            pts.extend(v.points[1..].iter().copied());
        }
        BlockRoute {
            points: pts,
            first_line: chosen[0].first_line,
            last_line: chosen[chosen.len() - 1].last_line,
        }
    }
}

pub(crate) fn block_plan(
    lines: &Lines,
    lo: usize,
    hi: usize,
    paths: &AreaPaths,
    sweep: Option<Sweep>,
) -> BlockRoutes {
    let cells = cells_of(lines, lo, hi);
    let variants: Vec<BlockRoute> = cells.iter().flat_map(|c| cell_variants(c, paths)).collect();
    let count = cells.len();
    let mut picks: Vec<Vec<usize>> = Vec::new();
    if count <= MAX_PERMUTED_CELLS {
        let grid_size = 4usize.pow(count as u32);
        for order in super::allocation::permutations(count) {
            for g in 0..grid_size {
                // itertools.product(range(4), repeat=count): the last place turns fastest.
                let mut row = vec![0; count];
                let mut rest = g;
                for k in (0..count).rev() {
                    row[k] = order[k] * 4 + rest % 4;
                    rest /= 4;
                }
                picks.push(row);
            }
        }
    } else {
        for first in 0..4 {
            let mut chosen = vec![first];
            for ci in 1..count {
                let end = *variants[*chosen.last().expect("starts with one")]
                    .points
                    .last()
                    .expect("variants have points");
                let gaps: Vec<f64> = (0..4)
                    .map(|vi| dist(end, variants[ci * 4 + vi].points[0]))
                    .collect();
                let mut best = 0;
                for vi in 1..4 {
                    if gaps[vi] < gaps[best] {
                        best = vi;
                    }
                }
                chosen.push(ci * 4 + best);
            }
            picks.push(chosen);
        }
    }
    if let Some(sweep) = sweep {
        let want = match sweep {
            Sweep::Ascending => (lo, hi - 1),
            Sweep::Descending => (hi - 1, lo),
        };
        picks.retain(|row| {
            variants[row[0]].first_line == want.0
                && variants[row[row.len() - 1]].last_line == want.1
        });
    }
    BlockRoutes { variants, picks }
}

/// Every candidate route over lines `lo..hi`, joined.
pub(crate) fn block_routes(
    lines: &Lines,
    lo: usize,
    hi: usize,
    paths: &AreaPaths,
    sweep: Option<Sweep>,
) -> Vec<BlockRoute> {
    let plan = block_plan(lines, lo, hi, paths, sweep);
    (0..plan.len()).map(|i| plan.route(i, paths)).collect()
}
