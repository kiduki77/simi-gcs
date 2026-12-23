//! Polygons in frame metres and the few shapely operations the judgment uses: unions and
//! differences of strips (through `i_overlay`, whose output lands on a grid finer than a
//! micrometre at sortie sizes), and the bounds of a photo's ground quad.

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::single::SingleFloatOverlay;

use super::Xy;

/// Rings are open: the first point is not repeated at the end.
#[derive(Debug, Clone, PartialEq)]
pub struct Polygon {
    pub exterior: Vec<Xy>,
    pub holes: Vec<Vec<Xy>>,
}

impl Polygon {
    pub fn new(exterior: Vec<Xy>) -> Self {
        Polygon {
            exterior,
            holes: Vec::new(),
        }
    }

    pub fn area(&self) -> f64 {
        ring_area(&self.exterior).abs() - self.holes.iter().map(|h| ring_area(h).abs()).sum::<f64>()
    }

    pub(super) fn rings(&self) -> impl Iterator<Item = &Vec<Xy>> {
        std::iter::once(&self.exterior).chain(&self.holes)
    }
}

/// A set of polygons, as a shapely Polygon or MultiPolygon. Empty is the empty polygon.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Region {
    pub parts: Vec<Polygon>,
}

impl Region {
    pub fn area(&self) -> f64 {
        self.parts.iter().map(Polygon::area).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// `[min x, min y, max x, max y]`; `None` when empty.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let mut points = self.points();
        let [x, y] = points.next()?;
        Some(points.fold([x, y, x, y], |[x0, y0, x1, y1], [x, y]| {
            [x0.min(x), y0.min(y), x1.max(x), y1.max(y)]
        }))
    }

    /// Whether the point is inside or on the boundary (shapely `covers`).
    pub fn covers(&self, p: Xy) -> bool {
        self.parts.iter().any(|part| {
            if part.rings().any(|ring| on_ring(ring, p)) {
                return true;
            }
            inside_ring(&part.exterior, p) && !part.holes.iter().any(|h| inside_ring(h, p))
        })
    }

    pub(super) fn points(&self) -> impl Iterator<Item = Xy> + '_ {
        self.parts
            .iter()
            .flat_map(Polygon::rings)
            .flatten()
            .copied()
    }

    /// The union of polygons that may overlap one another.
    pub fn union_all(polygons: impl IntoIterator<Item = Polygon>) -> Region {
        // Shells counter-clockwise and holes clockwise, so non-zero fill unites them.
        let oriented = |mut ring: Vec<Xy>, ccw: bool| {
            if (ring_area(&ring) > 0.0) != ccw {
                ring.reverse();
            }
            ring
        };
        let subject: Vec<Vec<Xy>> = polygons
            .into_iter()
            .flat_map(|p| {
                std::iter::once(oriented(p.exterior, true))
                    .chain(p.holes.into_iter().map(|h| oriented(h, false)))
            })
            .collect();
        if subject.is_empty() {
            return Region::default();
        }
        let none: Vec<Vec<Xy>> = Vec::new();
        from_shapes(
            subject.overlay(&none, OverlayRule::Subject, FillRule::NonZero),
            &[&subject],
        )
    }

    pub fn union(&self, other: &Region) -> Region {
        self.overlay(other, OverlayRule::Union)
    }

    pub fn difference(&self, other: &Region) -> Region {
        if self.is_empty() {
            return Region::default();
        }
        self.overlay(other, OverlayRule::Difference)
    }

    pub(super) fn overlay(&self, other: &Region, rule: OverlayRule) -> Region {
        let (a, b) = (self.contours(), other.contours());
        if a.is_empty() && b.is_empty() {
            return Region::default();
        }
        from_shapes(a.overlay(&b, rule, FillRule::EvenOdd), &[&a, &b])
    }

    fn contours(&self) -> Vec<Vec<Xy>> {
        self.parts
            .iter()
            .flat_map(Polygon::rings)
            .cloned()
            .collect()
    }
}

impl From<Polygon> for Region {
    fn from(polygon: Polygon) -> Self {
        Region {
            parts: vec![polygon],
        }
    }
}

fn from_shapes(shapes: Vec<Vec<Vec<Xy>>>, sources: &[&[Vec<Xy>]]) -> Region {
    let edges: Vec<(Xy, Xy)> = sources
        .iter()
        .flat_map(|s| s.iter())
        .flat_map(|ring| (0..ring.len()).map(move |i| (ring[i], ring[(i + 1) % ring.len()])))
        .collect();
    let open = |ring: Vec<Xy>| {
        let mut out: Vec<Xy> = Vec::with_capacity(ring.len());
        for p in ring {
            let p = restored(p, &edges);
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
        parts: shapes
            .into_iter()
            .filter(|shape| !shape.is_empty())
            .map(|mut shape| {
                let exterior = open(shape.remove(0));
                Polygon {
                    exterior,
                    holes: shape.into_iter().map(open).collect(),
                }
            })
            .filter(|p| p.exterior.len() >= 3 && p.area() > 0.0)
            .collect(),
    }
}

/// How far `i_overlay` may move a vertex: its grid step at sortie sizes is well under this.
const SNAP_M: f64 = 1e-5;

/// The point an overlay output vertex stands for, where GEOS puts it: the input vertex it lies
/// on, or the crossing of two input edges it lies on. A cell centre on an edge then falls on the
/// same side as in the old engine.
fn restored(p: Xy, edges: &[(Xy, Xy)]) -> Xy {
    let mut near_vertex: Option<(f64, Xy)> = None;
    for &(v, _) in edges {
        let d = dist(p, v);
        if d <= SNAP_M && near_vertex.is_none_or(|(best, _)| d < best) {
            near_vertex = Some((d, v));
        }
    }
    if let Some((_, v)) = near_vertex {
        return v;
    }
    let near: Vec<(Xy, Xy)> = edges
        .iter()
        .copied()
        .filter(|&(a, b)| point_to_segment(p, a, b) <= SNAP_M)
        .collect();
    for (i, &(a, b)) in near.iter().enumerate() {
        for &(c, d) in &near[i + 1..] {
            let (r, s) = ([b[0] - a[0], b[1] - a[1]], [d[0] - c[0], d[1] - c[1]]);
            let denom = r[0] * s[1] - r[1] * s[0];
            if denom == 0.0 {
                continue;
            }
            let t = ((c[0] - a[0]) * s[1] - (c[1] - a[1]) * s[0]) / denom;
            let q = [a[0] + t * r[0], a[1] + t * r[1]];
            if dist(p, q) <= SNAP_M {
                return q;
            }
        }
    }
    p
}

fn point_to_segment(p: Xy, a: Xy, b: Xy) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
    };
    dist(p, [a[0] + t * dx, a[1] + t * dy])
}

/// The signed area: positive counter-clockwise.
pub(super) fn ring_area(ring: &[Xy]) -> f64 {
    let n = ring.len();
    let mut sum = 0.0;
    for i in 0..n {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        sum += a[0] * b[1] - b[0] * a[1];
    }
    sum / 2.0
}

/// shapely `LineString([a, b]).buffer(half, cap_style="flat")`: the rectangle `half` to each side.
pub(super) fn segment_strip(a: Xy, b: Xy, half: f64) -> Polygon {
    let left = offset(a, b, half);
    let right = offset(a, b, -half);
    Polygon::new(vec![right.0, right.1, left.1, left.0])
}

/// GEOS 3.14 buffers a segment shorter than this share of the distance to nothing on one side
/// (measured: the cut sits at 1e-4 for widths from 0.5 m to 100 m).
const SHORT_SIDE_RATIO: f64 = 1e-4;

/// shapely `LineString([a, b]).buffer(distance, single_sided=True)`: the rectangle between the
/// segment and its offset, on the left for a positive distance and on the right for a negative.
/// `None` where GEOS gives the empty polygon.
pub(super) fn segment_side(a: Xy, b: Xy, distance: f64) -> Option<Polygon> {
    if dist(a, b) < distance.abs() * SHORT_SIDE_RATIO {
        return None;
    }
    let side = offset(a, b, distance);
    Some(Polygon::new(vec![a, b, side.1, side.0]))
}

/// GEOS `OffsetSegmentGenerator::computeOffsetSegment`.
fn offset(a: Xy, b: Xy, distance: f64) -> (Xy, Xy) {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len = (dx * dx + dy * dy).sqrt();
    let ux = distance * dx / len;
    let uy = distance * dy / len;
    ([a[0] - uy, a[1] + ux], [b[0] - uy, b[1] + ux])
}

/// shapely `Point(centre).buffer(radius)`: the 64-gon GEOS draws, clockwise from due east.
pub(super) fn circle(centre: Xy, radius: f64) -> Polygon {
    let step = 2.0 * std::f64::consts::PI / 64.0;
    Polygon::new(
        (0..64)
            .map(|i| {
                let angle = -f64::from(i) * step;
                [
                    centre[0] + radius * angle.cos(),
                    centre[1] + radius * angle.sin(),
                ]
            })
            .collect(),
    )
}

/// shapely `affinity.scale(polygon, factor, factor, origin=Point(origin))`.
pub(super) fn scaled(ring: &[Xy], factor: f64, origin: Xy) -> Vec<Xy> {
    let (xoff, yoff) = (
        origin[0] - origin[0] * factor,
        origin[1] - origin[1] * factor,
    );
    ring.iter()
        .map(|p| [factor * p[0] + xoff, factor * p[1] + yoff])
        .collect()
}

/// GEOS's mitre limit for `join_style="mitre"`.
const MITRE_LIMIT: f64 = 5.0;

/// shapely `polygon.buffer(distance, join_style="mitre")` of a convex ring. Outward every corner
/// is the meeting of the two offset edges, cut square at the mitre limit; inward the result is the
/// part of the ring at least `-distance` inside every edge, empty when nothing is.
pub(super) fn mitre_buffer(ring: &[Xy], distance: f64) -> Region {
    let mut ring = ring.to_vec();
    if ring_area(&ring) < 0.0 {
        ring.reverse();
    }
    let n = ring.len();
    if n < 3 || ring_area(&ring) == 0.0 {
        return Region::default();
    }
    if distance == 0.0 {
        return Polygon::new(ring).into();
    }
    // Counter-clockwise, so an edge's outside is on its right.
    let edge = |i: usize| (ring[i], ring[(i + 1) % n]);
    if distance < 0.0 {
        let mut kept = ring.clone();
        for i in 0..n {
            let (a, b) = edge(i);
            let (oa, ob) = offset(a, b, -distance);
            kept = clip_left(&kept, oa, ob);
            if kept.len() < 3 {
                return Region::default();
            }
        }
        return if ring_area(&kept) > 0.0 {
            Polygon::new(kept).into()
        } else {
            Region::default()
        };
    }
    let limit = MITRE_LIMIT * distance;
    let mut out = Vec::with_capacity(n * 2);
    for (i, &corner) in ring.iter().enumerate() {
        let (a, b) = edge((i + n - 1) % n);
        let prev = offset(a, b, -distance);
        let (a, b) = edge(i);
        let next = offset(a, b, -distance);
        let meet = lines_meet(prev, next);
        match meet {
            Some(p) if dist(p, corner) <= limit => out.push(p),
            _ => {
                // The square cut of a limited mitre: across the outward bisector, `limit` out.
                let d0 = unit([corner[0] - prev.1[0], corner[1] - prev.1[1]]);
                let d1 = unit([corner[0] - next.0[0], corner[1] - next.0[1]]);
                let out_dir = unit([-(d0[0] + d1[0]), -(d0[1] + d1[1])]);
                for (p, q) in [prev, next] {
                    let dir = [q[0] - p[0], q[1] - p[1]];
                    let along = dir[0] * out_dir[0] + dir[1] * out_dir[1];
                    let t = (limit
                        - ((p[0] - corner[0]) * out_dir[0] + (p[1] - corner[1]) * out_dir[1]))
                        / along;
                    out.push([p[0] + t * dir[0], p[1] + t * dir[1]]);
                }
            }
        }
    }
    Polygon::new(out).into()
}

/// The part of a counter-clockwise ring on the left of the line through `a` and `b`.
fn clip_left(ring: &[Xy], a: Xy, b: Xy) -> Vec<Xy> {
    let side = |p: Xy| (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
    let mut out = Vec::with_capacity(ring.len() + 1);
    for i in 0..ring.len() {
        let (p, q) = (ring[i], ring[(i + 1) % ring.len()]);
        let (sp, sq) = (side(p), side(q));
        if sp >= 0.0 {
            out.push(p);
        }
        if (sp >= 0.0) != (sq >= 0.0) {
            let t = sp / (sp - sq);
            out.push([p[0] + t * (q[0] - p[0]), p[1] + t * (q[1] - p[1])]);
        }
    }
    out
}

fn lines_meet((p1, p2): (Xy, Xy), (q1, q2): (Xy, Xy)) -> Option<Xy> {
    let (d1, d2) = (
        [p2[0] - p1[0], p2[1] - p1[1]],
        [q2[0] - q1[0], q2[1] - q1[1]],
    );
    let den = d1[0] * d2[1] - d1[1] * d2[0];
    if den == 0.0 {
        return None;
    }
    let t = ((q1[0] - p1[0]) * d2[1] - (q1[1] - p1[1]) * d2[0]) / den;
    Some([p1[0] + t * d1[0], p1[1] + t * d1[1]])
}

fn unit(v: Xy) -> Xy {
    let len = v[0].hypot(v[1]);
    [v[0] / len, v[1] / len]
}

pub(super) fn dist(a: Xy, b: Xy) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn on_ring(ring: &[Xy], p: Xy) -> bool {
    (0..ring.len()).any(|i| {
        let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
        let cross = (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
        cross == 0.0
            && p[0] >= a[0].min(b[0])
            && p[0] <= a[0].max(b[0])
            && p[1] >= a[1].min(b[1])
            && p[1] <= a[1].max(b[1])
    })
}

/// Even-odd crossing test; the boundary is the caller's business.
fn inside_ring(ring: &[Xy], p: Xy) -> bool {
    let mut inside = false;
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x {
                inside = !inside;
            }
        }
    }
    inside
}
