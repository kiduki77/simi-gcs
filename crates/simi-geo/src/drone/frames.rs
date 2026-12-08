//! Gimbal frames and the optical-to-NED chain (`dxsky_geo/frames.py`).

use std::str::FromStr;

use super::linalg::{mat_mul, rot_z};
use super::{GeoError, Mat3};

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

pub(super) fn vehicle_yaw_rad(r_body_to_ned: Mat3) -> f64 {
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
