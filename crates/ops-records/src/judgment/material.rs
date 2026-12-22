//! What the judgment reads from one sortie's bundle: the shutters with the camera pose at each,
//! the flown path and the GNSS altitude at arming. The adapter from the archived capture record
//! builds it (G6-09c).

use super::geometry::{CameraPose, GimbalAttitude, Quaternion};
use super::vocabulary::GnssFixType;

/// The GNSS sample just before a shutter. Categorical, so never interpolated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GnssFix {
    pub fix_type: Option<GnssFixType>,
    pub h_acc_m: Option<f64>,
    pub v_acc_m: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShutterPose {
    pub lat: f64,
    pub lon: f64,
    /// Above home.
    pub alt_rel_m: f64,
    pub vehicle_q: Quaternion,
    /// Only in bundles with a gimbal channel.
    pub gimbal: Option<GimbalAttitude>,
}

impl ShutterPose {
    pub fn camera(&self) -> CameraPose {
        CameraPose {
            vehicle_q: self.vehicle_q,
            gimbal: self.gimbal,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shutter {
    /// Shutter order from 1: the answer's photo-N.
    pub number: u32,
    /// Microseconds since the Unix epoch.
    pub at_us: i64,
    /// How the shutter time was found (`px4_camera_trigger`, `companion_cmd`, ...).
    pub time_method: Option<String>,
    /// The flight controller's shutter number, when the vehicle reported it.
    pub seq: Option<i64>,
    pub pose: Option<ShutterPose>,
    pub gnss: Option<GnssFix>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathSample {
    /// Microseconds since the Unix epoch.
    pub at_us: i64,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortieMaterial {
    /// `None` when the bundle could not place any shutter (no events file, no clock, ...).
    pub shutters: Option<Vec<Shutter>>,
    pub path: Vec<PathSample>,
    /// The GNSS altitude of the first position sample, at arming.
    pub arm_alt_amsl_m: Option<f64>,
}

impl SortieMaterial {
    pub fn shutters(&self) -> &[Shutter] {
        self.shutters.as_deref().unwrap_or_default()
    }

    /// The arm point: the first path sample, `(lat, lon)`.
    pub fn arm_point(&self) -> Option<(f64, f64)> {
        self.path.first().map(|s| (s.lat, s.lon))
    }
}
