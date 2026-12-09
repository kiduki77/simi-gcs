//! A line offset sideways, as GEOS `OffsetCurve` with bevel joins offsets it for the old corridor
//! planner (Shapely `offset_curve`).
//!
//! GEOS builds a raw offset curve (shallow inner vertices dropped, outer corners bevelled, inner
//! corners cut where the two offset segments cross, a small loop where they do not), then keeps
//! the stretches of it that lie on the boundary of the line's buffer. The buffer here is the
//! region the raw buffer ring winds around at least once, which is how GEOS labels its depths. A
//! stretch is on the boundary when the ring winds around the point just inside it and not the
//! point just outside it. Stretches that meet end to end along the boundary form one section,
//! split where GEOS starts reading the ring; more than one section is no line.

use simi_geo::Utmk;

/// GEOS `BufferParameters` default: input vertices closer than this share of the offset to the
/// line through their neighbours are dropped on the inner side.
const SIMPLIFY_FACTOR: f64 = 0.01;
/// GEOS `BufferInputLineSimplifier`: vertices sampled per window.
const SIMPLIFY_SAMPLES: usize = 10;
/// GEOS `OffsetSegmentGenerator`: an outer corner whose two offset ends are closer than this share
/// of the offset keeps one of them.
const OFFSET_SEGMENT_SEPARATION_FACTOR: f64 = 1e-3;
/// GEOS `OffsetSegmentGenerator`: an inner corner whose offset ends do not cross but are this
/// close keeps one of them.
const INSIDE_TURN_VERTEX_SNAP_DISTANCE_FACTOR: f64 = 1e-3;
/// GEOS `OffsetSegmentString`: a point this share of the offset from the last one is not added.
const CURVE_VERTEX_SNAP_DISTANCE_FACTOR: f64 = 1e-4;
/// Shapely 2 `offset_curve` default quadrant segments, for the buffer's round end caps.
const QUADRANT_SEGMENTS: f64 = 16.0;
/// GEOS `OffsetCurve`: a buffer segment within this share of the offset of a raw segment is on it.
const MATCH_DISTANCE_FACTOR: f64 = 10_000.0;
/// Where two stretches count as meeting, and how far outside a stretch the winding is read.
const NODE_M: f64 = 1e-9;
const OUTSIDE_M: f64 = 1e-6;

pub(super) fn sub(a: Utmk, b: Utmk) -> (f64, f64) {
    (a.x - b.x, a.y - b.y)
}

pub(super) fn distance(a: Utmk, b: Utmk) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

pub(super) fn length(line: &[Utmk]) -> f64 {
    line.windows(2).map(|w| distance(w[0], w[1])).sum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Left,
    Right,
    Straight,
}

/// Which way `q` lies from the line `p0`→`p1`.
fn orientation(p0: Utmk, p1: Utmk, q: Utmk) -> Turn {
    let (dx1, dy1) = sub(p1, p0);
    let (dx2, dy2) = sub(q, p1);
    let det = dx1 * dy2 - dy1 * dx2;
    if det > 0.0 {
        Turn::Left
    } else if det < 0.0 {
        Turn::Right
    } else {
        Turn::Straight
    }
}

fn point_segment_distance(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    let (dx, dy) = sub(b, a);
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return distance(p, a);
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0);
    distance(
        p,
        Utmk {
            x: a.x + t * dx,
            y: a.y + t * dy,
        },
    )
}

/// The line with shallow inner-side vertices dropped, as GEOS `BufferInputLineSimplifier` does
/// before offsetting: `inner` is the turn that bends toward the offset side.
fn simplify(line: &[Utmk], tolerance: f64, inner: Turn) -> Vec<Utmk> {
    let n = line.len();
    let mut deleted = vec![false; n];
    let next = |deleted: &[bool], i: usize| {
        let mut j = i + 1;
        while j < n && deleted[j] {
            j += 1;
        }
        j
    };
    let shallow = |p0: Utmk, p1: Utmk, p2: Utmk| point_segment_distance(p1, p0, p2) < tolerance;
    loop {
        let mut changed = false;
        // GEOS starts its window at the second vertex, so the first two always stay.
        let mut index = 1;
        let mut mid = next(&deleted, index);
        let mut last = next(&deleted, mid);
        while last < n {
            let (p0, p1, p2) = (line[index], line[mid], line[last]);
            let step = ((last - index) / SIMPLIFY_SAMPLES).max(1);
            let deletable = orientation(p0, p1, p2) == inner
                && shallow(p0, p1, p2)
                && (index..last)
                    .step_by(step)
                    .all(|i| shallow(p0, p1, line[i]));
            if deletable {
                deleted[mid] = true;
                changed = true;
                index = last;
            } else {
                index = mid;
            }
            mid = next(&deleted, index);
            last = next(&deleted, mid);
        }
        if !changed {
            break;
        }
    }
    line.iter()
        .zip(&deleted)
        .filter(|(_, deleted)| !**deleted)
        .map(|(p, _)| *p)
        .collect()
}

/// The segment `a`→`b` moved `d` to its left.
fn offset_segment(a: Utmk, b: Utmk, d: f64) -> (Utmk, Utmk) {
    let (dx, dy) = sub(b, a);
    let len = dx.hypot(dy);
    let (ux, uy) = (d * dx / len, d * dy / len);
    (
        Utmk {
            x: a.x - uy,
            y: a.y + ux,
        },
        Utmk {
            x: b.x - uy,
            y: b.y + ux,
        },
    )
}

type Segment = (Utmk, Utmk);

fn envelopes_meet((p1, p2): Segment, (q1, q2): Segment) -> bool {
    p1.x.max(p2.x) >= q1.x.min(q2.x)
        && q1.x.max(q2.x) >= p1.x.min(p2.x)
        && p1.y.max(p2.y) >= q1.y.min(q2.y)
        && q1.y.max(q2.y) >= p1.y.min(p2.y)
}

/// The points two closed segments share: none, one, or for collinear overlapping segments the
/// ends of the overlap. One point is where GEOS `LineIntersector` puts it.
fn meet(p: Segment, q: Segment) -> Vec<Utmk> {
    let ((p1, p2), (q1, q2)) = (p, q);
    if !envelopes_meet(p, q) {
        return Vec::new();
    }
    let (pq1, pq2) = (orientation(p1, p2, q1), orientation(p1, p2, q2));
    if pq1 == pq2 && pq1 != Turn::Straight {
        return Vec::new();
    }
    let (qp1, qp2) = (orientation(q1, q2, p1), orientation(q1, q2, p2));
    if qp1 == qp2 && qp1 != Turn::Straight {
        return Vec::new();
    }
    if [pq1, pq2, qp1, qp2].iter().all(|t| *t == Turn::Straight) {
        let within = |s: Segment, x: Utmk| envelopes_meet(s, (x, x));
        let mut shared: Vec<Utmk> = [q1, q2].into_iter().filter(|x| within(p, *x)).collect();
        shared.extend([p1, p2].into_iter().filter(|x| within(q, *x)));
        return shared;
    }
    for (turn, at) in [(pq1, q1), (pq2, q2), (qp1, p1), (qp2, p2)] {
        if turn == Turn::Straight {
            return vec![at];
        }
    }
    // GEOS `Intersection::intersection`: homogeneous coordinates about the envelopes' middle.
    let midx = (p1.x.min(p2.x).max(q1.x.min(q2.x)) + p1.x.max(p2.x).min(q1.x.max(q2.x))) / 2.0;
    let midy = (p1.y.min(p2.y).max(q1.y.min(q2.y)) + p1.y.max(p2.y).min(q1.y.max(q2.y))) / 2.0;
    let (p1x, p1y, p2x, p2y) = (p1.x - midx, p1.y - midy, p2.x - midx, p2.y - midy);
    let (q1x, q1y, q2x, q2y) = (q1.x - midx, q1.y - midy, q2.x - midx, q2.y - midy);
    let (px, py, pw) = (p1y - p2y, p2x - p1x, p1x * p2y - p2x * p1y);
    let (qx, qy, qw) = (q1y - q2y, q2x - q1x, q1x * q2y - q2x * q1y);
    let w = px * qy - qx * py;
    let (x, y) = ((py * qw - qy * pw) / w, (qx * pw - px * qw) / w);
    if x.is_finite() && y.is_finite() {
        vec![Utmk {
            x: x + midx,
            y: y + midy,
        }]
    } else {
        vec![p1]
    }
}

/// The points of one curve, dropping any too close to the last.
struct Curve {
    points: Vec<Utmk>,
    snap: f64,
}

impl Curve {
    fn new(d: f64) -> Self {
        Self {
            points: Vec::new(),
            snap: d * CURVE_VERTEX_SNAP_DISTANCE_FACTOR,
        }
    }

    fn add(&mut self, p: Utmk) {
        if self
            .points
            .last()
            .is_none_or(|last| distance(*last, p) >= self.snap)
        {
            self.points.push(p);
        }
    }

    /// GEOS `addLineEndCap`, round: around the end `b` of `a`→`b` clockwise from its left offset
    /// to its right offset, through `addDirectedFillet` points.
    fn add_end_cap(&mut self, a: Utmk, b: Utmk, d: f64) {
        let segments = (QUADRANT_SEGMENTS * 2.0) as usize;
        let step = std::f64::consts::PI / segments as f64;
        let start = (b.y - a.y).atan2(b.x - a.x) + std::f64::consts::FRAC_PI_2;
        self.add(offset_segment(a, b, d).1);
        for i in 0..segments {
            let angle = start - i as f64 * step;
            self.add(Utmk {
                x: b.x + d * angle.cos(),
                y: b.y + d * angle.sin(),
            });
        }
        self.add(offset_segment(a, b, -d).1);
    }
}

/// The raw curve `d` to the left of `line`, as GEOS `OffsetSegmentGenerator` adds its points
/// with bevel joins. The first point is the first segment's.
fn side_curve(line: &[Utmk], d: f64, curve: &mut Curve) {
    let mut offset1 = offset_segment(line[0], line[1], d);
    curve.add(offset1.0);
    for w in line.windows(3) {
        let (s0, s1, s2) = (w[0], w[1], w[2]);
        let offset0 = offset_segment(s0, s1, d);
        offset1 = offset_segment(s1, s2, d);
        match orientation(s0, s1, s2) {
            Turn::Straight => {
                let (ax, ay) = sub(s1, s0);
                let (bx, by) = sub(s2, s1);
                if ax * bx + ay * by < 0.0 {
                    curve.add(offset0.1);
                    curve.add(offset1.0);
                }
            }
            Turn::Right => {
                curve.add(offset0.1);
                if distance(offset0.1, offset1.0) >= d * OFFSET_SEGMENT_SEPARATION_FACTOR {
                    curve.add(offset1.0);
                }
            }
            Turn::Left => match meet(offset0, offset1).first() {
                Some(at) => curve.add(*at),
                None => {
                    curve.add(offset0.1);
                    if distance(offset0.1, offset1.0) >= d * INSIDE_TURN_VERTEX_SNAP_DISTANCE_FACTOR
                    {
                        let half = |p: Utmk| Utmk {
                            x: (p.x + s1.x) / 2.0,
                            y: (p.y + s1.y) / 2.0,
                        };
                        curve.add(half(offset0.1));
                        curve.add(half(offset1.0));
                        curve.add(offset1.0);
                    }
                }
            },
        }
    }
    curve.add(offset1.1);
}

/// The raw curves of both sides: the left one along the line, the right one from the end back.
/// Each side drops its own shallow inner vertices first.
fn side_curves(line: &[Utmk], d: f64) -> (Vec<Utmk>, Vec<Utmk>) {
    let tolerance = d * SIMPLIFY_FACTOR;
    let mut left = Curve::new(d);
    side_curve(&simplify(line, tolerance, Turn::Left), d, &mut left);
    let mut back = simplify(line, tolerance, Turn::Right);
    back.reverse();
    let mut right = Curve::new(d);
    side_curve(&back, d, &mut right);
    (left.points, right.points)
}

/// The line's raw buffer ring, clockwise: left side, round cap at the end, right side back, round
/// cap at the start (GEOS `OffsetCurveBuilder::computeLineBufferCurve`). Each side's first point
/// is left to the cap before it, which is built on the other side's simplified line.
fn buffer_ring(line: &[Utmk], left: &[Utmk], right: &[Utmk], d: f64) -> Vec<Utmk> {
    let tolerance = d * SIMPLIFY_FACTOR;
    let plus = simplify(line, tolerance, Turn::Left);
    let minus = simplify(line, tolerance, Turn::Right);
    let mut ring = Curve::new(d);
    for p in &left[1..] {
        ring.add(*p);
    }
    ring.add_end_cap(plus[plus.len() - 2], plus[plus.len() - 1], d);
    for p in &right[1..] {
        ring.add(*p);
    }
    ring.add_end_cap(minus[1], minus[0], d);
    let mut ring = ring.points;
    ring.push(ring[0]);
    ring
}

/// How many times the closed `ring` winds clockwise around `p`.
fn clockwise_winding(ring: &[Utmk], p: Utmk) -> i32 {
    let mut winding = 0;
    for w in ring.windows(2) {
        let (a, b) = (w[0], w[1]);
        let cross = (b.x - a.x) * (p.y - a.y) - (p.x - a.x) * (b.y - a.y);
        if a.y <= p.y {
            if b.y > p.y && cross > 0.0 {
                winding -= 1;
            }
        } else if b.y <= p.y && cross < 0.0 {
            winding += 1;
        }
    }
    winding
}

/// The stretches of `curve` on the buffer boundary of `ring`, `outside_left` naming the side of
/// `curve` the buffer's outside is on, joined end to end along the boundary.
fn boundary_sections(curve: &[Utmk], ring: &[Utmk], d: f64, outside_left: bool) -> Vec<Vec<Utmk>> {
    let ring_segments: Vec<Segment> = ring.windows(2).map(|w| (w[0], w[1])).collect();
    let mut pieces: Vec<Segment> = Vec::new();
    for w in curve.windows(2) {
        let (a, b) = (w[0], w[1]);
        let len = distance(a, b);
        if len == 0.0 {
            continue;
        }
        let (dx, dy) = sub(b, a);
        let along = |p: Utmk| ((p.x - a.x) * dx + (p.y - a.y) * dy) / (len * len);
        let mut nodes: Vec<(f64, Utmk)> = vec![(0.0, a), (1.0, b)];
        for other in &ring_segments {
            for p in meet((a, b), *other) {
                let t = along(p);
                if t > 0.0 && t < 1.0 {
                    nodes.push((t, p));
                }
            }
        }
        nodes.sort_by(|x, y| x.0.total_cmp(&y.0));
        nodes.dedup_by(|x, y| distance(x.1, y.1) <= NODE_M);
        let (nx, ny) = if outside_left {
            (-dy / len, dx / len)
        } else {
            (dy / len, -dx / len)
        };
        for pair in nodes.windows(2) {
            let (u, v) = (pair[0].1, pair[1].1);
            let probe = |side: f64| Utmk {
                x: (u.x + v.x) / 2.0 + side * OUTSIDE_M * nx,
                y: (u.y + v.y) / 2.0 + side * OUTSIDE_M * ny,
            };
            if clockwise_winding(ring, probe(1.0)) == 0 && clockwise_winding(ring, probe(-1.0)) >= 1
            {
                pieces.push((u, v));
            }
        }
    }
    let follows = |earlier: &Segment, later: &Segment| distance(earlier.1, later.0) <= NODE_M;
    let mut used = vec![false; pieces.len()];
    let mut runs: Vec<Vec<usize>> = Vec::new();
    // Runs start where no stretch leads in; what remains is closed loops.
    let starts: Vec<usize> = (0..pieces.len())
        .filter(|&i| !pieces.iter().any(|other| follows(other, &pieces[i])))
        .chain(0..pieces.len())
        .collect();
    for start in starts {
        if used[start] {
            continue;
        }
        let mut run = vec![start];
        used[start] = true;
        while let Some(next) = (0..pieces.len())
            .find(|&j| !used[j] && follows(&pieces[*run.last().unwrap()], &pieces[j]))
        {
            used[next] = true;
            run.push(next);
        }
        runs.push(run);
    }
    // GEOS starts extracting at the stretch lowest along the raw curve. A run that stretch is in
    // the middle of becomes two sections there; a loop starts there.
    if let [run] = runs.as_mut_slice() {
        let match_m = d / MATCH_DISTANCE_FACTOR;
        let location = |piece: &Segment| {
            curve
                .windows(2)
                .enumerate()
                .filter(|(_, w)| {
                    point_segment_distance(piece.0, w[0], w[1]) <= match_m
                        && point_segment_distance(piece.1, w[0], w[1]) <= match_m
                })
                .map(|(i, w)| i as f64 + fraction(piece.0, w[0], w[1]))
                .fold(f64::INFINITY, f64::min)
        };
        let lowest = (0..run.len())
            .min_by(|x, y| location(&pieces[run[*x]]).total_cmp(&location(&pieces[run[*y]])))
            .unwrap_or(0);
        let closed = run.len() > 1 && follows(&pieces[*run.last().unwrap()], &pieces[run[0]]);
        if closed {
            run.rotate_left(lowest);
        } else if lowest > 0 {
            let tail = run.split_off(lowest);
            runs.push(tail);
        }
    }
    runs.into_iter()
        .map(|run| {
            let mut section = vec![pieces[run[0]].0];
            section.extend(run.iter().map(|&i| pieces[i].1));
            section
        })
        .collect()
}

/// Where `p` projects onto `a`→`b`, as a share of it clamped to the segment.
fn fraction(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    let (dx, dy) = sub(b, a);
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return 0.0;
    }
    (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0)
}

/// `line` offset `offset_m` to its left (right when negative), in the line's direction. `None`
/// when the offset is no single line: it falls apart in sections, or nothing of it is left.
pub(super) fn offset_curve(line: &[Utmk], offset_m: f64) -> Option<Vec<Utmk>> {
    let mut points: Vec<Utmk> = Vec::with_capacity(line.len());
    for p in line {
        if points.last() != Some(p) {
            points.push(*p);
        }
    }
    if points.len() == 2 {
        let (a, b) = offset_segment(points[0], points[1], offset_m);
        return Some(vec![a, b]);
    }
    let d = offset_m.abs();
    let (left, right) = side_curves(&points, d);
    let ring = buffer_ring(&points, &left, &right, d);
    let mut sections = if offset_m > 0.0 {
        boundary_sections(&left, &ring, d, true)
    } else {
        let mut right = right;
        right.reverse();
        boundary_sections(&right, &ring, d, false)
    };
    match sections.len() {
        1 => sections.pop(),
        _ => None,
    }
}

/// A line that never meets itself, except where a closed line's ends meet (Shapely `is_simple`).
pub(super) fn is_simple(line: &[Utmk]) -> bool {
    let segments: Vec<Segment> = line
        .windows(2)
        .filter(|w| w[0] != w[1])
        .map(|w| (w[0], w[1]))
        .collect();
    let closed = line.len() > 2 && line.first() == line.last();
    let backtracks = |a: Segment, b: Segment| {
        let (ax, ay) = sub(a.1, a.0);
        let (bx, by) = sub(b.1, b.0);
        orientation(b.0, b.1, a.1) == Turn::Straight
            && orientation(a.0, a.1, b.1) == Turn::Straight
            && ax * bx + ay * by < 0.0
    };
    for i in 0..segments.len() {
        for j in i + 1..segments.len() {
            let (a, b) = (segments[i], segments[j]);
            if j == i + 1 {
                if backtracks(a, b) {
                    return false;
                }
            } else if closed && i == 0 && j == segments.len() - 1 {
                if backtracks(b, a) || meet(a, b).iter().any(|p| *p != a.0) {
                    return false;
                }
            } else if !meet(a, b).is_empty() {
                return false;
            }
        }
    }
    true
}

/// How far along `line` the points closest to `p` are: the least and the greatest station among
/// the segments within `eps` of the closest distance. Shapely `project` takes the first closest
/// segment, so a point level with two parts of the line goes to whichever rounding favours.
pub(super) fn stations(line: &[Utmk], p: Utmk, eps: f64) -> (f64, f64) {
    let mut start = 0.0;
    let mut near: Vec<(f64, f64)> = Vec::with_capacity(line.len());
    for w in line.windows(2) {
        let (a, b) = (w[0], w[1]);
        let len = distance(a, b);
        near.push((
            point_segment_distance(p, a, b),
            start + fraction(p, a, b) * len,
        ));
        start += len;
    }
    let best = near.iter().map(|(d, _)| *d).fold(f64::INFINITY, f64::min);
    near.iter().filter(|(d, _)| *d <= best + eps).fold(
        (f64::INFINITY, f64::NEG_INFINITY),
        |(low, high), (_, at)| (low.min(*at), high.max(*at)),
    )
}

/// Whether every point of `path` lies within `r` of `line`: each path segment is covered by the
/// union of the capsules around the line's segments.
pub(super) fn within(line: &[Utmk], path: &[Utmk], r: f64) -> bool {
    path.windows(2).all(|w| {
        let mut spans: Vec<(f64, f64)> = line
            .windows(2)
            .filter_map(|l| capsule_span((w[0], w[1]), (l[0], l[1]), r))
            .collect();
        spans.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut reach = 0.0;
        for (low, high) in spans {
            if low > reach {
                return false;
            }
            reach = f64::max(reach, high);
        }
        reach >= 1.0
    })
}

/// The share of `path` (from 0 at its start to 1 at its end) within `r` of the segment `(c, e)`.
/// The capsule is convex, so this is one span: the hull of the spans in its two end discs and in
/// the rectangle between them.
fn capsule_span((a, b): Segment, (c, e): Segment, r: f64) -> Option<(f64, f64)> {
    let (vx, vy) = sub(b, a);
    let mut spans = vec![disc_span(a, (vx, vy), c, r), disc_span(a, (vx, vy), e, r)];
    let len = distance(c, e);
    if len > 0.0 {
        let (ux, uy) = ((e.x - c.x) / len, (e.y - c.y) / len);
        let (ax, ay) = sub(a, c);
        let along = (ax * ux + ay * uy, vx * ux + vy * uy);
        let across = (ay * ux - ax * uy, vy * ux - vx * uy);
        spans.push(linear_span(along, 0.0, len).and_then(|(l0, h0)| {
            linear_span(across, -r, r).and_then(|(l1, h1)| {
                let (low, high) = (l0.max(l1), h0.min(h1));
                (low <= high).then_some((low, high))
            })
        }));
    }
    let (low, high) = spans
        .into_iter()
        .flatten()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), (low, high)| {
            (l.min(low), h.max(high))
        });
    (low <= high).then_some((low, high))
}

/// Where `value + t * slope` stays within `min..=max` for `t` in `0..=1`.
fn linear_span((value, slope): (f64, f64), min: f64, max: f64) -> Option<(f64, f64)> {
    let (low, high) = if slope == 0.0 {
        if !(min..=max).contains(&value) {
            return None;
        }
        (0.0, 1.0)
    } else {
        let (t0, t1) = ((min - value) / slope, (max - value) / slope);
        (t0.min(t1).max(0.0), t0.max(t1).min(1.0))
    };
    (low <= high).then_some((low, high))
}

/// Where `a + t * v` stays within `r` of `c` for `t` in `0..=1`.
fn disc_span(a: Utmk, (vx, vy): (f64, f64), c: Utmk, r: f64) -> Option<(f64, f64)> {
    let (wx, wy) = sub(a, c);
    let qa = vx * vx + vy * vy;
    let qb = vx * wx + vy * wy;
    let qc = wx * wx + wy * wy - r * r;
    if qa == 0.0 {
        return (qc <= 0.0).then_some((0.0, 1.0));
    }
    let disc = qb * qb - qa * qc;
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let (low, high) = (((-qb - root) / qa).max(0.0), ((-qb + root) / qa).min(1.0));
    (low <= high).then_some((low, high))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f64, y: f64) -> Utmk {
        Utmk { x, y }
    }

    #[test]
    fn within_sees_a_gap_between_two_parts_of_the_line() {
        // Two legs 100 m apart, joined far away: a path across the middle leaves the 10 m reach.
        let line = [p(0.0, 0.0), p(1000.0, 0.0), p(1000.0, 100.0), p(0.0, 100.0)];
        assert!(within(&line, &[p(0.0, 5.0), p(500.0, 9.0)], 10.0));
        assert!(within(&line, &[p(995.0, 50.0), p(1005.0, 50.0)], 10.0));
        assert!(!within(&line, &[p(500.0, 5.0), p(500.0, 95.0)], 10.0));
        // Past the end of the line, only its round end counts.
        assert!(within(&line, &[p(-7.0, -7.0), p(-7.0, 0.0)], 10.0));
        assert!(!within(&line, &[p(-8.0, -8.0), p(0.0, -8.0)], 10.0));
    }
}
