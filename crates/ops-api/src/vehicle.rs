use std::collections::BTreeMap;
use std::num::{NonZeroU8, NonZeroU16};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use simi_mavlink::{Mode, Profile};
use tokio::sync::watch;

use crate::command::Availabilities;
use crate::fence::Breach;
use crate::link::{BoardId, LinkId, LinkState};
use crate::pending::Pending;
use crate::time::{Fresh, Stamp};

/// A vehicle's MAVLink system id. 0 is broadcast and 251..=255 belong to ground stations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sysid(u8);

impl Sysid {
    pub const fn new(value: u8) -> Option<Self> {
        match value {
            1..=250 => Some(Self(value)),
            _ => None,
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Armed {
    Armed,
    Disarmed,
}

/// Where the armed value came from. An arm or disarm ACK shows at once; the next telemetry wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArmedBasis {
    Telemetry,
    CommandAck,
}

/// Armed and more than 1.0 m above home. `Unknown` when the altitude is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Airborne {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VehicleOrigin {
    Real,
    Sim { studio: String, run_id: String },
}

/// One unbroken stretch in which the GCS hears the vehicle on a live link with a trusted identity.
/// A new epoch begins each time that stretch ends: the link is lost, or the identity stops being
/// trusted or keeps another board. A fact read from the vehicle in one epoch says nothing about
/// the next, because another board may answer on the same sysid by then. Unique within one server
/// run, across vehicles too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkEpoch(u64);

impl LinkEpoch {
    /// The epoch of a snapshot built outside the fleet, as tests do.
    pub const INITIAL: Self = Self(0);

    /// An epoch nothing in this run has used.
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The number, for records. It means nothing in another server run.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Spec A-15. Two devices answering as one sysid make every observation of it untrustworthy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IdentityState {
    Ok,
    Conflict {
        links: Vec<LinkId>,
    },
    /// One board is kept after another was dropped or an administrator chose it. Commands other
    /// than A-26 emergency commands go only on `routable`, the links that hear the sysid and whose
    /// last AUTOPILOT_VERSION named `kept`. Empty when no such link exists.
    Restricted {
        kept: BoardId,
        routable: Vec<LinkId>,
    },
}

impl IdentityState {
    /// Whether the observations of this sysid describe one known board. Not in a conflict, and not
    /// when the kept board is heard on no trusted link: its stored observations may be the dropped
    /// board's. Every reader treats untrusted observations as unknown, never as a safe value.
    pub fn observations_trusted(&self) -> bool {
        match self {
            Self::Ok => true,
            Self::Conflict { .. } => false,
            Self::Restricted { routable, .. } => !routable.is_empty(),
        }
    }
}

/// WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub lat_deg: f64,
    pub lon_deg: f64,
}

/// Height above home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Altitude {
    pub above_home_m: f64,
}

/// Where the nose points, degrees clockwise from true north.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heading {
    pub deg: f64,
}

/// Climb is positive upward.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Velocity {
    pub ground_mps: f64,
    pub climb_mps: f64,
}

/// The mission item the vehicle flies now, from MISSION_CURRENT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MissionCurrent {
    pub seq: u16,
    /// Items on the vehicle. `None` when the vehicle did not say (a MAVLink 1 link, 0, or 65535
    /// for no mission).
    pub total: Option<u16>,
    pub state: MissionState,
}

/// MISSION_CURRENT `mission_state`. `Unknown` for 0, a value newer than this list, and a vehicle
/// that does not send the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MissionState {
    Unknown,
    NoMission,
    NotStarted,
    Active,
    Paused,
    Complete,
}

/// The mission as the operator planned it: the vehicle's MISSION_CURRENT state, and the item
/// numbers of the upload record it rests on (spec OPS-27).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MissionProgress {
    pub state: MissionState,
    pub basis: ProgressBasis,
}

/// Item numbers exist only on a record the vehicle agrees with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressBasis {
    Upload {
        upload: UploadId,
        total_items: u16,
        current_item: Option<ItemNumber>,
        reached_item: Option<ItemNumber>,
    },
    Unknown(ProgressUnknown),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressUnknown {
    FirmwareUnknown,
    NoRecord,
    RecordUnknown,
    FirmwareMismatch,
    CountUnreported,
    CountMismatch,
}

/// A 1-based item number in the upload record's item order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemNumber(NonZeroU16);

impl ItemNumber {
    pub const fn new(value: u16) -> Option<Self> {
        match NonZeroU16::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

/// The id of a `mission_uploads` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UploadId(pub i64);

/// One battery report. A part the vehicle did not report is `None`, not zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Battery {
    pub voltage_v: Option<f64>,
    pub remaining_pct: Option<f64>,
    pub current_a: Option<f64>,
}

/// MAVLink GPS_FIX_TYPE. `Other` keeps a value newer than this list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixType {
    NoGps,
    NoFix,
    Fix2d,
    Fix3d,
    Dgps,
    RtkFloat,
    RtkFixed,
    Static,
    Ppp,
    Other(u8),
}

impl FixType {
    pub const fn from_mavlink(value: u8) -> Self {
        match value {
            0 => Self::NoGps,
            1 => Self::NoFix,
            2 => Self::Fix2d,
            3 => Self::Fix3d,
            4 => Self::Dgps,
            5 => Self::RtkFloat,
            6 => Self::RtkFixed,
            7 => Self::Static,
            8 => Self::Ppp,
            other => Self::Other(other),
        }
    }

    pub const fn to_mavlink(self) -> u8 {
        match self {
            Self::NoGps => 0,
            Self::NoFix => 1,
            Self::Fix2d => 2,
            Self::Fix3d => 3,
            Self::Dgps => 4,
            Self::RtkFloat => 5,
            Self::RtkFixed => 6,
            Self::Static => 7,
            Self::Ppp => 8,
            Self::Other(value) => value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpsFix {
    pub fix: FixType,
    pub satellites: Option<u8>,
    pub hdop: Option<Hdop>,
}

/// Horizontal dilution of precision in hundredths, as GPS_RAW_INT `eph` carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hdop(u16);

impl Hdop {
    /// `None` for `u16::MAX`, which MAVLink uses for unknown.
    pub const fn from_eph(eph: u16) -> Option<Self> {
        match eph {
            u16::MAX => None,
            value => Some(Self(value)),
        }
    }

    pub const fn hundredths(self) -> u16 {
        self.0
    }

    pub fn value(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

/// One onboard sensor as SYS_STATUS reports it. Absent and disabled are not failures: a missing
/// sensor is not a broken one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SensorState {
    Ok,
    Fail,
    Absent,
    Disabled,
}

/// The SYS_STATUS sensors the arming checks rest on. `ekf` is the AHRS bit, which ArduPilot and
/// PX4 set from the estimator's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorHealth {
    pub gyro: SensorState,
    pub accel: SensorState,
    pub mag: SensorState,
    pub baro: SensorState,
    pub gps: SensorState,
    pub ekf: SensorState,
    pub rc: SensorState,
    pub prearm_check: SensorState,
}

/// The vehicle's home. Its altitude is above mean sea level, unlike [`Altitude`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Home {
    pub position: Position,
    pub amsl_m: f64,
}

/// One MAVLink component of one vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComponentAddress {
    pub sysid: Sysid,
    pub component: NonZeroU8,
}

/// What the companion computer's capability report says about pointing and tracking (spec A-13,
/// OPS-10). The fleet agent hands it to the vehicle actor; until a report arrives the snapshot
/// has none and every tracking verb is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetIntel {
    pub available: bool,
    pub pointing: bool,
    /// The only component tracking and ROI commands go to.
    pub tracking_component: Option<ComponentAddress>,
    /// The gimbal manager it announced. Operator gimbal angles go there.
    pub gimbal_manager: Option<ComponentAddress>,
}

/// The last map pointing request this server made to the vehicle's gimbal (spec OPS-10).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GimbalPointing {
    /// None since the server started. One made before a restart may still hold.
    Unknown,
    /// The tracking component accepted pointing at `at`.
    Active { at: Position, since: Stamp },
    /// The operator cleared it.
    Cleared,
    /// An operator gimbal command took the gimbal back.
    Overridden,
}

/// Where the fields the companion computer also reports come from right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Companion,
    Mavlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SwitchReason {
    /// The companion computer's telemetry arrived, so it leads again.
    CompanionHeard,
    /// The companion computer went quiet, so MAVLink took over.
    CompanionSilent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSwitch {
    pub reason: SwitchReason,
    pub at: Stamp,
}

/// The current source and the last time and reason it changed. `None` until the first change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetrySource {
    pub current: Source,
    pub switched: Option<SourceSwitch>,
}

/// The one word an operator reads for a vehicle. `Unknown` when the fresh observations cannot
/// tell, `Offline` when nothing was heard for a while.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VehicleStatus {
    Unknown,
    Offline,
    Landed,
    Ready,
    Flying,
    Returning,
}

/// One vehicle as the vehicle actor last published it. Immutable; the actor publishes a new one at
/// the end of each reduce and whenever time alone changes a verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleSnapshot {
    pub sysid: Sysid,
    pub origin: VehicleOrigin,
    pub profile: Profile,
    pub link: LinkState,
    pub link_epoch: LinkEpoch,
    pub identity: IdentityState,
    pub source: TelemetrySource,
    pub armed: Fresh<(Armed, ArmedBasis)>,
    pub mode: Fresh<Mode>,
    pub position: Fresh<Position>,
    pub altitude: Fresh<Altitude>,
    pub heading: Fresh<Heading>,
    pub velocity: Fresh<Velocity>,
    pub battery: Fresh<Battery>,
    pub gps: Fresh<GpsFix>,
    pub sensors: Fresh<SensorHealth>,
    pub home: Option<Home>,
    pub mission: Fresh<MissionCurrent>,
    /// Stamped with the MISSION_CURRENT it was computed from.
    pub mission_progress: Fresh<MissionProgress>,
    pub target_intel: Option<TargetIntel>,
    pub pointing: GimbalPointing,
    pub status: VehicleStatus,
    /// What the server's land_here and pad order sequencers wait to do for this vehicle.
    pub pending: Pending,
    /// Open geofence breaches, by fence name. A breach stays open while the position is unknown
    /// or stale: an unknown position is never taken as back inside.
    pub breaches: Vec<Breach>,
    /// What `ops_vehicle::availability` computed from the rest of this snapshot, as of `updated`.
    pub availability: Availabilities,
    pub updated: Stamp,
}

impl VehicleSnapshot {
    /// A vehicle the core knows but has no observation of. `availability` is the caller's, because
    /// only `ops-vehicle` computes it.
    pub fn unobserved(
        sysid: Sysid,
        origin: VehicleOrigin,
        link: LinkState,
        identity: IdentityState,
        availability: Availabilities,
        updated: Stamp,
    ) -> Self {
        Self {
            sysid,
            origin,
            profile: Profile::Unresolved,
            link,
            link_epoch: LinkEpoch::INITIAL,
            identity,
            source: TelemetrySource {
                current: Source::Mavlink,
                switched: None,
            },
            armed: Fresh::unknown(),
            mode: Fresh::unknown(),
            position: Fresh::unknown(),
            altitude: Fresh::unknown(),
            heading: Fresh::unknown(),
            velocity: Fresh::unknown(),
            battery: Fresh::unknown(),
            gps: Fresh::unknown(),
            sensors: Fresh::unknown(),
            home: None,
            mission: Fresh::unknown(),
            mission_progress: Fresh::unknown(),
            target_intel: None,
            pointing: GimbalPointing::Unknown,
            status: VehicleStatus::Unknown,
            pending: Pending::default(),
            breaches: Vec::new(),
            availability,
            updated,
        }
    }
}

/// Every vehicle the core knows, published as one value so a reader sees one consistent moment.
pub type FleetSnapshot = Arc<BTreeMap<Sysid, Arc<VehicleSnapshot>>>;

/// Contract for implementors. The fleet snapshot holds every vehicle the core is responsible for,
/// including one that is registered or routed but has not sent telemetry yet, with its unknown
/// fields left unknown. `ArmedGuard` with `GuardScope::AllVehicles` checks exactly the vehicles in
/// the snapshot, so a vehicle missing from it is never refused.
pub trait VehicleStates: Send + Sync {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>>;

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysid_accepts_only_vehicle_range() {
        assert_eq!(Sysid::new(0), None);
        assert_eq!(Sysid::new(1).map(Sysid::get), Some(1));
        assert_eq!(Sysid::new(250).map(Sysid::get), Some(250));
        assert!((251..=255).all(|value| Sysid::new(value).is_none()));
    }
}
