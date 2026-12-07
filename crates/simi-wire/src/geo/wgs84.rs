//! WGS84 and local NED (`dxsky_geo/wgs84.py`).

use super::linalg::{add, mat_vec, norm, scale, sub, transpose};
use super::{GeoError, Mat3, Vec3};

const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;
const WGS84_E2: f64 = WGS84_F * (2.0 - WGS84_F);
/// The drone accepts any finite height. Past this the ECEF sums lose every metre of precision (and
/// overflow near 1e154), and no aircraft flies there, so the GCS refuses it.
pub const MAX_ABS_HEIGHT_M: f64 = 1e6;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geodetic {
    lat_deg: f64,
    lon_deg: f64,
    h_m: f64,
}

impl Geodetic {
    pub fn new(lat_deg: f64, lon_deg: f64, h_m: f64) -> Result<Self, GeoError> {
        if !(lat_deg.is_finite() && lon_deg.is_finite() && h_m.is_finite()) {
            return Err(GeoError::NonFinite);
        }
        if !(-90.0..=90.0).contains(&lat_deg) {
            return Err(GeoError::LatitudeOutOfRange(lat_deg));
        }
        if !(-180.0..=180.0).contains(&lon_deg) {
            return Err(GeoError::LongitudeOutOfRange(lon_deg));
        }
        if !(-MAX_ABS_HEIGHT_M..=MAX_ABS_HEIGHT_M).contains(&h_m) {
            return Err(GeoError::HeightOutOfRange(h_m));
        }
        Ok(Self {
            lat_deg,
            lon_deg,
            h_m,
        })
    }

    pub fn lat_deg(self) -> f64 {
        self.lat_deg
    }

    pub fn lon_deg(self) -> f64 {
        self.lon_deg
    }

    pub fn h_m(self) -> f64 {
        self.h_m
    }
}

pub(super) fn geodetic_to_ecef(p: Geodetic) -> Vec3 {
    let lat = p.lat_deg.to_radians();
    let lon = p.lon_deg.to_radians();
    let (sl, cl) = lat.sin_cos();
    let n = WGS84_A / (1.0 - WGS84_E2 * sl * sl).sqrt();
    [
        (n + p.h_m) * cl * lon.cos(),
        (n + p.h_m) * cl * lon.sin(),
        (n * (1.0 - WGS84_E2) + p.h_m) * sl,
    ]
}

pub(super) fn ecef_to_geodetic(x: Vec3) -> Result<Geodetic, GeoError> {
    let [px, py, pz] = x;
    let p = px.hypot(py);
    let lon = if p > 0.0 { py.atan2(px) } else { 0.0 };
    let mut lat = pz.atan2(p * (1.0 - WGS84_E2));
    for _ in 0..30 {
        let (sl, cl) = lat.sin_cos();
        let root = (1.0 - WGS84_E2 * sl * sl).sqrt();
        let n = WGS84_A / root;
        // Valid at every latitude, the poles included: no division by cos(lat).
        let h = p * cl + pz * sl - WGS84_A * root;
        let new_lat = pz.atan2(p * (1.0 - WGS84_E2 * n / (n + h)));
        let converged = (new_lat - lat).abs() < 1e-15;
        lat = new_lat;
        if converged {
            break;
        }
    }
    let (sl, cl) = lat.sin_cos();
    let h = p * cl + pz * sl - WGS84_A * (1.0 - WGS84_E2 * sl * sl).sqrt();
    let mut lon_deg = lon.to_degrees();
    if lon_deg > 180.0 {
        lon_deg -= 360.0;
    }
    Geodetic::new(lat.to_degrees(), lon_deg, h)
}

pub(super) fn ecef_to_ned_rotation(lat_deg: f64, lon_deg: f64) -> Mat3 {
    let (sl, cl) = lat_deg.to_radians().sin_cos();
    let (so, co) = lon_deg.to_radians().sin_cos();
    [
        [-sl * co, -sl * so, cl],
        [-so, co, 0.0],
        [-cl * co, -cl * so, -sl],
    ]
}

pub(super) fn up_ecef(lat_deg: f64, lon_deg: f64) -> Vec3 {
    scale(ecef_to_ned_rotation(lat_deg, lon_deg)[2], -1.0)
}

/// Tangent plane at `origin`, converted exactly through ECEF (no flat-earth approximation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalNed {
    origin: Geodetic,
    pub(super) origin_ecef: Vec3,
    ecef_to_ned: Mat3,
    ned_to_ecef: Mat3,
}

impl LocalNed {
    pub fn new(origin: Geodetic) -> Self {
        let ecef_to_ned = ecef_to_ned_rotation(origin.lat_deg, origin.lon_deg);
        Self {
            origin,
            origin_ecef: geodetic_to_ecef(origin),
            ecef_to_ned,
            ned_to_ecef: transpose(ecef_to_ned),
        }
    }

    pub fn origin(&self) -> Geodetic {
        self.origin
    }

    pub fn to_ned(&self, p: Geodetic) -> Vec3 {
        mat_vec(self.ecef_to_ned, sub(geodetic_to_ecef(p), self.origin_ecef))
    }

    pub fn to_geodetic(&self, ned: Vec3) -> Result<Geodetic, GeoError> {
        ecef_to_geodetic(add(self.origin_ecef, mat_vec(self.ned_to_ecef, ned)))
    }

    pub(super) fn direction_to_ecef(&self, d_ned: Vec3) -> Vec3 {
        mat_vec(self.ned_to_ecef, d_ned)
    }
}

/// Line of sight a gimbal follows, not the geodesic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RangeBearing {
    pub horizontal_m: f64,
    pub slant_m: f64,
    pub bearing_deg: f64,
    pub elevation_deg: f64,
}

pub fn range_bearing(from: Geodetic, to: Geodetic) -> RangeBearing {
    let ned = LocalNed::new(from).to_ned(to);
    let horizontal = ned[0].hypot(ned[1]);
    let mut bearing = if horizontal > 0.0 {
        ned[1].atan2(ned[0]).to_degrees().rem_euclid(360.0)
    } else {
        0.0
    };
    if bearing >= 360.0 {
        bearing = 0.0;
    }
    RangeBearing {
        horizontal_m: horizontal,
        slant_m: norm(ned),
        bearing_deg: bearing,
        elevation_deg: (-ned[2]).atan2(horizontal).to_degrees(),
    }
}
