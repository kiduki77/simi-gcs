//! Ground to gimbal angles (`dxsky_geo/pointing.py`).

use super::frames::{GimbalFrame, OPTICAL_TO_FRD, vehicle_yaw_rad};
use super::linalg::{
    clamp_like_python, mat_mul, mat_vec, norm, rot_y, rot_z, transpose, unit, wrap_deg,
};
use super::pose::{Mounting, VehicleState, camera_origin};
use super::wgs84::{Geodetic, LocalNed};
use super::{GeoError, Vec3};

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
///
/// Near nadir and zenith the yaw follows the target's horizontal offset however small, so a gimbal
/// following a target that passes under the vehicle swings through a half turn, and rounding residue
/// can pick the yaw for a target straight below. Only an exactly vertical line of sight reads yaw 0.
/// The drone does the same, and the GCS keeps it so its preview matches what the drone commands.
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
