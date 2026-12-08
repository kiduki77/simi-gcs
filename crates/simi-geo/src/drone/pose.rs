//! Where the camera is and where it looks (`dxsky_geo/pose.py`).

use super::camera::{Intrinsics, optical_to_pixel};
use super::frames::{GimbalFrame, optical_to_ned};
use super::linalg::{UnitQuat, ZERO, mat_vec, transpose};
use super::wgs84::{Geodetic, LocalNed};
use super::{GeoError, Mat3, Vec3};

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

pub(super) fn camera_origin(
    vehicle: &VehicleState,
    mounting: &Mounting,
) -> Result<Geodetic, GeoError> {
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
