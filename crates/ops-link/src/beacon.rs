//! Vehicle discovery by broadcast beacon on UDP 14549 (spec A-25).
//!
//! The beacon port only receives. A reply would teach the vehicle's router our address and stop
//! its broadcast, ending discovery for every other GCS. The socket lives in [`BeaconSocket`],
//! which offers no way to send.
//!
//! A beacon carries no authentication, so anyone on the LAN can claim a sysid. Discovery therefore
//! stays below everything someone configured:
//! - A discovered link opens only after its address sent 3 beacons in a row for the sysid, and
//!   moves to a new address only after the old link has not heard the sysid for 15 s and the new
//!   address sent 3 beacons in a row. Beacons from one address closer than 500 ms count once.
//! - A discovered link is bound to the sysids that beaconed for it, at most 16. The manager
//!   ignores every other sysid on it, ranks it below every configured role, never takes its frames
//!   as identity evidence, and never owns, moves or removes a link it did not discover.
//! - A discovered link serves only sysids no configured link has ever heard and whose last route
//!   was not signed. Once a configured link hears the sysid, discovery lets it go.
//! - A beacon from a loopback, unspecified, broadcast or multicast address opens nothing.
//! - A discovered link whose beacons stopped 60 s ago and that hears no vehicle is closed.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use ops_api::{LinkId, Sysid};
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
            for frame in FrameParser::new().push(&buffer[..len]) {
                if let Some(sysid) = autopilot_heartbeat(&frame.header, &frame.message) {
                    let beacon = Beacon {
                        sysid,
                        host: from.ip(),
                    };
                    if beacons.is_closed() {
                        return;
                    }
                    let _ = beacons.try_send(beacon);
                }
            }
        }
    }))
}

/// An address a vehicle can be reached at. Loopback, unspecified, broadcast and multicast
/// addresses are not.
fn usable_host(host: IpAddr) -> bool {
    match host {
        IpAddr::V4(v4) => {
            !(v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast())
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast()),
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
        let Beacon { sysid, host } = beacon;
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
