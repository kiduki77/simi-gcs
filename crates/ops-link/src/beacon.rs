//! Vehicle discovery by broadcast beacon on UDP 14549 (spec A-25).
//!
//! The beacon port only receives. A reply would teach the vehicle's router our address and stop
//! its broadcast, ending discovery for every other GCS. The socket lives in [`BeaconSocket`],
//! which offers no way to send.
//!
//! An unsigned beacon carries no authentication, so anyone on the LAN can claim a sysid. A vehicle
//! whose signing keys say `require_signed_beacon` is therefore discovered only by beacons signed
//! with its current or pending key, each with a newer signing timestamp than the last one
//! accepted. Any other beacon for it is dropped, recorded in the vehicle's signing observations
//! as unsigned, badly signed or replayed, and counts for nothing below.
//!
//! Discovery stays below everything someone configured:
//! - A discovered link opens only after its address sent 3 beacons in a row for the sysid, and
//!   moves to a new address only after the old link has not heard the sysid for 15 s and the new
//!   address sent 3 beacons in a row. Beacons from one address closer than 500 ms count once.
//! - A discovered link is bound to the sysids that beaconed for it, at most 16. The manager
//!   ignores every other sysid on it, ranks it below every configured role, never takes its frames
//!   as identity evidence, and never owns, moves or removes a link it did not discover.
//! - A discovered link serves only sysids no configured link has ever heard. Once a configured
//!   link hears the sysid, discovery lets it go.
//! - A discovered link verifies and signs with the signing table like every other link.
//! - A beacon from a loopback, unspecified, broadcast or multicast address opens nothing, an
//!   IPv4-mapped IPv6 address included.
//! - A discovered link whose beacons stopped 60 s ago and that hears no vehicle is closed.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use ops_api::{BeaconRejection, LinkId, Sysid, VehicleKeys};
use simi_mavlink::keyring::{is_signed, signed_by};
use simi_mavlink::mavlink::{MAVLinkMessageRaw, MAVLinkV2MessageRaw};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::codec::{FrameParser, autopilot_heartbeat};

pub const BEACON_PORT: u16 = 14549;
/// The old link must not have heard the sysid this long before a beacon from elsewhere replaces
/// it.
pub const REPLACE_AFTER_SILENCE: Duration = Duration::from_secs(15);
/// Consecutive beacons an address must send before a link opens or moves to it.
pub const AGREEING_BEACONS: u8 = 3;
/// Beacons for one sysid from one address closer together than this count once. A vehicle
/// beacons once a second.
pub const BEACON_MIN_GAP: Duration = Duration::from_millis(500);
/// A discovered link whose beacons stopped this long ago and that hears no vehicle is closed.
pub const DISCOVERED_EXPIRY: Duration = Duration::from_secs(60);
/// Discovered links open at once at most. Beacons beyond it open nothing.
pub const MAX_DISCOVERED_LINKS: usize = 32;
/// Sysids one discovered link serves at most.
pub const MAX_SYSIDS_PER_DISCOVERED_LINK: usize = 16;
/// How often the manager looks for discovered links to close.
const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// An autopilot HEARTBEAT that arrived on the beacon port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Beacon {
    pub sysid: Sysid,
    pub host: IpAddr,
    /// The frame, when it carries a signature. The manager checks it against the vehicle's keys.
    pub signed: Option<SignedBeacon>,
}

/// A beacon frame that carries a MAVLink 2 signature, not yet checked.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SignedBeacon(MAVLinkV2MessageRaw);

impl fmt::Debug for SignedBeacon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignedBeacon(..)")
    }
}

impl Beacon {
    /// The autopilot beacons in one datagram that came from `host`.
    pub fn parse(datagram: &[u8], host: IpAddr) -> Vec<Self> {
        let frames = FrameParser::new().push(datagram);
        let beacons = frames.into_iter().filter_map(|frame| {
            let sysid = autopilot_heartbeat(&frame.header, &frame.message)?;
            let signed = match frame.raw {
                MAVLinkMessageRaw::V2(raw) if is_signed(&raw) => Some(SignedBeacon(raw)),
                _ => None,
            };
            Some(Self {
                sysid,
                host,
                signed,
            })
        });
        beacons.collect()
    }
}

/// Spec A-25 for a vehicle whose beacons must be signed: the beacon counts when its current or
/// pending key signed it and its timestamp is newer than `floor`, the last one accepted. Returns
/// the timestamp to accept next time. With no keys (the vehicle's key is missing) nothing passes.
pub(crate) fn verify_beacon(
    beacon: &Beacon,
    keys: Option<&VehicleKeys>,
    floor: Option<u64>,
) -> Result<u64, BeaconRejection> {
    let Some(SignedBeacon(frame)) = &beacon.signed else {
        return Err(BeaconRejection::Unsigned);
    };
    let ring = keys
        .map(|keys| [Some(&keys.current), keys.pending.as_ref()])
        .unwrap_or_default();
    if !ring
        .into_iter()
        .flatten()
        .any(|key| signed_by(frame, &key.key))
    {
        return Err(BeaconRejection::BadSignature);
    }
    let timestamp = frame.signature_timestamp();
    if floor.is_some_and(|last| timestamp <= last) {
        return Err(BeaconRejection::Replay);
    }
    Ok(timestamp)
}

/// A receive-only UDP socket.
struct BeaconSocket(UdpSocket);

impl BeaconSocket {
    async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.0.recv_from(buffer).await
    }
}

/// Binds the beacon port and reports every autopilot beacon. Beacons that find `beacons` full are
/// dropped; the next one comes a second later.
pub async fn listen_beacons(
    bind: SocketAddr,
    beacons: mpsc::Sender<Beacon>,
) -> io::Result<JoinHandle<()>> {
    let socket = BeaconSocket(UdpSocket::bind(bind).await?);
    Ok(tokio::spawn(async move {
        let mut buffer = vec![0u8; 65_536];
        loop {
            let (len, from) = match socket.recv_from(&mut buffer).await {
                Ok(received) => received,
                // ICMP port unreachable from unrelated traffic surfaces here on Windows.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "beacon port failed, discovery stops");
                    return;
                }
            };
            for beacon in Beacon::parse(&buffer[..len], from.ip()) {
                if beacons.is_closed() {
                    return;
                }
                let _ = beacons.try_send(beacon);
            }
        }
    }))
}

/// An address a vehicle can be reached at. Loopback, unspecified, broadcast and multicast
/// addresses are not, and an IPv4-mapped IPv6 address is judged as the IPv4 address it carries: a
/// dual-stack socket reports 127.0.0.1 as `::ffff:127.0.0.1`.
fn usable_host(host: IpAddr) -> bool {
    match host {
        IpAddr::V4(v4) => {
            !(v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast())
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => usable_host(IpAddr::V4(v4)),
            None => !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast()),
        },
    }
}

/// What the manager does about one beacon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Discovery {
    Keep,
    Add { host: IpAddr },
    Replace { old: LinkId, host: IpAddr },
}

/// A discovered link one sysid is bound to.
#[derive(Debug, Clone, Copy)]
struct Owned {
    link: LinkId,
    host: IpAddr,
    last_beacon: Instant,
}

/// An address other than the owned one and its run of beacons.
#[derive(Debug, Clone, Copy)]
struct Agreeing {
    host: IpAddr,
    count: u8,
    last: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct Discoveries {
    owned: BTreeMap<Sysid, Owned>,
    agreeing: BTreeMap<Sysid, Agreeing>,
    next_sweep: Option<Instant>,
}

impl Discoveries {
    /// `silence` is how long a link has not heard the sysid's autopilot, counted from the link's
    /// creation when it never did.
    pub fn observe(
        &mut self,
        beacon: Beacon,
        now: Instant,
        silence: impl Fn(LinkId) -> Duration,
    ) -> Discovery {
        let Beacon { sysid, host, .. } = beacon;
        if !usable_host(host) {
            return Discovery::Keep;
        }
        if let Some(owned) = self.owned.get_mut(&sysid)
            && owned.host == host
        {
            owned.last_beacon = now;
            self.agreeing.remove(&sysid);
            return Discovery::Keep;
        }
        let run = match self.agreeing.get(&sysid) {
            Some(run)
                if run.host == host && now.saturating_duration_since(run.last) < BEACON_MIN_GAP =>
            {
                return Discovery::Keep;
            }
            Some(run) if run.host == host => run.count.saturating_add(1),
            _ => 1,
        };
        self.agreeing.insert(
            sysid,
            Agreeing {
                host,
                count: run,
                last: now,
            },
        );
        if run < AGREEING_BEACONS {
            return Discovery::Keep;
        }
        match self.owned.get(&sysid) {
            None => Discovery::Add { host },
            Some(old) if silence(old.link) >= REPLACE_AFTER_SILENCE => Discovery::Replace {
                old: old.link,
                host,
            },
            Some(_) => Discovery::Keep,
        }
    }

    /// Binds `sysid` to a discovered link at `host`.
    pub fn bind(&mut self, sysid: Sysid, link: LinkId, host: IpAddr, now: Instant) {
        self.owned.insert(
            sysid,
            Owned {
                link,
                host,
                last_beacon: now,
            },
        );
        self.agreeing.remove(&sysid);
        self.next_sweep.get_or_insert(now + SWEEP_EVERY);
    }

    /// Unbinds `sysid`. True when its link is now bound to no sysid.
    pub fn unbind(&mut self, sysid: Sysid) -> bool {
        let Some(owned) = self.owned.remove(&sysid) else {
            return false;
        };
        !self.owned.values().any(|other| other.link == owned.link)
    }

    /// Whether frames from `sysid` on the discovered `link` may be used.
    pub fn bound(&self, link: LinkId, sysid: Sysid) -> bool {
        self.owned
            .get(&sysid)
            .is_some_and(|owned| owned.link == link)
    }

    /// How many sysids are bound to `link`.
    pub fn sysids_on(&self, link: LinkId) -> usize {
        self.owned
            .values()
            .filter(|owned| owned.link == link)
            .count()
    }

    /// The discovered link `sysid` is bound to.
    pub fn link_of(&self, sysid: Sysid) -> Option<LinkId> {
        self.owned.get(&sysid).map(|owned| owned.link)
    }

    pub fn link_removed(&mut self, link: LinkId) {
        self.owned.retain(|_, owned| owned.link != link);
    }

    pub fn next_sweep(&self) -> Option<Instant> {
        self.next_sweep
    }

    /// Discovered links whose every bound sysid stopped beaconing [`DISCOVERED_EXPIRY`] ago. The
    /// caller closes those that hear no vehicle.
    pub fn sweep(&mut self, now: Instant) -> Vec<LinkId> {
        self.next_sweep = (!self.owned.is_empty()).then_some(now + SWEEP_EVERY);
        let mut links: BTreeMap<LinkId, bool> = BTreeMap::new();
        for owned in self.owned.values() {
            let stale = now.saturating_duration_since(owned.last_beacon) >= DISCOVERED_EXPIRY;
            *links.entry(owned.link).or_insert(true) &= stale;
        }
        links
            .into_iter()
            .filter(|(_, stale)| *stale)
            .map(|(link, _)| link)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_mapped_addresses_are_judged_as_ipv4() {
        let usable = |host: &str| usable_host(host.parse().unwrap());
        assert!(!usable("127.0.0.1"));
        assert!(!usable("::1"));
        assert!(!usable("::ffff:127.0.0.1"));
        assert!(!usable("::ffff:0.0.0.0"));
        assert!(!usable("::ffff:255.255.255.255"));
        assert!(!usable("::ffff:224.0.0.1"));
        assert!(usable("::ffff:192.168.0.10"));
        assert!(usable("192.168.0.10"));
        assert!(usable("fe80::1"));
    }
}
