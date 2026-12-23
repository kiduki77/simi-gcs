//! The `PreviewSfm` stage's sparse points on the quality map. The model is fitted to the photos'
//! recorded positions with a similarity (Horn's closed form), so its points land in cells; each
//! point's depth uncertainty comes from its widest pair of observing cameras.

use std::collections::HashMap;

use simi_geo::drone::LocalNed;
use simi_geo::{LonLat, Utmk, to_utmk};

use crate::colmap::{SparseModel, rotation};
use crate::geometry::{Grid, Vec3, angle_deg, norm, sub};
use crate::tables::SfmWeights;

/// Observations of one point that the baseline search looks at.
const MAX_TRACK: usize = 16;

pub(crate) struct Similarity {
    scale: f64,
    r: [[f64; 3]; 3],
    t: Vec3,
    pub rms_m: f64,
}

impl Similarity {
    pub fn apply(&self, x: Vec3) -> Vec3 {
        let r = &self.r;
        [0, 1, 2]
            .map(|i| self.scale * (r[i][0] * x[0] + r[i][1] * x[1] + r[i][2] * x[2]) + self.t[i])
    }
}

/// The similarity taking model points onto site points, `None` for fewer than three pairs or a
/// layout that leaves the rotation open (all on one line).
pub(crate) fn align(pairs: &[(Vec3, Vec3)]) -> Option<Similarity> {
    if pairs.len() < 3 {
        return None;
    }
    let n = pairs.len() as f64;
    let mean = |pick: fn(&(Vec3, Vec3)) -> Vec3| {
        let sum = pairs
            .iter()
            .map(pick)
            .fold([0.0; 3], |a, v| [a[0] + v[0], a[1] + v[1], a[2] + v[2]]);
        sum.map(|v| v / n)
    };
    let (cm, cp) = (mean(|p| p.0), mean(|p| p.1));
    let mut s = [[0.0; 3]; 3];
    let (mut aa, mut bb) = (0.0, 0.0);
    for (m, p) in pairs {
        let (a, b) = (sub(*m, cm), sub(*p, cp));
        for j in 0..3 {
            for k in 0..3 {
                s[j][k] += a[j] * b[k];
            }
        }
        aa += norm(a).powi(2);
        bb += norm(b).powi(2);
    }
    if aa <= f64::EPSILON || bb <= f64::EPSILON {
        return None;
    }
    let [[sxx, sxy, sxz], [syx, syy, syz], [szx, szy, szz]] = s;
    let horn = [
        [sxx + syy + szz, syz - szy, szx - sxz, sxy - syx],
        [syz - szy, sxx - syy - szz, sxy + syx, szx + sxz],
        [szx - sxz, sxy + syx, -sxx + syy - szz, syz + szy],
        [sxy - syx, szx + sxz, syz + szy, -sxx - syy + szz],
    ];
    let (values, vectors) = jacobi(horn);
    let mut order = [0, 1, 2, 3];
    order.sort_by(|&i, &j| values[j].total_cmp(&values[i]));
    let (top, next) = (values[order[0]], values[order[1]]);
    if top - next <= 1e-9 * top.abs().max(1e-300) {
        return None;
    }
    let q = [0, 1, 2, 3].map(|k| vectors[k][order[0]]);
    let scale = (bb / aa).sqrt();
    let r = rotation(q);
    let rcm = [0, 1, 2].map(|i| r[i][0] * cm[0] + r[i][1] * cm[1] + r[i][2] * cm[2]);
    let t = [0, 1, 2].map(|i| cp[i] - scale * rcm[i]);
    let mut fit = Similarity {
        scale,
        r,
        t,
        rms_m: 0.0,
    };
    let sq: f64 = pairs
        .iter()
        .map(|(m, p)| norm(sub(fit.apply(*m), *p)).powi(2))
        .sum();
    fit.rms_m = (sq / n).sqrt();
    Some(fit)
}

/// Eigenvalues and eigenvectors (as columns) of a symmetric 4×4 matrix, cyclic Jacobi.
fn jacobi(mut a: [[f64; 4]; 4]) -> ([f64; 4], [[f64; 4]; 4]) {
    let mut v = [[0.0; 4]; 4];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..64 {
        let off: f64 = (0..4)
            .flat_map(|p| (p + 1..4).map(move |q| (p, q)))
            .map(|(p, q)| a[p][q] * a[p][q])
            .sum();
        if off < 1e-30 {
            break;
        }
        for p in 0..4 {
            for q in p + 1..4 {
                if a[p][q] == 0.0 {
                    continue;
                }
                let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for row in &mut a {
                    let (kp, kq) = (row[p], row[q]);
                    row[p] = c * kp - s * kq;
                    row[q] = s * kp + c * kq;
                }
                for k in 0..4 {
                    let (pk, qk) = (a[p][k], a[q][k]);
                    a[p][k] = c * pk - s * qk;
                    a[q][k] = s * pk + c * qk;
                }
                for row in &mut v {
                    let (kp, kq) = (row[p], row[q]);
                    row[p] = c * kp - s * kq;
                    row[q] = s * kp + c * kq;
                }
            }
        }
    }
    ([a[0][0], a[1][1], a[2][2], a[3][3]], v)
}

/// One sparse point on the site plane.
pub(crate) struct Placed {
    at: Utmk,
    error_px: f64,
    sigma_m: Option<f64>,
}

pub(crate) fn place(
    model: &SparseModel,
    fit: &Similarity,
    frame: &LocalNed,
    weights: &SfmWeights,
) -> Vec<Placed> {
    let focal: HashMap<u32, f64> = model.cameras.iter().map(|c| (c.id, c.focal_px())).collect();
    let cameras: HashMap<u32, (Vec3, f64)> = model
        .images
        .iter()
        .map(|i| {
            let f = focal.get(&i.camera_id).copied().unwrap_or(f64::NAN);
            (i.id, (fit.apply(i.centre()), f))
        })
        .collect();
    model
        .points
        .iter()
        .filter_map(|point| {
            let x = fit.apply(point.xyz);
            let g = frame.to_geodetic(x).ok()?;
            let mut seen: Vec<(Vec3, f64)> = Vec::new();
            for id in &point.track {
                if seen.len() == MAX_TRACK {
                    break;
                }
                if let Some(&cam) = cameras.get(id)
                    && !seen.iter().any(|s| s.0 == cam.0)
                {
                    seen.push(cam);
                }
            }
            let sigma_px = point.error_px.max(weights.min_sigma_px);
            Some(Placed {
                at: to_utmk(LonLat {
                    lon: g.lon_deg(),
                    lat: g.lat_deg(),
                }),
                error_px: point.error_px,
                sigma_m: depth_sigma(x, &seen, sigma_px),
            })
        })
        .collect()
}

/// `D² σ / (f B)` for the pair of cameras that sees `x` at the widest angle.
fn depth_sigma(x: Vec3, cameras: &[(Vec3, f64)], sigma_px: f64) -> Option<f64> {
    let mut best: Option<(f64, f64)> = None;
    for (i, a) in cameras.iter().enumerate() {
        for b in &cameras[i + 1..] {
            let (ra, rb) = (sub(a.0, x), sub(b.0, x));
            let angle = angle_deg(ra, rb);
            let baseline = norm(sub(a.0, b.0));
            let depth = (norm(ra) + norm(rb)) / 2.0;
            let f = (a.1 + b.1) / 2.0;
            let sigma = depth * depth * sigma_px / (f * baseline);
            if baseline > 0.0 && sigma.is_finite() && best.is_none_or(|(widest, _)| angle > widest)
            {
                best = Some((angle, sigma));
            }
        }
    }
    best.map(|(_, sigma)| sigma)
}

/// What the sparse points near one cell say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PointStats {
    pub count: u32,
    pub reproj_px: Option<f64>,
    pub sigma_m: Option<f64>,
}

/// Per cell of `grid`, the points within `radius_m` of its centre.
pub(crate) fn cell_stats(grid: &Grid, points: &[Placed], radius_m: f64) -> Vec<PointStats> {
    let spec = grid.spec;
    let mut slots: Vec<Vec<usize>> = vec![Vec::new(); (spec.cols * spec.rows) as usize];
    for (i, p) in points.iter().enumerate() {
        if let Some((col, row)) = grid.slot(p.at) {
            slots[(row * spec.cols + col) as usize].push(i);
        }
    }
    let reach = (radius_m / spec.cell_m).ceil() as i64;
    grid.cells
        .iter()
        .map(|cell| {
            let mut near = Vec::new();
            for row in i64::from(cell.row) - reach..=i64::from(cell.row) + reach {
                for col in i64::from(cell.col) - reach..=i64::from(cell.col) + reach {
                    if !(0..i64::from(spec.cols)).contains(&col)
                        || !(0..i64::from(spec.rows)).contains(&row)
                    {
                        continue;
                    }
                    for &i in &slots[(row * i64::from(spec.cols) + col) as usize] {
                        let p = &points[i];
                        if (p.at.x - cell.plane.x).hypot(p.at.y - cell.plane.y) <= radius_m {
                            near.push(p);
                        }
                    }
                }
            }
            let count = near.len() as u32;
            let reproj_px = (count > 0)
                .then(|| near.iter().map(|p| p.error_px).sum::<f64>() / f64::from(count));
            let mut sigmas: Vec<f64> = near.iter().filter_map(|p| p.sigma_m).collect();
            sigmas.sort_by(f64::total_cmp);
            PointStats {
                count,
                reproj_px,
                sigma_m: sigmas.get(sigmas.len() / 2).copied(),
            }
        })
        .collect()
}
