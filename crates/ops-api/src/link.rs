use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU8, NonZeroU16};
use std::pin::Pin;

pub use simi_mavlink::keyring::{SigningKey, SigningStream, SigningTimestamps, VersionedKey};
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

/// An address a vehicle is told to dial to reach the GCS (`gcs.host`), in the form the vehicle is
/// sent: trimmed, without a trailing dot or brackets, a name in lowercase. `Display` writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GcsHost {
    /// An IPv4 address, with an IPv4-mapped IPv6 address read as the IPv4 one.
    Ip(Ipv4Addr),
    Name(String),
}

/// Why a vehicle told to dial a host would never reach the GCS again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcsHostRefusal {
    /// Empty, over 253 characters, an empty label, or a character the vehicle config refuses in
    /// a host: only ASCII letters, digits, `.`, `_` and `-` in a name, and `:` and `[ ]` only
    /// around an IP.
    Malformed,
    /// Digits and dots, or `0x` hex, that are not a dotted quad. The vehicle's resolver reads
    /// `2130706433`, `0x7f000001`, `127.1` and `017700000001` as 127.0.0.1 and `0` as 0.0.0.0.
    NotCanonical,
    /// Loopback, unspecified, or a localhost name. Linux connects all of them to the vehicle.
    /// Debian maps the vehicle's own hostname to 127.0.1.1, which loopback covers. The vehicle's
    /// own LAN address reaches the vehicle too, but only the vehicle knows its addresses, so it
    /// passes here.
    TheVehicle,
    /// An IPv6 address. The vehicle dials `udpc:{host}:{port}` with gomavlib's IPv4-only client.
    Ipv6,
    /// Broadcast, multicast, or `0.0.0.0/8`: no one host answers there. A subnet's broadcast
    /// address passes, because the vehicle's netmask is not known here.
    NotUnicast,
}

impl GcsHost {
    const MAX_CHARS: usize = 253;

    pub fn parse(host: &str) -> Result<Self, GcsHostRefusal> {
        let host = host.trim();
        let host = host.strip_suffix('.').unwrap_or(host);
        let host_chars = |c: char| c.is_ascii_alphanumeric() || "._:[]-".contains(c);
        if host.is_empty() || host.len() > Self::MAX_CHARS || !host.chars().all(host_chars) {
            return Err(GcsHostRefusal::Malformed);
        }
        let bracketed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        if let Ok(ip) = bracketed.unwrap_or(host).parse::<IpAddr>() {
            return Self::ip(ip.to_canonical());
        }
        let empty_label = host.split('.').any(str::is_empty);
        if bracketed.is_some() || host.contains([':', '[', ']']) || empty_label {
            return Err(GcsHostRefusal::Malformed);
        }
        if host.split('.').all(numeric_label) {
            return Err(GcsHostRefusal::NotCanonical);
        }
        let name = host.to_ascii_lowercase();
        let local = matches!(
            name.as_str(),
            "localhost"
                | "localhost.localdomain"
                | "localhost6"
                | "localhost6.localdomain6"
                | "ip6-localhost"
                | "ip6-loopback"
        ) || name.ends_with(".localhost");
        if local {
            return Err(GcsHostRefusal::TheVehicle);
        }
        Ok(Self::Name(name))
    }

    fn ip(ip: IpAddr) -> Result<Self, GcsHostRefusal> {
        if ip.is_loopback() || ip.is_unspecified() {
            return Err(GcsHostRefusal::TheVehicle);
        }
        let IpAddr::V4(ip) = ip else {
            return Err(GcsHostRefusal::Ipv6);
        };
        if ip.is_broadcast() || ip.is_multicast() || ip.octets()[0] == 0 {
            return Err(GcsHostRefusal::NotUnicast);
        }
        Ok(Self::Ip(ip))
    }
}

impl std::fmt::Display for GcsHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ip(ip) => ip.fmt(f),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// A label `inet_aton` reads as a number: decimal, octal, or `0x` hex.
fn numeric_label(label: &str) -> bool {
    let hex = label
        .get(..2)
        .filter(|prefix| prefix.eq_ignore_ascii_case("0x"))
        .map(|_| &label[2..]);
    match hex {
        Some(digits) => digits.bytes().all(|b| b.is_ascii_hexdigit()),
        None => label.bytes().all(|b| b.is_ascii_digit()),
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

impl LinkEndpoint {
    /// A serial or USB cable, or an address on this machine: nobody else on a network can read
    /// what crosses it. A key sent in the clear may cross only such a link unless an admin
    /// acknowledges otherwise (spec A-16).
    pub fn is_direct(&self) -> bool {
        match self {
            Self::Serial { .. } => true,
            Self::UdpListen { bind } => bind.ip().to_canonical().is_loopback(),
            Self::UdpClient { host, .. } | Self::TcpClient { host, .. } => {
                host.as_str() == "localhost"
                    || host
                        .as_str()
                        .trim_matches(['[', ']'])
                        .parse::<IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback())
            }
        }
    }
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
    /// A Studio attached a sim vehicle on this link. The link speaks for `sysid` alone, and only
    /// until another link hears it, so a sim vehicle never stands in for a real one. When `peer`
    /// is set, the link takes datagrams from that address alone.
    Sim {
        sysid: Sysid,
        peer: Option<IpAddr>,
    },
}

/// One vehicle's MAVLink 2 signing (spec FLT-23). Every link verifies frames from the sysid by
/// it and signs frames to it; a sysid with no entry is unsigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VehicleSigning {
    Keys(VehicleKeys),
    /// The vehicle enforces signing and its key is missing or unreadable. Every frame from the
    /// sysid is dropped on every link and nothing is sent to it: enforcement never fails open.
    KeyMissing,
}

impl VehicleSigning {
    pub fn keys(&self) -> Option<&VehicleKeys> {
        match self {
            Self::Keys(keys) => Some(keys),
            Self::KeyMissing => None,
        }
    }

    /// Unsigned and badly signed frames from the sysid are dropped.
    pub fn enforced(&self) -> bool {
        self.keys().is_none_or(|keys| keys.enforce_inbound)
    }

    /// Only signed beacons count for the sysid (spec A-25).
    pub fn requires_signed_beacon(&self) -> bool {
        self.keys().is_none_or(|keys| keys.require_signed_beacon)
    }
}

/// The keys of a signed vehicle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleKeys {
    pub current: VersionedKey,
    /// The key the vehicle is moving to. Accepted inbound, and a link signs frames to the vehicle
    /// with it once the vehicle's autopilot signed a verified frame with it there. The key that
    /// was current stays accepted for a day, or until an admin retires it.
    pub pending: Option<VersionedKey>,
    /// Unsigned and badly signed frames from this sysid are dropped on every link.
    pub enforce_inbound: bool,
    /// Its beacons count for discovery only when signed with `current` or `pending` and newer
    /// than the last one accepted (spec A-25).
    pub require_signed_beacon: bool,
}

/// The signing keys of every signed vehicle. Every link uses the same table. A [`Sysid`] is one
/// of 250 values, so the table never holds more.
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

/// What the links saw of one signed vehicle's frames, all links together. Times are when the
/// newest one arrived.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    pub endpoint: LinkEndpoint,
    pub role: LinkRole,
    pub origin: LinkOrigin,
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

/// The signed vehicles one link hears: those in the [`SigningTable`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkSigningStatus {
    /// Their frames pass the signature check on this link.
    pub verified: Vec<Sysid>,
    /// Their frames arrive unsigned, badly signed or replayed, and the vehicle does not enforce.
    pub unverified: Vec<Sysid>,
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
    /// `None` while the link hears no signed vehicle.
    pub signing: Option<LinkSigningStatus>,
    /// `None` until a radio on the link sends RADIO_STATUS.
    pub radio: Option<RadioStatus>,
}

/// One frame as a link task received it, for code that needs raw messages (setup wizard,
/// calibration). `signed` is true when the sender is a signed vehicle and the frame passed its
/// signature check; from a vehicle that enforces signing no other frame is handed over.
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
    /// The vehicle is signed and its route's link has not verified its autopilot yet (spec A-16).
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

/// Spec A-19. What a queued command does to the copies of earlier commands to the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EarlierCopies {
    /// An operator flight request. Every earlier copy stops; if the link refuses this command,
    /// copies of the same command go on.
    Stop,
    /// A payload, take-back or internal command. No copy changes.
    Keep,
}

/// Spec A-17, A-22. Who queued a command. A label the link stores with the command and returns
/// when a later identical command is refused. It carries no authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueuedBy {
    Operator,
    PadOrder,
    LandHere,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SendError {
    LinkUnavailable(LinkUnavailable),
    /// The same (sysid, command, component) is already waiting for its ACK (spec A-17). `by`
    /// names who queued the waiting command; `None` when a parameter or mission transfer holds
    /// the key.
    RequestInFlight {
        by: Option<QueuedBy>,
    },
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
    VehicleUnsupported {
        mav_type: u8,
    },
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
}

/// A flight controller's hardware id from AUTOPILOT_VERSION. ArduPilot often leaves `uid` zero
/// and fills `uid2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardId {
    Uid(u64),
    Uid2([u8; 18]),
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The answer to a command already in the link manager's queue.
pub type CommandAnswer = BoxFuture<'static, Result<(), SendError>>;

/// The stored signing floors could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningTimestampsUnreadable;

/// How much a signing floor save must survive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SigningSave {
    /// The save that runs about once a second while timestamps advance. A power cut may lose it.
    Periodic,
    /// A key change or shutdown: on disk before the call returns.
    Durable,
}

/// What keeps a frame recorded before a restart a replay after it: per vehicle, the newest
/// accepted signing timestamp of every stream it signs on any link, and of its signed beacons.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningFloors {
    /// A stream names its system, so these are per vehicle.
    pub streams: SigningTimestamps,
    /// The newest accepted signed beacon of each vehicle (spec A-25).
    pub beacons: BTreeMap<Sysid, u64>,
}

impl SigningFloors {
    /// Raises every floor to `other`'s where that is higher.
    pub fn merge(&mut self, other: &SigningFloors) {
        for (stream, newest) in &other.streams {
            let kept = self.streams.entry(*stream).or_default();
            *kept = (*kept).max(*newest);
        }
        for (sysid, newest) in &other.beacons {
            let kept = self.beacons.entry(*sysid).or_default();
            *kept = (*kept).max(*newest);
        }
    }
}

/// Keeps the signing floors across restarts. The app loads them before the link manager starts
/// and never starts it when they did not load. The manager saves them at most once a second while
/// they advance, and durably at a key change and at shutdown, on the blocking pool. A save never
/// moves a stored floor back.
pub trait SigningTimestampStore: Send + Sync {
    fn save(&self, floors: &SigningFloors, how: SigningSave);
}

/// Security decisions about links that only an administrator makes. Only admin-gated HTTP
/// routes hold this trait (G2-09, G3); operator code paths get [`LinkControl`] alone.
pub trait LinkAdmin: Send + Sync {
    /// Every link stops accepting and using the vehicle's retired key if its version is `version`
    /// or older. Nothing happens when the vehicle has no such key.
    fn retire_signing_key(
        &self,
        sysid: Sysid,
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

    /// Puts the command in the link manager's queue and resolves once it is there, with its
    /// answer. Commands are sent in the order they were queued, so a caller that queues one at a
    /// time decides the order they reach the vehicle in.
    ///
    /// The answer resolves when the vehicle accepts (IN_PROGRESS counts, spec A-19) or the send
    /// fails. The A-26 emergency commands (return, land, mode change, speed change) are never
    /// refused for another command in flight or an identity conflict; their answer is
    /// `AckAmbiguous` when the ACK cannot be tied to them.
    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer>;

    /// Queues the command as the operator's and waits for its answer. A command to the autopilot
    /// stops the copies of earlier commands.
    fn send_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
    ) -> BoxFuture<'_, Result<(), SendError>> {
        let earlier = match component {
            TargetComponent::Autopilot => EarlierCopies::Stop,
            TargetComponent::Id(_) => EarlierCopies::Keep,
        };
        Box::pin(async move {
            self.queue_command(sysid, component, command, QueuedBy::Operator, earlier)
                .await
                .await
        })
    }

    /// Spec A-19. Stops every copy still due of an earlier command to `sysid`, except the copies
    /// of a command the same as `keep`: an operator request to the vehicle, even one refused
    /// before it reached the link, overrides what came before it, and a repeat of the same
    /// command asks for what the copies already carry. Resolves once no stopped copy can go out.
    fn stop_resends(&self, sysid: Sysid, keep: Option<MavCommand>) -> BoxFuture<'_, ()>;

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
    fn gcs_host_refuses_what_the_vehicle_cannot_dial() {
        let too_long = "a".repeat(254);
        let refused: [(GcsHostRefusal, &[&str]); 5] = [
            (
                GcsHostRefusal::TheVehicle,
                &[
                    "127.0.0.1",
                    "127.8.9.10",
                    "127.0.1.1",
                    "127.0.0.1.",
                    " localhost ",
                    "LocalHost.",
                    "drone.localhost",
                    "localhost.localdomain",
                    "localhost6",
                    "localhost6.localdomain6",
                    "ip6-localhost",
                    "IP6-Loopback",
                    "::1",
                    "[::1]",
                    "::ffff:127.0.0.1",
                    "0.0.0.0",
                    "::",
                ],
            ),
            (
                GcsHostRefusal::NotCanonical,
                &[
                    "2130706433",
                    "0x7f000001",
                    "0X7F.1",
                    "127.1",
                    "017700000001",
                    "127.0.0.01",
                    "0",
                    "0.",
                    "0x",
                    "1.2.3.4.5",
                ],
            ),
            (
                GcsHostRefusal::Malformed,
                &[
                    "",
                    " ",
                    ".",
                    "..",
                    "gcs\0",
                    "gcs 1",
                    "\u{ff11}\u{ff10}.8.0.1",
                    "g\u{ff43}s",
                    "fe80::1%eth0",
                    "[fe80::1%eth0]",
                    "[gcs-1.vpn]",
                    "gcs-1:14550",
                    "[10.8.0.1",
                    &too_long,
                ],
            ),
            (
                GcsHostRefusal::Ipv6,
                &["fe80::1", "[fe80::1]", "2001:db8::1", "[2001:db8::1]."],
            ),
            (
                GcsHostRefusal::NotUnicast,
                &[
                    "255.255.255.255",
                    "224.0.0.1",
                    "239.255.255.250",
                    "0.1.2.3",
                    "::ffff:224.0.0.1",
                ],
            ),
        ];
        for (refusal, hosts) in refused {
            for host in hosts {
                assert_eq!(GcsHost::parse(host), Err(refusal), "{host:?}");
            }
        }
    }

    #[test]
    fn gcs_host_keeps_the_form_the_vehicle_dials() {
        for (host, canonical) in [
            ("10.8.0.1", "10.8.0.1"),
            ("10.8.0.1.", "10.8.0.1"),
            (" 10.8.0.1 ", "10.8.0.1"),
            ("[10.8.0.1]", "10.8.0.1"),
            ("::ffff:10.8.0.1", "10.8.0.1"),
            ("[::ffff:10.8.0.1]", "10.8.0.1"),
            ("169.254.10.1", "169.254.10.1"),
            ("GCS-1.vpn.", "gcs-1.vpn"),
            ("cafe", "cafe"),
            ("1e100.net", "1e100.net"),
            ("localhost.example", "localhost.example"),
            ("my_gcs", "my_gcs"),
        ] {
            let parsed = GcsHost::parse(host).map(|host| host.to_string());
            assert_eq!(parsed.as_deref(), Ok(canonical), "{host:?}");
        }
        assert_eq!(
            GcsHost::parse("::ffff:10.8.0.1"),
            Ok(GcsHost::Ip(Ipv4Addr::new(10, 8, 0, 1)))
        );
        let longest = "a".repeat(253);
        assert_eq!(
            GcsHost::parse(&longest).map(|host| host.to_string()),
            Ok(longest)
        );
    }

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
    fn only_a_cable_or_this_machine_counts_as_a_direct_link() {
        let port = NonZeroU16::new(5760).unwrap();
        let tcp = |host: &str| LinkEndpoint::TcpClient {
            host: Host::new(host).unwrap(),
            port,
        };
        for host in ["127.0.0.1", "127.8.0.1", "::1", "[::1]", "localhost"] {
            assert!(tcp(host).is_direct(), "{host}");
        }
        for host in ["10.0.0.5", "192.168.0.10", "drone-1.local", "0.0.0.0"] {
            assert!(!tcp(host).is_direct(), "{host}");
        }
        let serial = LinkEndpoint::Serial {
            device: SerialDevice::new("COM3").unwrap(),
            baud: Baud::new(57_600).unwrap(),
        };
        assert!(serial.is_direct());
        let listen = |bind: &str| LinkEndpoint::UdpListen {
            bind: bind.parse().unwrap(),
        };
        assert!(listen("127.0.0.1:14550").is_direct());
        assert!(
            !listen("0.0.0.0:14550").is_direct(),
            "every interface hears it"
        );
    }

    #[test]
    fn param_name_is_mavlink_id() {
        assert!(ParamName::new("").is_none());
        assert!(ParamName::new("ABCDEFGHIJKLMNOPQ").is_none());
        assert!(ParamName::new("ARMING CHECK").is_none());
        assert!(ParamName::new("FS_THR_ENABLE").is_some());
    }
}

/// One TIMESYNC round trip to a vehicle's autopilot: the FC boot time it answered and the GCS
/// wall time that boot time maps to, half the round trip either side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockAnchor {
    pub sysid: Sysid,
    pub link: LinkId,
    /// The reply's `tc1`.
    pub fc_boot_ns: u64,
    /// The request's wall send time plus half the round trip.
    pub utc_ns: i64,
    /// Half the monotonic round trip.
    pub sigma_ns: u64,
    pub received: Stamp,
}

/// What `LinkManager::clock_anchors` publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorFeed {
    Anchor(ClockAnchor),
    /// The identity gate of the sysid changed: anchors gathered before it are not to be trusted.
    Reset(Sysid),
}
