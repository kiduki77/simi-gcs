//! Pixel to ground and ground to gimbal geometry, ported from the drone's `dxsky_geo` so both ends
//! agree number for number (`vectors/vectors-geo.json`, pinned in `parity/pins.toml`).
//!
//! Conventions: WGS84 for exchange, local NED for computation, vehicle FRD with `q_body_to_ned` as a
//! Hamilton `[w, x, y, z]` quaternion. Gimbal angles follow MAVLink (degrees, pitch up +, yaw right +,
//! ZYX). Camera optical frame is x right, y down, z forward. Pixels follow OpenCV (centres on
//! integers); contract coordinates are `0..1` from the top-left edge. Heights stay in the caller's
//! datum.

use std::fmt;

mod camera;
mod frames;
mod ground;
mod linalg;
mod locate;
mod pointing;
mod pose;
mod wgs84;

pub use camera::{
    CameraModel, Distortion, Grade, Intrinsics, ZoomEntry, distort, normalized_to_pixel, undistort,
};
pub use frames::{GimbalFrame, OPTICAL_TO_FRD, optical_to_ned};
pub use ground::LevelGround;
pub use linalg::{UnitQuat, mat_vec, quat_to_mat};
pub use locate::{
    BearingOnlyReason, Ellipse, ErrorBudget, ImagePoint, Localization, Outcome, PositionFix,
    RandomSource, RandomTerm, SystematicSource, SystematicTerm, locate,
};
pub use pointing::{PointingSolution, point_at};
pub use pose::{CameraPose, GimbalState, Mounting, Platform, Ray, VehicleState, camera_pose};
pub use wgs84::{Geodetic, LocalNed, MAX_ABS_HEIGHT_M, RangeBearing, range_bearing};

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
    HeightOutOfRange(f64),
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
            Self::HeightOutOfRange(h) => {
                write!(f, "height {h} m outside +-{MAX_ABS_HEIGHT_M} m")
            }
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
