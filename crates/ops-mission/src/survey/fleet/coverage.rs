//! How many photos see each part of the area along the planned routes (old
//! `survey_photo_coverage.py`). A ground rectangle (nadir, landscape) sits at every trigger
//! point and grid samples count the photos they fall in. The first photo is one trigger distance
//! after the start, which counts the thinner case.

use super::geom::{Poly, Region, Xy, numpy_sum, xy};

pub(crate) const MIN_SEEN_ONCE: f64 = 0.999;
const MULTI_VIEW_COUNT: u32 = 5;
pub(crate) const MIN_MULTI_VIEW: f64 = 0.95;
const SAMPLE_STEP_M: f64 = 2.0;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PhotoCoverage {
    pub(crate) seen_once: f64,
    pub(crate) multi_view: f64,
    pub(crate) photos: u32,
    /// A sample standing for where the area is unseen, and where it has fewer than five views.
    pub(crate) unseen_at: Option<Xy>,
    pub(crate) thin_at: Option<Xy>,
}

impl PhotoCoverage {
    pub(crate) fn ok(&self) -> bool {
        self.seen_once >= MIN_SEEN_ONCE && self.multi_view >= MIN_MULTI_VIEW
    }

    pub(crate) fn swept(&self) -> bool {
        self.seen_once >= MIN_SEEN_ONCE
    }
}

/// The camera geometry the coverage counts with.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Footprint {
    pub(crate) trigger_distance_m: f64,
    pub(crate) across_m: f64,
    pub(crate) along_m: f64,
    pub(crate) ahead_m: f64,
    /// Video: a frame at every turn too.
    pub(crate) frame_at_turns: bool,
}

/// `numpy.arange(start, stop, step)`: NumPy steps by the difference of its first two values.
fn arange(start: f64, stop: f64, step: f64) -> Vec<f64> {
    let len = ((stop - start) / step).ceil();
    if len <= 0.0 {
        return Vec::new();
    }
    let delta = (start + step) - start;
    (0..len as usize)
        .map(|i| start + i as f64 * delta)
        .collect()
}

/// `numpy.searchsorted`: the first index whose value is not below (`right`: above) `v`.
fn searchsorted(values: &[f64], v: f64, right: bool) -> usize {
    values.partition_point(|&x| if right { x <= v } else { x < v })
}

pub(crate) fn photo_coverage(
    area: &Region,
    routes: &[&[Xy]],
    footprint: &Footprint,
) -> PhotoCoverage {
    let (minx, miny, maxx, maxy) = area.bounds();
    let xs = arange(minx, maxx, SAMPLE_STEP_M);
    let ys = arange(miny, maxy, SAMPLE_STEP_M);
    let (nx, ny) = (xs.len(), ys.len());
    let mut inside = vec![false; nx * ny];
    for (i, &y) in ys.iter().enumerate() {
        for (j, &x) in xs.iter().enumerate() {
            inside[i * nx + j] = area.contains(xy(x, y));
        }
    }
    let mut counts = vec![0u32; nx * ny];
    let mut photos = 0u32;
    let (half_along, half_across) = (footprint.along_m / 2.0, footprint.across_m / 2.0);
    let mut shoot = |px: f64, py: f64, ux: f64, uy: f64| {
        let (vx, vy) = (-uy, ux);
        let (x, y) = (px + footprint.ahead_m * ux, py + footprint.ahead_m * uy);
        let corners: Vec<Xy> = [(1.0, 1.0), (1.0, -1.0), (-1.0, -1.0), (-1.0, 1.0)]
            .iter()
            .map(|&(sa, sc)| {
                xy(
                    x + sa * half_along * ux + sc * half_across * vx,
                    y + sa * half_along * uy + sc * half_across * vy,
                )
            })
            .collect();
        let (cx0, cy0, cx1, cy1) = super::geom::bounds_of(corners.iter().copied());
        let (i0, i1) = (searchsorted(&ys, cy0, false), searchsorted(&ys, cy1, true));
        let (j0, j1) = (searchsorted(&xs, cx0, false), searchsorted(&xs, cx1, true));
        if i0 < i1 && j0 < j1 {
            let rect = Poly::simple(corners);
            for i in i0..i1 {
                for j in j0..j1 {
                    if rect.contains(xy(xs[j], ys[i])) {
                        counts[i * nx + j] += 1;
                    }
                }
            }
        }
        photos += 1;
    };
    for route in routes {
        let (mut walked, mut next_at) = (0.0, footprint.trigger_distance_m);
        for w in route.windows(2) {
            let (p0, p1) = (w[0], w[1]);
            let length = (p1.x - p0.x).hypot(p1.y - p0.y);
            if length == 0.0 {
                continue;
            }
            let (ux, uy) = ((p1.x - p0.x) / length, (p1.y - p0.y) / length);
            if footprint.frame_at_turns {
                shoot(p0.x, p0.y, ux, uy);
            }
            while next_at <= walked + length + 1e-9 {
                let t = (next_at - walked) / length;
                shoot(p0.x + t * (p1.x - p0.x), p0.y + t * (p1.y - p0.y), ux, uy);
                next_at += footprint.trigger_distance_m;
            }
            walked += length;
        }
    }
    let seen: Vec<u32> = (0..nx * ny)
        .filter(|&k| inside[k])
        .map(|k| counts[k])
        .collect();
    if seen.is_empty() {
        return PhotoCoverage {
            seen_once: 0.0,
            multi_view: 0.0,
            photos,
            unseen_at: None,
            thin_at: None,
        };
    }
    let size = seen.len() as f64;
    let share = |min: u32| seen.iter().filter(|&&c| c >= min).count() as f64 / size;
    let centre = |min: u32| {
        let short: Vec<Xy> = (0..nx * ny)
            .filter(|&k| inside[k] && counts[k] < min)
            .map(|k| xy(xs[k % nx], ys[k / nx]))
            .collect();
        centre_of(&short)
    };
    PhotoCoverage {
        seen_once: share(1),
        multi_view: share(MULTI_VIEW_COUNT),
        photos,
        unseen_at: centre(1),
        thin_at: centre(MULTI_VIEW_COUNT),
    }
}

/// The short sample nearest the short samples' mean: the mean of scattered gaps can be outside.
fn centre_of(short: &[Xy]) -> Option<Xy> {
    if short.is_empty() {
        return None;
    }
    let n = short.len() as f64;
    let mx = numpy_sum(&short.iter().map(|p| p.x).collect::<Vec<_>>()) / n;
    let my = numpy_sum(&short.iter().map(|p| p.y).collect::<Vec<_>>()) / n;
    let mut best = 0;
    let mut best_d = f64::INFINITY;
    for (k, p) in short.iter().enumerate() {
        let d = (p.x - mx) * (p.x - mx) + (p.y - my) * (p.y - my);
        if d < best_d {
            best_d = d;
            best = k;
        }
    }
    Some(short[best])
}
