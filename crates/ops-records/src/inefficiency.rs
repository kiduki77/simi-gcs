//! Inefficient stretches of a flown track (spec REC-10): hovering, retracing, leaving the planned
//! line, and climbing and sinking again and again. A pure function of the track and the plan; the
//! same input gives the same stretches. It says what happened, never why.
//!
//! Ported from the old `sortie_efficiency_analysis.py` with its thresholds, which were never tuned
//! on real flights. Times are whole microseconds and a stretch inside a track is placed the way the
//! old `timedelta * float` placed it, so the stretches match the old ones exactly.

use std::collections::HashMap;

use serde::Serialize;
use utoipa::ToSchema;

/// Below this height the vehicle is on the ground, before takeoff or after landing.
const GROUND_ALT_M: f64 = 1.0;
/// Above GPS speed noise (usually under 0.3), below walking speed (1.4).
const HOVER_SPEED_M_S: f64 = 0.5;
/// A stop for one photo or one turn is not a stretch.
const HOVER_MIN_S: f64 = 20.0;
/// Climbing or sinking in place is not a stop.
const HOVER_ALT_BAND_M: f64 = 3.0;
/// A gap between samples longer than this is a link loss, and no stretch spans it. A thinned track
/// may stretch it to three times its median step.
const SAMPLE_GAP_S: f64 = 5.0;
const SAMPLE_GAP_FACTOR: f64 = 3.0;
/// GPS jitter while stopped does not add distance: the trail moves only in steps this long.
const TRAIL_STEP_M: f64 = 2.5;
/// Larger than path tracking error, smaller than a survey line spacing (4.7 m on a real test).
const BACKTRACK_RADIUS_M: f64 = 3.0;
/// Right after a turn the earlier path is close by, so only what lies this far behind counts.
const BACKTRACK_MIN_PATH_M: f64 = 30.0;
/// Only a heading turned by more than 135 degrees. Passing again the same way is not a retrace.
const BACKTRACK_OPPOSITE_COS: f64 = -0.7;
const BACKTRACK_MIN_LEN_M: f64 = 50.0;
/// Retraced trail points this close together are one stretch.
const BACKTRACK_JOIN_POINTS: usize = 6;
/// A planned loiter's default radius.
const PLANNED_HOLD_RADIUS_M: f64 = 30.0;
/// Above GPS, wind and turn radius error.
const OFF_ROUTE_M: f64 = 40.0;
const OFF_ROUTE_MIN_S: f64 = 15.0;
/// Above terrain and barometer noise.
const CHURN_AMPLITUDE_M: f64 = 5.0;
/// Climbing once and sinking once is two swings; only going on and on counts.
const CHURN_MIN_SWINGS: usize = 4;
const CHURN_MAX_GAP_S: f64 = 120.0;
const M_PER_DEG: f64 = 111_320.0;

/// One sample of the flown track.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackPoint {
    /// UTC milliseconds.
    pub at_ms: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub alt_rel_m: Option<f64>,
    pub ground_speed_m_s: Option<f64>,
    pub armed: Option<bool>,
    pub mode: Option<String>,
}

/// What a plan step means to the route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    /// Jumps back, so the plan is not one line.
    DoJump,
    Loiter,
    /// Returns to where the vehicle took off.
    Rtl,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub kind: StepKind,
    /// `(lat, lon)`, when the step goes somewhere.
    pub position: Option<(f64, f64)>,
    pub hold_s: Option<f64>,
}

/// The plan the track is compared with.
#[derive(Debug, Clone, Copy)]
pub enum PlanRoute<'a> {
    /// The sortie flew no uploaded plan.
    NoPlan,
    /// Nobody can say which plan it flew.
    Unavailable,
    Steps(&'a [PlanStep]),
}

/// `checked`: compared with the plan. `no_plan`: flown without one. `plan_unusable`: the plan is
/// not one straight line, or names no place. `plan_unavailable`: nobody can say which plan it flew.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteCheck {
    Checked,
    NoPlan,
    PlanUnusable,
    PlanUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    Hover,
    Backtrack,
    OffRoute,
    AltitudeChurn,
}

impl SegmentKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SegmentKind::Hover => "hover",
            SegmentKind::Backtrack => "backtrack",
            SegmentKind::OffRoute => "off_route",
            SegmentKind::AltitudeChurn => "altitude_churn",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub kind: SegmentKind,
    /// UTC milliseconds, with the microseconds of a time inside the track.
    pub started_at_ms: f64,
    pub ended_at_ms: f64,
    pub duration_s: f64,
    /// Horizontal distance flown inside the stretch.
    pub distance_m: f64,
    /// Retraced length, farthest distance from the plan line, or summed climbs and sinks. `None`
    /// for a hover.
    pub measure_m: Option<f64>,
    /// Hover only: whether it stopped where the plan holds. `None` without a plan.
    pub planned_hold: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// In time order.
    pub segments: Vec<Segment>,
    /// Located samples. Zero means there is no track to look at, not that it flew well.
    pub sample_count: usize,
    pub airborne_s: f64,
    pub flown_distance_m: f64,
    pub planned_distance_m: Option<f64>,
    pub route_check: RouteCheck,
}

/// The inefficient stretches of `points` against `plan`.
pub fn analyze(points: &[TrackPoint], plan: PlanRoute<'_>) -> Analysis {
    let (fixes, trail, frame) = fixes(points);
    let (route, route_check) = planned_route(plan);
    let Some(frame) = frame else {
        return Analysis {
            segments: Vec::new(),
            sample_count: 0,
            airborne_s: 0.0,
            flown_distance_m: 0.0,
            planned_distance_m: None,
            route_check,
        };
    };
    let gap_s = gap_s(&fixes);
    let holds: Option<Vec<(f64, f64)>> = route.as_ref().map(|route| {
        route
            .holds
            .iter()
            .map(|&(lat, lon)| frame.xy(lat, lon))
            .collect()
    });
    let mut segments = hover_segments(&fixes, gap_s, holds.as_deref());
    segments.extend(backtrack_segments(&trail));
    segments.extend(altitude_churn_segments(&fixes));
    let mut planned_distance_m = None;
    if let Some(route) = &route {
        let line = route_line(route, &frame);
        planned_distance_m = Some(length(&line));
        segments.extend(off_route_segments(&trail, &line));
    }
    segments.sort_by_key(|segment| segment.0);
    Analysis {
        segments: segments.into_iter().map(|(_, segment)| segment).collect(),
        sample_count: fixes.len(),
        airborne_s: airborne_s(&fixes, gap_s),
        flown_distance_m: fixes.last().map_or(0.0, |fix| fix.path_m),
        planned_distance_m,
        route_check,
    }
}

/// East and north metres from an origin. Close enough over one flight.
#[derive(Debug, Clone, Copy)]
struct Frame {
    lat: f64,
    lon: f64,
}

impl Frame {
    fn xy(&self, lat: f64, lon: f64) -> (f64, f64) {
        (
            (lon - self.lon) * self.lat.to_radians().cos() * M_PER_DEG,
            (lat - self.lat) * M_PER_DEG,
        )
    }
}

#[derive(Debug, Clone)]
struct Fix {
    at_us: i64,
    x: f64,
    y: f64,
    alt_m: Option<f64>,
    speed_m_s: Option<f64>,
    mode: Option<String>,
    /// Horizontal distance flown up to here, counted in trail steps.
    path_m: f64,
}

impl Fix {
    fn airborne(&self) -> bool {
        self.alt_m.is_none_or(|alt| alt >= GROUND_ALT_M)
    }

    fn alt(&self) -> f64 {
        self.alt_m.unwrap_or(0.0)
    }

    fn returning(&self) -> bool {
        let mode = self.mode.as_deref().unwrap_or("").to_lowercase();
        mode.contains("rtl") || mode.contains("land")
    }
}

fn seconds(us: i64) -> f64 {
    us as f64 / 1e6
}

/// The located samples, and the trail joining them in [`TRAIL_STEP_M`] steps.
fn fixes(points: &[TrackPoint]) -> (Vec<Fix>, Vec<Fix>, Option<Frame>) {
    let mut sorted: Vec<&TrackPoint> = points.iter().collect();
    sorted.sort_by_key(|point| point.at_ms);
    let mut frame: Option<Frame> = None;
    let mut fixes: Vec<Fix> = Vec::new();
    let mut trail: Vec<Fix> = Vec::new();
    for p in sorted {
        let (Some(lat), Some(lon)) = (p.lat, p.lon) else {
            continue;
        };
        if p.armed == Some(false) {
            continue;
        }
        let at_us = p.at_ms * 1000;
        let frame = *frame.get_or_insert(Frame { lat, lon });
        let (x, y) = frame.xy(lat, lon);
        if trail.is_empty() {
            trail.push(Fix {
                at_us,
                x,
                y,
                alt_m: None,
                speed_m_s: None,
                mode: p.mode.clone(),
                path_m: 0.0,
            });
        }
        let anchor = trail.last().cloned().expect("the trail starts above");
        let reach = (x - anchor.x).hypot(y - anchor.y);
        let steps = py_floordiv(reach, TRAIL_STEP_M) as i64;
        for step in 1..=steps {
            let share = step as f64 * TRAIL_STEP_M / reach;
            trail.push(Fix {
                at_us: anchor.at_us + scale_us(at_us - anchor.at_us, share),
                x: anchor.x + (x - anchor.x) * share,
                y: anchor.y + (y - anchor.y) * share,
                alt_m: None,
                speed_m_s: None,
                mode: p.mode.clone(),
                path_m: anchor.path_m + step as f64 * TRAIL_STEP_M,
            });
        }
        fixes.push(Fix {
            at_us,
            x,
            y,
            alt_m: p.alt_rel_m,
            speed_m_s: p.ground_speed_m_s,
            mode: p.mode.clone(),
            path_m: trail.last().expect("the trail starts above").path_m,
        });
    }
    (fixes, trail, frame)
}

/// Python's `a // b` for floats.
fn py_floordiv(a: f64, b: f64) -> f64 {
    let mut rem = a % b;
    let mut div = (a - rem) / b;
    if rem != 0.0 && ((b < 0.0) != (rem < 0.0)) {
        rem += b;
        div -= 1.0;
    }
    let _ = rem;
    if div == 0.0 {
        return 0f64.copysign(a / b);
    }
    let floor = div.floor();
    if div - floor > 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `us * share` rounded half to even, exactly as Python's `timedelta * float`.
fn scale_us(us: i64, share: f64) -> i64 {
    if share == 0.0 || us == 0 {
        return 0;
    }
    let bits = share.to_bits();
    let negative = bits >> 63 == 1;
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mantissa, exp) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    let mut numerator = i128::from(us) * i128::from(mantissa);
    if negative {
        numerator = -numerator;
    }
    if exp >= 0 {
        return (numerator << exp) as i64;
    }
    let shift = -exp;
    if shift >= 126 {
        return 0;
    }
    let denominator = 1i128 << shift;
    let quotient = numerator.div_euclid(denominator);
    let remainder = numerator.rem_euclid(denominator);
    let twice = remainder * 2;
    let rounded = if twice > denominator || (twice == denominator && quotient % 2 != 0) {
        quotient + 1
    } else {
        quotient
    };
    rounded as i64
}

fn gap_s(fixes: &[Fix]) -> f64 {
    let mut steps: Vec<f64> = fixes
        .windows(2)
        .map(|pair| seconds(pair[1].at_us - pair[0].at_us))
        .collect();
    if steps.is_empty() {
        return SAMPLE_GAP_S;
    }
    steps.sort_by(f64::total_cmp);
    SAMPLE_GAP_S.max(SAMPLE_GAP_FACTOR * steps[steps.len() / 2])
}

fn airborne_s(fixes: &[Fix], gap_s: f64) -> f64 {
    let mut total = 0.0;
    for pair in fixes.windows(2) {
        let step = seconds(pair[1].at_us - pair[0].at_us);
        if pair[0].airborne() && pair[1].airborne() && step <= gap_s {
            total += step;
        }
    }
    total
}

/// A stretch keyed by its start, so stretches of every kind sort into time order.
type Keyed = (i64, Segment);

fn segment(
    kind: SegmentKind,
    first: &Fix,
    last: &Fix,
    measure_m: Option<f64>,
    planned_hold: Option<bool>,
) -> Keyed {
    (
        first.at_us,
        Segment {
            kind,
            started_at_ms: first.at_us as f64 / 1000.0,
            ended_at_ms: last.at_us as f64 / 1000.0,
            duration_s: seconds(last.at_us - first.at_us),
            distance_m: last.path_m - first.path_m,
            measure_m,
            planned_hold,
        },
    )
}

fn hover_segments(fixes: &[Fix], gap_s: f64, holds: Option<&[(f64, f64)]>) -> Vec<Keyed> {
    let still =
        |fix: &Fix| fix.airborne() && fix.speed_m_s.is_some_and(|speed| speed < HOVER_SPEED_M_S);
    let continues = |run: &[&Fix], fix: &Fix| {
        let last = run.last().expect("a run is never empty here");
        seconds(fix.at_us - last.at_us) <= gap_s
            && (fix.alt() - run[0].alt()).abs() <= HOVER_ALT_BAND_M
    };
    let mut found = Vec::new();
    let mut run: Vec<&Fix> = Vec::new();
    for fix in fixes.iter().map(Some).chain(std::iter::once(None)) {
        if let Some(fix) = fix
            && still(fix)
            && (run.is_empty() || continues(&run, fix))
        {
            run.push(fix);
            continue;
        }
        if let (Some(first), Some(last)) = (run.first(), run.last())
            && seconds(last.at_us - first.at_us) >= HOVER_MIN_S
        {
            let planned = holds.map(|holds| {
                holds
                    .iter()
                    .any(|&(x, y)| (first.x - x).hypot(first.y - y) <= PLANNED_HOLD_RADIUS_M)
            });
            found.push(segment(SegmentKind::Hover, first, last, None, planned));
        }
        run = match fix {
            Some(fix) if still(fix) => vec![fix],
            _ => Vec::new(),
        };
    }
    found
}

fn headings(trail: &[Fix]) -> Vec<(f64, f64)> {
    let last = trail.len().saturating_sub(1);
    (0..trail.len())
        .map(|k| {
            let before = &trail[k.saturating_sub(1)];
            let after = &trail[(k + 1).min(last)];
            let (dx, dy) = (after.x - before.x, after.y - before.y);
            let length = dx.hypot(dy);
            if length > 0.0 {
                (dx / length, dy / length)
            } else {
                (0.0, 0.0)
            }
        })
        .collect()
}

fn cell_of(fix: &Fix) -> (i64, i64) {
    (
        py_floordiv(fix.x, BACKTRACK_RADIUS_M) as i64,
        py_floordiv(fix.y, BACKTRACK_RADIUS_M) as i64,
    )
}

fn backtrack_segments(trail: &[Fix]) -> Vec<Keyed> {
    let headings = headings(trail);
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut flagged = vec![false; trail.len()];
    let mut indexed = 0;
    for (k, fix) in trail.iter().enumerate() {
        while indexed < k && fix.path_m - trail[indexed].path_m >= BACKTRACK_MIN_PATH_M {
            grid.entry(cell_of(&trail[indexed]))
                .or_default()
                .push(indexed);
            indexed += 1;
        }
        if fix.returning() {
            continue;
        }
        let (cx, cy) = cell_of(fix);
        'cells: for dx in -1..=1 {
            for dy in -1..=1 {
                for &i in grid.get(&(cx + dx, cy + dy)).map_or(&[][..], Vec::as_slice) {
                    let earlier = &trail[i];
                    let near = (fix.x - earlier.x).hypot(fix.y - earlier.y) <= BACKTRACK_RADIUS_M;
                    let opposite = headings[k].0 * headings[i].0 + headings[k].1 * headings[i].1
                        < BACKTRACK_OPPOSITE_COS;
                    if near && opposite {
                        flagged[k] = true;
                        break 'cells;
                    }
                }
            }
        }
    }
    let marked: Vec<usize> = (0..trail.len()).filter(|&k| flagged[k]).collect();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for k in marked {
        match groups.last_mut() {
            Some(group) if k - group[group.len() - 1] <= BACKTRACK_JOIN_POINTS + 1 => group.push(k),
            _ => groups.push(vec![k]),
        }
    }
    let mut found = Vec::new();
    for group in groups {
        let retraced = group[1..]
            .iter()
            .fold(0.0, |sum, &k| sum + (trail[k].path_m - trail[k - 1].path_m));
        if retraced >= BACKTRACK_MIN_LEN_M {
            let (first, last) = (&trail[group[0]], &trail[group[group.len() - 1]]);
            found.push(segment(
                SegmentKind::Backtrack,
                first,
                last,
                Some(retraced),
                None,
            ));
        }
    }
    found
}

struct Route {
    waypoints: Vec<(f64, f64)>,
    returns_home: bool,
    /// Where the plan stops: loiters and waypoints with a hold.
    holds: Vec<(f64, f64)>,
}

fn planned_route(plan: PlanRoute<'_>) -> (Option<Route>, RouteCheck) {
    let steps = match plan {
        PlanRoute::NoPlan => return (None, RouteCheck::NoPlan),
        PlanRoute::Unavailable => return (None, RouteCheck::PlanUnavailable),
        PlanRoute::Steps(steps) => steps,
    };
    if steps.is_empty() || steps.iter().any(|step| step.kind == StepKind::DoJump) {
        return (None, RouteCheck::PlanUnusable);
    }
    let mut waypoints = Vec::new();
    let mut holds = Vec::new();
    for step in steps {
        if let Some(position) = step.position {
            waypoints.push(position);
            if step.kind == StepKind::Loiter || step.hold_s.is_some_and(|hold| hold > 0.0) {
                holds.push(position);
            }
        }
    }
    if waypoints.is_empty() {
        return (None, RouteCheck::PlanUnusable);
    }
    let returns_home = steps.last().is_some_and(|step| step.kind == StepKind::Rtl);
    (
        Some(Route {
            waypoints,
            returns_home,
            holds,
        }),
        RouteCheck::Checked,
    )
}

/// The plan line starts where the vehicle took off and returns there when the plan ends in RTL.
fn route_line(route: &Route, frame: &Frame) -> Vec<(f64, f64)> {
    let mut line = vec![(0.0, 0.0)];
    line.extend(route.waypoints.iter().map(|&(lat, lon)| frame.xy(lat, lon)));
    if route.returns_home {
        line.push((0.0, 0.0));
    }
    line
}

fn length(line: &[(f64, f64)]) -> f64 {
    line.windows(2)
        .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
        .sum()
}

fn distance_to_line(x: f64, y: f64, line: &[(f64, f64)]) -> f64 {
    line.windows(2)
        .map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            let edge = (end.0 - start.0, end.1 - start.1);
            let span = edge.0 * edge.0 + edge.1 * edge.1;
            let along = if span > 0.0 {
                ((x - start.0) * edge.0 + (y - start.1) * edge.1) / span
            } else {
                0.0
            };
            let along = along.clamp(0.0, 1.0);
            (start.0 + along * edge.0 - x).hypot(start.1 + along * edge.1 - y)
        })
        .fold(f64::INFINITY, f64::min)
}

fn off_route_segments(trail: &[Fix], line: &[(f64, f64)]) -> Vec<Keyed> {
    let mut found = Vec::new();
    let mut run: Vec<&Fix> = Vec::new();
    let mut away: Vec<f64> = Vec::new();
    for fix in trail.iter().map(Some).chain(std::iter::once(None)) {
        if let Some(fix) = fix {
            let deviation = distance_to_line(fix.x, fix.y, line);
            if deviation > OFF_ROUTE_M {
                run.push(fix);
                away.push(deviation);
                continue;
            }
        }
        if let (Some(first), Some(last)) = (run.first(), run.last())
            && seconds(last.at_us - first.at_us) >= OFF_ROUTE_MIN_S
        {
            let farthest = away.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            found.push(segment(
                SegmentKind::OffRoute,
                first,
                last,
                Some(farthest),
                None,
            ));
        }
        run.clear();
        away.clear();
    }
    found
}

fn altitude_churn_segments(fixes: &[Fix]) -> Vec<Keyed> {
    let aloft: Vec<&Fix> = fixes
        .iter()
        .filter(|fix| fix.airborne() && fix.alt_m.is_some())
        .collect();
    let mut swings = swings(&aloft);
    // The first climb is the takeoff and the last sink the landing.
    if let Some(&(start, end)) = swings.first()
        && aloft[end].alt() > aloft[start].alt()
    {
        swings.remove(0);
    }
    if let Some(&(start, end)) = swings.last()
        && aloft[end].alt() < aloft[start].alt()
        && end == aloft.len() - 1
    {
        swings.pop();
    }
    let mut found = Vec::new();
    let mut batch: Vec<(usize, usize)> = Vec::new();
    for swing in swings
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
    {
        if let Some(swing) = swing
            && batch.last().is_none_or(|&(_, end)| {
                seconds(aloft[swing.0].at_us - aloft[end].at_us) <= CHURN_MAX_GAP_S
            })
        {
            batch.push(swing);
            continue;
        }
        if batch.len() >= CHURN_MIN_SWINGS {
            let vertical = batch.iter().fold(0.0, |sum, &(start, end)| {
                sum + (aloft[end].alt() - aloft[start].alt()).abs()
            });
            let (first, last) = (aloft[batch[0].0], aloft[batch[batch.len() - 1].1]);
            found.push(segment(
                SegmentKind::AltitudeChurn,
                first,
                last,
                Some(vertical),
                None,
            ));
        }
        batch = swing.into_iter().collect();
    }
    found
}

/// Each climb or sink of more than [`CHURN_AMPLITUDE_M`], as indices of its first and last fix.
fn swings(fixes: &[&Fix]) -> Vec<(usize, usize)> {
    if fixes.is_empty() {
        return Vec::new();
    }
    let mut pivots = vec![0];
    let mut extreme = 0;
    let mut direction = 0.0;
    for (i, fix) in fixes.iter().enumerate().skip(1) {
        let rise = fix.alt() - fixes[extreme].alt();
        if direction == 0.0 && rise.abs() >= CHURN_AMPLITUDE_M {
            direction = if rise > 0.0 { 1.0 } else { -1.0 };
            extreme = i;
        } else if direction != 0.0 && rise * direction > 0.0 {
            extreme = i;
        } else if direction != 0.0 && -rise * direction >= CHURN_AMPLITUDE_M {
            pivots.push(extreme);
            direction = -direction;
            extreme = i;
        }
    }
    if pivots.last() != Some(&extreme) {
        pivots.push(extreme);
    }
    pivots.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_division_follows_python() {
        assert_eq!(py_floordiv(7.5, 2.5), 3.0);
        assert_eq!(py_floordiv(-0.1, 3.0), -1.0);
        assert_eq!(py_floordiv(-3.0, 3.0), -1.0);
        assert_eq!(py_floordiv(2.4999, 2.5), 0.0);
    }

    #[test]
    fn scaled_microseconds_round_half_to_even() {
        assert_eq!(scale_us(1_000_000, 0.5), 500_000);
        assert_eq!(scale_us(3, 0.5), 2);
        assert_eq!(scale_us(5, 0.5), 2);
        assert_eq!(scale_us(1_000_000, 1.0 / 3.0), 333_333);
        assert_eq!(scale_us(-5, 0.5), -2);
    }
}
