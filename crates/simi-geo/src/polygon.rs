//! A polygon known to be valid, and exact queries on it in the UTM-K plane.
//!
//! Distances to the boundary are computed, never approximated with a buffered polygon: the set of
//! points within `r` of the boundary is the union of one capsule per edge, so where a segment
//! enters it is a root of a quadratic or a linear equation. Rounded buffer corners are true arcs.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fmt;

use serde_json::{Value, json};

use crate::spans::Spans;
use crate::tm::{LonLat, Utmk, to_utmk};

/// Smallest area a fence may have, as the old GCS (`MIN_POLYGON_AREA_M2`).
pub const MIN_AREA_M2: f64 = 1.0;
/// Smallest distance between a vertex and any other vertex or edge, as the old GCS
/// (`MIN_POLYGON_CLEARANCE_M`, GEOS `minimum_clearance`). It also keeps every query far from
/// floating point trouble.
pub const MIN_CLEARANCE_M: f64 = 1.0;
/// Validation compares every vertex with every edge, so the count is bounded.
pub const MAX_VERTICES: usize = 1_000;
/// Lengths below this along a segment are points, not stretches.
pub const TOUCH_M: f64 = 1e-6;
/// Cells [`ValidPolygon::deeper_than`] may split before it gives up.
const DEPTH_SEARCH_CELLS: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub enum PolygonError {
    /// Not a GeoJSON `Polygon` geometry of `[lon, lat]` positions.
    NotAPolygon,
    /// Interior rings are not supported.
    HasHoles,
    /// GeoJSON rings repeat the first position at the end.
    NotClosed,
    TooFewVertices(usize),
    TooManyVertices(usize),
    NonFinite,
    OutOfRange(LonLat),
    /// Vertex `index` repeats the vertex before it.
    RepeatedVertex(usize),
    SelfIntersecting,
    AreaTooSmall(f64),
    ClearanceTooSmall(f64),
}

impl fmt::Display for PolygonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPolygon => f.write_str("not a GeoJSON Polygon of [lon, lat] positions"),
            Self::HasHoles => f.write_str("polygons with holes are not supported"),
            Self::NotClosed => f.write_str("the ring must end with its first position"),
            Self::TooFewVertices(n) => write!(f, "{n} vertices; at least 3 are needed"),
            Self::TooManyVertices(n) => write!(f, "{n} vertices; at most {MAX_VERTICES}"),
            Self::NonFinite => f.write_str("coordinates must be finite"),
            Self::OutOfRange(p) => write!(f, "lon {} lat {} is outside WGS84", p.lon, p.lat),
            Self::RepeatedVertex(i) => write!(f, "vertex {i} repeats the one before it"),
            Self::SelfIntersecting => f.write_str("the ring crosses or touches itself"),
            Self::AreaTooSmall(a) => write!(f, "area {a:.3} m2 is below {MIN_AREA_M2} m2"),
            Self::ClearanceTooSmall(c) => {
                write!(f, "minimum clearance {c:.3} m is below {MIN_CLEARANCE_M} m")
            }
        }
    }
}

impl std::error::Error for PolygonError {}

/// A simple polygon without holes, at least 1 m2 in area and 1 m in clearance. Holds the WGS84
/// ring as given and its UTM-K projection.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidPolygon {
    ring: Vec<LonLat>,
    plane: Vec<Utmk>,
}

impl TryFrom<&Value> for ValidPolygon {
    type Error = PolygonError;

    fn try_from(geojson: &Value) -> Result<Self, PolygonError> {
        if geojson.get("type").and_then(Value::as_str) != Some("Polygon") {
            return Err(PolygonError::NotAPolygon);
        }
        let rings = geojson
            .get("coordinates")
            .and_then(Value::as_array)
            .ok_or(PolygonError::NotAPolygon)?;
        let outer = match rings.as_slice() {
            [outer] => outer.as_array().ok_or(PolygonError::NotAPolygon)?,
            [] => return Err(PolygonError::NotAPolygon),
            _ => return Err(PolygonError::HasHoles),
        };
        let mut ring = outer
            .iter()
            .map(|position| match position.as_array().map(Vec::as_slice) {
                Some([lon, lat]) => match (lon.as_f64(), lat.as_f64()) {
                    (Some(lon), Some(lat)) => Ok(LonLat { lon, lat }),
                    _ => Err(PolygonError::NotAPolygon),
                },
                _ => Err(PolygonError::NotAPolygon),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if ring.len() < 2 || ring.first() != ring.last() {
            return Err(PolygonError::NotClosed);
        }
        ring.pop();
        Self::from_ring(ring)
    }
}

impl ValidPolygon {
    /// `ring` lists each vertex once, without repeating the first at the end.
    pub fn from_ring(ring: Vec<LonLat>) -> Result<Self, PolygonError> {
        let n = ring.len();
        if n < 3 {
            return Err(PolygonError::TooFewVertices(n));
        }
        if n > MAX_VERTICES {
            return Err(PolygonError::TooManyVertices(n));
        }
        for p in &ring {
            if !(p.lon.is_finite() && p.lat.is_finite()) {
                return Err(PolygonError::NonFinite);
            }
            if !((-180.0..=180.0).contains(&p.lon) && (-90.0..=90.0).contains(&p.lat)) {
                return Err(PolygonError::OutOfRange(*p));
            }
        }
        if let Some(i) = (0..n).find(|&i| ring[i] == ring[(i + n - 1) % n]) {
            return Err(PolygonError::RepeatedVertex(i));
        }
        let plane: Vec<Utmk> = ring.iter().copied().map(to_utmk).collect();
        let polygon = Self { ring, plane };
        if polygon.self_intersects() {
            return Err(PolygonError::SelfIntersecting);
        }
        let area = polygon.area_m2();
        if area < MIN_AREA_M2 {
            return Err(PolygonError::AreaTooSmall(area));
        }
        let clearance = polygon.minimum_clearance();
        if clearance < MIN_CLEARANCE_M {
            return Err(PolygonError::ClearanceTooSmall(clearance));
        }
        Ok(polygon)
    }

    pub fn ring(&self) -> &[LonLat] {
        &self.ring
    }

    pub fn plane(&self) -> &[Utmk] {
        &self.plane
    }

    /// The GeoJSON `Polygon` geometry, ring closed.
    pub fn to_geojson(&self) -> Value {
        let mut positions: Vec<Value> = self.ring.iter().map(|p| json!([p.lon, p.lat])).collect();
        positions.push(json!([self.ring[0].lon, self.ring[0].lat]));
        json!({ "type": "Polygon", "coordinates": [positions] })
    }

    fn edges(&self) -> impl Iterator<Item = (Utmk, Utmk)> + '_ {
        let n = self.plane.len();
        (0..n).map(move |i| (self.plane[i], self.plane[(i + 1) % n]))
    }

    pub fn area_m2(&self) -> f64 {
        let twice: f64 = self
            .edges()
            .map(|(p, q)| (p.x - q.x) * (p.y + q.y))
            .sum::<f64>();
        twice.abs() / 2.0
    }

    /// Inside or on the boundary.
    pub fn covers(&self, p: Utmk) -> bool {
        self.boundary_distance(p) <= TOUCH_M || self.strictly_inside(p)
    }

    pub fn boundary_distance(&self, p: Utmk) -> f64 {
        self.edges()
            .map(|(a, b)| point_segment_distance(p, a, b))
            .fold(f64::INFINITY, f64::min)
    }

    /// Distance to the boundary, positive inside and negative outside.
    pub fn signed_depth(&self, p: Utmk) -> f64 {
        let d = self.boundary_distance(p);
        if self.strictly_inside(p) { d } else { -d }
    }

    /// Even-odd crossing test. Points on the boundary may land on either side; callers check the
    /// boundary distance first.
    fn strictly_inside(&self, p: Utmk) -> bool {
        let mut inside = false;
        for (a, b) in self.edges() {
            if (a.y > p.y) != (b.y > p.y) {
                let x = a.x + (p.y - a.y) / (b.y - a.y) * (b.x - a.x);
                if p.x < x {
                    inside = !inside;
                }
            }
        }
        inside
    }

    /// Where the segment from `a` to `b` is inside the polygon or on its boundary. Stretches only;
    /// a segment that touches the polygon at one point has no span there.
    pub fn inside_spans(&self, a: Utmk, b: Utmk) -> Spans {
        let d = sub(b, a);
        let len = norm(d);
        if len == 0.0 {
            return if self.covers(a) {
                Spans::whole()
            } else {
                Spans::empty()
            };
        }
        let mut ts = vec![0.0, 1.0];
        for (p, q) in self.edges() {
            let e = sub(q, p);
            let ap = sub(p, a);
            let denom = cross(d, e);
            if denom.abs() > 1e-12 * len * norm(e) {
                let t = cross(ap, e) / denom;
                let s = cross(ap, d) / denom;
                if (0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t) {
                    ts.push(t);
                }
            } else if cross(ap, d).abs() <= TOUCH_M * len {
                for v in [p, q] {
                    let t = dot(sub(v, a), d) / (len * len);
                    if (0.0..=1.0).contains(&t) {
                        ts.push(t);
                    }
                }
            }
        }
        ts.sort_by(f64::total_cmp);
        ts.dedup();
        let mut spans = Spans::empty();
        for pair in ts.windows(2) {
            let (lo, hi) = (pair[0], pair[1]);
            if (hi - lo) * len < TOUCH_M {
                continue;
            }
            if self.covers(at(a, d, (lo + hi) / 2.0)) {
                spans = spans.union(&Spans::interval(lo, hi));
            }
        }
        spans
    }

    /// Where the segment from `a` to `b` is within `r` metres of the boundary, inclusive. Empty for
    /// a negative `r`.
    pub fn near_spans(&self, a: Utmk, b: Utmk, r: f64) -> Spans {
        if r < 0.0 {
            return Spans::empty();
        }
        let d = sub(b, a);
        if norm(d) == 0.0 {
            return if self.boundary_distance(a) <= r {
                Spans::whole()
            } else {
                Spans::empty()
            };
        }
        self.edges()
            .map(|(p, q)| capsule_spans(a, d, p, q, r))
            .fold(Spans::empty(), |all, one| all.union(&one))
    }

    /// Whether some point inside lies deeper than `r` metres from the boundary: `Some(true)` with a
    /// point found, `Some(false)` when none can be (a best-first cell search after Mapbox
    /// polylabel), `None` when the search ran out of cells first, which happens only when the
    /// deepest point is within a hair of `r`.
    pub fn deeper_than(&self, r: f64) -> Option<bool> {
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for p in &self.plane {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        let size = (max_x - min_x).min(max_y - min_y);
        let half = size / 2.0;
        let cell = |x: f64, y: f64, h: f64| Cell::new(Utmk { x, y }, h, self);
        let mut queue = BinaryHeap::new();
        let mut x = min_x;
        while x < max_x {
            let mut y = min_y;
            while y < max_y {
                queue.push(cell(x + half, y + half, half));
                y += size;
            }
            x += size;
        }
        let mut budget = DEPTH_SEARCH_CELLS;
        while let Some(c) = queue.pop() {
            if c.depth > r {
                return Some(true);
            }
            if c.potential <= r {
                return Some(false);
            }
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let h = c.half / 2.0;
            for (dx, dy) in [(-h, -h), (h, -h), (-h, h), (h, h)] {
                queue.push(cell(c.centre.x + dx, c.centre.y + dy, h));
            }
        }
        Some(false)
    }

    fn self_intersects(&self) -> bool {
        let n = self.plane.len();
        let edges: Vec<(Utmk, Utmk)> = self.edges().collect();
        for i in 0..n {
            for j in (i + 1)..n {
                let adjacent = j == i + 1 || (i == 0 && j == n - 1);
                if !adjacent && segments_touch(edges[i], edges[j]) {
                    return true;
                }
            }
        }
        false
    }

    fn minimum_clearance(&self) -> f64 {
        let n = self.plane.len();
        let mut clearance = f64::INFINITY;
        for i in 0..n {
            let v = self.plane[i];
            for j in 0..n {
                if j != i {
                    clearance = clearance.min(norm(sub(v, self.plane[j])));
                }
                let incident = j == i || (j + 1) % n == i;
                if !incident {
                    let (p, q) = (self.plane[j], self.plane[(j + 1) % n]);
                    clearance = clearance.min(point_segment_distance(v, p, q));
                }
            }
        }
        clearance
    }
}

struct Cell {
    centre: Utmk,
    half: f64,
    depth: f64,
    potential: f64,
}

impl Cell {
    fn new(centre: Utmk, half: f64, polygon: &ValidPolygon) -> Self {
        let depth = polygon.signed_depth(centre);
        Self {
            centre,
            half,
            depth,
            potential: depth + half * std::f64::consts::SQRT_2,
        }
    }
}

impl PartialEq for Cell {
    fn eq(&self, other: &Self) -> bool {
        self.potential == other.potential
    }
}

impl Eq for Cell {}

impl PartialOrd for Cell {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Cell {
    fn cmp(&self, other: &Self) -> Ordering {
        self.potential.total_cmp(&other.potential)
    }
}

fn sub(a: Utmk, b: Utmk) -> Utmk {
    Utmk {
        x: a.x - b.x,
        y: a.y - b.y,
    }
}

fn dot(a: Utmk, b: Utmk) -> f64 {
    a.x * b.x + a.y * b.y
}

fn cross(a: Utmk, b: Utmk) -> f64 {
    a.x * b.y - a.y * b.x
}

fn norm(a: Utmk) -> f64 {
    a.x.hypot(a.y)
}

fn at(a: Utmk, d: Utmk, t: f64) -> Utmk {
    Utmk {
        x: a.x + d.x * t,
        y: a.y + d.y * t,
    }
}

fn point_segment_distance(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    let ab = sub(b, a);
    let len2 = dot(ab, ab);
    let t = if len2 == 0.0 {
        0.0
    } else {
        (dot(sub(p, a), ab) / len2).clamp(0.0, 1.0)
    };
    norm(sub(p, at(a, ab, t)))
}

fn orientation(a: Utmk, b: Utmk, c: Utmk) -> f64 {
    cross(sub(b, a), sub(c, a))
}

fn on_segment(p: Utmk, a: Utmk, b: Utmk) -> bool {
    p.x >= a.x.min(b.x) && p.x <= a.x.max(b.x) && p.y >= a.y.min(b.y) && p.y <= a.y.max(b.y)
}

/// Whether two closed segments share any point.
fn segments_touch((a, b): (Utmk, Utmk), (c, d): (Utmk, Utmk)) -> bool {
    let (o1, o2) = (orientation(a, b, c), orientation(a, b, d));
    let (o3, o4) = (orientation(c, d, a), orientation(c, d, b));
    if o1 * o2 < 0.0 && o3 * o4 < 0.0 {
        return true;
    }
    (o1 == 0.0 && on_segment(c, a, b))
        || (o2 == 0.0 && on_segment(d, a, b))
        || (o3 == 0.0 && on_segment(a, c, d))
        || (o4 == 0.0 && on_segment(b, c, d))
}

/// `t` with `lo <= c0 + c1 * t <= hi`, as an interval of the real line.
fn linear_between(c0: f64, c1: f64, lo: f64, hi: f64) -> Option<(f64, f64)> {
    if c1 == 0.0 {
        return (lo <= c0 && c0 <= hi).then_some((f64::NEG_INFINITY, f64::INFINITY));
    }
    let (t1, t2) = ((lo - c0) / c1, (hi - c0) / c1);
    Some((t1.min(t2), t1.max(t2)))
}

/// `t` with `|a + t d - c| <= r`.
fn disk_spans(a: Utmk, d: Utmk, c: Utmk, r: f64) -> Spans {
    let f = sub(a, c);
    let qa = dot(d, d);
    let qb = dot(f, d);
    let qc = dot(f, f) - r * r;
    let disc = qb * qb - qa * qc;
    if disc < 0.0 {
        return Spans::empty();
    }
    let root = disc.sqrt();
    // The product of the roots is qc / qa; dividing avoids cancellation in the smaller root.
    let far = -(qb + qb.signum() * root);
    let (t1, t2) = if far == 0.0 {
        (0.0, 0.0)
    } else {
        (far / qa, qc / far)
    };
    Spans::interval(t1.min(t2), t1.max(t2))
}

/// `t` with the point `a + t d` within `r` of the segment `p q`.
fn capsule_spans(a: Utmk, d: Utmk, p: Utmk, q: Utmk, r: f64) -> Spans {
    let e = sub(q, p);
    let len = norm(e);
    let ap = sub(a, p);
    let along = linear_between(dot(ap, e) / (len * len), dot(d, e) / (len * len), 0.0, 1.0);
    let across = linear_between(cross(e, ap) / len, cross(e, d) / len, -r, r);
    let slab = match (along, across) {
        (Some((a1, a2)), Some((b1, b2))) => Spans::interval(a1.max(b1), a2.min(b2)),
        _ => Spans::empty(),
    };
    slab.union(&disk_spans(a, d, p, r))
        .union(&disk_spans(a, d, q, r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tm::from_utmk;

    /// A rectangle `2a` by `2b` metres centred at a point near Seoul.
    fn rect(a: f64, b: f64) -> ValidPolygon {
        let c = to_utmk(LonLat {
            lon: 127.0,
            lat: 37.5,
        });
        let ring = [(-a, -b), (a, -b), (a, b), (-a, b)]
            .iter()
            .map(|(u, v)| {
                from_utmk(Utmk {
                    x: c.x + u,
                    y: c.y + v,
                })
            })
            .collect();
        ValidPolygon::from_ring(ring).unwrap()
    }

    fn centre(polygon: &ValidPolygon) -> Utmk {
        let p = polygon.plane();
        Utmk {
            x: (p[0].x + p[2].x) / 2.0,
            y: (p[0].y + p[2].y) / 2.0,
        }
    }

    fn offset(c: Utmk, u: f64, v: f64) -> Utmk {
        Utmk {
            x: c.x + u,
            y: c.y + v,
        }
    }

    #[test]
    fn geojson_round_trips_and_rejects_bad_shapes() {
        let square = json!({"type": "Polygon", "coordinates": [[[127.0, 37.0], [127.001, 37.0], [127.001, 37.001], [127.0, 37.001], [127.0, 37.0]]]});
        let polygon = ValidPolygon::try_from(&square).unwrap();
        assert_eq!(polygon.ring().len(), 4);
        assert_eq!(polygon.to_geojson(), square);

        let bowtie = json!({"type": "Polygon", "coordinates": [[[127.0, 37.0], [127.001, 37.001], [127.001, 37.0], [127.0, 37.001], [127.0, 37.0]]]});
        assert_eq!(
            ValidPolygon::try_from(&bowtie),
            Err(PolygonError::SelfIntersecting)
        );
        let line = json!({"type": "Polygon", "coordinates": [[[127.0, 37.0], [127.001, 37.0], [127.002, 37.0], [127.0, 37.0]]]});
        assert!(matches!(
            ValidPolygon::try_from(&line),
            Err(PolygonError::AreaTooSmall(_) | PolygonError::SelfIntersecting)
        ));
        let open = json!({"type": "Polygon", "coordinates": [[[127.0, 37.0], [127.001, 37.0], [127.001, 37.001]]]});
        assert_eq!(ValidPolygon::try_from(&open), Err(PolygonError::NotClosed));
        let holed = json!({"type": "Polygon", "coordinates": [[[127.0, 37.0], [127.001, 37.0], [127.001, 37.001], [127.0, 37.0]], [[127.0, 37.0], [127.001, 37.0], [127.001, 37.001], [127.0, 37.0]]]});
        assert_eq!(ValidPolygon::try_from(&holed), Err(PolygonError::HasHoles));
        let point = json!({"type": "Point", "coordinates": [127.0, 37.0]});
        assert_eq!(
            ValidPolygon::try_from(&point),
            Err(PolygonError::NotAPolygon)
        );
        let swapped = json!({"type": "Polygon", "coordinates": [[[37.0, 127.0], [37.001, 127.0], [37.001, 127.001], [37.0, 127.0]]]});
        assert!(matches!(
            ValidPolygon::try_from(&swapped),
            Err(PolygonError::OutOfRange(_))
        ));
    }

    #[test]
    fn a_sliver_narrower_than_a_metre_is_refused() {
        assert!(matches!(
            ValidPolygon::from_ring(vec![
                LonLat {
                    lon: 127.0,
                    lat: 37.0
                },
                LonLat {
                    lon: 127.01,
                    lat: 37.0
                },
                LonLat {
                    lon: 127.01,
                    lat: 37.000_005
                },
            ]),
            Err(PolygonError::ClearanceTooSmall(_))
        ));
    }

    #[test]
    fn boundary_counts_as_covered_and_depth_is_signed() {
        let r = rect(100.0, 50.0);
        let c = centre(&r);
        assert!(r.covers(c));
        assert!(r.covers(offset(c, 100.0, 0.0)));
        assert!(!r.covers(offset(c, 100.01, 0.0)));
        assert!((r.signed_depth(offset(c, 90.0, 0.0)) - 10.0).abs() < 1e-6);
        assert!((r.signed_depth(offset(c, 0.0, 53.0)) + 3.0).abs() < 1e-6);
    }

    #[test]
    fn near_spans_follow_the_true_arc_at_a_corner() {
        let r = rect(100.0, 50.0);
        let c = centre(&r);
        let corner = offset(c, 100.0, 50.0);
        // A segment toward the corner along the diagonal, from 20 m out.
        let from = offset(corner, 20.0 / 2f64.sqrt(), 20.0 / 2f64.sqrt());
        let spans = r.near_spans(from, corner, 5.0);
        let (lo, hi) = spans.first().unwrap();
        assert!(
            (lo * 20.0 - 15.0).abs() < 1e-9,
            "enters the 5 m arc at 15 m"
        );
        assert_eq!(hi, 1.0);
    }

    #[test]
    fn inside_spans_cut_where_the_segment_crosses() {
        let r = rect(100.0, 50.0);
        let c = centre(&r);
        let spans = r.inside_spans(offset(c, -150.0, 0.0), offset(c, 150.0, 0.0));
        let [(lo, hi)] = spans.intervals() else {
            panic!("{spans:?}")
        };
        assert!((lo * 300.0 - 50.0).abs() < 1e-6 && (hi * 300.0 - 250.0).abs() < 1e-6);
    }

    #[test]
    fn depth_search_decides_either_side_of_the_half_width() {
        let r = rect(800.0, 4.0);
        assert_eq!(r.deeper_than(3.9), Some(true));
        assert_eq!(r.deeper_than(4.5), Some(false));
        assert_eq!(rect(800.0, 80.0).deeper_than(5.0), Some(true));
    }
}
