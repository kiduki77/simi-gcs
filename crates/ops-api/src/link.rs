use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::num::{NonZeroU8, NonZeroU16};
use std::pin::Pin;

use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use simi_mavlink::{CommandLong, ParamType, ParamValue};

use crate::time::Stamp;
use crate::vehicle::Sysid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkId(u32);

impl LinkId {
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Route preference. Lower wins. `ops-link` derives it from the link role and signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(pub u8);

/// The route a vehicle is reached through, as much as other crates need to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RouteSummary {
    pub link: LinkId,
    pub autopilot_component: u8,
    pub priority: Priority,
    pub signed: bool,
}

/// Whether a vehicle has a live route. Losing it keeps the last route and every observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    NeverSeen,
    Alive {
        route: RouteSummary,
        last_heartbeat: Stamp,
    },
    Lost {
        since: Stamp,
        last_route: RouteSummary,
    },
}

/// A host name or IP literal. Never empty, no whitespace, no commas.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Host(String);

impl Host {
    pub fn new(value: &str) -> Option<Self> {
        let valid = !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c == ',');
        valid.then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A serial device path such as `COM3` or `/dev/ttyUSB0`. Never empty, no NUL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SerialDevice(String);

impl SerialDevice {
    pub fn new(value: &str) -> Option<Self> {
        let valid = !value.is_empty() && !value.contains('\0');
        valid.then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Baud(u32);

impl Baud {
    pub const fn new(value: u32) -> Option<Self> {
        match value {
            1_200..=4_000_000 => Some(Self(value)),
            _ => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LinkEndpoint {
    Serial { device: SerialDevice, baud: Baud },
    UdpListen { bind: SocketAddr },
    UdpClient { host: Host, port: NonZeroU16 },
    TcpClient { host: Host, port: NonZeroU16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkRole {
    Primary,
    Secondary,
    Recovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkOrigin {
    Fixed,
    Manual,
    Discovered,
    Registry,
    Sim,
}

/// MAVLink 2 signing secret. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningKey(pub [u8; 32]);

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(..)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedKey {
    pub key: SigningKey,
    pub version: u32,
}

/// Signing for one link. `pending` is accepted inbound while a key change rolls out;
/// `enforce_inbound` drops unsigned and badly signed frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSigning {
    pub current: VersionedKey,
    pub pending: Option<VersionedKey>,
    pub enforce_inbound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    pub endpoint: LinkEndpoint,
    pub role: LinkRole,
    pub origin: LinkOrigin,
    pub signing: Option<LinkSigning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkPhase {
    /// Opened, no HEARTBEAT yet.
    Opening {
        since: Stamp,
    },
    Alive {
        last_heartbeat: Stamp,
    },
    /// Silent past the death deadline (spec A-20).
    Dead {
        since: Stamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStatus {
    pub id: LinkId,
    pub endpoint: LinkEndpoint,
    pub role: LinkRole,
    pub origin: LinkOrigin,
    pub phase: LinkPhase,
    pub vehicles: Vec<Sysid>,
}

/// One frame as a link task received it, for code that needs raw messages (setup wizard,
/// calibration). `signed` is true when the frame passed the link's signature check; a link that
/// enforces signing hands over no other frame.
#[derive(Debug, Clone)]
pub struct MavlinkFrame {
    pub link: LinkId,
    pub header: MavHeader,
    pub message: MavMessage,
    pub signed: bool,
    pub received: Stamp,
}

/// Which component of the vehicle a command goes to. `Autopilot` is the one its route reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetComponent {
    Autopilot,
    Id(NonZeroU8),
}

/// A MAVLink parameter id: 1 to 16 printable ASCII characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamName(String);

impl ParamName {
    pub fn new(value: &str) -> Option<Self> {
        let valid = (1..=16).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic());
        valid.then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamReading {
    pub name: ParamName,
    pub value: ParamValue,
    pub ty: ParamType,
    pub index: u16,
    pub count: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkUnavailable {
    NoRoute,
    /// Two devices answer as this sysid (spec A-15).
    IdentityConflict,
    /// The route's signed link does not know the flight controller's clock yet (spec A-16).
    SigningPending,
    /// The route's link has not caught up with earlier messages. Nothing was sent.
    Congested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VehicleResult {
    TemporarilyRejected,
    Denied,
    Unsupported,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SendError {
    LinkUnavailable(LinkUnavailable),
    /// The same (sysid, command, component) is already waiting for its ACK (spec A-17).
    RequestInFlight,
    /// No ACK within the deadline. The vehicle may or may not have acted.
    NoAck,
    VehicleRejected(VehicleResult),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParamError {
    LinkUnavailable(LinkUnavailable),
    RequestInFlight,
    ProfileUnresolved,
    NoResponse,
    Encode(simi_mavlink::ParamEncodeError),
    /// The vehicle echoed a different value than the one written.
    Rejected {
        echoed: ParamValue,
    },
    /// A full fetch ended with indexes missing.
    Incomplete {
        received: u16,
        count: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkAdminError {
    UnknownLink(LinkId),
    EndpointInUse {
        existing: LinkId,
    },
    /// The link manager is no longer running.
    ManagerStopped,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Keeps each signed link's newest accepted MAVLink signing timestamp across restarts, so a
/// frame recorded before a restart is still a replay after it. The link manager loads the value
/// when a link starts and saves it periodically and when the link closes. It calls both from its
/// actor, so neither may block: an implementation answers from memory and writes behind.
pub trait SigningTimestampStore: Send + Sync {
    fn load(&self, endpoint: &LinkEndpoint) -> Option<u64>;

    fn save(&self, endpoint: &LinkEndpoint, newest: u64);
}

/// Link administration and the raw sends other areas need. Callers that write to a vehicle pass
/// [`crate::ArmedGuard`] first; this trait only moves frames.
pub trait LinkControl: Send + Sync {
    fn add_link(&self, spec: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>>;

    fn remove_link(&self, link: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>>;

    fn link_statuses(&self) -> Vec<LinkStatus>;

    fn set_link_signing(
        &self,
        link: LinkId,
        signing: Option<LinkSigning>,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>>;

    /// Resolves when the vehicle accepts (IN_PROGRESS counts, spec A-19) or the send fails.
    fn send_command_long(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: CommandLong,
    ) -> BoxFuture<'_, Result<(), SendError>>;

    fn read_param(
        &self,
        sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>>;

    /// Encodes `value` with the vehicle's firmware convention and returns the echoed reading.
    fn write_param(
        &self,
        sysid: Sysid,
        name: ParamName,
        value: f64,
        ty: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>>;

    fn fetch_params(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parts_reject_malformed_values() {
        assert!(Host::new("").is_none());
        assert!(Host::new("10.0.0.1, 10.0.0.2").is_none());
        assert!(Host::new("drone 1").is_none());
        assert!(Host::new("192.168.0.10").is_some());
        assert!(SerialDevice::new("").is_none());
        assert!(SerialDevice::new("COM3\0").is_none());
        assert!(Baud::new(1_199).is_none());
        assert!(Baud::new(4_000_001).is_none());
        assert_eq!(Baud::new(57_600).map(Baud::get), Some(57_600));
    }

    #[test]
    fn param_name_is_mavlink_id() {
        assert!(ParamName::new("").is_none());
        assert!(ParamName::new("ABCDEFGHIJKLMNOPQ").is_none());
        assert!(ParamName::new("ARMING CHECK").is_none());
        assert!(ParamName::new("FS_THR_ENABLE").is_some());
    }

    #[test]
    fn signing_key_is_not_printed() {
        let key = SigningKey([0xAB; 32]);
        assert_eq!(format!("{key:?}"), "SigningKey(..)");
    }
}
