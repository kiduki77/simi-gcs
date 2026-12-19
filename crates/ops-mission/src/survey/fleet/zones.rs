//! Avoid zones: places people use, flown over less "where it can be helped" (old
//! `soft_zone_cost.py`). A geofence forbids; this only costs. Survey lines are not drawn over a
//! zone; transit pays the length it flies inside zones times a weight (s/m), so a detour wins
//! when it is cheaper. The default weight 0.1 cost 1 % time for 6 % less length crossed
//! (old trial, 2026-10-23).

use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap};

use super::geom::{Poly, Region, Xy, dist, simplify, union};

pub(crate) const DEFAULT_WEIGHT_S_PER_M: f64 = 0.1;
/// Zone outlines are simplified this much: a grown outline has hundreds of vertices and the
/// detour graph explodes (old measurement 5 s to 103 s).
const SIMPLIFY_M: f64 = 2.0;
const EDGE_TOLERANCE_M: f64 = 0.5;

type Key = (u64, u64, u64, u64);

fn key(a: Xy, b: Xy) -> Key {
    (a.x.to_bits(), a.y.to_bits(), b.x.to_bits(), b.y.to_bits())
}

/// For each vertex, the vertices it reaches without crossing a zone and how far they are.
type Graph = Vec<Vec<(usize, f64)>>;

pub(crate) struct SoftZones {
    union: Option<Region>,
    verts: Vec<Xy>,
    segment_memo: RefCell<HashMap<Key, f64>>,
    graph: RefCell<Option<Graph>>,
    detour_memo: RefCell<HashMap<Key, Vec<Xy>>>,
    transit_memo: RefCell<HashMap<Key, Vec<Xy>>>,
}

#[derive(PartialEq)]
struct Queued(f64, usize);

impl Eq for Queued {}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl SoftZones {
    /// `zones` are valid simple polygons on the survey plane.
    pub(crate) fn new(zones: &[Poly]) -> SoftZones {
        let kept: Vec<Poly> = zones.iter().filter(|z| z.area() > 1.0).cloned().collect();
        let merged = if kept.is_empty() {
            None
        } else {
            let merged = simplify(&merged_zones(&kept), SIMPLIFY_M);
            (!merged.is_empty()).then_some(merged)
        };
        let verts = merged
            .iter()
            .flat_map(|m| m.polys.iter().flat_map(|p| p.outer.iter().copied()))
            .collect();
        SoftZones {
            union: merged,
            verts,
            segment_memo: RefCell::new(HashMap::new()),
            graph: RefCell::new(None),
            detour_memo: RefCell::new(HashMap::new()),
            transit_memo: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn empty(&self) -> bool {
        self.union.is_none()
    }

    /// Length of segment `a`-`b` inside the zones, their edges included.
    pub(crate) fn segment_exposure(&self, a: Xy, b: Xy) -> f64 {
        let Some(zones) = &self.union else {
            return 0.0;
        };
        if a == b {
            return 0.0;
        }
        let ordered = if super::geom::cmp_xy(&a, &b).is_le() {
            key(a, b)
        } else {
            key(b, a)
        };
        if let Some(&found) = self.segment_memo.borrow().get(&ordered) {
            return found;
        }
        let found = zones.segment_length_inside(a, b);
        self.segment_memo.borrow_mut().insert(ordered, found);
        found
    }

    pub(crate) fn exposure(&self, points: &[Xy]) -> f64 {
        if self.empty() {
            return 0.0;
        }
        points
            .windows(2)
            .map(|w| self.segment_exposure(w[0], w[1]))
            .sum()
    }

    fn free(&self, a: Xy, b: Xy) -> bool {
        match &self.union {
            None => true,
            Some(zones) => !zones.eroded_meets(a, b, EDGE_TOLERANCE_M),
        }
    }

    fn with_graph<T>(&self, f: impl FnOnce(&[Vec<(usize, f64)>]) -> T) -> T {
        let mut slot = self.graph.borrow_mut();
        let graph = slot.get_or_insert_with(|| {
            let n = self.verts.len();
            let mut graph = vec![Vec::new(); n];
            for i in 0..n {
                for j in i + 1..n {
                    if self.free(self.verts[i], self.verts[j]) {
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

    /// The shortest way from `a` to `b` around the zones' insides.
    fn detour(&self, a: Xy, b: Xy) -> Vec<Xy> {
        if self.empty() || self.free(a, b) {
            return vec![a, b];
        }
        let k = key(a, b);
        if let Some(found) = self.detour_memo.borrow().get(&k) {
            return found.clone();
        }
        let verts = &self.verts;
        let n = verts.len();
        let ends: Vec<Option<f64>> = (0..n)
            .map(|i| self.free(verts[i], b).then(|| dist(verts[i], b)))
            .collect();
        let starts: Vec<bool> = (0..n).map(|i| self.free(a, verts[i])).collect();
        let found = self.with_graph(|graph| {
            let mut best_dist: Vec<Option<f64>> = vec![None; n];
            let mut prev: Vec<Option<usize>> = vec![None; n];
            let mut queue = BinaryHeap::new();
            for i in 0..n {
                if starts[i] {
                    let d = dist(a, verts[i]);
                    best_dist[i] = Some(d);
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
        });
        self.detour_memo.borrow_mut().insert(k, found.clone());
        found
    }

    /// The way from `a` to `b` that costs least: straight, or around the zones when the time
    /// saved in zones pays for the longer flight.
    pub(crate) fn transit(&self, a: Xy, b: Xy, weight_s_per_m: f64, speed_ms: f64) -> Vec<Xy> {
        if self.empty() || weight_s_per_m <= 0.0 {
            return vec![a, b];
        }
        let k = key(a, b);
        if let Some(found) = self.transit_memo.borrow().get(&k) {
            return found.clone();
        }
        let around = self.detour(a, b);
        let found = if around == [a, b] {
            around
        } else {
            let cost = |path: &[Xy]| {
                let length: f64 = path.windows(2).map(|w| dist(w[0], w[1])).sum();
                length / speed_ms + weight_s_per_m * self.exposure(path)
            };
            if cost(&around) < cost(&[a, b]) {
                around
            } else {
                vec![a, b]
            }
        };
        self.transit_memo.borrow_mut().insert(k, found.clone());
        found
    }
}

/// The zones as one region: unioned only when two overlap, so the outline the detour graph is
/// built on keeps the vertices as drawn.
fn merged_zones(zones: &[Poly]) -> Region {
    let any_overlap = (0..zones.len()).any(|i| {
        (i + 1..zones.len())
            .any(|j| super::geom::overlaps(&zones[i], &Region::single(zones[j].clone())))
    });
    if any_overlap {
        union(zones)
    } else {
        Region {
            polys: zones.to_vec(),
        }
    }
}
