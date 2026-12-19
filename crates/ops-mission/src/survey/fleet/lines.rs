//! One set of sweep lines over the whole area: the candidate headings and the lines at a heading
//! (old `survey_line_set.py`). Lines are drawn over the whole area at once so the side overlap
//! holds across the cut between vehicles. Headings are the area's edges (fewest lines, Bochkarev
//! and Smith 2016) and a 5 degree grid; a concave area's line is cut into stretches.

use super::geom::{Region, Xy, xy};

const DIRECTION_GRID_DEG: u32 = 5;
/// Stretches shorter than this graze a vertex and are dropped.
const MIN_SEGMENT_M: f64 = 1.0;

/// One stretch of a sweep line: `a` at its lower along-line coordinate `ua`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Stretch {
    pub(crate) line: usize,
    pub(crate) a: Xy,
    pub(crate) b: Xy,
    pub(crate) ua: f64,
    pub(crate) ub: f64,
}

/// Lines that meet the area, each with its stretches in along-line order.
pub(crate) type Lines = Vec<Vec<Stretch>>;

/// Python's `round(x, 1)` of a heading, as the old set rounded edge headings. Never `-0.0`.
fn round1(x: f64) -> f64 {
    super::geom::py_round(x, 1) + 0.0
}

/// The area's edge headings and the grid, ascending, degrees clockwise from north in `[0, 180)`.
pub(crate) fn sweep_directions(rings: &[&[Xy]]) -> Vec<f64> {
    let mut all: Vec<f64> = Vec::new();
    for ring in rings {
        let n = ring.len();
        for i in 0..n {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            all.push(round1(
                (b.x - a.x).atan2(b.y - a.y).to_degrees().rem_euclid(180.0),
            ));
        }
    }
    all.extend((0..180).step_by(DIRECTION_GRID_DEG as usize).map(f64::from));
    all.sort_by(f64::total_cmp);
    all.dedup();
    all
}

/// The sweep lines over `area` at `theta_deg`, at most `spacing_m` apart and spread so both edges
/// are covered. Lines that miss the area are left out.
pub(crate) fn sweep_lines(area: &Region, theta_deg: f64, spacing_m: f64) -> Lines {
    let t = theta_deg.to_radians();
    let (s, c) = (t.sin(), t.cos());
    let uv = |p: Xy| (p.x * s + p.y * c, p.x * c - p.y * s);
    let to_xy = |u: f64, v: f64| xy(u * s + v * c, u * c - v * s);
    let verts: Vec<Xy> = area
        .polys
        .iter()
        .flat_map(|p| p.outer.iter().copied())
        .collect();
    if verts.is_empty() {
        return Vec::new();
    }
    let (mut umin, mut umax) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut vmin, mut vmax) = (f64::INFINITY, f64::NEG_INFINITY);
    for &p in &verts {
        let (u, v) = uv(p);
        umin = umin.min(u);
        umax = umax.max(u);
        vmin = vmin.min(v);
        vmax = vmax.max(v);
    }
    let span = vmax - vmin;
    let count = ((span / spacing_m - 1e-9).ceil() as usize).max(1);
    let offsets: Vec<f64> = if count == 1 {
        vec![vmin + span / 2.0]
    } else {
        let (first, last) = (vmin + spacing_m / 2.0, vmax - spacing_m / 2.0);
        (0..count)
            .map(|k| first + k as f64 * (last - first) / (count - 1) as f64)
            .collect()
    };
    let mut lines: Lines = Vec::new();
    for v in offsets {
        let (start, end) = (to_xy(umin - 1.0, v), to_xy(umax + 1.0, v));
        let (dx, dy) = (end.x - start.x, end.y - start.y);
        let len = dx.hypot(dy);
        let mut found: Vec<(Xy, Xy, f64, f64)> = Vec::new();
        for &(t0, t1) in area.inside_spans(start, end).intervals() {
            if (t1 - t0) * len < MIN_SEGMENT_M {
                continue;
            }
            let p0 = xy(start.x + t0 * dx, start.y + t0 * dy);
            let p1 = xy(start.x + t1 * dx, start.y + t1 * dy);
            let (u0, u1) = (uv(p0).0, uv(p1).0);
            if u0 > u1 {
                found.push((p1, p0, u1, u0));
            } else {
                found.push((p0, p1, u0, u1));
            }
        }
        found.sort_by(|a, b| a.2.total_cmp(&b.2));
        if !found.is_empty() {
            let index = lines.len();
            lines.push(
                found
                    .into_iter()
                    .map(|(a, b, ua, ub)| Stretch {
                        line: index,
                        a,
                        b,
                        ua,
                        ub,
                    })
                    .collect(),
            );
        }
    }
    lines
}
