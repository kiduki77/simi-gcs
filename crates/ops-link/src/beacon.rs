//! Vehicle discovery by broadcast beacon on UDP 14549 (spec A-25).
//!
//! The beacon port only receives. A reply would teach the vehicle's router our address and stop
//! its broadcast, ending discovery for every other GCS. The socket lives in [`BeaconSocket`],
//! which offers no way to send.
//!
//! A beacon carries no authentication, so anyone on the LAN can claim a sysid. A discovered link
//! moves to a new address only after the old link has been silent for 15 s and the new address
//! sent 3 beacons in a row.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::time::Duration;

use ops_api::{LinkId, Sysid};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::codec::{FrameParser, autopilot_heartbeat};

pub const BEACON_PORT: u16 = 14549;
/// The old link must be silent this long before a beacon from elsewhere replaces it.
pub const REPLACE_AFTER_SILENCE: Duration = Duration::from_secs(15);
/// Consecutive beacons the new address must send before it replaces the old link.
pub const AGREEING_BEACONS: u8 = 3;

/// Where to listen and which port a discovered vehicle takes link traffic on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BeaconConfig {
    pub bind: SocketAddr,
    pub link_port: NonZeroU16,
}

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

/// What the manager does about one beacon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Discovery {
    Keep,
    Add { host: IpAddr },
    Replace { old: LinkId, host: IpAddr },
}

#[derive(Debug, Default)]
pub(crate) struct Discoveries {
    /// The discovered link per vehicle and the address it goes to.
    owned: BTreeMap<Sysid, (LinkId, IpAddr)>,
    /// An address other than the owned one and how many beacons in a row it sent.
    agreeing: BTreeMap<Sysid, (IpAddr, u8)>,
}

impl Discoveries {
    /// `silence` is how long the link has not heard an autopilot HEARTBEAT, `None` when never.
    pub fn observe(
        &mut self,
        beacon: Beacon,
        silence: impl Fn(LinkId) -> Option<Duration>,
    ) -> Discovery {
        let Beacon { sysid, host } = beacon;
        let owned = self.owned.get(&sysid).copied();
        if owned.is_some_and(|(_, owned_host)| owned_host == host) {
            self.agreeing.remove(&sysid);
            return Discovery::Keep;
        }
        let count = match self.agreeing.get(&sysid) {
            Some((candidate, count)) if *candidate == host => count.saturating_add(1),
            _ => 1,
        };
        self.agreeing.insert(sysid, (host, count));
        let Some((old, _)) = owned else {
            return Discovery::Add { host };
        };
        let silent_long = silence(old).is_none_or(|silent| silent >= REPLACE_AFTER_SILENCE);
        if silent_long && count >= AGREEING_BEACONS {
            Discovery::Replace { old, host }
        } else {
            Discovery::Keep
        }
    }

    pub fn added(&mut self, sysid: Sysid, link: LinkId, host: IpAddr) {
        self.owned.insert(sysid, (link, host));
        self.agreeing.remove(&sysid);
    }

    pub fn link_removed(&mut self, link: LinkId) {
        self.owned.retain(|_, (owned, _)| *owned != link);
    }
}
