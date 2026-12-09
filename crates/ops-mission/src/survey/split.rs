//! Split survey (spec MIS-10): the area cut into pieces of equal area, one per vehicle, each
//! planned as its own survey, as the old `split_area` and `plan_shares`. All or nothing: a piece
//! that fails fails the split, because a missing piece is ground nobody flies.

use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_geo::{Utmk, ValidPolygon};
use utoipa::ToSchema;

use super::area::plan_resolved;
use super::{
    AreaSurvey, SurveyLines, area_polygon, intent_of, issue, out_of_range, plan_point, resolve,
};
use crate::plan::{PlanPoint, SurveyIntent};
use crate::validate::{PlanIssue, PlanIssueCode};

/// Vehicles one survey may be split between. More pieces get narrower than a line spacing.
pub const MAX_SHARES: u32 = 16;
const BISECTION_STEPS: usize = 50;
/// A piece whose bounding box is narrower than this is refused.
const MIN_SHARE_WIDTH_M: f64 = 5.0;

/// How the area is cut. `columns` cuts across the sweep heading's x axis, `rows` along it, and
/// `grid` into rows times columns, both at least 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SplitShape {
    Columns,
    Rows,
    Grid,
}

/// One vehicle's piece and its survey.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SurveyShare {
    /// From 0, in cutting order.
    pub index: usize,
    pub area: Vec<PlanPoint>,
    pub area_m2: f64,
    pub lines: SurveyLines,
    /// Without a basis: each piece is planned alone, so its line numbers are not the survey's.
    pub intent: SurveyIntent,
}

type Ring = Vec<(f64, f64)>;

/// Splits `request`'s area into `count` pieces cut as `shape`, the cutting axes turned with the
/// sweep heading, and plans each piece with the request's pattern.
pub fn split_survey(
    request: &AreaSurvey,
    count: u32,
    shape: SplitShape,
) -> Result<Vec<SurveyShare>, PlanIssue> {
    let resolved = resolve(&request.pattern);
    if !(1..=MAX_SHARES).contains(&count) {
        return Err(out_of_range(
            "count",
            f64::from(count),
            1.0,
            f64::from(MAX_SHARES),
        ));
    }
    let polygon = area_polygon(&request.area, None)?;
    let pieces = split_area(&polygon, count as usize, shape, request.angle_deg)?;
    let resolved = resolved?;
    pieces
        .into_iter()
        .enumerate()
        .map(|(index, (area, area_m2))| {
            let piece = area_polygon(&area, Some(index))?;
            let lines =
                plan_resolved(&piece, &resolved, request.angle_deg).map_err(|mut issue| {
                    issue.params.insert("share".into(), json!(index));
                    issue
                })?;
            let intent = intent_of(&area, request.angle_deg, &lines, None);
            Ok(SurveyShare {
                index,
                area,
                area_m2,
                lines,
                intent,
            })
        })
        .collect()
}

/// The pieces as WGS84 rings and their areas.
fn split_area(
    polygon: &ValidPolygon,
    count: usize,
    shape: SplitShape,
    angle_deg: f64,
) -> Result<Vec<(Vec<PlanPoint>, f64)>, PlanIssue> {
    // The heading is clockwise and a shapely rotation counterclockwise: align with +angle, restore
    // with -angle, about the plane origin, as the old code.
    let ring: Ring = polygon.plane().iter().map(|p| (p.x, p.y)).collect();
    let aligned = rotate(&ring, angle_deg);
    let pieces = match shape {
        SplitShape::Grid => {
            let (rows, cols) = grid_factors(count)?;
            let mut cells = Vec::new();
            for band in strips(&aligned, rows, Axis::Y)? {
                cells.extend(strips(&band, cols, Axis::X)?);
            }
            cells
        }
        SplitShape::Columns => strips(&aligned, count, Axis::X)?,
        SplitShape::Rows => strips(&aligned, count, Axis::Y)?,
    };
    Ok(pieces
        .iter()
        .map(|piece| {
            let restored = rotate(piece, -angle_deg);
            let area = restored
                .iter()
                .map(|&(x, y)| plan_point(Utmk { x, y }))
                .collect();
            (area, ring_area(&restored))
        })
        .collect())
}

/// shapely `rotate(geom, angle_deg, origin=(0, 0))`.
fn rotate(ring: &[(f64, f64)], angle_deg: f64) -> Ring {
    let angle = angle_deg * std::f64::consts::PI / 180.0;
    let (mut sin, mut cos) = (angle.sin(), angle.cos());
    if cos.abs() < 2.5e-16 {
        cos = 0.0;
    }
    if sin.abs() < 2.5e-16 {
        sin = 0.0;
    }
    ring.iter()
        .map(|&(x, y)| (cos * x - sin * y, sin * x + cos * y))
        .collect()
}

fn grid_factors(count: usize) -> Result<(usize, usize), PlanIssue> {
    (2..=count.isqrt())
        .rev()
        .find(|&rows| count.is_multiple_of(rows) && count / rows >= 2)
        .map(|rows| (rows, count / rows))
        .ok_or_else(|| issue(PlanIssueCode::ShareGridInvalid, json!({ "count": count })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    X,
    Y,
}

impl Axis {
    fn of(self, p: (f64, f64)) -> f64 {
        match self {
            Axis::X => p.0,
            Axis::Y => p.1,
        }
    }
}

fn bounds(ring: &[(f64, f64)]) -> (f64, f64, f64, f64) {
    ring.iter().fold(
        (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        |(x0, y0, x1, y1), &(x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
    )
}

fn ring_area(ring: &[(f64, f64)]) -> f64 {
    let n = ring.len();
    let twice: f64 = (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum();
    twice.abs() / 2.0
}

/// `count` strips of equal area across `axis`, cut by bisection.
fn strips(ring: &[(f64, f64)], count: usize, axis: Axis) -> Result<Vec<Ring>, PlanIssue> {
    if count == 1 {
        return Ok(vec![ring.to_vec()]);
    }
    let (x0, y0, x1, y1) = bounds(ring);
    let (lo, hi) = match axis {
        Axis::X => (x0, x1),
        Axis::Y => (y0, y1),
    };
    let target = ring_area(ring) / count as f64;
    let mut pieces = Vec::with_capacity(count);
    let mut edge = lo;
    for k in 1..count {
        let cut = equal_area_cut(ring, target * k as f64, lo, hi, axis);
        pieces.push(slice(ring, edge, cut, axis)?);
        edge = cut;
    }
    pieces.push(slice(ring, edge, hi, axis)?);
    Ok(pieces)
}

fn equal_area_cut(ring: &[(f64, f64)], target: f64, lo: f64, hi: f64, axis: Axis) -> f64 {
    let (mut low, mut high) = (lo, hi);
    for _ in 0..BISECTION_STEPS {
        let mid = (low + high) / 2.0;
        let below: f64 = clip(ring, axis, mid, false)
            .iter()
            .map(|r| ring_area(r))
            .sum();
        if below < target {
            low = mid;
        } else {
            high = mid;
        }
    }
    (low + high) / 2.0
}

/// The part of `ring` with `axis` between `start` and `end`, refused when it is empty, narrower
/// than [`MIN_SHARE_WIDTH_M`], or in more than one piece.
fn slice(ring: &[(f64, f64)], start: f64, end: f64, axis: Axis) -> Result<Ring, PlanIssue> {
    let parts: Vec<Ring> = clip(ring, axis, start, true)
        .iter()
        .flat_map(|part| clip(part, axis, end, false))
        .collect();
    let area: f64 = parts.iter().map(|r| ring_area(r)).sum();
    if parts.is_empty() || area <= 0.0 {
        return Err(issue(
            PlanIssueCode::ShareTooThin,
            json!({ "width_m": 0.0 }),
        ));
    }
    let all: Ring = parts.iter().flatten().copied().collect();
    let (x0, y0, x1, y1) = bounds(&all);
    let width = (x1 - x0).min(y1 - y0);
    if width < MIN_SHARE_WIDTH_M {
        return Err(issue(
            PlanIssueCode::ShareTooThin,
            json!({ "width_m": width }),
        ));
    }
    match <[Ring; 1]>::try_from(parts) {
        Ok([only]) => Ok(only),
        Err(_) => Err(issue(PlanIssueCode::ShareDisjoint, json!({}))),
    }
}

/// The parts of the simple polygon `ring` on one side of the line `axis = value`: above it when
/// `keep_above`, else below. Each part is a ring; a concave ring may give several. A vertex on the
/// line counts as outside, so a part never runs along the line.
fn clip(ring: &[(f64, f64)], axis: Axis, value: f64, keep_above: bool) -> Vec<Ring> {
    let side = |p: (f64, f64)| {
        if keep_above {
            axis.of(p) - value
        } else {
            value - axis.of(p)
        }
    };
    let s: Vec<f64> = ring.iter().map(|&p| side(p)).collect();
    if s.iter().all(|&v| v >= 0.0) {
        return vec![ring.to_vec()];
    }
    if s.iter().all(|&v| v <= 0.0) {
        return Vec::new();
    }
    let n = ring.len();
    let crossing = |i: usize, j: usize| {
        let (a, b) = (ring[i], ring[j]);
        let t = s[i] / (s[i] - s[j]);
        match axis {
            Axis::X => (value, a.1 + t * (b.1 - a.1)),
            Axis::Y => (a.0 + t * (b.0 - a.0), value),
        }
    };
    // Chains run from where the ring enters the kept side to where it leaves it.
    let start = (0..n).find(|&i| s[i] <= 0.0).unwrap_or(0);
    let mut chains: Vec<Ring> = Vec::new();
    let mut current: Ring = Vec::new();
    for k in 0..n {
        let i = (start + k) % n;
        let j = (i + 1) % n;
        let (inside_i, inside_j) = (s[i] > 0.0, s[j] > 0.0);
        if !inside_i && inside_j {
            current = vec![crossing(i, j)];
        }
        if inside_j {
            push_distinct(&mut current, ring[j]);
        }
        if inside_i && !inside_j {
            push_distinct(&mut current, crossing(i, j));
            chains.push(std::mem::take(&mut current));
        }
    }
    // Along the line, the polygon's inside lies between the 1st and 2nd crossing, the 3rd and
    // 4th, and so on. A chain's exit joins the entry it is paired with.
    let along = |p: (f64, f64)| match axis {
        Axis::X => p.1,
        Axis::Y => p.0,
    };
    let mut ends: Vec<(f64, usize, bool)> = Vec::with_capacity(chains.len() * 2);
    for (c, chain) in chains.iter().enumerate() {
        ends.push((along(chain[0]), c, true));
        ends.push((along(chain[chain.len() - 1]), c, false));
    }
    ends.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut next = vec![usize::MAX; chains.len()];
    for pair in ends.chunks(2) {
        match pair {
            [(_, exit, false), (_, entry, true)] | [(_, entry, true), (_, exit, false)] => {
                next[*exit] = *entry;
            }
            _ => return vec![chains.concat()],
        }
    }
    let mut seen = vec![false; chains.len()];
    let mut parts = Vec::new();
    for first in 0..chains.len() {
        if seen[first] {
            continue;
        }
        let mut part: Ring = Vec::new();
        let mut c = first;
        while !seen[c] {
            seen[c] = true;
            for &p in &chains[c] {
                push_distinct(&mut part, p);
            }
            c = next[c];
        }
        if part.len() > 1 && part[0] == part[part.len() - 1] {
            part.pop();
        }
        if part.len() >= 3 {
            parts.push(part);
        }
    }
    parts
}

fn push_distinct(ring: &mut Ring, p: (f64, f64)) {
    if ring.last() != Some(&p) {
        ring.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_u_cut_across_its_arms_gives_two_parts() {
        let u: Ring = vec![
            (0.0, 0.0),
            (30.0, 0.0),
            (30.0, 30.0),
            (20.0, 30.0),
            (20.0, 10.0),
            (10.0, 10.0),
            (10.0, 30.0),
            (0.0, 30.0),
        ];
        let above = clip(&u, Axis::Y, 20.0, true);
        assert_eq!(above.len(), 2);
        assert!(
            above
                .iter()
                .all(|part| (ring_area(part) - 100.0).abs() < 1e-9)
        );
        let below = clip(&u, Axis::Y, 20.0, false);
        assert_eq!(below.len(), 1);
        assert!((ring_area(&below[0]) - 500.0).abs() < 1e-9);
    }
}
