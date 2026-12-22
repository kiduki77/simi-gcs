//! The judgment extent: which stretch of each plan line the sortie group attempted, the lines it
//! did not attempt, and the seam bands where it meets other sorties.
//!
//! An attempt comes from the reached mission items. The extent is the band between the centre
//! lines of two neighbour lines where both were attempted, and half a line band on a side with no
//! planned neighbour. A side whose planned neighbour was not attempted is not judged: it counts as
//! that neighbour's `not_flown`. With several plan units, lines are merged to find neighbours, and
//! a line counts only the attempts of its own unit's sorties.

use super::Xy;
use super::plan::{PlanLine, PlanLines, along_range};
use super::region::{Polygon, Region, segment_side, segment_strip};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AttemptedSpan {
    /// Index into [`PlanLines::lines`].
    pub line: usize,
    /// The end of the attempted stretch, in metres from the line start. The line length when the
    /// whole line was attempted.
    pub until_m: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NotFlown {
    /// Line numbers inside the unit's own plan ([`PlanLine::plan_number`]).
    pub line_first: i64,
    pub line_last: i64,
    pub area: Region,
    pub unit: usize,
}

/// What one sortie shows it attempted: reached plan step numbers and the photo nadir points.
#[derive(Debug, Clone, PartialEq)]
pub struct SortieAttempt {
    pub reached_steps: Vec<usize>,
    pub shutter_points: Vec<Xy>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgmentExtent {
    pub area: Region,
    pub attempted: Vec<AttemptedSpan>,
    pub not_flown: Vec<NotFlown>,
    /// The bands touching other sorties. Inside the extent, painted as cannot-judge.
    pub seam: Option<Region>,
    pub single_line: bool,
    /// Per plan unit, the band its lines judged (seams left out).
    pub unit_areas: Vec<Region>,
}

/// `attempts` holds, per plan unit, the attempts of that unit's sorties: each unit numbers its
/// plan steps on its own.
///
/// # Panics
///
/// When `attempts` does not hold one entry per plan unit.
pub fn judgment_extent(lines: &PlanLines, attempts: &[Vec<SortieAttempt>]) -> JudgmentExtent {
    assert_eq!(
        attempts.len(),
        lines.units.len(),
        "one attempt list per plan unit"
    );
    let mut until = vec![0.0_f64; lines.lines.len()];
    for (index, line) in lines.lines.iter().enumerate() {
        for attempt in &attempts[line.unit] {
            if let Some(got) = attempted_until(line, attempt, lines.unit_of(line).band_m()) {
                until[index] = until[index].max(got);
            }
        }
    }
    let attempted: Vec<AttemptedSpan> = until
        .iter()
        .enumerate()
        .filter(|&(_, &u)| u > 0.0)
        .map(|(line, &until_m)| AttemptedSpan { line, until_m })
        .collect();
    let spans: Vec<Option<f64>> = until.iter().map(|&u| (u > 0.0).then_some(u)).collect();
    let spans = spans.as_slice();
    let pieces: Vec<Vec<Polygon>> = (0..lines.units.len())
        .map(|unit| {
            attempted
                .iter()
                .filter(|span| lines.lines[span.line].unit == unit)
                .flat_map(|span| {
                    [1, -1]
                        .into_iter()
                        .flat_map(move |side| judged_side(lines, span, side, spans))
                })
                .collect()
        })
        .collect();
    let flown = Region::union_all(pieces.iter().flatten().cloned());
    let seam = seam(lines, &attempted);
    let area = match &seam {
        Some(seam) => flown.union(seam),
        None => flown,
    };
    let not_flown = not_flown(lines, &until, &area);
    JudgmentExtent {
        area,
        attempted,
        not_flown,
        seam,
        single_line: lines.spacing_m().is_none(),
        unit_areas: pieces.into_iter().map(Region::union_all).collect(),
    }
}

/// The band the attempted stretch of a line covers, stretched at the ends as far as the photos
/// reach. Line checks (per-line GSD, forward overlap against the plan) paint into it.
pub fn span_strip(lines: &PlanLines, span: &AttemptedSpan) -> Polygon {
    let line = &lines.lines[span.line];
    let (before, after) = photo_reach_m(lines, span);
    segment_strip(
        line.point_at(-before),
        line.point_at(span.until_m + after),
        lines.unit_of(line).band_m() / 2.0,
    )
}

/// The shutter places at the planned trigger distance inside the attempted stretch.
pub fn planned_shutters(lines: &PlanLines, span: &AttemptedSpan) -> Vec<Xy> {
    let line = &lines.lines[span.line];
    if line.trigger_m <= 0.0 {
        return Vec::new();
    }
    // Keep the end place when the line is a whole number of trigger distances long and the frame
    // conversion left a rounding error.
    let count = (span.until_m / line.trigger_m + 1e-6).floor() as usize + 1;
    (0..count)
        .map(|i| line.point_at(i as f64 * line.trigger_m))
        .collect()
}

/// How far the first and last photos of a reinspection line reach past its start and its end (the
/// end only when the line was flown to its planned end). The shape itself is the area, so those
/// photos cover the corners past the line ends.
pub fn photo_reach_m(lines: &PlanLines, span: &AttemptedSpan) -> (f64, f64) {
    let line = &lines.lines[span.line];
    let reach = lines.unit_of(line).end_reach_m;
    (
        reach,
        if span.until_m >= line.length_m() - 1e-6 {
            reach
        } else {
            0.0
        },
    )
}

fn attempted_until(line: &PlanLine, attempt: &SortieAttempt, band_m: f64) -> Option<f64> {
    let length = line.length_m();
    let furthest = attempt
        .shutter_points
        .iter()
        .filter(|&&p| {
            line.across(p).abs() <= band_m / 2.0
                && (-0.1 * length..=1.1 * length).contains(&line.along(p))
        })
        .map(|&p| line.along(p))
        .reduce(f64::max)
        .map(|t| t.min(length));
    let reached = &attempt.reached_steps;
    let (Some(&first), Some(&last)) = (reached.iter().min(), reached.iter().max()) else {
        // A unit with no reached reports counts as attempted only as far as its shutters go.
        return furthest;
    };
    // Reached reports go missing (four in each of two SITL fixtures), so the stretch comes from
    // the reports seen before and after the line.
    if first > line.end_step || last < line.start_step {
        return None;
    }
    if last >= line.end_step {
        return Some(length);
    }
    furthest
}

/// One side (left +1, right -1) of a line: an empty band when the stretch or the width is empty.
fn side_strip(line: &PlanLine, t0: f64, t1: f64, side: i32, width: f64) -> Option<Polygon> {
    if t1 - t0 <= 0.0 || width <= 0.0 {
        return None;
    }
    segment_side(
        line.point_at(t0),
        line.point_at(t1),
        f64::from(side) * width,
    )
}

/// The bands judged on one side of an attempted line: where the neighbour on that side was also
/// attempted (half the band between centre lines), and where that side has no planned neighbour
/// (half a line band).
fn judged_side(
    lines: &PlanLines,
    span: &AttemptedSpan,
    side: i32,
    spans: &[Option<f64>],
) -> Vec<Polygon> {
    let k = &lines.lines[span.line];
    let sides = &lines.sides()[span.line];
    let neighbours = if side > 0 { &sides.left } else { &sides.right };
    let planned: Vec<(f64, f64)> = neighbours
        .iter()
        .filter_map(|&j| along_range(k, span.until_m, &lines.lines[j], lines.lines[j].length_m()))
        .collect();
    let both: Vec<(f64, f64)> = neighbours
        .iter()
        .filter_map(|&j| {
            spans[j].and_then(|until| along_range(k, span.until_m, &lines.lines[j], until))
        })
        .collect();
    let width = lines.half_m(span.line, side);
    let reach = photo_reach_m(lines, span);
    let band_half = lines.unit_of(k).band_m() / 2.0;
    let extend = |(t0, t1): (f64, f64)| {
        (
            if t0 <= 1e-9 { t0 - reach.0 } else { t0 },
            if t1 >= span.until_m - 1e-9 {
                t1 + reach.1
            } else {
                t1
            },
        )
    };
    both.into_iter()
        .filter_map(|r| {
            let (t0, t1) = extend(r);
            side_strip(k, t0, t1, side, width)
        })
        .chain(
            outside((0.0, span.until_m), planned)
                .into_iter()
                .filter_map(|r| {
                    let (t0, t1) = extend(r);
                    side_strip(k, t0, t1, side, band_half)
                }),
        )
        .collect()
}

/// `whole` less the `covered` stretches.
fn outside(whole: (f64, f64), mut covered: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    covered.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut out = Vec::new();
    let mut cursor = whole.0;
    for (start, stop) in covered {
        if start > cursor {
            out.push((cursor, start.min(whole.1)));
        }
        cursor = cursor.max(stop);
    }
    if cursor < whole.1 {
        out.push((cursor, whole.1));
    }
    out.retain(|&(a, b)| b - a > 0.0);
    out
}

/// Per plan unit, the outer band of an end line whose line range is open. When the same survey's
/// neighbour block lies on that side (it is in the group too), that band lies between neighbour
/// lines and is no seam.
fn seam(lines: &PlanLines, attempted: &[AttemptedSpan]) -> Option<Region> {
    let mut pieces = Vec::new();
    for (unit, values) in lines.units.iter().enumerate() {
        let Some(intent) = &values.intent else {
            continue;
        };
        let mine: Vec<&AttemptedSpan> = attempted
            .iter()
            .filter(|s| lines.lines[s.line].unit == unit)
            .collect();
        if mine.is_empty() {
            continue;
        }
        let unit_lines: Vec<usize> = (0..lines.lines.len())
            .filter(|&i| lines.lines[i].unit == unit)
            .collect();
        let centre = centroid(
            mine.iter()
                .map(|s| (lines.lines[s.line].start, lines.lines[s.line].end)),
        );
        let ends = [
            (unit_lines[0], intent.line_first > 1),
            (
                unit_lines[unit_lines.len() - 1],
                intent.line_last < intent.line_total,
            ),
        ];
        for (index, open) in ends {
            let Some(span) = attempted.iter().find(|s| s.line == index) else {
                continue;
            };
            if !open {
                continue;
            }
            let line = &lines.lines[index];
            let inward = line.across(centre);
            let sides: &[i32] = if unit_lines.len() == 1 {
                &[1, -1]
            } else if inward > 0.0 {
                &[-1]
            } else {
                &[1]
            };
            for &side in sides {
                if has_sibling_block(lines, index, side, &intent.survey_id) {
                    continue;
                }
                pieces.extend(segment_side(
                    line.point_at(0.0),
                    line.point_at(span.until_m),
                    f64::from(side) * values.band_m(),
                ));
            }
        }
    }
    (!pieces.is_empty()).then(|| Region::union_all(pieces))
}

/// The length-weighted centre of the segments, as GEOS finds the centroid of lines.
fn centroid(segments: impl Iterator<Item = (Xy, Xy)>) -> Xy {
    let (mut sx, mut sy, mut total) = (0.0, 0.0, 0.0);
    for (a, b) in segments {
        let len = (b[0] - a[0]).hypot(b[1] - a[1]);
        sx += len * (a[0] + b[0]) / 2.0;
        sy += len * (a[1] + b[1]) / 2.0;
        total += len;
    }
    [sx / total, sy / total]
}

/// Whether the line's neighbours on that side include a line of the same survey's other unit.
fn has_sibling_block(lines: &PlanLines, index: usize, side: i32, survey_id: &str) -> bool {
    let line = &lines.lines[index];
    let sides = &lines.sides()[index];
    let neighbours = if side > 0 { &sides.left } else { &sides.right };
    neighbours.iter().any(|&j| {
        let other = &lines.lines[j];
        other.unit != line.unit
            && lines
                .unit_of(other)
                .intent
                .as_ref()
                .is_some_and(|i| i.survey_id == survey_id)
    })
}

/// The unflown stretch of a line reaches to the neighbour centre lines: the half an attempted
/// neighbour could not judge belongs to this line too. Runs of consecutive lines of one unit
/// merge into one entry.
fn not_flown(lines: &PlanLines, until: &[f64], flown: &Region) -> Vec<NotFlown> {
    let mut runs: Vec<Vec<(usize, Region)>> = Vec::new();
    for (index, line) in lines.lines.iter().enumerate() {
        let done = until[index];
        if done >= line.length_m() - 1e-6 {
            continue;
        }
        let sides = &lines.sides()[index];
        let band_half = lines.unit_of(line).band_m() / 2.0;
        let strips = [(1, sides.left_m), (-1, sides.right_m)]
            .into_iter()
            .filter_map(|(side, gap)| {
                side_strip(line, done, line.length_m(), side, gap.unwrap_or(band_half))
            });
        let piece = Region::union_all(strips).difference(flown);
        if piece.is_empty() {
            continue;
        }
        match runs.last_mut() {
            Some(run)
                if {
                    let previous = &lines.lines[run[run.len() - 1].0];
                    previous.unit == line.unit && previous.number == line.number - 1
                } =>
            {
                run.push((index, piece));
            }
            _ => runs.push(vec![(index, piece)]),
        }
    }
    runs.into_iter()
        .map(|run| {
            let (first, last) = (&lines.lines[run[0].0], &lines.lines[run[run.len() - 1].0]);
            let (line_first, line_last, unit) = (first.plan_number, last.plan_number, first.unit);
            let area = Region::union_all(run.into_iter().flat_map(|(_, piece)| piece.parts));
            NotFlown {
                line_first,
                line_last,
                area,
                unit,
            }
        })
        .collect()
}
