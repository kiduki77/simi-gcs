//! Whether the gimbal yaw matches the frame it was reported in (`earth`, `mixed`), against the
//! vehicle yaw at each shutter. A gimbal either follows the vehicle (a constant yaw offset) or
//! holds a bearing. When the reported frame fits neither but the other frame fits one, the
//! sortie's camera direction cannot be trusted.

use std::f64::consts::PI;

use super::geometry::{CameraPose, GimbalFrame, camera_axes, euler_zyx};
use super::material::Shutter;
use super::photo_usability::MIN_SHUTTER_ALT_M;
use super::vocabulary::CameraPointing;

/// The lag of a following gimbal and the interpolation error at the shutter.
pub const FIT_TOLERANCE_DEG: f64 = 15.0;
/// A wrong frame shows only on the few turn shutters between lines, so a fit needs nearly all.
pub const FIT_SHARE: f64 = 0.95;
/// Pairs this close to the tolerance are counted the old way, one by one.
const EDGE_BAND: f64 = 1e-9;

pub fn gimbal_yaw_frame_conflicts(shutters: &[Shutter]) -> bool {
    let poses: Vec<CameraPose> = shutters
        .iter()
        .filter_map(|s| s.pose)
        .filter(|p| p.gimbal.is_some() && p.alt_rel_m >= MIN_SHUTTER_ALT_M)
        .map(|p| p.camera())
        .collect();
    if poses.is_empty() {
        return false;
    }
    if poses
        .iter()
        .any(|p| p.gimbal.is_some_and(|g| g.frame == GimbalFrame::Unknown))
    {
        return true;
    }
    let vehicle: Vec<f64> = poses.iter().map(|p| euler_zyx(p.vehicle_q).2).collect();
    let reported: Vec<f64> = poses.iter().map(camera_azimuth).collect();
    let other: Vec<f64> = poses
        .iter()
        .map(|p| camera_azimuth(&read_as_other_frame(p)))
        .collect();
    !plausible(&reported, &vehicle) && plausible(&other, &vehicle)
}

fn read_as_other_frame(pose: &CameraPose) -> CameraPose {
    let mut gimbal = pose.gimbal.expect("filtered to gimbal poses");
    gimbal.frame = match gimbal.frame {
        GimbalFrame::Earth => GimbalFrame::Mixed,
        GimbalFrame::Mixed => GimbalFrame::Earth,
        GimbalFrame::Unknown => GimbalFrame::Unknown,
    };
    CameraPose {
        gimbal: Some(gimbal),
        ..*pose
    }
}

fn camera_azimuth(pose: &CameraPose) -> f64 {
    let Some(axes) = camera_axes(pose, CameraPointing::MeasuredGimbal) else {
        return f64::NAN;
    };
    // Centre plus up keeps a horizontal part even when the camera looks straight down.
    let toward = [
        axes.boresight[0] + axes.up[0],
        axes.boresight[1] + axes.up[1],
    ];
    toward[1].atan2(toward[0])
}

fn plausible(camera: &[f64], vehicle: &[f64]) -> bool {
    [0.0, 1.0].into_iter().any(|follows| {
        let angles: Vec<f64> = camera
            .iter()
            .zip(vehicle)
            .map(|(c, v)| c - follows * v)
            .collect();
        largest_cluster_share(&angles) >= FIT_SHARE
    })
}

/// The largest count of angles within the tolerance of one angle, over all angles (non-finite
/// angles count in the total only).
fn largest_cluster_share(angles: &[f64]) -> f64 {
    let finite: Vec<f64> = angles.iter().copied().filter(|a| a.is_finite()).collect();
    if finite.is_empty() {
        return 0.0;
    }
    let tolerance = FIT_TOLERANCE_DEG.to_radians();
    let turn = 2.0 * PI;
    let mut order: Vec<(f64, f64)> = finite.iter().map(|&a| (numpy_mod(a, turn), a)).collect();
    order.sort_by(|x, y| x.0.total_cmp(&y.0));
    let wrapped: Vec<f64> = order.iter().map(|o| o.0).collect();
    let original: Vec<f64> = order.iter().map(|o| o.1).collect();
    let count = original.len();
    let around: Vec<f64> = wrapped
        .iter()
        .map(|w| w - turn)
        .chain(wrapped.iter().copied())
        .chain(wrapped.iter().map(|w| w + turn))
        .collect();
    let left = |v: f64| around.partition_point(|&a| a < v);
    let right = |v: f64| around.partition_point(|&a| a <= v);
    let mut best = 0usize;
    for (i, &w) in wrapped.iter().enumerate() {
        let mut within =
            right(w + tolerance - EDGE_BAND) as i64 - left(w - tolerance + EDGE_BAND) as i64;
        let first = left(w - tolerance - EDGE_BAND);
        let last = right(w + tolerance + EDGE_BAND);
        if last as i64 - first as i64 != within {
            within = (first..last)
                .filter(|&k| {
                    let d = original[i] - original[k % count];
                    d.sin().atan2(d.cos()).abs() <= tolerance
                })
                .count() as i64;
        }
        best = best.max(within.max(0) as usize);
    }
    best as f64 / angles.len() as f64
}

/// numpy's `mod`: the remainder with the divisor's sign.
fn numpy_mod(a: f64, b: f64) -> f64 {
    let m = a % b;
    if m != 0.0 && (b < 0.0) != (m < 0.0) {
        m + b
    } else if m == 0.0 {
        0.0f64.copysign(b)
    } else {
        m
    }
}
