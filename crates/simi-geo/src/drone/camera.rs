//! Camera intrinsics, zoom and distortion (`dxsky_geo/camera.py`).

use super::linalg::unit;
use super::{GeoError, Vec3};

/// OpenCV `k1, k2, p1, p2` on normalized image coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Distortion {
    pub k1: f64,
    pub k2: f64,
    pub p1: f64,
    pub p2: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Intrinsics {
    width: u32,
    height: u32,
    fx: f64,
    fy: f64,
    cx: f64,
    cy: f64,
    distortion: Distortion,
}

impl Intrinsics {
    pub fn new(
        width: u32,
        height: u32,
        fx: f64,
        fy: f64,
        cx: f64,
        cy: f64,
        distortion: Distortion,
    ) -> Result<Self, GeoError> {
        let Distortion { k1, k2, p1, p2 } = distortion;
        let finite = [fx, fy, cx, cy, k1, k2, p1, p2]
            .iter()
            .all(|v| v.is_finite());
        if width == 0 || height == 0 || !finite || fx <= 0.0 || fy <= 0.0 {
            return Err(GeoError::InvalidIntrinsics);
        }
        Ok(Self {
            width,
            height,
            fx,
            fy,
            cx,
            cy,
            distortion,
        })
    }

    pub fn from_hfov(hfov_deg: f64, width: u32, height: u32) -> Result<Self, GeoError> {
        if !(0.0 < hfov_deg && hfov_deg < 180.0) {
            return Err(GeoError::FovOutOfRange(hfov_deg));
        }
        let (w, h) = (f64::from(width), f64::from(height));
        let f = w / (2.0 * (hfov_deg.to_radians() / 2.0).tan());
        Self::new(
            width,
            height,
            f,
            f,
            (w - 1.0) / 2.0,
            (h - 1.0) / 2.0,
            Distortion::default(),
        )
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fx(&self) -> f64 {
        self.fx
    }

    pub fn fy(&self) -> f64 {
        self.fy
    }

    pub fn cx(&self) -> f64 {
        self.cx
    }

    pub fn cy(&self) -> f64 {
        self.cy
    }

    pub fn distortion(&self) -> Distortion {
        self.distortion
    }

    fn has_distortion(&self) -> bool {
        self.distortion != Distortion::default()
    }

    pub(super) fn scaled_to(self, width: u32, height: u32) -> Result<Self, GeoError> {
        let sx = f64::from(width) / f64::from(self.width);
        let sy = f64::from(height) / f64::from(self.height);
        Self::new(
            width,
            height,
            self.fx * sx,
            self.fy * sy,
            (self.cx + 0.5) * sx - 0.5,
            (self.cy + 0.5) * sy - 0.5,
            self.distortion,
        )
    }

    fn with_focal(self, fx: f64, fy: f64) -> Result<Self, GeoError> {
        Self::new(
            self.width,
            self.height,
            fx,
            fy,
            self.cx,
            self.cy,
            self.distortion,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomEntry {
    pub zoom: f64,
    pub fx: f64,
    pub fy: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grade {
    Measured,
    FovOnly,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CameraModel {
    intrinsics: Intrinsics,
    grade: Grade,
    zoom_table: Vec<ZoomEntry>,
}

impl CameraModel {
    /// An empty `zoom_table` is a fixed lens.
    pub fn measured(intrinsics: Intrinsics, mut zoom_table: Vec<ZoomEntry>) -> Self {
        zoom_table.sort_by(|a, b| a.zoom.total_cmp(&b.zoom));
        Self {
            intrinsics,
            grade: Grade::Measured,
            zoom_table,
        }
    }

    pub fn fov_only(hfov_deg: f64, width: u32, height: u32) -> Result<Self, GeoError> {
        Ok(Self {
            intrinsics: Intrinsics::from_hfov(hfov_deg, width, height)?,
            grade: Grade::FovOnly,
            zoom_table: Vec::new(),
        })
    }

    pub fn grade(&self) -> Grade {
        self.grade
    }

    /// A zooming camera never assumes 1x for an unknown zoom.
    pub fn at_zoom(&self, zoom: Option<f64>) -> Result<Intrinsics, GeoError> {
        let (Some(lo), Some(hi)) = (self.zoom_table.first(), self.zoom_table.last()) else {
            return match zoom {
                Some(z) if z != 1.0 => Err(GeoError::FixedLensZoom(z)),
                _ => Ok(self.intrinsics),
            };
        };
        let Some(zoom) = zoom.filter(|z| z.is_finite()) else {
            return Err(GeoError::ZoomUnknown);
        };
        if zoom < lo.zoom - 1e-9 || zoom > hi.zoom + 1e-9 {
            return Err(GeoError::ZoomUnknown);
        }
        for pair in self.zoom_table.windows(2) {
            let [a, b] = [pair[0], pair[1]];
            if a.zoom <= zoom && zoom <= b.zoom {
                let t = if b.zoom == a.zoom {
                    0.0
                } else {
                    (zoom - a.zoom) / (b.zoom - a.zoom)
                };
                return self
                    .intrinsics
                    .with_focal(a.fx + t * (b.fx - a.fx), a.fy + t * (b.fy - a.fy));
            }
        }
        self.intrinsics.with_focal(lo.fx, lo.fy)
    }
}

pub fn normalized_to_pixel(nx: f64, ny: f64, width: u32, height: u32) -> (f64, f64) {
    (nx * f64::from(width) - 0.5, ny * f64::from(height) - 0.5)
}

pub fn distort(intr: &Intrinsics, x: f64, y: f64) -> (f64, f64) {
    let Distortion { k1, k2, p1, p2 } = intr.distortion;
    let r2 = x * x + y * y;
    let radial = 1.0 + k1 * r2 + k2 * r2 * r2;
    let xd = x * radial + 2.0 * p1 * x * y + p2 * (r2 + 2.0 * x * x);
    let yd = y * radial + p1 * (r2 + 2.0 * y * y) + 2.0 * p2 * x * y;
    (xd, yd)
}

/// Exact inverse of [`distort`] by Newton's method.
pub fn undistort(intr: &Intrinsics, xd: f64, yd: f64) -> Result<(f64, f64), GeoError> {
    if !intr.has_distortion() {
        return Ok((xd, yd));
    }
    let Distortion { k1, k2, p1, p2 } = intr.distortion;
    let (mut x, mut y) = (xd, yd);
    for _ in 0..50 {
        let (fx, fy) = distort(intr, x, y);
        let (ex, ey) = (fx - xd, fy - yd);
        if ex.abs() < 1e-14 && ey.abs() < 1e-14 {
            return Ok((x, y));
        }
        let r2 = x * x + y * y;
        let radial = 1.0 + k1 * r2 + k2 * r2 * r2;
        let g = k1 + 2.0 * k2 * r2;
        let j11 = radial + 2.0 * x * x * g + 2.0 * p1 * y + 6.0 * p2 * x;
        let j12 = 2.0 * x * y * g + 2.0 * p1 * x + 2.0 * p2 * y;
        let j21 = j12;
        let j22 = radial + 2.0 * y * y * g + 6.0 * p1 * y + 2.0 * p2 * x;
        let det = j11 * j22 - j12 * j21;
        if !det.is_finite() || det.abs() < 1e-12 {
            break;
        }
        x -= (j22 * ex - j12 * ey) / det;
        y -= (-j21 * ex + j11 * ey) / det;
    }
    let (fx, fy) = distort(intr, x, y);
    if (fx - xd).abs() < 1e-12 && (fy - yd).abs() < 1e-12 {
        return Ok((x, y));
    }
    Err(GeoError::DistortionDoesNotInvert)
}

pub(super) fn pixel_to_optical_ray(intr: &Intrinsics, u: f64, v: f64) -> Result<Vec3, GeoError> {
    let (x, y) = undistort(intr, (u - intr.cx) / intr.fx, (v - intr.cy) / intr.fy)?;
    unit([x, y, 1.0])
}

pub(super) fn optical_to_pixel(intr: &Intrinsics, d: Vec3) -> Option<(f64, f64)> {
    if d[2] <= 0.0 {
        return None;
    }
    let (xd, yd) = distort(intr, d[0] / d[2], d[1] / d[2]);
    Some((intr.fx * xd + intr.cx, intr.fy * yd + intr.cy))
}
