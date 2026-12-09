use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::num::{NonZeroU8, NonZeroU16};
use std::pin::Pin;

use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use simi_mavlink::{MavCommand, ParamType, ParamValue};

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

/// A host name or IP literal, lowercase, so two spellings of one host are one value. Never empty,
/// at most 253 characters (the DNS name limit), no whitespace, no commas.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Host(String);

impl Host {
    pub const MAX_CHARS: usize = 253;

    pub fn new(value: &str) -> Option<Self> {
        let valid = !value.is_empty()
            && value.chars().count() <= Self::MAX_CHARS
            && !value.chars().any(|c| c.is_whitespace() || c == ',');
        valid.then(|| Self(value.to_lowercase()))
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

/// One vehicle's MAVLink 2 signing keys (spec FLT-23). Every link verifies frames from the sysid
/// with them; a sysid with no entry is unsigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleSigning {
    pub current: VersionedKey,
    /// The key the vehicle is moving to. Accepted inbound, and becomes current for outgoing
    /// frames once the vehicle's autopilot signs with it.
    pub pending: Option<VersionedKey>,
    /// Unsigned and badly signed frames from this sysid are dropped on every link.
    pub enforce_inbound: bool,
    /// Its beacons count for discovery only when signed with `current` or `pending` and newer
    /// than the last one accepted (spec A-25).
    pub require_signed_beacon: bool,
}

/// The signing keys of every signed vehicle. Every link uses the same table.
pub type SigningTable = BTreeMap<Sysid, VehicleSigning>;

/// Why a signed vehicle's beacon was not used (spec A-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BeaconRejection {
    Unsigned,
    BadSignature,
    Replay,
}

/// How often the links saw each kind of frame from one signed vehicle since the process started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SigningCounts {
    pub verified: u64,
    pub unsigned: u64,
    pub bad_signature: u64,
    pub replay: u64,
    pub beacon_rejected: u64,
}

/// What the links saw of one signed vehicle's frames. Times are when the newest one arrived.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SigningObservation {
    /// The version of the key its autopilot (component 0 or 1) last signed a verified frame with.
    pub signed_with: Option<(u32, Stamp)>,
    pub last_unsigned: Option<Stamp>,
    pub last_bad_signature: Option<Stamp>,
    pub last_replay: Option<Stamp>,
    pub beacon_rejected: Option<(BeaconRejection, Stamp)>,
    pub counts: SigningCounts,
}

/// By sysid, for every sysid in the [`SigningTable`].
pub type SigningObservations = BTreeMap<Sysid, SigningObservation>;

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

/// The signing keys a signed link uses right now, by version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SigningKeys {
    pub current: u32,
    /// Accepted inbound while a key change rolls out. Becomes current once every vehicle heard
    /// on the link signs with it.
    pub pending: Option<u32>,
    /// The key current before the last promotion. Still accepted inbound and used for vehicles
    /// that sign with it, until it is retired or a day has passed.
    pub retired: Option<u32>,
    /// Vehicles heard on the link in the last few seconds that still sign with an older key than
    /// the newest one. While a key change waits, these are what holds it back.
    pub behind: Vec<Sysid>,
}

/// The last RADIO_STATUS a telemetry radio on the link reported. Each value is in the radio's own
/// units; `None` where the radio said unknown (255).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadioStatus {
    pub rssi: Option<u8>,
    pub remote_rssi: Option<u8>,
    pub noise: Option<u8>,
    pub remote_noise: Option<u8>,
    pub at: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStatus {
    pub id: LinkId,
    pub endpoint: LinkEndpoint,
    pub role: LinkRole,
    pub origin: LinkOrigin,
    pub phase: LinkPhase,
    pub vehicles: Vec<Sysid>,
    /// The vehicles in `vehicles` this link carries no command to but A-26 emergency commands,
    /// because of their identity state (spec A-15): in conflict, or kept on a board this link did
    /// not name in its last AUTOPILOT_VERSION.
    pub restricted: Vec<Sysid>,
    /// `None` on an unsigned link.
    pub signing: Option<SigningKeys>,
    /// `None` until a radio on the link sends RADIO_STATUS.
    pub radio: Option<RadioStatus>,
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
    /// One board is kept for this sysid and no link that hears it named that board in its last
    /// AUTOPILOT_VERSION (spec A-15). Emergency commands still go out.
    IdentityRestricted,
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
    /// An emergency command with the same key went out before this one was answered. The
    /// vehicle may or may not have acted on this one.
    Superseded,
    /// The ACK that came may answer another command with the same key, or another device
    /// answering as this sysid. The vehicle may or may not have acted on this one; telemetry
    /// confirms it.
    AckAmbiguous,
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
    /// The board was not heard as this sysid.
    UnknownBoard,
    /// A discovered link is never signed. A signed vehicle gets a configured link.
    DiscoveredLink(LinkId),
}

/// A flight controller's hardware id from AUTOPILOT_VERSION. ArduPilot often leaves `uid` zero
/// and fills `uid2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardId {
    Uid(u64),
    Uid2([u8; 18]),
}

/// One MAVLink 2 signing stream on a link: the signer's system and component and the link id it
/// signs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SigningStream {
    pub link_id: u8,
    pub system: u8,
    pub component: u8,
}

/// The newest accepted signing timestamp of every stream heard on one link.
pub type SigningTimestamps = BTreeMap<SigningStream, u64>;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Keeps each link's newest accepted MAVLink signing timestamp per stream across restarts, so a
/// frame recorded before a restart is still a replay after it. The link manager loads a link's
/// timestamps before the link starts, and saves them at most once a second while they advance and
/// when the link closes. Both calls run on the blocking pool, never on the manager's actor.
pub trait SigningTimestampStore: Send + Sync {
    /// Empty when nothing was saved for the endpoint.
    fn load(&self, endpoint: &LinkEndpoint) -> SigningTimestamps;

    fn save(&self, endpoint: &LinkEndpoint, timestamps: &SigningTimestamps);
}

/// Security decisions about links that only an administrator makes. Only admin-gated HTTP
/// routes hold this trait (G2-09, G3); operator code paths get [`LinkControl`] alone.
pub trait LinkAdmin: Send + Sync {
    /// Stops accepting and using the link's retired key if its version is `version` or older.
    fn retire_signing_key(
        &self,
        link: LinkId,
        version: u32,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>>;

    /// Ends an identity conflict (spec A-15) by trusting `board` as `sysid`. Evidence from any
    /// other board is ignored until no link hears the sysid, and a link where only another board
    /// was heard carries no route until it reports `board` or stops hearing the sysid. The caller
    /// audits the decision.
    fn acknowledge_identity(
        &self,
        sysid: Sysid,
        board: BoardId,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>>;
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

    /// Resolves when the vehicle accepts (IN_PROGRESS counts, spec A-19) or the send fails. The
    /// A-26 emergency commands (return, land, mode change, speed change) are never refused for
    /// another command in flight or an identity conflict; their answer is `AckAmbiguous` when the
    /// ACK cannot be tied to them.
    fn send_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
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
        assert!(Host::new(&"a".repeat(Host::MAX_CHARS)).is_some());
        assert!(Host::new(&"a".repeat(Host::MAX_CHARS + 1)).is_none());
        assert_eq!(Host::new("Drone-1.LOCAL"), Host::new("drone-1.local"));
        assert_eq!(
            Host::new("Drone-1.LOCAL").unwrap().as_str(),
            "drone-1.local"
        );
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
