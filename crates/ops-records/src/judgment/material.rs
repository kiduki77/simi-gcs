//! What the judgment reads from one sortie's bundle: the shutters with the camera pose at each,
//! the flown path, the reached mission items, the battery, how photos pair with shutters, and the
//! GNSS altitude at arming. The adapter from the archived capture record builds it (G6-09c).

use std::collections::BTreeSet;

use super::geometry::{CameraPose, GimbalAttitude, Quaternion};
use super::vocabulary::{CheckReason, GnssFixType};

/// The GNSS sample just before a shutter. Categorical, so never interpolated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GnssFix {
    pub fix_type: Option<GnssFixType>,
    pub h_acc_m: Option<f64>,
    pub v_acc_m: Option<f64>,
    pub satellites: Option<u32>,
    pub hdop: Option<f64>,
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

/// Why a bundle could place no shutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShuttersUnavailable {
    NoEventsFile,
    NoShutterEvents,
    NoClock,
    NoChannels,
}

impl ShuttersUnavailable {
    pub fn reason(self) -> CheckReason {
        match self {
            Self::NoEventsFile => CheckReason::NoEventsFile,
            Self::NoShutterEvents => CheckReason::NoShutterEvents,
            Self::NoClock => CheckReason::NoClock,
            Self::NoChannels => CheckReason::NoChannels,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathSample {
    /// Microseconds since the Unix epoch.
    pub at_us: i64,
    pub lat: f64,
    pub lon: f64,
    pub speed_m_s: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatterySample {
    /// Microseconds since the Unix epoch.
    pub at_us: i64,
    pub remaining_pct: f64,
}

/// A `mission.item_reached`, counted once however often the vehicle repeated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReachedItem {
    /// Microseconds since the Unix epoch.
    pub at_us: i64,
    /// The vehicle's mission item number.
    pub seq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingBasis {
    OnboardLink,
    Time,
    Order,
    None,
}

/// Which photo file each shutter took. Unpaired photos and shutters without a photo are counted,
/// never pushed into place.
#[derive(Debug, Clone, PartialEq)]
pub struct PhotoPairing {
    /// `(shutter number, photo path)`.
    pub paired: Vec<(u32, String)>,
    pub unpaired_photos: Vec<String>,
    pub shutters_without_photo: Vec<u32>,
    pub basis: PairingBasis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortieMaterial {
    /// The fingerprint of every file held for the sortie.
    pub bundle_digest: String,
    pub sysid: Option<u32>,
    /// Microseconds since the Unix epoch.
    pub armed_at_us: i64,
    /// The bundle's onboard software stamped shutters and channels with a UTC fit.
    pub utc_fit: bool,
    pub shutters: Result<Vec<Shutter>, ShuttersUnavailable>,
    pub path: Vec<PathSample>,
    pub gimbal_measured: bool,
    /// Samples per second of the gimbal channel, as the vehicle counted them.
    pub gimbal_observed_rate_hz: Option<f64>,
    /// Every shutter time method the events name, even when no shutter could be placed.
    pub shutter_time_methods: BTreeSet<String>,
    pub shutter_seq_reported: bool,
    /// Only when the bundle holds photos.
    pub photo_pairing: Option<PhotoPairing>,
    /// The `rtk_fixed` share of the GNSS quality channel; `None` without the channel.
    pub gnss_rtk_fixed_share: Option<f64>,
    /// Oldest first.
    pub battery: Vec<BatterySample>,
    /// `None` when the bundle holds no capture file: a camera writing only to its own card and
    /// a camera that never fired look the same.
    pub capture_file_total: Option<u32>,
    pub reached: Vec<ReachedItem>,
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
