//! Leg separation (spec MIS-11): how close the legs of mission plans come, without assuming when
//! each vehicle flies. Arrival times swing by minutes with wind, corner slow-downs, start times and
//! return paths, so two legs are in conflict only when they are closer than the minimum both
//! horizontally and vertically. Ported from the old `leg_separation.py`, with the leg paths taken
//! from the plans here instead of in the screen (old `plan_separation.ts`).
//!
//! A leg is what one vehicle flies: a plan's head, one lane and its tail, or a plan without lanes.
//! Only positions the plan names count: takeoff, landing and return happen around each vehicle's
//! home. A survey counts its planned waypoints. Altitudes are above home; the vertical gap of two
//! segments is measured between their altitude ranges. An altitude above sea level or above the
//! ground has no height above home without the terrain, so its vertical gap is 0: only horizontal
//! distance can separate it.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, from_utmk, in_area, to_utmk};
use utoipa::ToSchema;

use crate::plan::{AltitudeFrame, MissionItem, MissionPlan, PlanAltitude, PlanPoint, StepRef};
use crate::validate::{MAX_MISSION_ITEMS, PlanIssue, PlanIssueCode};

pub const DEFAULT_HORIZONTAL_MINIMUM_M: f64 = 30.0;
pub const DEFAULT_VERTICAL_MINIMUM_M: f64 = 15.0;
/// Legs compared in one request. Every pair is measured.
pub const MAX_LEGS: usize = 32;
/// Points one leg may have: a mission's items.
pub const MAX_LEG_POINTS: usize = MAX_MISSION_ITEMS;

/// Below both of these, two legs are in conflict.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SeparationMinimum {
    pub horizontal_m: f64,
    pub vertical_m: f64,
}

impl Default for SeparationMinimum {
    fn default() -> Self {
        Self {
            horizontal_m: DEFAULT_HORIZONTAL_MINIMUM_M,
            vertical_m: DEFAULT_VERTICAL_MINIMUM_M,
        }
    }
}

/// Which leg: plan `plan` (its index in the request), lane `lane`, or the plan's head and tail when
/// it has no lanes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct LegRef {
    pub plan: usize,
    pub lane: Option<String>,
    /// The lane's name, or the plan's when it has no lanes.
    pub name: String,
}

/// Where two legs come closest. When some segments of the pair break the minimum, the closest of
/// those is reported instead: the closest pair overall may be split by altitude, and showing it
/// would hide the conflict.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LegApproach {
    pub a: LegRef,
    pub b: LegRef,
    pub horizontal_m: f64,
    pub vertical_m: f64,
    /// Halfway between the two closest points.
    pub at: PlanPoint,
    pub conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SeparationReport {
    pub minimum: SeparationMinimum,
    /// Every pair of legs with points, in leg order.
    pub approaches: Vec<LegApproach>,
}

struct Leg {
    leg: LegRef,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Shape {
    Point(Utmk),
    Line(Utmk, Utmk),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Segment {
    pub(crate) shape: Shape,
    pub(crate) low: f64,
    pub(crate) high: f64,
}

/// The approaches of every pair of legs of `plans`. Refused with the plans' issues when a leg
/// cannot be measured: an unplanned survey, a point outside UTM-K, or
/// more legs or points than the bounds.
pub fn separation(
    plans: &[MissionPlan],
    minimum: SeparationMinimum,
) -> Result<SeparationReport, Vec<PlanIssue>> {
    let mut issues = Vec::new();
    for (field, value) in [
        ("horizontal_m", minimum.horizontal_m),
        ("vertical_m", minimum.vertical_m),
    ] {
        if !(value > 0.0 && value.is_finite()) {
            issues.push(issue(
                PlanIssueCode::ValueOutOfRange,
                None,
                json!({ "field": field, "value": value, "min": 0.0 }),
            ));
        }
    }
    let mut legs = Vec::new();
    for (index, plan) in plans.iter().enumerate() {
        let lanes: Vec<Option<&crate::plan::PlanLane>> = if plan.lanes.is_empty() {
            vec![None]
        } else {
            plan.lanes.iter().map(Some).collect()
        };
        for lane in lanes {
            let leg = LegRef {
                plan: index,
                lane: lane.map(|lane| lane.id.clone()),
                name: lane.map_or(&plan.name, |lane| &lane.name).clone(),
            };
            let points = leg_points(plan, index, lane, &mut issues);
            if points.len() > MAX_LEG_POINTS {
                issues.push(issue(
                    PlanIssueCode::TooManyItems,
                    None,
                    json!({ "plan": index, "lane": leg.lane, "count": points.len(), "max": MAX_LEG_POINTS }),
                ));
            }
            if !points.is_empty() {
                legs.push(Leg {
                    leg,
                    segments: segments(&points),
                });
            }
        }
    }
    if legs.len() > MAX_LEGS {
        issues.push(issue(
            PlanIssueCode::TooManyItems,
            None,
            json!({ "count": legs.len(), "max": MAX_LEGS }),
        ));
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    let mut approaches = Vec::new();
    for (i, a) in legs.iter().enumerate() {
        for b in &legs[i + 1..] {
            if let Some(found) = closest(&a.segments, &b.segments, minimum) {
                approaches.push(LegApproach {
                    a: a.leg.clone(),
                    b: b.leg.clone(),
                    horizontal_m: found.horizontal,
                    vertical_m: found.vertical,
                    at: {
                        let LonLat { lon, lat } = from_utmk(found.at);
                        PlanPoint {
                            lat_deg: lat,
                            lon_deg: lon,
                        }
                    },
                    conflict: found.conflict,
                });
            }
        }
    }
    Ok(SeparationReport {
        minimum,
        approaches,
    })
}

fn issue(code: PlanIssueCode, at: Option<&StepRef>, params: Value) -> PlanIssue {
    PlanIssue::new(
        code,
        at.map(|at| at.slot.clone()),
        at.map(|at| at.index),
        params,
    )
}

/// The points one leg flies through, on UTM-K, with their altitude above home when the plan says
/// it.
fn leg_points(
    plan: &MissionPlan,
    index: usize,
    lane: Option<&crate::plan::PlanLane>,
    issues: &mut Vec<PlanIssue>,
) -> Vec<(Utmk, Option<f64>)> {
    let mut points = Vec::new();
    for (at, step) in plan.flight_order(lane) {
        let positions: Vec<(PlanPoint, PlanAltitude)> = match &step.item {
            MissionItem::Waypoint {
                at: Some(p), alt, ..
            }
            | MissionItem::LoiterTime {
                at: Some(p), alt, ..
            }
            | MissionItem::LoiterTurns {
                at: Some(p), alt, ..
            }
            | MissionItem::LoiterUnlimited { at: Some(p), alt }
            | MissionItem::LoiterToAlt {
                at: Some(p), alt, ..
            } => vec![(*p, *alt)],
            MissionItem::Intent { intent } => match intent.flown_points() {
                Some(path) => path,
                None => {
                    issues.push(issue(
                        PlanIssueCode::SurveyNotPlanned,
                        Some(&at),
                        json!({ "plan": index }),
                    ));
                    continue;
                }
            },
            _ => continue,
        };
        for (p, alt) in positions {
            let alt = match alt.frame {
                AltitudeFrame::Relative => Some(alt.m),
                AltitudeFrame::Amsl | AltitudeFrame::Terrain => None,
            };
            let ll = LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            };
            if !in_area(ll) {
                issues.push(issue(
                    PlanIssueCode::OutsideFenceArea,
                    Some(&at),
                    json!({ "plan": index }),
                ));
                break;
            }
            points.push((to_utmk(ll), alt));
        }
    }
    points
}

/// An unknown altitude spans every height, so it overlaps any other segment vertically.
fn span(alts: &[Option<f64>]) -> (f64, f64) {
    alts.iter().fold(
        (f64::INFINITY, f64::NEG_INFINITY),
        |(low, high), alt| match alt {
            Some(alt) => (low.min(*alt), high.max(*alt)),
            None => (f64::NEG_INFINITY, f64::INFINITY),
        },
    )
}

pub(crate) fn segments(points: &[(Utmk, Option<f64>)]) -> Vec<Segment> {
    if let [(p, alt)] = points {
        let (low, high) = span(&[*alt]);
        return vec![Segment {
            shape: Shape::Point(*p),
            low,
            high,
        }];
    }
    points
        .windows(2)
        .map(|pair| {
            let ((a, a_alt), (b, b_alt)) = (pair[0], pair[1]);
            let (low, high) = span(&[a_alt, b_alt]);
            Segment {
                shape: if a == b {
                    Shape::Point(a)
                } else {
                    Shape::Line(a, b)
                },
                low,
                high,
            }
        })
        .collect()
}

pub(crate) struct Found {
    pub(crate) horizontal: f64,
    pub(crate) vertical: f64,
    pub(crate) at: Utmk,
    pub(crate) conflict: bool,
}

pub(crate) fn closest(a: &[Segment], b: &[Segment], minimum: SeparationMinimum) -> Option<Found> {
    let mut best: Option<(f64, f64, Utmk)> = None;
    let mut worst: Option<(f64, f64, Utmk)> = None;
    let below = |h: f64, v: f64, than: Option<(f64, f64, Utmk)>| {
        than.is_none_or(|(th, tv, _)| h < th || (h == th && v < tv))
    };
    for sa in a {
        for sb in b {
            let cutoff = minimum
                .horizontal_m
                .max(best.map_or(f64::INFINITY, |(h, _, _)| h));
            if bbox_gap(sa, sb) >= cutoff {
                continue;
            }
            let (horizontal, near_a, near_b) = nearest(sa.shape, sb.shape);
            let vertical = (sa.low.max(sb.low) - sa.high.min(sb.high)).max(0.0);
            let at = Utmk {
                x: (near_a.x + near_b.x) / 2.0,
                y: (near_a.y + near_b.y) / 2.0,
            };
            if below(horizontal, vertical, best) {
                best = Some((horizontal, vertical, at));
            }
            let violates = horizontal < minimum.horizontal_m && vertical < minimum.vertical_m;
            if violates && below(horizontal, vertical, worst) {
                worst = Some((horizontal, vertical, at));
            }
        }
    }
    let (found, conflict) = match (worst, best) {
        (Some(worst), _) => (worst, true),
        (None, Some(best)) => (best, false),
        (None, None) => return None,
    };
    Some(Found {
        horizontal: found.0,
        vertical: found.1,
        at: found.2,
        conflict,
    })
}

fn envelope(shape: Shape) -> (Utmk, Utmk) {
    match shape {
        Shape::Point(p) => (p, p),
        Shape::Line(a, b) => (
            Utmk {
                x: a.x.min(b.x),
                y: a.y.min(b.y),
            },
            Utmk {
                x: a.x.max(b.x),
                y: a.y.max(b.y),
            },
        ),
    }
}

fn bbox_gap(a: &Segment, b: &Segment) -> f64 {
    let (a0, a1) = envelope(a.shape);
    let (b0, b1) = envelope(b.shape);
    let dx = 0.0f64.max(b0.x - a1.x).max(a0.x - b1.x);
    let dy = 0.0f64.max(b0.y - a1.y).max(a0.y - b1.y);
    dx.hypot(dy)
}

pub(crate) fn dist(a: Utmk, b: Utmk) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// The distance between two shapes and the closest point on each, as GEOS `DistanceOp` picks them
/// (JTS `Distance.segmentToSegment`, `LineSegment.closestPoint(s)`).
pub(crate) fn nearest(a: Shape, b: Shape) -> (f64, Utmk, Utmk) {
    match (a, b) {
        (Shape::Point(p), Shape::Point(q)) => (dist(p, q), p, q),
        (Shape::Point(p), Shape::Line(c, d)) => {
            (point_to_segment(p, c, d), p, closest_point(p, c, d))
        }
        (Shape::Line(c, d), Shape::Point(p)) => {
            (point_to_segment(p, c, d), closest_point(p, c, d), p)
        }
        (Shape::Line(a0, a1), Shape::Line(b0, b1)) => {
            let (on_a, on_b) = closest_points(a0, a1, b0, b1);
            (segment_to_segment(a0, a1, b0, b1), on_a, on_b)
        }
    }
}

pub(crate) fn point_to_segment(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    if a == b {
        return dist(p, a);
    }
    let len2 = (b.x - a.x) * (b.x - a.x) + (b.y - a.y) * (b.y - a.y);
    let r = ((p.x - a.x) * (b.x - a.x) + (p.y - a.y) * (b.y - a.y)) / len2;
    if r <= 0.0 {
        return dist(p, a);
    }
    if r >= 1.0 {
        return dist(p, b);
    }
    let s = ((a.y - p.y) * (b.x - a.x) - (a.x - p.x) * (b.y - a.y)) / len2;
    s.abs() * len2.sqrt()
}

fn envelopes_meet(a: Utmk, b: Utmk, c: Utmk, d: Utmk) -> bool {
    a.x.min(b.x) <= c.x.max(d.x)
        && c.x.min(d.x) <= a.x.max(b.x)
        && a.y.min(b.y) <= c.y.max(d.y)
        && c.y.min(d.y) <= a.y.max(b.y)
}

pub(crate) fn segment_to_segment(a: Utmk, b: Utmk, c: Utmk, d: Utmk) -> f64 {
    let mut crossing = false;
    if envelopes_meet(a, b, c, d) {
        let denom = (b.x - a.x) * (d.y - c.y) - (b.y - a.y) * (d.x - c.x);
        if denom != 0.0 {
            let r = ((a.y - c.y) * (d.x - c.x) - (a.x - c.x) * (d.y - c.y)) / denom;
            let s = ((a.y - c.y) * (b.x - a.x) - (a.x - c.x) * (b.y - a.y)) / denom;
            crossing = (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&s);
        }
    }
    if crossing {
        return 0.0;
    }
    point_to_segment(a, c, d)
        .min(point_to_segment(b, c, d))
        .min(point_to_segment(c, a, b))
        .min(point_to_segment(d, a, b))
}

fn projection_factor(p: Utmk, a: Utmk, b: Utmk) -> f64 {
    if p == a {
        return 0.0;
    }
    if p == b {
        return 1.0;
    }
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    ((p.x - a.x) * dx + (p.y - a.y) * dy) / (dx * dx + dy * dy)
}

fn closest_point(p: Utmk, a: Utmk, b: Utmk) -> Utmk {
    let r = projection_factor(p, a, b);
    if r > 0.0 && r < 1.0 {
        return Utmk {
            x: a.x + r * (b.x - a.x),
            y: a.y + r * (b.y - a.y),
        };
    }
    if dist(a, p) < dist(b, p) { a } else { b }
}

pub(crate) fn closest_points(a0: Utmk, a1: Utmk, b0: Utmk, b1: Utmk) -> (Utmk, Utmk) {
    if let Some(p) = intersection(a0, a1, b0, b1) {
        return (p, p);
    }
    let mut best = (closest_point(b0, a0, a1), b0);
    let mut min = dist(best.0, b0);
    let candidates = [
        (closest_point(b1, a0, a1), b1),
        (a0, closest_point(a0, b0, b1)),
        (a1, closest_point(a1, b0, b1)),
    ];
    for (on_a, on_b) in candidates {
        let d = dist(on_a, on_b);
        if d < min {
            min = d;
            best = (on_a, on_b);
        }
    }
    best
}

/// The sign of the turn from `a` to `b` to `c`.
fn orientation(a: Utmk, b: Utmk, c: Utmk) -> i8 {
    let cross = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if cross > 0.0 {
        1
    } else if cross < 0.0 {
        -1
    } else {
        0
    }
}

fn in_envelope(a: Utmk, b: Utmk, q: Utmk) -> bool {
    q.x >= a.x.min(b.x) && q.x <= a.x.max(b.x) && q.y >= a.y.min(b.y) && q.y <= a.y.max(b.y)
}

/// Where segment `p` meets segment `q`, as the JTS `LineIntersector` reports its first point.
fn intersection(p1: Utmk, p2: Utmk, q1: Utmk, q2: Utmk) -> Option<Utmk> {
    if !envelopes_meet(p1, p2, q1, q2) {
        return None;
    }
    let pq1 = orientation(p1, p2, q1);
    let pq2 = orientation(p1, p2, q2);
    if (pq1 > 0 && pq2 > 0) || (pq1 < 0 && pq2 < 0) {
        return None;
    }
    let qp1 = orientation(q1, q2, p1);
    let qp2 = orientation(q1, q2, p2);
    if (qp1 > 0 && qp2 > 0) || (qp1 < 0 && qp2 < 0) {
        return None;
    }
    if pq1 == 0 && pq2 == 0 && qp1 == 0 && qp2 == 0 {
        let (p1q1p2, p1q2p2) = (in_envelope(p1, p2, q1), in_envelope(p1, p2, q2));
        let (q1p1q2, q1p2q2) = (in_envelope(q1, q2, p1), in_envelope(q1, q2, p2));
        return if p1q1p2 && p1q2p2 {
            Some(q1)
        } else if q1p1q2 && q1p2q2 {
            Some(p1)
        } else if p1q1p2 && (q1p1q2 || q1p2q2) {
            Some(q1)
        } else if p1q2p2 && (q1p1q2 || q1p2q2) {
            Some(q2)
        } else {
            None
        };
    }
    if pq1 == 0 || pq2 == 0 || qp1 == 0 || qp2 == 0 {
        // An endpoint touches the other segment.
        return Some(if p1 == q1 || p1 == q2 {
            p1
        } else if p2 == q1 || p2 == q2 {
            p2
        } else if pq1 == 0 {
            q1
        } else if pq2 == 0 {
            q2
        } else if qp1 == 0 {
            p1
        } else {
            p2
        });
    }
    let (dpx, dpy) = (p2.x - p1.x, p2.y - p1.y);
    let (dqx, dqy) = (q2.x - q1.x, q2.y - q1.y);
    let t = ((q1.x - p1.x) * dqy - (q1.y - p1.y) * dqx) / (dpx * dqy - dpy * dqx);
    Some(Utmk {
        x: p1.x + t * dpx,
        y: p1.y + t * dpy,
    })
}
