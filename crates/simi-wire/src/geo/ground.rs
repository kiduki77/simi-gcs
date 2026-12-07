//! The ground a ray meets (`dxsky_geo/ground.py`).

use super::linalg::{add, dot, scale};
use super::wgs84::{Geodetic, LocalNed, ecef_to_geodetic, up_ecef};
use super::{GeoError, Vec3};

// Farther than this the ray counts as grazing and has no intersection.
pub(super) const MAX_RANGE_M: f64 = 50_000.0;

/// `flat_home`: a level surface at `height_m` that follows the ellipsoid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelGround {
    height_m: f64,
    sigma_m: f64,
}

impl LevelGround {
    /// `sigma_m` may be infinite.
    pub fn new(height_m: f64, sigma_m: f64) -> Result<Self, GeoError> {
        if !height_m.is_finite() || sigma_m.is_nan() || sigma_m < 0.0 {
            return Err(GeoError::InvalidGround);
        }
        Ok(Self { height_m, sigma_m })
    }

    pub fn height_m(&self) -> f64 {
        self.height_m
    }

    pub fn sigma_m(&self) -> f64 {
        self.sigma_m
    }
}

/// `None` when the ray does not descend, starts below the surface, or grazes past `MAX_RANGE_M`.
pub(super) fn intersect_level(
    origin: Geodetic,
    direction_ned: Vec3,
    height_m: f64,
) -> Result<Option<Geodetic>, GeoError> {
    let above = origin.h_m() - height_m;
    if above <= 0.0 || direction_ned[2] <= 0.0 {
        return Ok(None);
    }
    let frame = LocalNed::new(origin);
    let o = frame.origin_ecef;
    let d = frame.direction_to_ecef(direction_ned);
    let mut t = above / direction_ned[2];
    for _ in 0..50 {
        if !(0.0 < t && t <= MAX_RANGE_M) {
            return Ok(None);
        }
        let p = ecef_to_geodetic(add(o, scale(d, t)))?;
        let err = p.h_m() - height_m;
        if err.abs() < 1e-6 {
            return Ok(Some(p));
        }
        let rate = dot(up_ecef(p.lat_deg(), p.lon_deg()), d);
        if rate >= 0.0 {
            return Ok(None);
        }
        t -= err / rate;
    }
    Ok(None)
}
