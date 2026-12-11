//! Plane geometry for the fleet survey, on the survey's local plane: UTM-K metres less the first
//! area vertex, x east and y north, as the old engine's `_Frame`.
//!
//! Containment and clipping are computed exactly against the rings. Distances "within r of the
//! boundary" use true arcs where GEOS approximates a buffer with chords; the two agree to well
//! under a millimetre at the radii used here. Unions and differences of polygons go through
//! `i_overlay`, whose output lands on a grid finer than a micrometre at survey sizes. Each output
//! vertex is then put back where GEOS puts it, on an input vertex or at the exact crossing of two
//! input edges, so a cut edge lies on the zone edge it came from and is measured as on it.

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::single::SingleFloatOverlay;
pub(crate) use simi_geo::Utmk as Xy;
use simi_geo::{Spans, from_utmk, to_utmk};

use crate::separation::{closest_points, point_to_segment, segment_to_segment};

/// A point closer than this to a ring is on it.
const ON_RING_M: f64 = 1e-9;

pub(crate) fn xy(x: f64, y: f64) -> Xy {
    Xy { x, y }
}

/// Python's `math.dist`.
pub(crate) fn dist(a: Xy, b: Xy) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// Total order of points by `(x, y)`, as Python orders coordinate tuples.
pub(crate) fn cmp_xy(a: &Xy, b: &Xy) -> std::cmp::Ordering {
    a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y))
}

/// The plane the survey is computed on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame {
    origin: Xy,
}

impl Frame {
    pub(crate) fn new(origin: simi_geo::LonLat) -> Frame {
        Frame {
            origin: to_utmk(origin),
        }
    }

    pub(crate) fn xy(&self, p: simi_geo::LonLat) -> Xy {
        let m = to_utmk(p);
        xy(m.x - self.origin.x, m.y - self.origin.y)
    }

    pub(crate) fn lonlat(&self, p: Xy) -> simi_geo::LonLat {
        from_utmk(xy(p.x + self.origin.x, p.y + self.origin.y))
    }

    /// The UTM-K position of `p`, after the round trip through longitude and latitude the old
    /// engine made when it handed points to its separation check.
    pub(crate) fn absolute(&self, p: Xy) -> Xy {
        to_utmk(self.lonlat(p))
    }
}

/// A polygon: one outer ring and its holes, none closed (the last point is not repeated).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Poly {
    pub(crate) outer: Vec<Xy>,
    pub(crate) holes: Vec<Vec<Xy>>,
}

/// Polygons that do not overlap.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Region {
    pub(crate) polys: Vec<Poly>,
}

fn ring_area(ring: &[Xy]) -> f64 {
    let n = ring.len();
    let mut twice = 0.0;
    for i in 0..n {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        twice += a.x * b.y - b.x * a.y;
    }
    twice / 2.0
}

fn edges(ring: &[Xy]) -> impl Iterator<Item = (Xy, Xy)> + '_ {
    (0..ring.len()).map(move |i| (ring[i], ring[(i + 1) % ring.len()]))
}

/// Even-odd crossing test of one ring; points on the ring count either way.
fn crosses(ring: &[Xy], p: Xy) -> bool {
    let mut inside = false;
    for (a, b) in edges(ring) {
        if (a.y > p.y) != (b.y > p.y) {
            let x = a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x);
            if p.x < x {
                inside = !inside;
            }
        }
    }
    inside
}

fn ring_distance(ring: &[Xy], p: Xy) -> f64 {
    edges(ring)
        .map(|(a, b)| point_to_segment(p, a, b))
        .fold(f64::INFINITY, f64::min)
}

impl Poly {
    pub(crate) fn simple(outer: Vec<Xy>) -> Poly {
        Poly {
            outer,
            holes: Vec::new(),
        }
    }

    pub(crate) fn rings(&self) -> impl Iterator<Item = &[Xy]> {
        std::iter::once(self.outer.as_slice()).chain(self.holes.iter().map(Vec::as_slice))
    }

    pub(crate) fn area(&self) -> f64 {
        ring_area(&self.outer).abs() - self.holes.iter().map(|h| ring_area(h).abs()).sum::<f64>()
    }

    fn boundary_distance(&self, p: Xy) -> f64 {
        self.rings()
            .map(|r| ring_distance(r, p))
            .fold(f64::INFINITY, f64::min)
    }

    fn crossing(&self, p: Xy) -> bool {
        self.rings().fold(false, |inside, r| inside ^ crosses(r, p))
    }

    /// Strictly inside: GEOS `contains` of a point.
    pub(crate) fn contains(&self, p: Xy) -> bool {
        self.crossing(p) && self.boundary_distance(p) > ON_RING_M
    }

    /// Inside or on the boundary.
    pub(crate) fn covers(&self, p: Xy) -> bool {
        self.crossing(p) || self.boundary_distance(p) <= ON_RING_M
    }

    /// GEOS `distance` from a point: 0 inside.
    pub(crate) fn distance_to(&self, p: Xy) -> f64 {
        if self.crossing(p) {
            0.0
        } else {
            self.boundary_distance(p)
        }
    }

    /// The stretches of segment `a`-`b` inside the polygon or on its boundary, as parameters.
    pub(crate) fn inside_spans(&self, a: Xy, b: Xy) -> Spans {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let len = dx.hypot(dy);
        if len == 0.0 {
            return if self.covers(a) {
                Spans::whole()
            } else {
                Spans::empty()
            };
        }
        let mut ts = vec![0.0, 1.0];
        for ring in self.rings() {
            for (p, q) in edges(ring) {
                let (ex, ey) = (q.x - p.x, q.y - p.y);
                let (apx, apy) = (p.x - a.x, p.y - a.y);
                let denom = dx * ey - dy * ex;
                if denom.abs() > 1e-12 * len * ex.hypot(ey) {
                    let t = (apx * ey - apy * ex) / denom;
                    let s = (apx * dy - apy * dx) / denom;
                    if (0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t) {
                        ts.push(t);
                    }
                } else if (apx * dy - apy * dx).abs() <= ON_RING_M * len {
                    for v in [p, q] {
                        let t = ((v.x - a.x) * dx + (v.y - a.y) * dy) / (len * len);
                        if (0.0..=1.0).contains(&t) {
                            ts.push(t);
                        }
                    }
                }
            }
        }
        ts.sort_by(f64::total_cmp);
        ts.dedup();
        let mut spans = Spans::empty();
        for pair in ts.windows(2) {
            let (lo, hi) = (pair[0], pair[1]);
            let mid = (lo + hi) / 2.0;
            if self.covers(xy(a.x + mid * dx, a.y + mid * dy)) {
                spans = spans.union(&Spans::interval(lo, hi));
            }
        }
        spans
    }

    /// Where segment `a`-`b` is within `r` of the boundary.
    pub(crate) fn near_spans(&self, a: Xy, b: Xy, r: f64) -> Spans {
        let d = xy(b.x - a.x, b.y - a.y);
        if d.x == 0.0 && d.y == 0.0 {
            return if self.boundary_distance(a) <= r {
                Spans::whole()
            } else {
                Spans::empty()
            };
        }
        self.rings()
            .flat_map(edges)
            .map(|(p, q)| capsule_spans(a, d, p, q, r))
            .fold(Spans::empty(), |all, one| all.union(&one))
    }

    /// GEOS `buffer(r).contains(segment)`: every point of the segment is inside or within `r`.
    pub(crate) fn buffer_covers(&self, a: Xy, b: Xy, r: f64) -> bool {
        let inside = self.inside_spans(a, b);
        if inside.intervals() == [(0.0, 1.0)] {
            return true;
        }
        // A stretch outside whose middle is farther than `r` from the boundary is not covered; no
        // need to grow every edge to find that out.
        for &(lo, hi) in inside.complement().intervals() {
            let mid = (lo + hi) / 2.0;
            if hi > lo
                && self.boundary_distance(xy(a.x + mid * (b.x - a.x), a.y + mid * (b.y - a.y))) > r
            {
                return false;
            }
        }
        let covered = inside.union(&self.near_spans(a, b, r));
        covered.intervals() == [(0.0, 1.0)]
    }

    /// Whether the segment meets the polygon shrunk by `r` (GEOS `buffer(-r).intersects`).
    pub(crate) fn eroded_meets(&self, a: Xy, b: Xy, r: f64) -> bool {
        let inside = self.inside_spans(a, b);
        if inside.intervals().iter().all(|&(lo, hi)| hi <= lo) {
            return false;
        }
        // A stretch inside whose middle is farther than `r` from the boundary meets it.
        for &(lo, hi) in inside.intervals() {
            let mid = (lo + hi) / 2.0;
            if hi > lo
                && self.boundary_distance(xy(a.x + mid * (b.x - a.x), a.y + mid * (b.y - a.y))) > r
            {
                return true;
            }
        }
        let deep = inside.intersect(&self.near_spans(a, b, r).complement());
        deep.intervals().iter().any(|&(lo, hi)| hi > lo)
    }
}

pub(crate) fn bounds_of(points: impl Iterator<Item = Xy>) -> (f64, f64, f64, f64) {
    points.fold(
        (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        |(x0, y0, x1, y1), p| (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y)),
    )
}

impl Region {
    pub(crate) fn single(poly: Poly) -> Region {
        Region { polys: vec![poly] }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.polys.is_empty()
    }

    pub(crate) fn area(&self) -> f64 {
        self.polys.iter().map(Poly::area).sum()
    }

    pub(crate) fn contains(&self, p: Xy) -> bool {
        self.polys.iter().any(|poly| poly.contains(p))
    }

    pub(crate) fn bounds(&self) -> (f64, f64, f64, f64) {
        bounds_of(self.polys.iter().flat_map(|p| p.outer.iter().copied()))
    }

    pub(crate) fn inside_spans(&self, a: Xy, b: Xy) -> Spans {
        self.polys
            .iter()
            .fold(Spans::empty(), |all, p| all.union(&p.inside_spans(a, b)))
    }

    /// Length of segment `a`-`b` inside the region or on its boundary.
    pub(crate) fn segment_length_inside(&self, a: Xy, b: Xy) -> f64 {
        let len = dist(a, b);
        self.inside_spans(a, b)
            .intervals()
            .iter()
            .map(|&(lo, hi)| (hi - lo) * len)
            .sum()
    }

    pub(crate) fn eroded_meets(&self, a: Xy, b: Xy, r: f64) -> bool {
        self.polys.iter().any(|p| p.eroded_meets(a, b, r))
    }
}

/// Where `a + t d` is within `r` of segment `p`-`q`: the band beside it and the discs at its ends.
fn capsule_spans(a: Xy, d: Xy, p: Xy, q: Xy, r: f64) -> Spans {
    let e = xy(q.x - p.x, q.y - p.y);
    let len = e.x.hypot(e.y);
    let disc = |c: Xy| disk_spans(a, d, c, r);
    if len == 0.0 {
        return disc(p);
    }
    let ap = xy(a.x - p.x, a.y - p.y);
    let along = linear_between(
        (ap.x * e.x + ap.y * e.y) / (len * len),
        (d.x * e.x + d.y * e.y) / (len * len),
        0.0,
        1.0,
    );
    let across = linear_between(
        (e.x * ap.y - e.y * ap.x) / len,
        (e.x * d.y - e.y * d.x) / len,
        -r,
        r,
    );
    let slab = match (along, across) {
        (Some((a1, a2)), Some((b1, b2))) => Spans::interval(a1.max(b1), a2.min(b2)),
        _ => Spans::empty(),
    };
    slab.union(&disc(p)).union(&disc(q))
}

/// Where `c0 + t c1` lies in `[lo, hi]`, as a parameter range (unbounded ends are kept wide).
fn linear_between(c0: f64, c1: f64, lo: f64, hi: f64) -> Option<(f64, f64)> {
    if c1 == 0.0 {
        return (lo..=hi)
            .contains(&c0)
            .then_some((f64::NEG_INFINITY, f64::INFINITY));
    }
    let (t1, t2) = ((lo - c0) / c1, (hi - c0) / c1);
    Some((t1.min(t2), t1.max(t2)))
}

fn disk_spans(a: Xy, d: Xy, c: Xy, r: f64) -> Spans {
    let f = xy(a.x - c.x, a.y - c.y);
    let qa = d.x * d.x + d.y * d.y;
    let qb = 2.0 * (f.x * d.x + f.y * d.y);
    let qc = f.x * f.x + f.y * f.y - r * r;
    let disc = qb * qb - 4.0 * qa * qc;
    if disc < 0.0 {
        return Spans::empty();
    }
    let root = disc.sqrt();
    Spans::interval((-qb - root) / (2.0 * qa), (-qb + root) / (2.0 * qa))
}

/// GEOS `distance` and `nearest_points` between two polylines: the first closest pair of
/// segments in order, as `DistanceOp` walks them. A one-point line is a point.
pub(crate) fn line_distance(a: &[Xy], b: &[Xy]) -> (f64, Xy, Xy) {
    let mut best = (f64::INFINITY, a[0], b[0]);
    let pieces = |line: &[Xy]| -> Vec<(Xy, Xy)> {
        if line.len() == 1 {
            vec![(line[0], line[0])]
        } else {
            line.windows(2).map(|w| (w[0], w[1])).collect()
        }
    };
    let (sa, sb) = (pieces(a), pieces(b));
    for &(a0, a1) in &sa {
        for &(b0, b1) in &sb {
            let d = shape_distance(a0, a1, b0, b1);
            if d < best.0 {
                let (pa, pb) = shape_closest(a0, a1, b0, b1);
                best = (d, pa, pb);
                if d <= 0.0 {
                    return best;
                }
            }
        }
    }
    best
}

fn shape_distance(a0: Xy, a1: Xy, b0: Xy, b1: Xy) -> f64 {
    match (a0 == a1, b0 == b1) {
        (true, true) => crate::separation::dist(a0, b0),
        (true, false) => point_to_segment(a0, b0, b1),
        (false, true) => point_to_segment(b0, a0, a1),
        (false, false) => segment_to_segment(a0, a1, b0, b1),
    }
}

fn shape_closest(a0: Xy, a1: Xy, b0: Xy, b1: Xy) -> (Xy, Xy) {
    use crate::separation::{Shape, nearest};
    let shape = |p: Xy, q: Xy| {
        if p == q {
            Shape::Point(p)
        } else {
            Shape::Line(p, q)
        }
    };
    let (_, pa, pb) = nearest(shape(a0, a1), shape(b0, b1));
    if a0 != a1 && b0 != b1 {
        return closest_points(a0, a1, b0, b1);
    }
    (pa, pb)
}

/// Distance between two sets of polylines.
pub(crate) fn lines_distance(a: &[Vec<Xy>], b: &[Vec<Xy>]) -> f64 {
    let mut best = f64::INFINITY;
    for la in a {
        for lb in b {
            best = best.min(line_distance(la, lb).0);
        }
    }
    best
}

/// GEOS `is_valid` for a ring without holes: at least three points, a non-zero area and no edge
/// touching another but its neighbours at their shared vertex.
pub(crate) fn valid_ring(ring: &[Xy]) -> bool {
    let n = ring.len();
    if n < 3 || ring_area(ring) == 0.0 {
        return false;
    }
    let all: Vec<(Xy, Xy)> = edges(ring).collect();
    for i in 0..n {
        for j in i + 1..n {
            let (a0, a1) = all[i];
            let (b0, b1) = all[j];
            let adjacent = j == i + 1 || (i == 0 && j == n - 1);
            if a0 == a1 || b0 == b1 {
                continue;
            }
            let d = segment_to_segment(a0, a1, b0, b1);
            if !adjacent {
                if d == 0.0 {
                    return false;
                }
                continue;
            }
            // Neighbours meet at one vertex; folding back over each other is a spike.
            let shared = if j == i + 1 { a1 } else { a0 };
            let (p, q) = if j == i + 1 { (a0, b1) } else { (b0, a1) };
            let cross = (p.x - shared.x) * (q.y - shared.y) - (p.y - shared.y) * (q.x - shared.x);
            let dot = (p.x - shared.x) * (q.x - shared.x) + (p.y - shared.y) * (q.y - shared.y);
            if cross == 0.0 && dot > 0.0 {
                return false;
            }
        }
    }
    true
}

/// The rings with the outer one counterclockwise and the holes clockwise, so overlapping
/// polygons add up under the non-zero rule instead of cancelling.
fn contours(poly: &Poly) -> Vec<Vec<[f64; 2]>> {
    poly.rings()
        .enumerate()
        .map(|(i, ring)| {
            let mut c: Vec<[f64; 2]> = ring.iter().map(|p| [p.x, p.y]).collect();
            if (ring_area(ring) > 0.0) != (i == 0) {
                c.reverse();
            }
            c
        })
        .collect()
}

/// How far `i_overlay` may move a vertex: its grid step at survey sizes is well under this.
const SNAP_M: f64 = 1e-5;

/// The point an overlay output vertex stands for: the input vertex it lies on, or the crossing
/// of the two input edges it lies on.
fn restored(p: Xy, sources: &[&[Vec<[f64; 2]>]]) -> Xy {
    let rings = || sources.iter().flat_map(|s| s.iter());
    let mut near_vertex: Option<(f64, Xy)> = None;
    for ring in rings() {
        for &[x, y] in ring {
            let d = dist(p, xy(x, y));
            if d <= SNAP_M && near_vertex.is_none_or(|(best, _)| d < best) {
                near_vertex = Some((d, xy(x, y)));
            }
        }
    }
    if let Some((_, v)) = near_vertex {
        return v;
    }
    let edges: Vec<(Xy, Xy)> = rings()
        .flat_map(|ring| {
            (0..ring.len()).map(move |i| {
                let ([ax, ay], [bx, by]) = (ring[i], ring[(i + 1) % ring.len()]);
                (xy(ax, ay), xy(bx, by))
            })
        })
        .filter(|&(a, b)| point_to_segment(p, a, b) <= SNAP_M)
        .collect();
    for (i, &(a, b)) in edges.iter().enumerate() {
        for &(c, d) in &edges[i + 1..] {
            let (r, s) = (xy(b.x - a.x, b.y - a.y), xy(d.x - c.x, d.y - c.y));
            let denom = r.x * s.y - r.y * s.x;
            if denom == 0.0 {
                continue;
            }
            let t = ((c.x - a.x) * s.y - (c.y - a.y) * s.x) / denom;
            let q = xy(a.x + t * r.x, a.y + t * r.y);
            if dist(p, q) <= SNAP_M {
                return q;
            }
        }
    }
    p
}

fn to_region(shapes: Vec<Vec<Vec<[f64; 2]>>>, sources: &[&[Vec<[f64; 2]>]]) -> Region {
    let ring = |c: Vec<[f64; 2]>| {
        let mut out: Vec<Xy> = Vec::with_capacity(c.len());
        for [x, y] in c {
            let p = restored(xy(x, y), sources);
            if out.last() != Some(&p) {
                out.push(p);
            }
        }
        if out.len() > 1 && out.first() == out.last() {
            out.pop();
        }
        out
    };
    Region {
        polys: shapes
            .into_iter()
            .filter(|shape| !shape.is_empty())
            .map(|mut shape| {
                let outer = ring(shape.remove(0));
                Poly {
                    outer,
                    holes: shape.into_iter().map(ring).collect(),
                }
            })
            .collect(),
    }
}

fn region_contours(region: &Region) -> Vec<Vec<[f64; 2]>> {
    region.polys.iter().flat_map(contours).collect()
}

/// The union of polygons that may overlap.
pub(crate) fn union(polys: &[Poly]) -> Region {
    let subject: Vec<Vec<[f64; 2]>> = polys.iter().flat_map(contours).collect();
    if subject.is_empty() {
        return Region::default();
    }
    let none: Vec<Vec<[f64; 2]>> = Vec::new();
    to_region(
        subject.overlay(&none, OverlayRule::Subject, FillRule::NonZero),
        &[&subject],
    )
}

fn overlay(a: &Region, b: &Region, rule: OverlayRule) -> Region {
    let (a, b) = (region_contours(a), region_contours(b));
    to_region(a.overlay(&b, rule, FillRule::EvenOdd), &[&a, &b])
}

pub(crate) fn difference(a: &Region, b: &Region) -> Region {
    overlay(a, b, OverlayRule::Difference)
}

pub(crate) fn intersection(a: &Region, b: &Region) -> Region {
    overlay(a, b, OverlayRule::Intersect)
}

/// Whether the interiors of `a` and the region meet.
pub(crate) fn overlaps(a: &Poly, b: &Region) -> bool {
    intersection(&Region::single(a.clone()), b).area() > 0.0
}

/// Douglas-Peucker on each ring, the ring's first point fixed, as GEOS simplifies a polygon that
/// keeps its topology. A ring that would fall under four points keeps all of them.
pub(crate) fn simplify(region: &Region, tolerance: f64) -> Region {
    let ring = |r: &[Xy]| -> Vec<Xy> {
        let mut closed = r.to_vec();
        closed.push(r[0]);
        let mut keep = vec![false; closed.len()];
        keep[0] = true;
        let last = closed.len() - 1;
        keep[last] = true;
        douglas_peucker(&closed, 0, last, tolerance, &mut keep);
        let kept: Vec<Xy> = closed
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(p, _)| *p)
            .collect();
        if kept.len() < 4 {
            r.to_vec()
        } else {
            kept[..kept.len() - 1].to_vec()
        }
    };
    Region {
        polys: region
            .polys
            .iter()
            .map(|p| Poly {
                outer: ring(&p.outer),
                holes: p.holes.iter().map(|h| ring(h)).collect(),
            })
            .collect(),
    }
}

fn douglas_peucker(points: &[Xy], i: usize, j: usize, tolerance: f64, keep: &mut [bool]) {
    if j <= i + 1 {
        return;
    }
    let mut max = -1.0;
    let mut at = i;
    for k in i + 1..j {
        let d = point_to_segment(points[k], points[i], points[j]);
        if d > max {
            max = d;
            at = k;
        }
    }
    if max <= tolerance {
        return;
    }
    keep[at] = true;
    douglas_peucker(points, i, at, tolerance, keep);
    douglas_peucker(points, at, j, tolerance, keep);
}

/// NumPy's pairwise sum (`pairwise_sum` in `loops_utils.h`), which `numpy.mean` uses.
pub(crate) fn numpy_sum(values: &[f64]) -> f64 {
    const BLOCK: usize = 128;
    let n = values.len();
    if n < 8 {
        let mut res = 0.0;
        for v in values {
            res += v;
        }
        res
    } else if n <= BLOCK {
        let mut r = [0.0; 8];
        r.copy_from_slice(&values[..8]);
        let mut i = 8;
        while i < n - n % 8 {
            for k in 0..8 {
                r[k] += values[i + k];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        for v in &values[i..] {
            res += v;
        }
        res
    } else {
        let mut half = n / 2;
        half -= half % 8;
        numpy_sum(&values[..half]) + numpy_sum(&values[half..])
    }
}

/// Python's `round(x, digits)`: the decimal nearest the exact binary value.
pub(crate) fn py_round(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.digits$}").parse().unwrap_or(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(c: f64, h: f64) -> Poly {
        Poly::simple(vec![
            xy(c - h, c - h),
            xy(c + h, c - h),
            xy(c + h, c + h),
            xy(c - h, c + h),
        ])
    }

    #[test]
    fn spans_and_buffers_follow_the_rings() {
        let sq = square(0.0, 10.0);
        let spans = sq.inside_spans(xy(-20.0, 0.0), xy(20.0, 0.0));
        assert_eq!(spans.intervals(), &[(0.25, 0.75)]);
        assert!(sq.buffer_covers(xy(-10.4, 0.0), xy(10.4, 0.0), 0.5));
        assert!(!sq.buffer_covers(xy(-10.6, 0.0), xy(10.4, 0.0), 0.5));
        assert!(sq.eroded_meets(xy(-20.0, 0.0), xy(20.0, 0.0), 0.5));
        assert!(!sq.eroded_meets(xy(-20.0, 9.8), xy(20.0, 9.8), 0.5));
        let edge =
            Region::single(sq.clone()).segment_length_inside(xy(-10.0, 10.0), xy(10.0, 10.0));
        assert_eq!(edge, 20.0);
    }

    #[test]
    fn difference_cuts_a_hole_and_union_merges() {
        let outer = Region::single(square(0.0, 10.0));
        let cut = difference(&outer, &Region::single(square(0.0, 2.0)));
        assert_eq!(cut.polys.len(), 1);
        assert_eq!(cut.polys[0].holes.len(), 1);
        assert!((cut.area() - 384.0).abs() < 1e-6);
        let merged = union(&[square(0.0, 2.0), square(3.0, 2.0)]);
        assert_eq!(merged.polys.len(), 1);
        // Two 4 m squares overlapping by 1 m by 1 m.
        assert!((merged.area() - 31.0).abs() < 1e-6);
    }

    #[test]
    fn numpy_sum_and_python_round() {
        let values: Vec<f64> = (0..1000).map(|i| f64::from(i) * 0.1).collect();
        assert!((numpy_sum(&values) - 49_950.0).abs() < 1e-9);
        assert_eq!(py_round(2.675, 2), 2.67);
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(-1.25, 1), -1.2);
    }

    #[test]
    fn bow_tie_is_invalid() {
        assert!(!valid_ring(&[
            xy(0.0, 0.0),
            xy(1.0, 1.0),
            xy(1.0, 0.0),
            xy(0.0, 1.0)
        ]));
        assert!(valid_ring(&[
            xy(0.0, 0.0),
            xy(1.0, 0.0),
            xy(1.0, 1.0),
            xy(0.0, 1.0)
        ]));
    }
}
