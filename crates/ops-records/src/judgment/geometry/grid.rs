//! The cell grid turned along the judgment area's long side, with caps on the cell count and on
//! the cells visited per photo. Laid along the axes, a diagonal corridor would take tens of
//! millions of cells.
//!
//! Cell (row, col) has its centre at `(u0 + (col + 0.5) res, v0 + (row + 0.5) res)` in the
//! (u, v) frame; turned by `angle_rad` that is frame metres (x east, y north). A cell is inside a
//! polygon when its centre is, by the rule and arithmetic of GDAL 3.12's polygon rasterizer, so a
//! cell here is the cell the old engine judged.

use std::ops::Range;

use super::Xy;
use super::hull;
use super::region::{Polygon, Region, circle, ring_area};

pub const MIN_RESOLUTION_M: f64 = 0.5;
/// About 40 B a cell, so about 160 MB.
pub const MAX_CELLS: usize = 4_000_000;
pub const CELL_VISIT_BUDGET: f64 = 9_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrincipalAxisGrid {
    pub angle_rad: f64,
    pub u0: f64,
    pub v0: f64,
    pub resolution_m: f64,
    pub nx: usize,
    pub ny: usize,
}

/// Rows and columns of a part of the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub rows: Range<usize>,
    pub cols: Range<usize>,
}

impl Window {
    pub fn width(&self) -> usize {
        self.cols.len()
    }

    pub fn len(&self) -> usize {
        self.rows.len() * self.cols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Per cell, how many polygons cover it, and how many cells the counting looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counts {
    /// Row-major, `ny` rows of `nx`.
    pub cells: Vec<u16>,
    pub visits: usize,
}

impl PrincipalAxisGrid {
    pub fn cell_total(&self) -> usize {
        self.nx * self.ny
    }

    pub fn cell_m2(&self) -> f64 {
        self.resolution_m * self.resolution_m
    }

    /// The frame metres of the window's cell centres, row-major in the window.
    pub fn centres(&self, window: &Window) -> Vec<Xy> {
        let mut out = Vec::with_capacity(window.len());
        for row in window.rows.clone() {
            for col in window.cols.clone() {
                out.push(self.centre(row as f64, col as f64));
            }
        }
        out
    }

    pub fn to_uv(&self, x: f64, y: f64) -> (f64, f64) {
        let (c, s) = (self.angle_rad.cos(), self.angle_rad.sin());
        (c * x + s * y, -s * x + c * y)
    }

    pub fn to_xy(&self, u: f64, v: f64) -> Xy {
        let (c, s) = (self.angle_rad.cos(), self.angle_rad.sin());
        [c * u - s * v, s * u + c * v]
    }

    /// The frame metres of a cell centre. Fractional rows and columns are fine.
    pub fn centre(&self, row: f64, col: f64) -> Xy {
        self.to_xy(
            self.u0 + (col + 0.5) * self.resolution_m,
            self.v0 + (row + 0.5) * self.resolution_m,
        )
    }

    /// `(row, col)` of the cell holding the point, `None` off the grid.
    pub fn cell_of(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        let (u, v) = self.to_uv(x, y);
        let col = ((u - self.u0) / self.resolution_m).floor();
        let row = ((v - self.v0) / self.resolution_m).floor();
        let inside = (0.0..self.ny as f64).contains(&row) && (0.0..self.nx as f64).contains(&col);
        inside.then_some((row as usize, col as usize))
    }

    /// The cells whose centres fall in the (u, v) box of the points. `None` off the grid.
    pub fn window_of(&self, points: impl IntoIterator<Item = Xy>) -> Option<Window> {
        let (mut umin, mut umax, mut vmin, mut vmax) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        for [x, y] in points {
            let (u, v) = self.to_uv(x, y);
            (umin, umax, vmin, vmax) = (umin.min(u), umax.max(u), vmin.min(v), vmax.max(v));
        }
        let res = self.resolution_m;
        let first = |min: f64, origin: f64| (((min - origin) / res - 0.5).ceil()).max(0.0);
        let stop = |max: f64, origin: f64, n: usize| {
            (((max - origin) / res - 0.5).floor() + 1.0).min(n as f64)
        };
        let (c0, c1) = (first(umin, self.u0), stop(umax, self.u0, self.nx));
        let (r0, r1) = (first(vmin, self.v0), stop(vmax, self.v0, self.ny));
        if c0 >= c1 || r0 >= r1 {
            return None;
        }
        Some(Window {
            rows: r0 as usize..r1 as usize,
            cols: c0 as usize..c1 as usize,
        })
    }

    /// Row-major cells whose centre is inside the region.
    pub fn mask(&self, region: &Region) -> Vec<bool> {
        let mut out = vec![false; self.cell_total()];
        for polygon in &region.parts {
            self.rasterize(polygon, 0, 0, self.nx, self.ny, &mut out);
        }
        out
    }

    /// The polygon's (u, v) box window, and the cells of that window whose centre is inside it.
    pub fn window_mask(&self, polygon: &Polygon) -> Option<(Window, Vec<bool>)> {
        let window = self.window_of(polygon.exterior.iter().copied())?;
        let mut local = vec![false; window.len()];
        self.rasterize(
            polygon,
            window.rows.start,
            window.cols.start,
            window.width(),
            window.rows.len(),
            &mut local,
        );
        Some((window, local))
    }

    /// For each cell, the number of polygons whose window mask holds it.
    pub fn count<'a>(&self, polygons: impl IntoIterator<Item = &'a Polygon>) -> Counts {
        let mut counts = Counts {
            cells: vec![0; self.cell_total()],
            visits: 0,
        };
        for polygon in polygons {
            let Some((window, local)) = self.window_mask(polygon) else {
                continue;
            };
            counts.visits += local.len();
            for (k, inside) in local.into_iter().enumerate() {
                if inside {
                    let row = window.rows.start + k / window.width();
                    let col = window.cols.start + k % window.width();
                    let cell = &mut counts.cells[row * self.nx + col];
                    *cell = cell.wrapping_add(1);
                }
            }
        }
        counts
    }

    /// GDAL's filled polygon rasterizer (`GDALdllImageFilledPolygon`, no all-touched) over a
    /// `width` x `height` window whose top left cell is (`r0`, `c0`).
    fn rasterize(
        &self,
        polygon: &Polygon,
        r0: usize,
        c0: usize,
        width: usize,
        height: usize,
        out: &mut [bool],
    ) {
        let inv = inverse_geotransform(self.geotransform(r0, c0));
        // GDAL turns every ring clockwise before the transform, so a horizontal edge on a scan
        // line burns at the bottom of a shell and not at its top.
        let parts: Vec<Vec<Xy>> = polygon
            .rings()
            .map(|ring| {
                let pixel = ring.iter().map(|&[x, y]| {
                    [
                        inv[0] + x * inv[1] + y * inv[2],
                        inv[3] + x * inv[4] + y * inv[5],
                    ]
                });
                if ring_area(ring) < 0.0 {
                    pixel.collect()
                } else {
                    pixel.rev().collect()
                }
            })
            .collect();
        let points = || parts.iter().flatten();
        let Some(first) = points().next() else {
            return;
        };
        let (mut dminy, mut dmaxy) = (first[1], first[1]);
        for p in points().skip(1) {
            if p[1] < dminy {
                dminy = p[1];
            } else if p[1] > dmaxy {
                dmaxy = p[1];
            }
        }
        let miny = dminy.max(0.0) as i64;
        let maxy = dmaxy.min(height as f64 - 1.0) as i64;
        let maxx = width as i64 - 1;
        let mut burn = |y: i64, start: i64, end: i64| {
            let (start, end) = (start.max(0), end.min(maxx));
            if start > end {
                return;
            }
            let row = y as usize * width;
            out[row + start as usize..=row + end as usize].fill(true);
        };
        let mut ints: Vec<i64> = Vec::new();
        for y in miny..=maxy {
            let dy = y as f64 + 0.5;
            ints.clear();
            for ring in &parts {
                for i in 0..ring.len() {
                    let (p1, p2) = (ring[(i + ring.len() - 1) % ring.len()], ring[i]);
                    let (mut dy1, mut dy2) = (p1[1], p2[1]);
                    if (dy1 < dy && dy2 < dy) || (dy1 > dy && dy2 > dy) {
                        continue;
                    }
                    let (dx1, dx2);
                    if dy1 < dy2 {
                        (dx1, dx2) = (p1[0], p2[0]);
                    } else if dy1 > dy2 {
                        std::mem::swap(&mut dy1, &mut dy2);
                        (dx1, dx2) = (p2[0], p1[0]);
                    } else {
                        // A horizontal edge on the scan line, right to left, is filled on its own.
                        if p1[0] > p2[0] {
                            let x1 = (p2[0] + 0.5).floor();
                            let x2 = (p1[0] + 0.5).floor();
                            if x1 > maxx as f64 || x2 <= 0.0 {
                                continue;
                            }
                            let x1 = x1.max(0.0) as i64;
                            let x2 = x2.min(width as f64) as i64;
                            burn(y, x1, x2 - 1);
                        }
                        continue;
                    }
                    if dy < dy2 && dy >= dy1 {
                        let intersect = ((dy - dy1) * (dx2 - dx1) / (dy2 - dy1) + dx1)
                            .clamp(f64::from(i32::MIN), f64::from(i32::MAX));
                        ints.push((intersect + 0.5).floor() as i64);
                    }
                }
            }
            ints.sort_unstable();
            for &[start, stop] in ints.as_chunks::<2>().0 {
                if start <= maxx && stop > 0 {
                    burn(y, start, stop - 1);
                }
            }
        }
    }

    /// GDAL order `(x0, a, b, y0, d, e)` of the affine transform of a window starting at
    /// (`r0`, `c0`): x = x0 + a col + b row, y = y0 + d col + e row.
    pub(super) fn geotransform(&self, r0: usize, c0: usize) -> [f64; 6] {
        let (c, s, res) = (
            self.angle_rad.cos(),
            self.angle_rad.sin(),
            self.resolution_m,
        );
        let (u, v) = (self.u0 + c0 as f64 * res, self.v0 + r0 as f64 * res);
        [
            c * u - s * v,
            res * c,
            -res * s,
            s * u + c * v,
            res * s,
            res * c,
        ]
    }
}

/// GDAL `GDALInvGeoTransform`.
fn inverse_geotransform(gt: [f64; 6]) -> [f64; 6] {
    if gt[2] == 0.0 && gt[4] == 0.0 && gt[1] != 0.0 && gt[5] != 0.0 {
        return [
            -gt[0] / gt[1],
            1.0 / gt[1],
            0.0,
            -gt[3] / gt[5],
            0.0,
            1.0 / gt[5],
        ];
    }
    let det = gt[1] * gt[5] - gt[2] * gt[4];
    let inv_det = 1.0 / det;
    [
        (gt[2] * gt[3] - gt[0] * gt[5]) * inv_det,
        gt[5] * inv_det,
        -gt[2] * inv_det,
        (-gt[1] * gt[3] + gt[0] * gt[4]) * inv_det,
        -gt[4] * inv_det,
        gt[1] * inv_det,
    ]
}

/// The grid over `area`: resolution `max(0.5 m, sqrt(box area / MAX_CELLS), sqrt(visited area /
/// CELL_VISIT_BUDGET))` along the principal axis, padded by `margin_m` of cells on every side so
/// a photo at the area's edge keeps all the cells it saw. Padding cells share the grid.
///
/// # Panics
///
/// On an empty area, as the old engine raised.
pub fn grid_along(area: &Region, visit_m2_total: f64, margin_m: f64) -> PrincipalAxisGrid {
    assert!(!area.is_empty(), "a grid needs an area");
    let points: Vec<Xy> = area.points().collect();
    let angle = hull::principal_angle(&points);
    let probe = PrincipalAxisGrid {
        angle_rad: angle,
        u0: 0.0,
        v0: 0.0,
        resolution_m: 1.0,
        nx: 1,
        ny: 1,
    };
    let (mut u0, mut v0, mut u1, mut v1) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for [x, y] in outline(&points) {
        let (u, v) = probe.to_uv(x, y);
        (u0, v0, u1, v1) = (u0.min(u), v0.min(v), u1.max(u), v1.max(v));
    }
    let bbox_m2 = ((u1 - u0 + 2.0 * margin_m) * (v1 - v0 + 2.0 * margin_m)).max(1.0);
    let mut resolution = MIN_RESOLUTION_M
        .max((bbox_m2 / MAX_CELLS as f64).sqrt())
        .max((visit_m2_total / CELL_VISIT_BUDGET).sqrt());
    loop {
        let pad = (margin_m / resolution).ceil() as usize;
        let nx = (((u1 - u0) / resolution).ceil() as usize).max(1) + 2 * pad;
        let ny = (((v1 - v0) / resolution).ceil() as usize).max(1) + 2 * pad;
        if nx * ny <= MAX_CELLS {
            return PrincipalAxisGrid {
                angle_rad: angle,
                u0: u0 - pad as f64 * resolution,
                v0: v0 - pad as f64 * resolution,
                resolution_m: resolution,
                nx,
                ny,
            };
        }
        // Rounding up added a row and went over the cap.
        resolution *= 1.01;
    }
}

/// The convex hull ring of the points. An area with no extent stands for itself grown by half
/// a metre (the old engine buffered the degenerate hull by `MIN_RESOLUTION_M`).
fn outline(points: &[Xy]) -> Vec<Xy> {
    match hull::convex_hull_ring(points) {
        Some(ring) => ring,
        None => points
            .iter()
            .flat_map(|&p| circle(p, MIN_RESOLUTION_M).exterior)
            .collect(),
    }
}

/// The area (m²) of the box around the points on axes turned by `angle_rad`. It sizes the cell
/// visits before the grid is laid.
pub fn window_m2(angle_rad: f64, points: &[Xy]) -> f64 {
    let (c, s) = (angle_rad.cos(), angle_rad.sin());
    let (mut umin, mut umax, mut vmin, mut vmax) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for &[x, y] in points {
        let (u, v) = (c * x + s * y, -s * x + c * y);
        (umin, umax, vmin, vmax) = (umin.min(u), umax.max(u), vmin.min(v), vmax.max(v));
    }
    (umax - umin) * (vmax - vmin)
}

/// The long-side direction of the area's minimum-area rectangle (radians from +x,
/// counter-clockwise). Plan lines run along the long side.
pub fn principal_angle(area: &Region) -> f64 {
    hull::principal_angle(&area.points().collect::<Vec<_>>())
}
