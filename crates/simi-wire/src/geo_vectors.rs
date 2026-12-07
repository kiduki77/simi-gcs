//! Pixel to ground and ground to gimbal geometry, ported from the drone's `dxsky_geo` so both ends
//! agree number for number (`vectors/vectors-geo.json`).
//!
//! Conventions: WGS84 for exchange, local NED for computation, vehicle FRD with `q_body_to_ned` as a
//! Hamilton `[w, x, y, z]` quaternion. Gimbal angles follow MAVLink (degrees, pitch up +, yaw right +,
//! ZYX). Camera optical frame is x right, y down, z forward. Pixels follow OpenCV (centres on
//! integers); contract coordinates are `0..1` from the top-left edge. Heights stay in the caller's
//! datum.

use std::fmt;
use std::str::FromStr;

pub type Vec3 = [f64; 3];
/// Row-major. `R_a_to_b` maps a vector in frame a to frame b.
pub type Mat3 = [[f64; 3]; 3];
/// Hamilton `[w, x, y, z]`.
pub type Quat = [f64; 4];

#[derive(Debug, Clone, PartialEq)]
pub enum GeoError {
    NonFinite,
    LatitudeOutOfRange(f64),
    LongitudeOutOfRange(f64),
    NotUnitQuaternion {
        norm: f64,
    },
    ZeroVector,
    UnknownFrame(String),
    InvalidIntrinsics,
    FovOutOfRange(f64),
    /// The camera zooms and this frame's zoom is missing or outside the calibrated table.
    ZoomUnknown,
    FixedLensZoom(f64),
    DistortionDoesNotInvert,
    InvalidGround,
    TargetAtCamera,
}

impl fmt::Display for GeoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite => f.write_str("coordinates must be finite"),
            Self::LatitudeOutOfRange(lat) => write!(f, "latitude {lat} outside [-90, 90]"),
            Self::LongitudeOutOfRange(lon) => write!(f, "longitude {lon} outside [-180, 180]"),
            Self::NotUnitQuaternion { norm } => write!(f, "not a unit quaternion (norm {norm:.6})"),
            Self::ZeroVector => f.write_str("cannot normalise a zero or non-finite vector"),
            Self::UnknownFrame(value) => {
                write!(
                    f,
                    "unknown gimbal frame {value:?}: expected body, earth or mixed"
                )
            }
            Self::InvalidIntrinsics => f.write_str(
                "intrinsics need a positive size, finite values and positive focal lengths",
            ),
            Self::FovOutOfRange(hfov) => {
                write!(f, "horizontal field of view {hfov} outside (0, 180)")
            }
            Self::ZoomUnknown => {
                f.write_str("the zoom of this frame is unknown to the camera model")
            }
            Self::FixedLensZoom(zoom) => {
                write!(
                    f,
                    "a fixed-lens camera has no zoom other than 1 (got {zoom})"
                )
            }
            Self::DistortionDoesNotInvert => {
                f.write_str("distortion model does not invert at this pixel")
            }
            Self::InvalidGround => f.write_str("ground height must be finite and sigma >= 0"),
            Self::TargetAtCamera => f.write_str("target is at the camera"),
        }
    }
}

impl std::error::Error for GeoError {}

const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
const ZERO: Vec3 = [0.0, 0.0, 0.0];
// A unit quaternion this far off is a wrong value, not lost bits, so it is refused, not normalised.
const QUAT_NORM_TOLERANCE: f64 = 1e-3;

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: Vec3, k: f64) -> Vec3 {
    [a[0] * k, a[1] * k, a[2] * k]
}

fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: Vec3) -> f64 {
    dot(a, a).sqrt()
}

fn unit(a: Vec3) -> Result<Vec3, GeoError> {
    let n = norm(a);
    if !(n.is_finite() && n > 0.0) {
        return Err(GeoError::ZeroVector);
    }
    Ok([a[0] / n, a[1] / n, a[2] / n])
}

pub fn mat_vec(m: Mat3, v: Vec3) -> Vec3 {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

fn transpose(m: Mat3) -> Mat3 {
    [
        [m[0][0], m[1][0], m[2][0]],
        [m[0][1], m[1][1], m[2][1]],
        [m[0][2], m[1][2], m[2][2]],
    ]
}

fn mat_mul(a: Mat3, b: Mat3) -> Mat3 {
    let bt = transpose(b);
    a.map(|row| [dot(row, bt[0]), dot(row, bt[1]), dot(row, bt[2])])
}

pub fn quat_to_mat(q: Quat) -> Mat3 {
    let [w, x, y, z] = q;
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

fn rot_y(a: f64) -> Mat3 {
    let (s, c) = a.sin_cos();
    [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]]
}

fn rot_z(a: f64) -> Mat3 {
    let (s, c) = a.sin_cos();
    [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]
}

fn small_rotation(v: Vec3) -> Mat3 {
    let theta = norm(v);
    if theta < 1e-300 {
        return IDENTITY;
    }
    let [kx, ky, kz] = [v[0] / theta, v[1] / theta, v[2] / theta];
    let (s, c) = theta.sin_cos();
    let t = 1.0 - c;
    [
        [c + kx * kx * t, kx * ky * t - kz * s, kx * kz * t + ky * s],
        [ky * kx * t + kz * s, c + ky * ky * t, ky * kz * t - kx * s],
        [kz * kx * t - ky * s, kz * ky * t + kx * s, c + kz * kz * t],
    ]
}

fn wrap_deg(value: f64) -> f64 {
    let wrapped = (value + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 { 180.0 } else { wrapped }
}

/// Python's `max(lo, min(hi, x))`, which keeps `hi` for a NaN `x` where `f64::clamp` would not.
fn clamp_like_python(x: f64, lo: f64, hi: f64) -> f64 {
    let capped = if x < hi { x } else { hi };
    if capped > lo { capped } else { lo }
}

/// Python's `max(x, 0.0)`, which keeps a NaN where `f64::max` would return 0.
fn nonneg(x: f64) -> f64 {
    if x < 0.0 { 0.0 } else { x }
}

/// Eigenvalues (major, minor) and the major axis angle in `[0, pi)` of `[[a, b], [b, c]]`.
fn sym2_eigen(a: f64, b: f64, c: f64) -> (f64, f64, f64) {
    let mean = 0.5 * (a + c);
    let diff = 0.5 * (a - c);
    let r = diff.hypot(b);
    let mut angle = 0.5 * (2.0 * b).atan2(a - c);
    if angle < 0.0 {
        angle += std::f64::consts::PI;
    }
    (mean + r, mean - r, angle)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitQuat(Quat);

impl UnitQuat {
    pub const IDENTITY: Self = Self([1.0, 0.0, 0.0, 0.0]);

    pub fn new(q: Quat) -> Result<Self, GeoError> {
        if !q.iter().all(|c| c.is_finite()) {
            return Err(GeoError::NonFinite);
        }
        let [w, x, y, z] = q;
        let n = (w * w + x * x + y * y + z * z).sqrt();
        if (n - 1.0).abs() > QUAT_NORM_TOLERANCE {
            return Err(GeoError::NotUnitQuaternion { norm: n });
        }
        Ok(Self([w / n, x / n, y / n, z / n]))
    }

    pub fn wxyz(self) -> Quat {
        self.0
    }

    pub fn to_mat(self) -> Mat3 {
        quat_to_mat(self.0)
    }
}

const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;
const WGS84_E2: f64 = WGS84_F * (2.0 - WGS84_F);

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

fn geodetic_to_ecef(p: Geodetic) -> Vec3 {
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

fn ecef_to_geodetic(x: Vec3) -> Result<Geodetic, GeoError> {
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

fn ecef_to_ned_rotation(lat_deg: f64, lon_deg: f64) -> Mat3 {
    let (sl, cl) = lat_deg.to_radians().sin_cos();
    let (so, co) = lon_deg.to_radians().sin_cos();
    [
        [-sl * co, -sl * so, cl],
        [-so, co, 0.0],
        [-cl * co, -cl * so, -sl],
    ]
}

fn up_ecef(lat_deg: f64, lon_deg: f64) -> Vec3 {
    scale(ecef_to_ned_rotation(lat_deg, lon_deg)[2], -1.0)
}

/// Tangent plane at `origin`, converted exactly through ECEF (no flat-earth approximation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalNed {
    origin: Geodetic,
    origin_ecef: Vec3,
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

    fn direction_to_ecef(&self, d_ned: Vec3) -> Vec3 {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GimbalFrame {
    Body,
    Earth,
    Mixed,
}

impl FromStr for GimbalFrame {
    type Err = GeoError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "body" => Ok(Self::Body),
            "earth" => Ok(Self::Earth),
            "mixed" => Ok(Self::Mixed),
            other => Err(GeoError::UnknownFrame(other.to_owned())),
        }
    }
}

/// Optical z to FRD x, x to y, y to z.
pub const OPTICAL_TO_FRD: Mat3 = [[0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

fn vehicle_yaw_rad(r_body_to_ned: Mat3) -> f64 {
    r_body_to_ned[1][0].atan2(r_body_to_ned[0][0])
}

/// body: `R_body->NED R_base R_gimbal R_mount OPT`; earth starts at `R_gimbal`; mixed starts at
/// `Rz(vehicle yaw)`.
pub fn optical_to_ned(
    r_body_to_ned: Mat3,
    r_gimbal: Mat3,
    frame: GimbalFrame,
    r_mount: Mat3,
    r_base: Mat3,
) -> Mat3 {
    let gimbal_to_ned = match frame {
        GimbalFrame::Body => mat_mul(mat_mul(r_body_to_ned, r_base), r_gimbal),
        GimbalFrame::Earth => r_gimbal,
        GimbalFrame::Mixed => mat_mul(rot_z(vehicle_yaw_rad(r_body_to_ned)), r_gimbal),
    };
    mat_mul(mat_mul(gimbal_to_ned, r_mount), OPTICAL_TO_FRD)
}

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

    fn scaled_to(self, width: u32, height: u32) -> Result<Self, GeoError> {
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

fn pixel_to_optical_ray(intr: &Intrinsics, u: f64, v: f64) -> Result<Vec3, GeoError> {
    let (x, y) = undistort(intr, (u - intr.cx) / intr.fx, (v - intr.cy) / intr.fy)?;
    unit([x, y, 1.0])
}

fn optical_to_pixel(intr: &Intrinsics, d: Vec3) -> Option<(f64, f64)> {
    if d[2] <= 0.0 {
        return None;
    }
    let (xd, yd) = distort(intr, d[0] / d[2], d[1] / d[2]);
    Some((intr.fx * xd + intr.cx, intr.fy * yd + intr.cy))
}

// Farther than this the ray counts as grazing and has no intersection.
const MAX_RANGE_M: f64 = 50_000.0;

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
fn intersect_level(
    origin: Geodetic,
    direction_ned: Vec3,
    height_m: f64,
) -> Result<Option<Geodetic>, GeoError> {
    let above = origin.h_m - height_m;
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
        let err = p.h_m - height_m;
        if err.abs() < 1e-6 {
            return Ok(Some(p));
        }
        let rate = dot(up_ecef(p.lat_deg, p.lon_deg), d);
        if rate >= 0.0 {
            return Ok(None);
        }
        t -= err / rate;
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VehicleState {
    pub position: Geodetic,
    pub q_body_to_ned: UnitQuat,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GimbalState {
    pub q: UnitQuat,
    pub frame: GimbalFrame,
}

/// `mount_q` is camera to gimbal; `base_q` is gimbal base to body and applies only to the body chain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mounting {
    pub lever_arm_body_m: Vec3,
    pub mount_q: UnitQuat,
    pub base_q: UnitQuat,
}

impl Default for Mounting {
    fn default() -> Self {
        Self {
            lever_arm_body_m: ZERO,
            mount_q: UnitQuat::IDENTITY,
            base_q: UnitQuat::IDENTITY,
        }
    }
}

/// Everything that places the camera at one instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Platform {
    pub vehicle: VehicleState,
    pub gimbal: GimbalState,
    pub mounting: Mounting,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ray {
    pub origin: Geodetic,
    pub direction_ned: Vec3,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraPose {
    /// NED at the camera position.
    pub frame: LocalNed,
    pub r_optical_to_ned: Mat3,
}

impl CameraPose {
    pub fn project(&self, intr: &Intrinsics, point: Geodetic) -> Option<(f64, f64)> {
        let d_opt = mat_vec(transpose(self.r_optical_to_ned), self.frame.to_ned(point));
        optical_to_pixel(intr, d_opt)
    }
}

fn camera_origin(vehicle: &VehicleState, mounting: &Mounting) -> Result<Geodetic, GeoError> {
    let arm = mat_vec(vehicle.q_body_to_ned.to_mat(), mounting.lever_arm_body_m);
    if arm == ZERO {
        return Ok(vehicle.position);
    }
    LocalNed::new(vehicle.position).to_geodetic(arm)
}

pub fn camera_pose(platform: &Platform) -> Result<CameraPose, GeoError> {
    let Platform {
        vehicle,
        gimbal,
        mounting,
    } = platform;
    let r_optical_to_ned = optical_to_ned(
        vehicle.q_body_to_ned.to_mat(),
        gimbal.q.to_mat(),
        gimbal.frame,
        mounting.mount_q.to_mat(),
        mounting.base_q.to_mat(),
    );
    Ok(CameraPose {
        frame: LocalNed::new(camera_origin(vehicle, mounting)?),
        r_optical_to_ned,
    })
}

const YAW_LIMIT_DEG: f64 = 180.0;
const PITCH_LIMIT_DEG: f64 = 90.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointingSolution {
    pub yaw_deg: f64,
    pub pitch_deg: f64,
    /// The boresight cannot reach the target with roll 0, or the angles were clamped to the limits.
    pub out_of_range: bool,
}

/// Gimbal angles that put `target` on the optical axis, roll fixed at 0. earth yaw is from true north,
/// mixed yaw from the vehicle heading, body angles relative to the vehicle.
pub fn point_at(
    vehicle: &VehicleState,
    target: Geodetic,
    frame: GimbalFrame,
    mounting: &Mounting,
) -> Result<PointingSolution, GeoError> {
    let origin = camera_origin(vehicle, mounting)?;
    let los_ned = LocalNed::new(origin).to_ned(target);
    if norm(los_ned) < 1e-6 {
        return Err(GeoError::TargetAtCamera);
    }
    let los = unit(los_ned)?;
    let r_b2n = vehicle.q_body_to_ned.to_mat();
    let v = match frame {
        GimbalFrame::Body => mat_vec(transpose(mat_mul(r_b2n, mounting.base_q.to_mat())), los),
        GimbalFrame::Earth => los,
        GimbalFrame::Mixed => mat_vec(transpose(rot_z(vehicle_yaw_rad(r_b2n))), los),
    };
    let axis = mat_vec(
        mounting.mount_q.to_mat(),
        mat_vec(OPTICAL_TO_FRD, [0.0, 0.0, 1.0]),
    );
    let (yaw, pitch, reachable) = solve_boresight(axis, v);
    let wanted_yaw = wrap_deg(yaw.to_degrees());
    let wanted_pitch = pitch.to_degrees();
    let yaw_deg = clamp_like_python(wanted_yaw, -YAW_LIMIT_DEG, YAW_LIMIT_DEG);
    let pitch_deg = clamp_like_python(wanted_pitch, -PITCH_LIMIT_DEG, PITCH_LIMIT_DEG);
    Ok(PointingSolution {
        yaw_deg,
        pitch_deg,
        out_of_range: !reachable
            || (yaw_deg - wanted_yaw).abs() > 1e-9
            || (pitch_deg - wanted_pitch).abs() > 1e-9,
    })
}

/// With roll 0 a sideways-tilted boresight cannot reach a cone around zenith and nadir; there it
/// returns the nearest pitch and `reachable = false`.
fn solve_boresight(axis: Vec3, v: Vec3) -> (f64, f64, bool) {
    let [ax, _, az] = axis;
    let horizontal = v[0].hypot(v[1]);
    let pitch0 = (-v[2]).atan2(horizontal);
    if (ax - 1.0).abs() < 1e-15 {
        let yaw = if horizontal > 1e-12 {
            v[1].atan2(v[0])
        } else {
            0.0
        };
        return (yaw, pitch0, true);
    }
    let r = ax.hypot(az);
    let phi = ax.atan2(az);
    let reachable = v[2].abs() <= r + 1e-12;
    let c = clamp_like_python(v[2] / r, -1.0, 1.0);
    let miss = |p: f64| wrap_deg((p - pitch0).to_degrees()).abs();
    let (first, second) = (c.acos() - phi, -c.acos() - phi);
    let pitch = if miss(second) < miss(first) {
        second
    } else {
        first
    };
    let pitch = wrap_deg(pitch.to_degrees()).to_radians();
    let w = mat_vec(rot_y(pitch), axis);
    if horizontal < 1e-12 && w[0].hypot(w[1]) < 1e-12 {
        return (0.0, pitch, reachable);
    }
    (v[1].atan2(v[0]) - w[1].atan2(w[0]), pitch, reachable)
}

const DEFAULT_MIN_DEPRESSION_DEG: f64 = 10.0;
const FOV_ONLY_PRINCIPAL_POINT_FRACTION: f64 = 0.02;
const FOV_ONLY_RADIAL_BOUND: f64 = 0.05;
// Central-difference step as a fraction of each sigma.
const STEP: f64 = 1e-2;

/// One-sigma random errors and systematic bounds. Bounds add linearly to the random part, not in
/// quadrature.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErrorBudget {
    pub vehicle_attitude_sigma_rad: Vec3,
    pub gimbal_attitude_sigma_rad: Vec3,
    pub horizontal_sigma_m: f64,
    pub vertical_sigma_m: f64,
    pub time_sigma_s: f64,
    pub velocity_ned_mps: Vec3,
    pub angular_rate_ned_rps: Vec3,
    pub mount_sigma_rad: Vec3,
    pub lever_arm_sigma_m: Vec3,
    pub pixel_sigma_px: f64,
    pub mount_bound_rad: f64,
    pub lever_arm_bound_m: f64,
    /// `None` takes the grade's default: 2% of the larger image side for fov_only, else 0.
    pub principal_point_bound_px: Option<f64>,
    /// `None` takes the grade's default: 0.05 for fov_only, else 0.
    pub radial_distortion_bound: Option<f64>,
    pub min_depression_deg: f64,
}

impl Default for ErrorBudget {
    fn default() -> Self {
        Self {
            vehicle_attitude_sigma_rad: ZERO,
            gimbal_attitude_sigma_rad: ZERO,
            horizontal_sigma_m: 0.0,
            vertical_sigma_m: 0.0,
            time_sigma_s: 0.0,
            velocity_ned_mps: ZERO,
            angular_rate_ned_rps: ZERO,
            mount_sigma_rad: ZERO,
            lever_arm_sigma_m: ZERO,
            pixel_sigma_px: 0.0,
            mount_bound_rad: 0.0,
            lever_arm_bound_m: 0.0,
            principal_point_bound_px: None,
            radial_distortion_bound: None,
            min_depression_deg: DEFAULT_MIN_DEPRESSION_DEG,
        }
    }
}

/// A point in the contract's `0..1` image coordinates, top-left edge origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImagePoint {
    pub nx: f64,
    pub ny: f64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomSource {
    VehicleAttitude,
    GimbalAttitude,
    Position,
    Time,
    Mount,
    LeverArm,
    Pixel,
    Ground,
}

impl RandomSource {
    pub const fn name(self) -> &'static str {
        match self {
            Self::VehicleAttitude => "vehicle_attitude",
            Self::GimbalAttitude => "gimbal_attitude",
            Self::Position => "position",
            Self::Time => "time",
            Self::Mount => "mount",
            Self::LeverArm => "lever_arm",
            Self::Pixel => "pixel",
            Self::Ground => "ground",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystematicSource {
    Mount,
    LeverArm,
    PrincipalPoint,
    Distortion,
}

impl SystematicSource {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mount => "mount",
            Self::LeverArm => "lever_arm",
            Self::PrincipalPoint => "principal_point",
            Self::Distortion => "distortion",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RandomTerm {
    pub source: RandomSource,
    /// `[NN, NE, EE]`, m².
    pub cov_ne: [f64; 3],
    pub sigma_d_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystematicTerm {
    pub source: SystematicSource,
    pub horizontal_m: f64,
    pub vertical_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ellipse {
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    /// Clockwise from true north, `[0, 180)`.
    pub major_azimuth_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearingOnlyReason {
    LowDepression,
    NoIntersection,
}

impl BearingOnlyReason {
    pub const fn name(self) -> &'static str {
        match self {
            Self::LowDepression => "low_depression",
            Self::NoIntersection => "no_intersection",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PositionFix {
    pub point: Geodetic,
    pub slant_range_m: f64,
    /// `[NN, NE, EE]`, m².
    pub cov_ne: [f64; 3],
    pub sigma_d_m: f64,
    pub ellipse95: Ellipse,
    pub random_terms: Vec<RandomTerm>,
    pub systematic_terms: Vec<SystematicTerm>,
}

impl PositionFix {
    pub fn systematic_horizontal_m(&self) -> f64 {
        self.systematic_terms
            .iter()
            .fold(0.0, |sum, t| sum + t.horizontal_m)
    }

    pub fn systematic_vertical_m(&self) -> f64 {
        self.systematic_terms
            .iter()
            .fold(0.0, |sum, t| sum + t.vertical_m)
    }

    /// First of the largest, as Python's `max`.
    pub fn dominant_random(&self) -> Option<RandomSource> {
        let key = |t: &RandomTerm| t.cov_ne[0] + t.cov_ne[2];
        first_max(&self.random_terms, key).map(|t| t.source)
    }

    pub fn dominant_systematic(&self) -> Option<SystematicSource> {
        first_max(&self.systematic_terms, |t| t.horizontal_m).map(|t| t.source)
    }
}

fn first_max<T>(items: &[T], key: impl Fn(&T) -> f64) -> Option<&T> {
    let (first, rest) = items.split_first()?;
    Some(rest.iter().fold(
        first,
        |best, item| {
            if key(item) > key(best) { item } else { best }
        },
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The ray is reported without a point.
    BearingOnly(BearingOnlyReason),
    Position(PositionFix),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Localization {
    pub ray: Ray,
    pub bearing_deg: f64,
    pub depression_deg: f64,
    pub outcome: Outcome,
}

impl Localization {
    /// `(h_acc, v_acc)` in metres for `CAMERA_TRACKING_GEO_STATUS`. `None` means do not send: an
    /// unknown accuracy is never reported as 0.
    pub fn geo_status_accuracy(&self) -> Option<(f64, f64)> {
        let Outcome::Position(fix) = &self.outcome else {
            return None;
        };
        let [nn, ne, ee] = fix.cov_ne;
        let (major, _, _) = sym2_eigen(nn, ne, ee);
        let h = nonneg(major).sqrt() + fix.systematic_horizontal_m();
        let v = fix.sigma_d_m + fix.systematic_vertical_m();
        (h.is_finite() && v.is_finite()).then_some((h, v))
    }
}

/// One perturbation of every input the chain reads. Each error component is a unit `Delta` scaled by
/// the probe step.
#[derive(Debug, Clone, Copy, Default)]
struct Delta {
    att: Vec3,
    gim: Vec3,
    pos: Vec3,
    dt: f64,
    mount: Vec3,
    arm: Vec3,
    px: [f64; 2],
    ground: f64,
}

impl Delta {
    fn scaled(self, h: f64) -> Self {
        Self {
            att: scale(self.att, h),
            gim: scale(self.gim, h),
            pos: scale(self.pos, h),
            dt: self.dt * h,
            mount: scale(self.mount, h),
            arm: scale(self.arm, h),
            px: [self.px[0] * h, self.px[1] * h],
            ground: self.ground * h,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Component {
    unit: Delta,
    sigma: f64,
}

fn axis_deltas(select: fn(&mut Delta) -> &mut Vec3) -> [Delta; 3] {
    [0, 1, 2].map(|i| {
        let mut delta = Delta::default();
        select(&mut delta)[i] = 1.0;
        delta
    })
}

fn vec_components(select: fn(&mut Delta) -> &mut Vec3, sigmas: Vec3) -> Vec<Component> {
    axis_deltas(select)
        .into_iter()
        .zip(sigmas)
        .map(|(unit, sigma)| Component { unit, sigma })
        .collect()
}

fn pixel_deltas() -> [Delta; 2] {
    [[1.0, 0.0], [0.0, 1.0]].map(|px| Delta {
        px,
        ..Delta::default()
    })
}

fn random_sources(budget: &ErrorBudget, ground_sigma: f64) -> Vec<(RandomSource, Vec<Component>)> {
    let (hs, vs) = (budget.horizontal_sigma_m, budget.vertical_sigma_m);
    let single = |unit: Delta, sigma: f64| vec![Component { unit, sigma }];
    let pixel = pixel_deltas()
        .into_iter()
        .map(|unit| Component {
            unit,
            sigma: budget.pixel_sigma_px,
        })
        .collect();
    vec![
        (
            RandomSource::VehicleAttitude,
            vec_components(|d| &mut d.att, budget.vehicle_attitude_sigma_rad),
        ),
        (
            RandomSource::GimbalAttitude,
            vec_components(|d| &mut d.gim, budget.gimbal_attitude_sigma_rad),
        ),
        (
            RandomSource::Position,
            vec_components(|d| &mut d.pos, [hs, hs, vs]),
        ),
        (
            RandomSource::Time,
            single(
                Delta {
                    dt: 1.0,
                    ..Delta::default()
                },
                budget.time_sigma_s,
            ),
        ),
        (
            RandomSource::Mount,
            vec_components(|d| &mut d.mount, budget.mount_sigma_rad),
        ),
        (
            RandomSource::LeverArm,
            vec_components(|d| &mut d.arm, budget.lever_arm_sigma_m),
        ),
        (RandomSource::Pixel, pixel),
        (
            RandomSource::Ground,
            single(
                Delta {
                    ground: 1.0,
                    ..Delta::default()
                },
                ground_sigma,
            ),
        ),
    ]
}

fn probe_step(sigma: f64) -> f64 {
    if sigma.is_finite() {
        sigma * STEP
    } else {
        1e-3
    }
}

fn inf_or_zero(x: f64) -> f64 {
    if x.abs() > 1e-12 { f64::INFINITY } else { 0.0 }
}

/// The pixel-to-ground chain at one pixel, re-evaluated under perturbations.
struct Chain<'a> {
    platform: &'a Platform,
    intr: Intrinsics,
    u: f64,
    v: f64,
    ground: &'a LevelGround,
    budget: &'a ErrorBudget,
    r_b2n: Mat3,
    r_g: Mat3,
    r_mount: Mat3,
    r_base: Mat3,
    vehicle_frame: LocalNed,
}

impl Chain<'_> {
    fn ray(&self, d: &Delta) -> Result<Ray, GeoError> {
        let r_b2n = mat_mul(self.r_b2n, small_rotation(d.att));
        let r_g = mat_mul(self.r_g, small_rotation(d.gim));
        let r_mount = mat_mul(self.r_mount, small_rotation(d.mount));
        let mut r = optical_to_ned(r_b2n, r_g, self.platform.gimbal.frame, r_mount, self.r_base);
        if d.dt != 0.0 {
            r = mat_mul(
                small_rotation(scale(self.budget.angular_rate_ned_rps, d.dt)),
                r,
            );
        }
        let optical = pixel_to_optical_ray(&self.intr, self.u + d.px[0], self.v + d.px[1])?;
        let direction_ned = unit(mat_vec(r, optical))?;
        let arm = mat_vec(r_b2n, add(self.platform.mounting.lever_arm_body_m, d.arm));
        let offset = add(add(arm, d.pos), scale(self.budget.velocity_ned_mps, d.dt));
        let origin = if offset == ZERO {
            self.platform.vehicle.position
        } else {
            self.vehicle_frame.to_geodetic(offset)?
        };
        Ok(Ray {
            origin,
            direction_ned,
        })
    }

    fn point(&self, d: &Delta) -> Result<Option<Geodetic>, GeoError> {
        let ray = self.ray(d)?;
        intersect_level(
            ray.origin,
            ray.direction_ned,
            self.ground.height_m + d.ground,
        )
    }

    /// Central difference of the point in NED at `target`; `None` when either side misses the ground.
    fn point_derivative(
        &self,
        target: &LocalNed,
        unit: Delta,
        h: f64,
    ) -> Result<Option<Vec3>, GeoError> {
        let plus = self.point(&unit.scaled(h))?;
        let minus = self.point(&unit.scaled(-h))?;
        Ok(plus.zip(minus).map(|(plus, minus)| {
            scale(
                sub(target.to_ned(plus), target.to_ned(minus)),
                1.0 / (2.0 * h),
            )
        }))
    }
}

/// Locates one pixel on the ground with a first-order (central difference) error propagation.
/// Below `budget.min_depression_deg`, or when the ray misses the ground, only the ray is reported.
pub fn locate(
    platform: &Platform,
    camera: &CameraModel,
    zoom: Option<f64>,
    pixel: ImagePoint,
    ground: &LevelGround,
    budget: &ErrorBudget,
) -> Result<Localization, GeoError> {
    let mut intr = camera.at_zoom(zoom)?;
    if (intr.width, intr.height) != (pixel.width, pixel.height) {
        intr = intr.scaled_to(pixel.width, pixel.height)?;
    }
    let (u, v) = normalized_to_pixel(pixel.nx, pixel.ny, pixel.width, pixel.height);
    let chain = Chain {
        platform,
        intr,
        u,
        v,
        ground,
        budget,
        r_b2n: platform.vehicle.q_body_to_ned.to_mat(),
        r_g: platform.gimbal.q.to_mat(),
        r_mount: platform.mounting.mount_q.to_mat(),
        r_base: platform.mounting.base_q.to_mat(),
        vehicle_frame: LocalNed::new(platform.vehicle.position),
    };
    let nominal = Delta::default();
    let ray = chain.ray(&nominal)?;
    let d = ray.direction_ned;
    let bearing = d[1].atan2(d[0]).to_degrees().rem_euclid(360.0);
    let bearing_deg = if bearing >= 360.0 { 0.0 } else { bearing };
    let depression_deg = clamp_like_python(d[2], -1.0, 1.0).asin().to_degrees();
    let low = depression_deg < budget.min_depression_deg;
    let point = if low { None } else { chain.point(&nominal)? };
    let Some(point) = point else {
        let reason = if low {
            BearingOnlyReason::LowDepression
        } else {
            BearingOnlyReason::NoIntersection
        };
        return Ok(Localization {
            ray,
            bearing_deg,
            depression_deg,
            outcome: Outcome::BearingOnly(reason),
        });
    };

    let target = LocalNed::new(point);
    let mut random_terms = Vec::new();
    for (source, components) in random_sources(budget, ground.sigma_m) {
        let (mut nn, mut ne, mut ee, mut dd) = (0.0, 0.0, 0.0, 0.0);
        for Component { unit, sigma } in components {
            if sigma == 0.0 {
                continue;
            }
            let Some(j) = chain.point_derivative(&target, unit, probe_step(sigma))? else {
                (nn, ee, dd) = (f64::INFINITY, f64::INFINITY, f64::INFINITY);
                continue;
            };
            if sigma.is_finite() {
                let g = scale(j, sigma);
                nn += g[0] * g[0];
                ne += g[0] * g[1];
                ee += g[1] * g[1];
                dd += g[2] * g[2];
            } else {
                nn += inf_or_zero(j[0]);
                ee += inf_or_zero(j[1]);
                dd += inf_or_zero(j[2]);
            }
        }
        if nn != 0.0 || ee != 0.0 || dd != 0.0 {
            random_terms.push(RandomTerm {
                source,
                cov_ne: [nn, ne, ee],
                sigma_d_m: dd.sqrt(),
            });
        }
    }

    let cov_ne = [0, 1, 2].map(|i| random_terms.iter().fold(0.0, |s, t| s + t.cov_ne[i]));
    let sigma_d_m = random_terms
        .iter()
        .fold(0.0, |s, t| s + t.sigma_d_m * t.sigma_d_m)
        .sqrt();
    let systematic_terms = systematic(&chain, &target, camera.grade, u, v)?;
    let slant_range_m = norm(sub(geodetic_to_ecef(ray.origin), geodetic_to_ecef(point)));
    Ok(Localization {
        ray,
        bearing_deg,
        depression_deg,
        outcome: Outcome::Position(PositionFix {
            point,
            slant_range_m,
            cov_ne,
            sigma_d_m,
            ellipse95: ellipse95(cov_ne),
            random_terms,
            systematic_terms,
        }),
    })
}

fn ellipse95(cov: [f64; 3]) -> Ellipse {
    let [nn, ne, ee] = cov;
    let (major, minor, angle) = sym2_eigen(nn, ne, ee);
    if !cov.iter().all(|c| c.is_finite()) {
        return Ellipse {
            semi_major_m: f64::INFINITY,
            semi_minor_m: f64::INFINITY,
            major_azimuth_deg: 0.0,
        };
    }
    // sqrt of the chi-square 95% quantile with 2 degrees of freedom.
    let k = (-2.0 * 0.05_f64.ln()).sqrt();
    Ellipse {
        semi_major_m: k * nonneg(major).sqrt(),
        semi_minor_m: k * nonneg(minor).sqrt(),
        major_azimuth_deg: angle.to_degrees().rem_euclid(180.0),
    }
}

/// Worst-case (horizontal, vertical) displacement for a bound `b` on a parameter whose Jacobian columns
/// are `columns`.
fn bound(columns: &[Vec3], b: f64) -> (f64, f64) {
    if b == 0.0 || columns.is_empty() {
        return (0.0, 0.0);
    }
    let sum = |f: fn(&Vec3) -> f64| columns.iter().fold(0.0, |s, c| s + f(c));
    let (major, _, _) = sym2_eigen(
        sum(|c| c[0] * c[0]),
        sum(|c| c[0] * c[1]),
        sum(|c| c[1] * c[1]),
    );
    let sv_h = nonneg(major).sqrt();
    let sv_v = sum(|c| c[2] * c[2]).sqrt();
    if !b.is_finite() {
        return (inf_or_zero(sv_h), inf_or_zero(sv_v));
    }
    (sv_h * b, sv_v * b)
}

fn systematic(
    chain: &Chain<'_>,
    target: &LocalNed,
    grade: Grade,
    u: f64,
    v: f64,
) -> Result<Vec<SystematicTerm>, GeoError> {
    let (budget, intr) = (chain.budget, &chain.intr);
    let fov_only = grade == Grade::FovOnly;
    let principal_point = budget.principal_point_bound_px.unwrap_or(if fov_only {
        FOV_ONLY_PRINCIPAL_POINT_FRACTION * f64::from(intr.width.max(intr.height))
    } else {
        0.0
    });
    let k = budget.radial_distortion_bound.unwrap_or(if fov_only {
        FOV_ONLY_RADIAL_BOUND
    } else {
        0.0
    });
    let (dx, dy) = (u - intr.cx, v - intr.cy);
    let r_px = dx.hypot(dy);

    let mut probes: Vec<(SystematicSource, Vec<Delta>, f64, f64)> = vec![
        (
            SystematicSource::Mount,
            axis_deltas(|d| &mut d.mount).to_vec(),
            1e-5,
            budget.mount_bound_rad,
        ),
        (
            SystematicSource::LeverArm,
            axis_deltas(|d| &mut d.arm).to_vec(),
            1e-3,
            budget.lever_arm_bound_m,
        ),
        (
            SystematicSource::PrincipalPoint,
            pixel_deltas().to_vec(),
            1e-2,
            principal_point,
        ),
    ];
    if k != 0.0 && r_px > 0.0 {
        let (nx, ny) = (dx / intr.fx, dy / intr.fy);
        let radial_px = k * (nx * nx + ny * ny) * r_px;
        let radial = Delta {
            px: [dx / r_px, dy / r_px],
            ..Delta::default()
        };
        probes.push((SystematicSource::Distortion, vec![radial], 1e-2, radial_px));
    }

    let mut terms = Vec::new();
    for (source, units, h, b) in probes {
        if b == 0.0 {
            continue;
        }
        let columns: Option<Vec<Vec3>> = units
            .into_iter()
            .map(|unit| chain.point_derivative(target, unit, h))
            .collect::<Result<_, _>>()?;
        let (horizontal_m, vertical_m) = columns
            .as_deref()
            .map_or((f64::INFINITY, f64::INFINITY), |c| bound(c, b));
        terms.push(SystematicTerm {
            source,
            horizontal_m,
            vertical_m,
        });
    }
    Ok(terms)
}
