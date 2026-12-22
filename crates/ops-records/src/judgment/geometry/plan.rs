//! The capture lines of a plan: one leg of a capture span (from the waypoint before a positive
//! `camera_trigger_distance` to the zero one), each line's spatial neighbours, and the values of
//! the plan unit the line belongs to. Several plan units (fleet blocks, plans of a sortie group)
//! merge into one line set so neighbours are found across plan borders.

use serde::Serialize;

use super::camera::{CaptureCamera, nadir_footprint_size_m};
use super::{LocalMetricFrame, Xy};
use crate::judgment::vocabulary::Georeferencing;

/// Legs between survey lines are shorter than a photo is wide. They are not lines.
pub const CONNECTOR_MAX_FOOTPRINTS: f64 = 1.0;
/// A plan camera tilted further than this from straight down makes an oblique mission. The
/// overlap rules and tilt checks assume nadir photos.
pub const OBLIQUE_PLAN_DEG: f64 = 10.0;
/// Another leg of the same sweep crosses within this, so it is not a neighbour line.
pub const SAME_SWEEP_M: f64 = 1.0;
/// Lines crossing at more than this are not neighbours (another leg of a bent corridor).
pub const PARALLEL_DEG: f64 = 30.0;
/// A line heading that wobbles between 0 and 180 degrees near due north still counts lines from
/// the same side (the planner's grid angle).
pub const SWEEP_WRAP_DEG: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlanStep {
    Waypoint {
        lat: f64,
        lon: f64,
        alt_m: f64,
        home_relative: bool,
    },
    /// Zero (or not a number) ends a capture span.
    TriggerDistance {
        distance_m: f64,
    },
    GimbalPitch {
        pitch_deg: Option<f64>,
    },
    ChangeSpeed {
        speed_m_s: Option<f64>,
    },
    DoJump,
    Other,
}

/// The `survey` intent the planner stored with the plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanIntent {
    pub survey_id: String,
    pub target_gsd_m_per_px: f64,
    pub front_overlap: f64,
    pub side_overlap: f64,
    pub gimbal_pitch_deg: f64,
    pub line_first: i64,
    pub line_last: i64,
    pub line_total: i64,
    pub georeferencing: Georeferencing,
}

/// The plan a sortie flew.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturePlan {
    pub steps: Vec<PlanStep>,
    pub intent: Option<PlanIntent>,
    /// Uploaded as a reinspection mission (its library key names the sortie it refills).
    pub reinspection: bool,
}

/// Only when judging a reinspection flight. `spacing_m` is the requested line spacing for a plan
/// without a survey intent, `None` when unknown. Reinspection shapes are usually smaller than one
/// photo, so lines are shorter than a photo is wide and the planner packs narrow shapes tighter
/// than the requested spacing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReinspectionLayout {
    pub spacing_m: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanUnavailable {
    NoPlan,
    PlanUnusable,
    PlanWithoutCapture,
    PlanAltitudeNotHomeRelative,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanLine {
    /// The number across all merged lines; `plan_number` is the number inside its own plan.
    pub number: i64,
    /// Index into [`PlanLines::units`].
    pub unit: usize,
    pub plan_number: i64,
    pub start: Xy,
    pub end: Xy,
    pub start_step: usize,
    pub end_step: usize,
    /// Planned altitudes above home at the two ends.
    pub start_alt_m: f64,
    pub end_alt_m: f64,
    pub trigger_m: f64,
}

impl PlanLine {
    pub fn altitude_m(&self) -> f64 {
        (self.start_alt_m + self.end_alt_m) / 2.0
    }

    pub fn length_m(&self) -> f64 {
        dist(self.start, self.end)
    }

    /// The planned altitude at `t` metres from the start, held at the ends.
    pub fn altitude_at(&self, t: f64) -> f64 {
        let k = (t / self.length_m().max(1e-9)).clamp(0.0, 1.0);
        self.start_alt_m + k * (self.end_alt_m - self.start_alt_m)
    }

    pub fn along(&self, p: Xy) -> f64 {
        let ([x0, y0], [x1, y1]) = (self.start, self.end);
        ((p[0] - x0) * (x1 - x0) + (p[1] - y0) * (y1 - y0)) / self.length_m().max(1e-9)
    }

    /// Positive on the left of the line's direction.
    pub fn across(&self, p: Xy) -> f64 {
        let ([x0, y0], [x1, y1]) = (self.start, self.end);
        ((p[1] - y0) * (x1 - x0) - (p[0] - x0) * (y1 - y0)) / self.length_m().max(1e-9)
    }

    pub fn point_at(&self, t: f64) -> Xy {
        let k = t / self.length_m().max(1e-9);
        [
            self.start[0] + k * (self.end[0] - self.start[0]),
            self.start[1] + k * (self.end[1] - self.start[1]),
        ]
    }
}

/// A line's spatial neighbours: the closest lines overlapping it along its direction, on its left
/// (+) and right (-), as indexes into [`PlanLines::lines`], with their crossing distance.
#[derive(Debug, Clone, PartialEq)]
pub struct LineSides {
    pub left: Vec<usize>,
    pub right: Vec<usize>,
    pub left_m: Option<f64>,
    pub right_m: Option<f64>,
}

/// The values of one plan unit. A line is measured with its own unit's values.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanUnitValues {
    pub camera: CaptureCamera,
    /// Median distance between neighbour lines. `None` with a single line.
    pub spacing_m: Option<f64>,
    pub photo_width_m: f64,
    pub photo_length_m: f64,
    pub altitude_m: f64,
    pub off_nadir_deg: f64,
    pub intent: Option<PlanIntent>,
    pub cruise_speed_m_s: Option<f64>,
    /// How far the end photos of a line reach past it along the line. Half a photo for a
    /// reinspection flight, zero otherwise.
    pub end_reach_m: f64,
}

impl PlanUnitValues {
    /// The band one line covers. With a single line, half the photo width (a guess: W/4 trimmed
    /// from each side).
    pub fn band_m(&self) -> f64 {
        self.spacing_m.unwrap_or(self.photo_width_m / 2.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanLines {
    pub lines: Vec<PlanLine>,
    pub units: Vec<PlanUnitValues>,
    sides: Vec<LineSides>,
}

impl PlanLines {
    pub fn new(lines: Vec<PlanLine>, units: Vec<PlanUnitValues>) -> Self {
        let sides = line_sides(&lines);
        PlanLines {
            lines,
            units,
            sides,
        }
    }

    /// Each line's neighbours, parallel to `lines`.
    pub fn sides(&self) -> &[LineSides] {
        &self.sides
    }

    /// The line spacing; `None` when no unit has neighbour lines.
    pub fn spacing_m(&self) -> Option<f64> {
        median(self.units.iter().filter_map(|u| u.spacing_m).collect())
    }

    pub fn unit_of(&self, line: &PlanLine) -> &PlanUnitValues {
        &self.units[line.unit]
    }

    /// Whether the mission is oblique. `None` when oblique and nadir units are mixed: their
    /// overlaps cannot be measured together.
    pub fn oblique(&self) -> Option<bool> {
        let mut kinds = self
            .units
            .iter()
            .map(|u| u.off_nadir_deg > OBLIQUE_PLAN_DEG);
        let first = kinds.next()?;
        kinds.all(|k| k == first).then_some(first)
    }

    /// The heading (degrees from north, 0 to 180) of the unit's longest line.
    pub fn angle_deg_of(&self, unit: usize) -> f64 {
        let mut longest: Option<&PlanLine> = None;
        for line in self.lines.iter().filter(|l| l.unit == unit) {
            if longest.is_none_or(|l| line.length_m() > l.length_m()) {
                longest = Some(line);
            }
        }
        longest.map_or(0.0, |l| heading_deg(l.start, l.end))
    }

    /// Whether the units' line ranges run from 1 to the last line of each survey. False when a
    /// unit has no intent.
    pub fn surveys_closed(&self) -> bool {
        let mut surveys: Vec<(&str, Vec<&PlanIntent>)> = Vec::new();
        for unit in &self.units {
            let Some(intent) = &unit.intent else {
                return false;
            };
            match surveys.iter_mut().find(|(id, _)| *id == intent.survey_id) {
                Some((_, intents)) => intents.push(intent),
                None => surveys.push((&intent.survey_id, vec![intent])),
            }
        }
        surveys.into_iter().all(|(_, mut intents)| {
            let total = intents[0].line_total;
            intents.sort_by_key(|i| i.line_first);
            let mut reached = 0;
            for intent in intents {
                if intent.line_first > reached + 1 {
                    return false;
                }
                reached = reached.max(intent.line_last);
            }
            reached >= total
        })
    }

    /// The width a line covers on one side (left +1, right -1): half the way to the neighbour
    /// centre line, or half the band without a neighbour.
    pub fn half_m(&self, index: usize, side: i32) -> f64 {
        let sides = &self.sides[index];
        let gap = if side > 0 {
            sides.left_m
        } else {
            sides.right_m
        };
        gap.map_or(self.unit_of(&self.lines[index]).band_m() / 2.0, |gap| {
            gap / 2.0
        })
    }
}

/// The capture lines of a plan in the frame. With a layout, legs are told from connectors by
/// their angle to the longest leg instead of their length, and the band never shrinks below the
/// requested spacing.
pub fn plan_lines(
    plan: Option<&CapturePlan>,
    camera: &CaptureCamera,
    frame: LocalMetricFrame,
    layout: Option<ReinspectionLayout>,
) -> Result<PlanLines, PlanUnavailable> {
    let plan = plan.ok_or(PlanUnavailable::NoPlan)?;
    let steps = &plan.steps;
    if steps.is_empty() || steps.iter().any(|s| matches!(s, PlanStep::DoJump)) {
        return Err(PlanUnavailable::PlanUnusable);
    }
    let spans: Vec<Vec<SpanPoint>> = capture_spans(steps)
        .into_iter()
        .filter(|s| s.len() >= 2)
        .collect();
    if spans.is_empty() {
        return Err(PlanUnavailable::PlanWithoutCapture);
    }
    if spans.iter().flatten().any(|p| !p.home_relative) {
        return Err(PlanUnavailable::PlanAltitudeNotHomeRelative);
    }
    let intent = plan.intent.as_ref();
    let legs: Vec<(SpanPoint, SpanPoint, Xy, Xy)> = spans
        .iter()
        .flat_map(|span| span.windows(2))
        .map(|pair| {
            (
                pair[0],
                pair[1],
                frame.xy(pair[0].lat, pair[0].lon),
                frame.xy(pair[1].lat, pair[1].lon),
            )
        })
        .collect();
    let mut longest = &legs[0];
    for leg in &legs[1..] {
        if dist(leg.2, leg.3) > dist(longest.2, longest.3) {
            longest = leg;
        }
    }
    let longest_heading = heading_deg(longest.2, longest.3);
    let first = intent.map_or(1, |i| i.line_first);
    let mut lines = Vec::new();
    let mut grid_ends = Vec::new();
    for &(a, b, start, end) in &legs {
        let altitude = (a.alt_m + b.alt_m) / 2.0;
        if layout.is_none()
            && dist(start, end)
                <= CONNECTOR_MAX_FOOTPRINTS * nadir_footprint_size_m(camera, altitude).0
        {
            continue;
        }
        if layout.is_some() && heading_gap_deg(start, end, longest_heading) > PARALLEL_DEG {
            continue;
        }
        let number = first + lines.len() as i64;
        lines.push(PlanLine {
            number,
            unit: 0,
            plan_number: number,
            start,
            end,
            start_step: a.step,
            end_step: b.step,
            start_alt_m: a.alt_m,
            end_alt_m: b.alt_m,
            trigger_m: a.trigger_m,
        });
        let utmk = |p: SpanPoint| {
            let u = simi_geo::to_utmk(simi_geo::LonLat {
                lon: p.lon,
                lat: p.lat,
            });
            [u.x, u.y]
        };
        grid_ends.push((utmk(a), utmk(b)));
    }
    if lines.is_empty() {
        return Err(PlanUnavailable::PlanWithoutCapture);
    }
    if let Some(intent) = intent
        && (intent.line_first > 1 || intent.line_last < intent.line_total)
    {
        lines = in_sweep_order(&lines, &grid_ends);
    }
    let altitude =
        median(lines.iter().map(PlanLine::altitude_m).collect()).expect("lines is not empty");
    let (width, length) = nadir_footprint_size_m(camera, altitude);
    // Two lines flown back and forth hold each other on the same (right) side, so counting one
    // side alone would find no spacing.
    let gaps: Vec<f64> = line_sides(&lines)
        .into_iter()
        .flat_map(|s| [s.left_m, s.right_m])
        .flatten()
        .collect();
    let mut spacing = median(gaps);
    let requested = layout.and_then(|layout| match intent {
        Some(intent) => Some(width * (1.0 - intent.side_overlap)),
        None => layout.spacing_m,
    });
    if let Some(requested) = requested {
        spacing = Some(spacing.unwrap_or(0.0).max(requested));
    }
    let unit = PlanUnitValues {
        camera: *camera,
        spacing_m: spacing,
        photo_width_m: width,
        photo_length_m: length,
        altitude_m: altitude,
        off_nadir_deg: intended_off_nadir_deg(steps),
        intent: intent.cloned(),
        cruise_speed_m_s: steps.iter().find_map(|s| match s {
            PlanStep::ChangeSpeed { speed_m_s } => *speed_m_s,
            _ => None,
        }),
        end_reach_m: if layout.is_some() { length / 2.0 } else { 0.0 },
    };
    Ok(PlanLines::new(lines, vec![unit]))
}

/// The plan lines of several plan units as one set. Lines are renumbered from 1 across the set
/// and keep their number inside their plan in `plan_number`. A single unit comes back as is.
pub fn merge_plan_lines(parts: Vec<PlanLines>) -> PlanLines {
    if parts.len() == 1 {
        return parts.into_iter().next().expect("one part");
    }
    let mut lines: Vec<PlanLine> = Vec::new();
    let mut units = Vec::new();
    for part in parts {
        let offset = units.len();
        for line in part.lines {
            let number = lines.len() as i64 + 1;
            lines.push(PlanLine {
                number,
                unit: offset + line.unit,
                ..line
            });
        }
        units.extend(part.units);
    }
    PlanLines::new(lines, units)
}

/// How far from straight down the plan points the camera: the first gimbal step with a pitch.
pub fn intended_off_nadir_deg(steps: &[PlanStep]) -> f64 {
    steps
        .iter()
        .find_map(|s| match s {
            PlanStep::GimbalPitch {
                pitch_deg: Some(pitch),
            } => Some((90.0 + pitch).abs()),
            _ => None,
        })
        .unwrap_or(0.0)
}

/// Each line's neighbours by where it lies on the ground. Plan order need not be spatial order:
/// a fleet block can be flown backwards, and a concave area puts several legs on one sweep.
pub fn line_sides(lines: &[PlanLine]) -> Vec<LineSides> {
    lines
        .iter()
        .enumerate()
        .map(|(ki, k)| {
            let mut left: Vec<(f64, usize)> = Vec::new();
            let mut right: Vec<(f64, usize)> = Vec::new();
            for (ji, j) in lines.iter().enumerate() {
                if ji == ki
                    || crossing_deg(k, j) > PARALLEL_DEG
                    || along_range(k, k.length_m(), j, j.length_m()).is_none()
                {
                    continue;
                }
                let offset = k.across(j.point_at(j.length_m() / 2.0));
                if offset.abs() > SAME_SWEEP_M {
                    if offset > 0.0 { &mut left } else { &mut right }.push((offset.abs(), ji));
                }
            }
            let nearest = |found: &[(f64, usize)]| {
                let closest = found.iter().map(|&(d, _)| d).reduce(f64::min);
                let near = closest.map_or_else(Vec::new, |closest| {
                    found
                        .iter()
                        .filter(|&&(d, _)| d - closest <= SAME_SWEEP_M)
                        .map(|&(_, j)| j)
                        .collect()
                });
                (near, closest)
            };
            let ((left, left_m), (right, right_m)) = (nearest(&left), nearest(&right));
            LineSides {
                left,
                right,
                left_m,
                right_m,
            }
        })
        .collect()
}

/// Where line `j`'s stretch `[0, j_until_m]`, laid on line `k`'s direction, overlaps `k`'s
/// `[0, k_until_m]`, in metres from `k`'s start.
pub fn along_range(
    k: &PlanLine,
    k_until_m: f64,
    j: &PlanLine,
    j_until_m: f64,
) -> Option<(f64, f64)> {
    let (a, b) = (k.along(j.point_at(0.0)), k.along(j.point_at(j_until_m)));
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let (start, stop) = (lo.max(0.0), k_until_m.min(hi));
    (stop - start > 0.0).then_some((start, stop))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupRefusal {
    GroupMemberWithoutPlan,
    GroupMemberWithoutCamera,
    GroupObliqueMixedWithNadir,
}

/// One plan unit of a sortie group.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupUnit {
    pub plan: Option<CapturePlan>,
    pub camera: Option<CaptureCamera>,
}

/// Why a group cannot be judged together, and the index of the unit at fault. The checks run in
/// the old engine's order: a missing camera anywhere first, then the first unit without usable
/// plan lines, then oblique units mixed with nadir ones.
pub fn group_refusal(
    units: &[GroupUnit],
    frame: LocalMetricFrame,
) -> Option<(GroupRefusal, usize)> {
    if let Some(index) = units.iter().position(|u| u.camera.is_none()) {
        return Some((GroupRefusal::GroupMemberWithoutCamera, index));
    }
    let mut oblique = Vec::with_capacity(units.len());
    for (index, unit) in units.iter().enumerate() {
        let camera = unit.camera.as_ref().expect("checked above");
        let layout = unit
            .plan
            .as_ref()
            .is_some_and(|p| p.reinspection)
            .then_some(ReinspectionLayout { spacing_m: None });
        let Ok(part) = plan_lines(unit.plan.as_ref(), camera, frame, layout) else {
            return Some((GroupRefusal::GroupMemberWithoutPlan, index));
        };
        oblique.push(part.units[0].off_nadir_deg > OBLIQUE_PLAN_DEG);
    }
    let first = *oblique.first()?;
    oblique
        .iter()
        .position(|&o| o != first)
        .map(|index| (GroupRefusal::GroupObliqueMixedWithNadir, index))
}

#[derive(Debug, Clone, Copy)]
struct SpanPoint {
    lat: f64,
    lon: f64,
    alt_m: f64,
    home_relative: bool,
    step: usize,
    trigger_m: f64,
}

fn capture_spans(steps: &[PlanStep]) -> Vec<Vec<SpanPoint>> {
    let mut spans = Vec::new();
    let mut current: Option<Vec<SpanPoint>> = None;
    let mut last_waypoint: Option<SpanPoint> = None;
    let mut trigger = 0.0;
    for (step, kind) in steps.iter().enumerate() {
        match *kind {
            PlanStep::Waypoint {
                lat,
                lon,
                alt_m,
                home_relative,
            } => {
                let point = SpanPoint {
                    lat,
                    lon,
                    alt_m,
                    home_relative,
                    step,
                    trigger_m: trigger,
                };
                last_waypoint = Some(point);
                if let Some(current) = &mut current {
                    current.push(point);
                }
            }
            PlanStep::TriggerDistance { distance_m } if distance_m > 0.0 => {
                trigger = distance_m;
                if current.is_none() {
                    current = Some(
                        last_waypoint
                            .map(|p| SpanPoint {
                                trigger_m: trigger,
                                ..p
                            })
                            .into_iter()
                            .collect(),
                    );
                }
            }
            PlanStep::TriggerDistance { .. } => {
                if let Some(span) = current.take() {
                    spans.push(span);
                }
            }
            _ => {}
        }
    }
    spans.extend(current);
    spans
}

/// Fleet blocks may be flown backwards, so plan order is not line order. As the planner numbers
/// them, a line further right of the line direction (0 to 180 degrees) gets a larger number. A
/// plan covering the whole survey has no outer line numbers and is left alone.
fn in_sweep_order(lines: &[PlanLine], grid_ends: &[(Xy, Xy)]) -> Vec<PlanLine> {
    let mut longest = &grid_ends[0];
    for ends in &grid_ends[1..] {
        if dist(ends.0, ends.1) > dist(longest.0, longest.1) {
            longest = ends;
        }
    }
    let heading = heading_deg(longest.0, longest.1);
    let theta = if heading > 180.0 - SWEEP_WRAP_DEG {
        heading - 180.0
    } else {
        heading
    }
    .to_radians();
    let (sin_t, cos_t) = (theta.sin(), theta.cos());
    let position = |(a, b): &(Xy, Xy)| {
        let (x, y) = ((a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0);
        (round_1(x * cos_t - y * sin_t), x * sin_t + y * cos_t)
    };
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|&i, &j| {
        let (a, b) = (position(&grid_ends[i]), position(&grid_ends[j]));
        a.partial_cmp(&b).expect("plan coordinates are finite")
    });
    let first = lines[0].number;
    order
        .into_iter()
        .enumerate()
        .map(|(rank, i)| PlanLine {
            number: first + rank as i64,
            plan_number: first + rank as i64,
            ..lines[i]
        })
        .collect()
}

/// Python's `round(x, 1)`: the nearest tenth of the exact binary value, ties to even.
fn round_1(x: f64) -> f64 {
    format!("{x:.1}").parse().expect("a formatted float parses")
}

/// Degrees clockwise from north, folded into 0 to 180.
pub(super) fn heading_deg(start: Xy, end: Xy) -> f64 {
    (end[0] - start[0])
        .atan2(end[1] - start[1])
        .to_degrees()
        .rem_euclid(180.0)
}

fn heading_gap_deg(start: Xy, end: Xy, angle_deg: f64) -> f64 {
    let gap = (heading_deg(start, end) - angle_deg)
        .abs()
        .rem_euclid(180.0);
    gap.min(180.0 - gap)
}

fn crossing_deg(a: &PlanLine, b: &PlanLine) -> f64 {
    let angle = ((a.end[1] - a.start[1]).atan2(a.end[0] - a.start[0])
        - (b.end[1] - b.start[1]).atan2(b.end[0] - b.start[0]))
    .abs();
    let angle = angle.to_degrees().rem_euclid(180.0);
    angle.min(180.0 - angle)
}

/// Python `statistics.median`.
pub(super) fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

/// Python's `math.dist`.
pub(super) fn dist(a: Xy, b: Xy) -> f64 {
    super::py_hypot(&[a[0] - b[0], a[1] - b[1]])
}
