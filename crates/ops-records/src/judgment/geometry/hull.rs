//! The direction of the long side of an area's minimum-area rectangle, step for step as GEOS 3.14
//! computes `minimum_rotated_rectangle` for the old engine. The grid is laid along it, so the same
//! input must give the same angle, not just one off by half a turn.

use super::Xy;

/// GEOS `ConvexHull`: the hull ring, clockwise from the lowest (then leftmost) point and closed.
/// Fewer than three distinct points, or all on one line, give no ring.
pub(super) fn convex_hull_ring(points: &[Xy]) -> Option<Vec<Xy>> {
    let mut unique: Vec<Xy> = points.to_vec();
    unique.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    unique.dedup();
    if unique.len() < 3 {
        return None;
    }
    let mut pts = unique;
    for i in 1..pts.len() {
        let (p0, pi) = (pts[0], pts[i]);
        if pi[1] < p0[1] || (pi[1] == p0[1] && pi[0] < p0[0]) {
            pts.swap(0, i);
        }
    }
    let origin = pts[0];
    pts.sort_by(|p, q| polar_compare(origin, *p, *q).cmp(&0));
    let mut ps: Vec<Xy> = vec![pts[0], pts[1], pts[2]];
    for &c in &pts[3..] {
        let mut p = ps.pop().expect("three points pushed");
        while let Some(&back) = ps.last() {
            if orientation(back, p, c) <= 0 {
                break;
            }
            p = ps.pop().expect("checked non-empty");
        }
        ps.push(p);
        ps.push(c);
    }
    ps.push(pts[0]);
    let cleaned = clean_ring(&ps);
    (cleaned.len() > 3).then_some(cleaned)
}

/// The angle (radians, counter-clockwise from +x) of the longer of the first two sides of the
/// minimum-area rectangle. Zero when the hull is not a ring.
pub(super) fn principal_angle(points: &[Xy]) -> f64 {
    let Some(ring) = convex_hull_ring(points) else {
        return 0.0;
    };
    let corners = minimum_rectangle(&ring);
    let edges = [
        [corners[1][0] - corners[0][0], corners[1][1] - corners[0][1]],
        [corners[2][0] - corners[1][0], corners[2][1] - corners[1][1]],
    ];
    let [dx, dy] = if edges[1][0].hypot(edges[1][1]) > edges[0][0].hypot(edges[0][1]) {
        edges[1]
    } else {
        edges[0]
    };
    dy.atan2(dx)
}

/// GEOS `RadiallyLessThen`: negative when `p` comes before `q` around `o`.
fn polar_compare(o: Xy, p: Xy, q: Xy) -> i32 {
    match orientation(o, p, q) {
        1 => return 1,
        -1 => return -1,
        _ => {}
    }
    if p[1] != q[1] {
        return if p[1] > q[1] { 1 } else { -1 };
    }
    if p[0] != q[0] {
        return if p[0] > q[0] { 1 } else { -1 };
    }
    0
}

fn clean_ring(original: &[Xy]) -> Vec<Xy> {
    let last = original[original.len() - 1];
    let mut cleaned = Vec::new();
    let mut prev: Option<Xy> = None;
    for pair in original.windows(2) {
        let (curr, next) = (pair[0], pair[1]);
        if curr == next {
            continue;
        }
        if prev.is_some_and(|prev| is_between(prev, curr, next)) {
            continue;
        }
        cleaned.push(curr);
        prev = Some(curr);
    }
    cleaned.push(last);
    cleaned
}

fn is_between(c1: Xy, c2: Xy, c3: Xy) -> bool {
    if orientation(c1, c2, c3) != 0 {
        return false;
    }
    if c1[0] != c3[0] && ((c1[0] <= c2[0] && c2[0] <= c3[0]) || (c3[0] <= c2[0] && c2[0] <= c1[0]))
    {
        return true;
    }
    if c1[1] != c3[1] && ((c1[1] <= c2[1] && c2[1] <= c3[1]) || (c3[1] <= c2[1] && c2[1] <= c1[1]))
    {
        return true;
    }
    false
}

/// GEOS `MinimumAreaRectangle::computeConvexRing` over a clockwise closed ring: the corners in
/// GEOS order, the first side on the base segment.
fn minimum_rectangle(ring: &[Xy]) -> [Xy; 4] {
    let mut min_area = f64::MAX;
    let mut best = (0, 0, 0, 0);
    let mut diameter = 1;
    let mut left = 1;
    let mut right = 0;
    for i in 0..ring.len() - 1 {
        let base = (ring[i], ring[i + 1]);
        diameter = furthest_vertex(ring, base, diameter, 0);
        let diam_pt = ring[diameter];
        let diam = (project(base, diam_pt), diam_pt);
        left = furthest_vertex(ring, diam, left, 1);
        if i == 0 {
            right = diameter;
        }
        right = furthest_vertex(ring, diam, right, -1);
        let width =
            distance_perpendicular(diam, ring[left]) + distance_perpendicular(diam, ring[right]);
        let area = dist(diam.0, diam.1) * width;
        if area < min_area {
            min_area = area;
            best = (i, diameter, left, right);
        }
    }
    let (i, diameter, left, right) = best;
    rectangle_from_side_points(
        ring[i],
        ring[i + 1],
        ring[diameter],
        ring[left],
        ring[right],
    )
}

type Segment = (Xy, Xy);

fn furthest_vertex(ring: &[Xy], base: Segment, start: usize, orient: i32) -> usize {
    let mut max_distance = oriented_distance(base, ring[start], orient);
    let mut next_distance = max_distance;
    let mut max_index = start;
    let mut next_index = max_index;
    while further_or_equal(next_distance, max_distance, orient) {
        max_distance = next_distance;
        max_index = next_index;
        next_index = if max_index + 1 >= ring.len() - 1 {
            0
        } else {
            max_index + 1
        };
        if next_index == start {
            break;
        }
        next_distance = oriented_distance(base, ring[next_index], orient);
    }
    max_index
}

fn further_or_equal(d1: f64, d2: f64, orient: i32) -> bool {
    match orient {
        0 => d1.abs() >= d2.abs(),
        1 => d1 >= d2,
        _ => d1 <= d2,
    }
}

fn oriented_distance(seg: Segment, p: Xy, orient: i32) -> f64 {
    let d = if seg.0 == seg.1 {
        dist(seg.0, p)
    } else {
        let d = distance_perpendicular(seg, p);
        if orientation(seg.0, seg.1, p) < 0 {
            -d
        } else {
            d
        }
    };
    if orient == 0 { d.abs() } else { d }
}

fn distance_perpendicular((a, b): Segment, p: Xy) -> f64 {
    if a == b {
        return dist(a, p);
    }
    let len2 = (b[0] - a[0]) * (b[0] - a[0]) + (b[1] - a[1]) * (b[1] - a[1]);
    let s = ((a[1] - p[1]) * (b[0] - a[0]) - (a[0] - p[0]) * (b[1] - a[1])) / len2;
    s.abs() * len2.sqrt()
}

fn project((p0, p1): Segment, p: Xy) -> Xy {
    if p == p0 || p == p1 {
        return p;
    }
    let r = if p0 == p1 {
        0.0
    } else {
        let (dx, dy) = (p1[0] - p0[0], p1[1] - p0[1]);
        ((p[0] - p0[0]) * dx + (p[1] - p0[1]) * dy) / (dx * dx + dy * dy)
    };
    [p0[0] + r * (p1[0] - p0[0]), p0[1] + r * (p1[1] - p0[1])]
}

fn dist(a: Xy, b: Xy) -> f64 {
    let (dx, dy) = (a[0] - b[0], a[1] - b[1]);
    (dx * dx + dy * dy).sqrt()
}

/// GEOS `Rectangle::createFromSidePts`.
fn rectangle_from_side_points(
    base_right: Xy,
    base_left: Xy,
    opposite: Xy,
    left_side: Xy,
    right_side: Xy,
) -> [Xy; 4] {
    let dx = base_left[0] - base_right[0];
    let dy = base_left[1] - base_right[1];
    let c = |a: f64, b: f64, p: Xy| a * p[1] - b * p[0];
    let base_line = standard_line(-dy, dx, c(dx, dy, base_right));
    let opp_line = standard_line(-dy, dx, c(dx, dy, opposite));
    let left_line = standard_line(-dx, -dy, c(-dy, dx, left_side));
    let right_line = standard_line(-dx, -dy, c(-dy, dx, right_side));
    let corner = |side: Xy, input: Xy, a: Segment, b: Segment| {
        if side == input {
            input
        } else {
            line_intersection(a, b)
        }
    };
    [
        corner(right_side, base_right, base_line, right_line),
        corner(left_side, base_left, base_line, left_line),
        corner(left_side, opposite, opp_line, left_line),
        corner(right_side, opposite, opp_line, right_line),
    ]
}

fn standard_line(a: f64, b: f64, c: f64) -> Segment {
    if b.abs() > a.abs() {
        ([0.0, c / b], [1.0, c / b - a / b])
    } else {
        ([c / a, 0.0], [c / a - b / a, 1.0])
    }
}

/// GEOS `CGAlgorithmsDD::intersection`: the crossing of two infinite lines in double-double.
fn line_intersection((p1, p2): Segment, (q1, q2): Segment) -> Xy {
    let d = Dd::from;
    let (px, py) = (d(p1[1]) - d(p2[1]), d(p2[0]) - d(p1[0]));
    let pw = d(p1[0]) * d(p2[1]) - d(p2[0]) * d(p1[1]);
    let (qx, qy) = (d(q1[1]) - d(q2[1]), d(q2[0]) - d(q1[0]));
    let qw = d(q1[0]) * d(q2[1]) - d(q2[0]) * d(q1[1]);
    let x = py * qw - qy * pw;
    let y = qx * pw - px * qw;
    let w = px * qy - qx * py;
    [(x / w).value(), (y / w).value()]
}

/// The double-double arithmetic of GEOS `DD` (after JTS `DoubleDouble`).
#[derive(Clone, Copy)]
struct Dd {
    hi: f64,
    lo: f64,
}

impl From<f64> for Dd {
    fn from(hi: f64) -> Self {
        Dd { hi, lo: 0.0 }
    }
}

impl Dd {
    fn value(self) -> f64 {
        self.hi + self.lo
    }
}

impl std::ops::Add for Dd {
    type Output = Dd;
    fn add(self, y: Dd) -> Dd {
        let s = self.hi + y.hi;
        let t = self.lo + y.lo;
        let e = s - self.hi;
        let f = t - self.lo;
        let s2 = (y.hi - e) + (self.hi - (s - e));
        let t2 = (y.lo - f) + (self.lo - (t - f));
        let e = s2 + t;
        let h_big = s + e;
        let h = e + (s - h_big);
        let e = t2 + h;
        let hi = h_big + e;
        Dd {
            hi,
            lo: e + (h_big - hi),
        }
    }
}

impl std::ops::Neg for Dd {
    type Output = Dd;
    fn neg(self) -> Dd {
        Dd {
            hi: -self.hi,
            lo: -self.lo,
        }
    }
}

impl std::ops::Sub for Dd {
    type Output = Dd;
    fn sub(self, y: Dd) -> Dd {
        self + -y
    }
}

impl std::ops::Mul for Dd {
    type Output = Dd;
    fn mul(self, y: Dd) -> Dd {
        let c_big = self.hi * y.hi;
        let c = self.hi.mul_add(y.hi, -c_big) + (self.hi * y.lo + self.lo * y.hi);
        let hi = c_big + c;
        Dd {
            hi,
            lo: c + (c_big - hi),
        }
    }
}

impl std::ops::Div for Dd {
    type Output = Dd;
    fn div(self, y: Dd) -> Dd {
        let c_big = self.hi / y.hi;
        let u_big = c_big * y.hi;
        let u = c_big.mul_add(y.hi, -u_big);
        let c = ((((self.hi - u_big) - u) + self.lo) - c_big * y.lo) / y.hi;
        let hi = c_big + c;
        Dd {
            hi,
            lo: (c_big - hi) + c,
        }
    }
}

/// GEOS `Orientation::index`: 1 when `p1`, `p2`, `q` turn counter-clockwise, -1 clockwise, 0 on
/// one line. Exact: the fast filter first, then the exact sign of the determinant.
pub(super) fn orientation(p1: Xy, p2: Xy, q: Xy) -> i32 {
    let detleft = (p1[0] - q[0]) * (p2[1] - q[1]);
    let detright = (p1[1] - q[1]) * (p2[0] - q[0]);
    let det = detleft - detright;
    let detsum = if detleft > 0.0 {
        if detright <= 0.0 {
            return sign(det);
        }
        detleft + detright
    } else if detleft < 0.0 {
        if detright >= 0.0 {
            return sign(det);
        }
        -detleft - detright
    } else {
        return sign(det);
    };
    let errbound = 1e-15 * detsum;
    if det >= errbound || -det >= errbound {
        return sign(det);
    }
    exact_orientation(p1, p2, q)
}

fn sign(v: f64) -> i32 {
    if v > 0.0 {
        1
    } else if v < 0.0 {
        -1
    } else {
        0
    }
}

/// The exact sign of `(p2 - p1) x (q - p2)`, by error-free sums and products.
fn exact_orientation(p1: Xy, p2: Xy, q: Xy) -> i32 {
    let dx1 = two_sum(p2[0], -p1[0]);
    let dy1 = two_sum(p2[1], -p1[1]);
    let dx2 = two_sum(q[0], -p2[0]);
    let dy2 = two_sum(q[1], -p2[1]);
    let mut terms = Vec::with_capacity(16);
    for (a, b, negate) in [(dx1, dy2, false), (dy1, dx2, true)] {
        for x in [a.0, a.1] {
            for y in [b.0, b.1] {
                let (hi, lo) = two_product(x, y);
                if negate {
                    terms.extend([-hi, -lo]);
                } else {
                    terms.extend([hi, lo]);
                }
            }
        }
    }
    let mut expansion: Vec<f64> = Vec::new();
    for term in terms {
        let mut carry = term;
        let mut next = Vec::with_capacity(expansion.len() + 1);
        for &e in &expansion {
            let (sum, err) = two_sum(carry, e);
            if err != 0.0 {
                next.push(err);
            }
            carry = sum;
        }
        if carry != 0.0 {
            next.push(carry);
        }
        expansion = next;
    }
    expansion.last().map_or(0, |&top| sign(top))
}

fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

fn two_product(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    (p, a.mul_add(b, -p))
}
