//! Reinspection flights against the sortie they refill, and the shape of a reshoot flight.
//!
//! Each reinspection flight is judged whole by the same engine; here its covered cells move onto
//! the original grid, the strip a position offset could fake is cut off, and the seam with ground
//! covered otherwise is marked. A reshoot zone grows by the position error and becomes a rectangle
//! along the survey lines, wide enough for one line and long enough for overlapping photos.

use std::collections::HashMap;

use super::geometry::{LocalMetricFrame, M_PER_DEG, PrincipalAxisGrid, Window, Xy};
use super::ledger::AreaCells;

pub const RESHOOT_MARGIN_M: f64 = 5.0;
pub const RESHOOT_SIMPLIFY_M: f64 = 1.0;
pub const BATTERY_RESERVE_PCT: f64 = 25.0;

/// What one reinspection flight covered, on its own grid.
#[derive(Debug, Clone)]
pub struct FlightCover {
    pub grid: PrincipalAxisGrid,
    pub frame: LocalMetricFrame,
    pub inside: Vec<bool>,
    pub covered: Vec<bool>,
    /// How far the two flights may sit apart.
    pub margin_m: f64,
}

/// In the area's window: the reshoot cells still open, and the filled cells on a seam.
#[derive(Debug, Clone, PartialEq)]
pub struct AreaClosure {
    pub remaining: Vec<bool>,
    pub seam: Vec<bool>,
}

/// Per cell of `window` on `grid` (the whole grid without one), the value of the `source` cell
/// under its centre; `fill` off the source grid.
pub fn carried<T: Copy>(
    values: &[T],
    source: &PrincipalAxisGrid,
    source_frame: &LocalMetricFrame,
    grid: &PrincipalAxisGrid,
    frame: &LocalMetricFrame,
    window: Option<&Window>,
    fill: T,
) -> Vec<T> {
    let whole = Window {
        rows: 0..grid.ny,
        cols: 0..grid.nx,
    };
    let window = window.unwrap_or(&whole);
    let source_cos = source_frame.lat.to_radians().cos();
    let scale = source_cos / frame.lat.to_radians().cos();
    let shift_x = (frame.lon - source_frame.lon) * source_cos * M_PER_DEG;
    let shift_y = (frame.lat - source_frame.lat) * M_PER_DEG;
    grid.centres(window)
        .into_iter()
        .map(|[x, y]| {
            let (u, v) = source.to_uv(shift_x + x * scale, shift_y + y);
            let col = ((u - source.u0) / source.resolution_m).floor();
            let row = ((v - source.v0) / source.resolution_m).floor();
            if row >= 0.0 && row < source.ny as f64 && col >= 0.0 && col < source.nx as f64 {
                values[row as usize * source.nx + col as usize]
            } else {
                fill
            }
        })
        .collect()
}

/// Per flight, the covered cells less those within its margin of ground that neither it, the
/// original flight nor another reinspection flight judged: the two flights may sit that far
/// apart. Where the filled cells meet ground covered otherwise lies a seam.
pub fn close_area(
    area: &AreaCells,
    grid: &PrincipalAxisGrid,
    frame: &LocalMetricFrame,
    others: &[bool],
    flights: &[FlightCover],
) -> AreaClosure {
    let resolution = grid.resolution_m;
    let margin = flights.iter().map(|f| f.margin_m).fold(0.0, f64::max);
    let pad = (margin / resolution).ceil() as usize + 1;
    let window = Window {
        rows: area.window.rows.start.saturating_sub(pad)..(area.window.rows.end + pad).min(grid.ny),
        cols: area.window.cols.start.saturating_sub(pad)..(area.window.cols.end + pad).min(grid.nx),
    };
    let (w, h) = (window.width(), window.rows.len());
    let good: Vec<bool> = window
        .rows
        .clone()
        .flat_map(|r| window.cols.clone().map(move |c| (r, c)))
        .map(|(r, c)| others[r * grid.nx + c])
        .collect();
    let insides: Vec<Vec<bool>> = flights
        .iter()
        .map(|f| {
            carried(
                &f.inside,
                &f.grid,
                &f.frame,
                grid,
                frame,
                Some(&window),
                false,
            )
        })
        .collect();
    let covers: Vec<Vec<bool>> = flights
        .iter()
        .map(|f| {
            carried(
                &f.covered,
                &f.grid,
                &f.frame,
                grid,
                frame,
                Some(&window),
                false,
            )
        })
        .collect();
    let covering: Vec<usize> = (0..good.len())
        .map(|k| covers.iter().filter(|c| c[k]).count())
        .collect();
    let mut filled = vec![false; good.len()];
    let mut seam = near(&good, w, h, margin, resolution, false);
    for ((flight, inside), covered) in flights.iter().zip(&insides).zip(&covers) {
        let rest: Vec<bool> = (0..good.len())
            .map(|k| covering[k] - usize::from(covered[k]) > 0)
            .collect();
        let open: Vec<bool> = (0..good.len())
            .map(|k| !(inside[k] || good[k] || rest[k]))
            .collect();
        let cut = near(&open, w, h, flight.margin_m, resolution, true);
        let others_cover: Vec<bool> = (0..good.len()).map(|k| rest[k] && !covered[k]).collect();
        let by_others = near(&others_cover, w, h, margin, resolution, false);
        for k in 0..good.len() {
            filled[k] |= covered[k] && !cut[k];
            seam[k] |= covered[k] && !rest[k] && by_others[k];
        }
    }
    let (dr, dc) = (
        area.window.rows.start - window.rows.start,
        area.window.cols.start - window.cols.start,
    );
    let aw = area.window.width();
    let at = |k: usize| (k / aw + dr) * w + k % aw + dc;
    AreaClosure {
        remaining: area
            .cells
            .iter()
            .enumerate()
            .map(|(k, &on)| on && !filled[at(k)])
            .collect(),
        seam: area
            .cells
            .iter()
            .enumerate()
            .map(|(k, &on)| on && filled[at(k)] && seam[at(k)])
            .collect(),
    }
}

/// Cells within `margin_m` of a set cell (cell centres, Euclidean, OpenCV's precise distance in
/// single precision). Off the window counts as set when `beyond`.
fn near(
    cells: &[bool],
    w: usize,
    h: usize,
    margin_m: f64,
    resolution_m: f64,
    beyond: bool,
) -> Vec<bool> {
    let (pw, ph) = (w + 2, h + 2);
    let set = |r: usize, c: usize| {
        if r == 0 || c == 0 || r == ph - 1 || c == pw - 1 {
            beyond
        } else {
            cells[(r - 1) * w + c - 1]
        }
    };
    let any = (0..ph).any(|r| (0..pw).any(|c| set(r, c)));
    if !any {
        return vec![false; w * h];
    }
    let squared = squared_distances(pw, ph, set);
    let limit = (margin_m + resolution_m / 2.0) as f32;
    let res = resolution_m as f32;
    (1..=h)
        .flat_map(|r| (1..=w).map(move |c| (r, c)))
        .map(|(r, c)| ((squared[r * pw + c] as f64).sqrt() as f32) * res <= limit)
        .collect()
}

/// Exact squared distance to the nearest set cell (Felzenszwalb and Huttenlocher).
fn squared_distances(w: usize, h: usize, set: impl Fn(usize, usize) -> bool) -> Vec<i64> {
    const FAR: i64 = i64::MAX / 4;
    let mut column = vec![FAR; w * h];
    for c in 0..w {
        let mut last: Option<usize> = None;
        for r in 0..h {
            if set(r, c) {
                last = Some(r);
            }
            if let Some(l) = last {
                column[r * w + c] = ((r - l) as i64).pow(2);
            }
        }
        let mut next: Option<usize> = None;
        for r in (0..h).rev() {
            if set(r, c) {
                next = Some(r);
            }
            if let Some(n) = next {
                column[r * w + c] = column[r * w + c].min(((n - r) as i64).pow(2));
            }
        }
    }
    let mut out = vec![FAR; w * h];
    let mut hull: Vec<usize> = Vec::with_capacity(w);
    let mut starts: Vec<f64> = Vec::with_capacity(w + 1);
    for r in 0..h {
        let f = |q: usize| column[r * w + q];
        hull.clear();
        starts.clear();
        for q in 0..w {
            if f(q) >= FAR {
                continue;
            }
            loop {
                let Some(&p) = hull.last() else {
                    hull.push(q);
                    starts.push(f64::NEG_INFINITY);
                    break;
                };
                let s = ((f(q) + (q * q) as i64) - (f(p) + (p * p) as i64)) as f64
                    / (2.0 * (q as f64 - p as f64));
                if s <= *starts.last().unwrap() {
                    hull.pop();
                    starts.pop();
                    continue;
                }
                hull.push(q);
                starts.push(s);
                break;
            }
        }
        if hull.is_empty() {
            continue;
        }
        let mut k = 0;
        for q in 0..w {
            while k + 1 < hull.len() && starts[k + 1] < q as f64 {
                k += 1;
            }
            let p = hull[k];
            out[r * w + q] = (q as i64 - p as i64).pow(2) + f(p);
        }
    }
    out
}

/// The survey a reshoot flies: line direction (clockwise from north), spacing, and how far past
/// the cells to fly along the lines.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurveyLines {
    pub angle_deg: f64,
    pub spacing_m: f64,
    pub along_pad_m: f64,
}

/// The cells grown by `margin_m`, one ring per separate piece (lon, lat, open), the widest first.
/// Each piece becomes the rectangle along the survey lines that holds it, at least one line wide
/// and padded along the lines.
///
/// The grown cells are rectangles along the grid axes (a mitre buffer of cell edges), so their
/// union is read on the grid of their edges: pieces are edge-connected blocks of that grid, and a
/// piece's extremes in any direction lie on its block corners.
pub fn reshoot_rings(
    grid: &PrincipalAxisGrid,
    window: &Window,
    cells: &[bool],
    frame: &LocalMetricFrame,
    margin_m: f64,
    lines: SurveyLines,
) -> Vec<Vec<(f64, f64)>> {
    let res = grid.resolution_m;
    let width = window.width().max(1);
    let mut rects: Vec<[f64; 4]> = Vec::new();
    for (r, row) in cells.chunks(width).enumerate() {
        let mut c = 0;
        while c < row.len() {
            if !row[c] {
                c += 1;
                continue;
            }
            let start = c;
            while c < row.len() && row[c] {
                c += 1;
            }
            rects.push([
                grid.u0 + (window.cols.start + start) as f64 * res - margin_m,
                grid.u0 + (window.cols.start + c) as f64 * res + margin_m,
                grid.v0 + (window.rows.start + r) as f64 * res - margin_m,
                grid.v0 + (window.rows.start + r + 1) as f64 * res + margin_m,
            ]);
        }
    }
    let breaks = |lo: usize, hi: usize| {
        let mut b: Vec<f64> = rects.iter().flat_map(|r| [r[lo], r[hi]]).collect();
        b.sort_by(f64::total_cmp);
        b.dedup();
        b
    };
    let (us, vs) = (breaks(0, 1), breaks(2, 3));
    let (nu, nv) = (us.len().saturating_sub(1), vs.len().saturating_sub(1));
    let at = |b: &[f64], x: f64| b.partition_point(|&y| y < x);
    let mut covered = vec![false; nu * nv];
    for r in &rects {
        for j in at(&vs, r[2])..at(&vs, r[3]) {
            for i in at(&us, r[0])..at(&us, r[1]) {
                covered[j * nu + i] = true;
            }
        }
    }
    let mut seen = vec![false; covered.len()];
    let mut pieces: Vec<(f64, Vec<Xy>)> = Vec::new();
    for first in 0..covered.len() {
        if !covered[first] || seen[first] {
            continue;
        }
        seen[first] = true;
        let mut stack = vec![first];
        let mut members = Vec::new();
        let mut area = 0.0;
        while let Some(k) = stack.pop() {
            members.push(k);
            let (i, j) = (k % nu, k / nu);
            area += (us[i + 1] - us[i]) * (vs[j + 1] - vs[j]);
            let mut push = |n: usize| {
                if covered[n] && !seen[n] {
                    seen[n] = true;
                    stack.push(n);
                }
            };
            if i > 0 {
                push(k - 1);
            }
            if i + 1 < nu {
                push(k + 1);
            }
            if j > 0 {
                push(k - nu);
            }
            if j + 1 < nv {
                push(k + nu);
            }
        }
        let shell: Vec<Xy> = outline(&members, &covered, nu, nv)
            .into_iter()
            .map(|(i, j)| grid.to_xy(us[i], vs[j]))
            .collect();
        pieces.push((area, simplify_ring(&shell, RESHOOT_SIMPLIFY_M)));
    }
    pieces.sort_by(|a, b| b.0.total_cmp(&a.0));
    pieces
        .iter()
        .map(|(_, shell)| {
            flyable(shell, lines)
                .into_iter()
                .map(|[x, y]| frame.lonlat(x, y))
                .collect()
        })
        .collect()
}

/// The outer boundary of edge-connected blocks as block corner indices, clockwise, corners only.
fn outline(members: &[usize], covered: &[bool], nu: usize, nv: usize) -> Vec<(usize, usize)> {
    let on = |i: isize, j: isize| {
        i >= 0
            && j >= 0
            && (i as usize) < nu
            && (j as usize) < nv
            && covered[j as usize * nu + i as usize]
    };
    let mut next: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
    for &k in members {
        let (i, j) = (k % nu, k / nu);
        let (ii, jj) = (i as isize, j as isize);
        let mut edge = |a: (usize, usize), b: (usize, usize)| next.entry(a).or_default().push(b);
        if !on(ii, jj - 1) {
            edge((i + 1, j), (i, j));
        }
        if !on(ii, jj + 1) {
            edge((i, j + 1), (i + 1, j + 1));
        }
        if !on(ii - 1, jj) {
            edge((i, j), (i, j + 1));
        }
        if !on(ii + 1, jj) {
            edge((i + 1, j + 1), (i + 1, j));
        }
    }
    let mut rings: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut starts: Vec<(usize, usize)> = next.keys().copied().collect();
    starts.sort_unstable();
    for start in starts {
        while next.get(&start).is_some_and(|n| !n.is_empty()) {
            let mut ring = vec![start];
            let mut at = start;
            while let Some(b) = next.get_mut(&at).and_then(Vec::pop) {
                if b == start {
                    break;
                }
                ring.push(b);
                at = b;
            }
            rings.push(ring);
        }
    }
    let signed = |ring: &[(usize, usize)]| -> f64 {
        let n = ring.len();
        (0..n)
            .map(|k| {
                let (a, b) = (ring[k], ring[(k + 1) % n]);
                a.0 as f64 * b.1 as f64 - b.0 as f64 * a.1 as f64
            })
            .sum::<f64>()
    };
    let shell = rings
        .into_iter()
        .max_by(|a, b| signed(a).abs().total_cmp(&signed(b).abs()))
        .unwrap_or_default();
    let n = shell.len();
    (0..n)
        .filter(|&k| {
            let (a, b, c) = (shell[(k + n - 1) % n], shell[k], shell[(k + 1) % n]);
            !((a.0 == b.0 && b.0 == c.0) || (a.1 == b.1 && b.1 == c.1))
        })
        .map(|k| shell[k])
        .collect()
}

/// GEOS `TopologyPreservingSimplifier` on one clockwise ring (open), the way shapely's
/// `simplify` runs it on a buffered union: Douglas-Peucker from the vertex furthest west (then
/// north), then the ring's end point when its neighbours' chord passes within the tolerance.
fn simplify_ring(shell: &[Xy], tolerance: f64) -> Vec<Xy> {
    let n = shell.len();
    if n < 4 {
        return shell.to_vec();
    }
    let start = (0..n)
        .min_by(|&a, &b| {
            shell[a][0]
                .total_cmp(&shell[b][0])
                .then(shell[b][1].total_cmp(&shell[a][1]))
        })
        .unwrap_or(0);
    let pts: Vec<Xy> = (0..=n).map(|k| shell[(start + k) % n]).collect();
    let mut kept: Vec<(usize, usize)> = Vec::new();
    simplify_section(&pts, 0, n, 0, tolerance, &mut kept);
    let mut out: Vec<Xy> = kept.iter().map(|&(i, _)| pts[i]).collect();
    if out.len() + 1 > 4 {
        let (last, first) = (kept[kept.len() - 1], kept[0]);
        if point_to_segment(pts[first.0], pts[last.0], pts[first.1]) <= tolerance {
            out.remove(0);
        }
    }
    out
}

fn simplify_section(
    pts: &[Xy],
    i: usize,
    j: usize,
    depth: usize,
    tolerance: f64,
    kept: &mut Vec<(usize, usize)>,
) {
    let depth = depth + 1;
    if i + 1 == j {
        kept.push((i, j));
        return;
    }
    let result_size = if kept.is_empty() { 0 } else { kept.len() + 1 };
    let mut valid = !(result_size < 4 && depth + 1 < 4);
    let (mut far, mut far_distance) = (i, -1.0);
    for k in i + 1..j {
        let d = point_to_segment(pts[k], pts[i], pts[j]);
        if d > far_distance {
            far_distance = d;
            far = k;
        }
    }
    if far_distance > tolerance {
        valid = false;
    }
    if valid {
        kept.push((i, j));
        return;
    }
    simplify_section(pts, i, far, depth, tolerance, kept);
    simplify_section(pts, far, j, depth, tolerance, kept);
}

/// GEOS `Distance::pointToSegment`.
fn point_to_segment(p: Xy, a: Xy, b: Xy) -> f64 {
    if a == b {
        return (p[0] - a[0]).hypot(p[1] - a[1]);
    }
    let len2 = (b[0] - a[0]) * (b[0] - a[0]) + (b[1] - a[1]) * (b[1] - a[1]);
    let r = ((p[0] - a[0]) * (b[0] - a[0]) + (p[1] - a[1]) * (b[1] - a[1])) / len2;
    if r <= 0.0 {
        return (p[0] - a[0]).hypot(p[1] - a[1]);
    }
    if r >= 1.0 {
        return (p[0] - b[0]).hypot(p[1] - b[1]);
    }
    let s = ((a[1] - p[1]) * (b[0] - a[0]) - (a[0] - p[0]) * (b[1] - a[1])) / len2;
    s.abs() * len2.sqrt()
}

fn flyable(shell: &[Xy], lines: SurveyLines) -> [Xy; 4] {
    let theta = lines.angle_deg.to_radians();
    let (sin_t, cos_t) = (theta.sin(), theta.cos());
    let us = shell.iter().map(|[x, y]| x * sin_t + y * cos_t);
    let vs = shell.iter().map(|[x, y]| x * cos_t - y * sin_t);
    let (u_min, u_max) = us.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), u| {
        (a.min(u), b.max(u))
    });
    let (v_min, v_max) = vs.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
        (a.min(v), b.max(v))
    });
    let v_mid = (v_min + v_max) / 2.0;
    let half_v = (v_max - v_min).max(lines.spacing_m) / 2.0;
    let (u_lo, u_hi) = (u_min - lines.along_pad_m, u_max + lines.along_pad_m);
    [
        (u_lo, v_mid - half_v),
        (u_hi, v_mid - half_v),
        (u_hi, v_mid + half_v),
        (u_lo, v_mid + half_v),
    ]
    .map(|(u, v)| [u * sin_t + v * cos_t, u * cos_t - v * sin_t])
}

/// Batteries for a flight, keeping the reserve.
pub fn battery_count(minutes: f64, pct_per_min: f64) -> u32 {
    ((minutes * pct_per_min / (100.0 - BATTERY_RESERVE_PCT)).ceil() as u32).max(1)
}
