//! The small vector, matrix and quaternion helpers of `dxsky_geo/_linalg.py`.

use super::{GeoError, Mat3, Quat, Vec3};

pub(super) const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
pub(super) const ZERO: Vec3 = [0.0, 0.0, 0.0];
// A unit quaternion this far off is a wrong value, not lost bits, so it is refused, not normalised.
pub(super) const QUAT_NORM_TOLERANCE: f64 = 1e-3;

pub(super) fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(super) fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(super) fn scale(a: Vec3, k: f64) -> Vec3 {
    [a[0] * k, a[1] * k, a[2] * k]
}

pub(super) fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(super) fn norm(a: Vec3) -> f64 {
    dot(a, a).sqrt()
}

pub(super) fn unit(a: Vec3) -> Result<Vec3, GeoError> {
    let n = norm(a);
    if !(n.is_finite() && n > 0.0) {
        return Err(GeoError::ZeroVector);
    }
    Ok([a[0] / n, a[1] / n, a[2] / n])
}

pub fn mat_vec(m: Mat3, v: Vec3) -> Vec3 {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

pub(super) fn transpose(m: Mat3) -> Mat3 {
    [
        [m[0][0], m[1][0], m[2][0]],
        [m[0][1], m[1][1], m[2][1]],
        [m[0][2], m[1][2], m[2][2]],
    ]
}

pub(super) fn mat_mul(a: Mat3, b: Mat3) -> Mat3 {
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

pub(super) fn rot_y(a: f64) -> Mat3 {
    let (s, c) = a.sin_cos();
    [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]]
}

pub(super) fn rot_z(a: f64) -> Mat3 {
    let (s, c) = a.sin_cos();
    [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]]
}

pub(super) fn small_rotation(v: Vec3) -> Mat3 {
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

pub(super) fn wrap_deg(value: f64) -> f64 {
    let wrapped = (value + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 { 180.0 } else { wrapped }
}

/// Python's `max(lo, min(hi, x))`, which keeps `hi` for a NaN `x` where `f64::clamp` would not.
pub(super) fn clamp_like_python(x: f64, lo: f64, hi: f64) -> f64 {
    let capped = if x < hi { x } else { hi };
    if capped > lo { capped } else { lo }
}

/// Python's `max(x, 0.0)`, which keeps a NaN where `f64::max` would return 0.
pub(super) fn nonneg(x: f64) -> f64 {
    if x < 0.0 { 0.0 } else { x }
}

/// Eigenvalues (major, minor) and the major axis angle in `[0, pi)` of `[[a, b], [b, c]]`.
pub(super) fn sym2_eigen(a: f64, b: f64, c: f64) -> (f64, f64, f64) {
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
