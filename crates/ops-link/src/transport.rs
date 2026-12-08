//! Byte pipes to vehicles: UDP server and client, TCP client, serial. The link task frames, signs
//! and parses; a transport only moves bytes and, on a shared UDP listen socket, remembers which
//! source address speaks for which vehicle.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Instant;

use ops_api::link::BoxFuture;
use ops_api::{LinkEndpoint, Sysid};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio_serial::{SerialPortBuilderExt, SerialStream};

use crate::link_task::HEARTBEAT_TIMEOUT;

const DATAGRAM_MAX: usize = 65_536;
const STREAM_READ_MAX: usize = 4_096;
/// One UDP listen socket answers at most this many (source, vehicle) pairs.
const UDP_PEER_MAX: usize = 250;

/// What one receive brought. A datagram is parsed on its own; stream bytes continue the frame
/// the previous read left unfinished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Stream(Vec<u8>),
    Datagram { bytes: Vec<u8>, from: SocketAddr },
}

/// Who a frame is for. A frame addressed to one vehicle never reaches another vehicle's source
/// address on a shared socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    Everyone,
    Vehicle(Sysid),
}

/// A byte pipe to vehicles.
pub trait Transport: Send + 'static {
    /// The next bytes received, never empty. Must be cancel safe. An error means the transport is
    /// down and the task will reopen it; errors a transport can live through are its own business.
    fn recv(&mut self) -> impl Future<Output = io::Result<Inbound>> + Send;

    /// Sends bytes holding whole frames. The task ignores the result apart from logging it.
    fn send(
        &mut self,
        bytes: &[u8],
        to: Destination,
    ) -> impl Future<Output = io::Result<()>> + Send;

    /// The datagram source `from` just sent a valid autopilot HEARTBEAT for `sysid`, after the
    /// signature check. A transport that answers many sources on one socket answers it, for
    /// `sysid`, until it stays silent for [`HEARTBEAT_TIMEOUT`].
    fn admit_peer(&mut self, _from: SocketAddr, _sysid: Sysid) {}
}

/// Opens a fresh transport. Called at start, after the transport fails, and when a dead link is
/// reopened.
pub trait Connect: Send + 'static {
    type Transport: Transport;

    fn connect(&self) -> BoxFuture<'static, io::Result<Self::Transport>>;
}

/// The real transports.
#[derive(Debug, Clone)]
pub struct EndpointConnector(LinkEndpoint);

impl EndpointConnector {
    pub fn new(endpoint: LinkEndpoint) -> Self {
        Self(endpoint)
    }
}

impl Connect for EndpointConnector {
    type Transport = EndpointTransport;

    fn connect(&self) -> BoxFuture<'static, io::Result<EndpointTransport>> {
        let endpoint = self.0.clone();
        Box::pin(async move { EndpointTransport::open(endpoint).await })
    }
}

#[derive(Debug)]
pub struct EndpointTransport {
    io: EndpointIo,
    buffer: Box<[u8]>,
}

#[derive(Debug)]
enum EndpointIo {
    /// A swarm shares one listen port from many source ports.
    UdpListen {
        socket: UdpSocket,
        peers: UdpPeers,
    },
    UdpClient {
        socket: UdpSocket,
        remote: SocketAddr,
    },
    Tcp(TcpStream),
    Serial(SerialStream),
}

/// Sources on a UDP listen socket that sent a valid autopilot HEARTBEAT within
/// [`HEARTBEAT_TIMEOUT`], per vehicle. Anything else that reaches the port hears nothing back. A
/// full table refuses newcomers rather than cut off a vehicle it already answers.
#[derive(Debug, Default)]
struct UdpPeers {
    last_heard: Vec<(SocketAddr, Sysid, Instant)>,
}

impl UdpPeers {
    fn admit(&mut self, from: SocketAddr, sysid: Sysid, now: Instant) {
        self.expire(now);
        let known = self
            .last_heard
            .iter_mut()
            .find(|(addr, vehicle, _)| *addr == from && *vehicle == sysid);
        if let Some((_, _, at)) = known {
            *at = now;
        } else if self.last_heard.len() < UDP_PEER_MAX {
            self.last_heard.push((from, sysid, now));
        }
    }

    /// Every live address `to` reaches, each once.
    fn live(&mut self, to: Destination, now: Instant) -> Vec<SocketAddr> {
        self.expire(now);
        let mut addrs: Vec<SocketAddr> = Vec::new();
        for (addr, sysid, _) in &self.last_heard {
            let wanted = match to {
                Destination::Everyone => true,
                Destination::Vehicle(target) => *sysid == target,
            };
            if wanted && !addrs.contains(addr) {
                addrs.push(*addr);
            }
        }
        addrs
    }

    fn expire(&mut self, now: Instant) {
        self.last_heard
            .retain(|(_, _, at)| now.saturating_duration_since(*at) < HEARTBEAT_TIMEOUT);
    }
}

fn clock() -> Instant {
    tokio::time::Instant::now().into_std()
}

impl EndpointTransport {
    async fn open(endpoint: LinkEndpoint) -> io::Result<Self> {
        let (io, buffer_len) = match endpoint {
            LinkEndpoint::UdpListen { bind } => {
                let socket = UdpSocket::bind(bind).await?;
                let peers = UdpPeers::default();
                (EndpointIo::UdpListen { socket, peers }, DATAGRAM_MAX)
            }
            LinkEndpoint::UdpClient { host, port } => {
                let remote = lookup_host((host.as_str(), port.get()))
                    .await?
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
                let local: SocketAddr = if remote.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                }
                .parse()
                .expect("unspecified address literal");
                let socket = UdpSocket::bind(local).await?;
                socket.connect(remote).await?;
                (EndpointIo::UdpClient { socket, remote }, DATAGRAM_MAX)
            }
            LinkEndpoint::TcpClient { host, port } => {
                let stream = TcpStream::connect((host.as_str(), port.get())).await?;
                stream.set_nodelay(true)?;
                (EndpointIo::Tcp(stream), STREAM_READ_MAX)
            }
            LinkEndpoint::Serial { device, baud } => {
                // Opening a serial device blocks, for seconds on some USB drivers.
                let port = tokio::task::spawn_blocking(move || {
                    tokio_serial::new(device.as_str(), baud.get()).open_native_async()
                })
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::from)?;
                (EndpointIo::Serial(port), STREAM_READ_MAX)
            }
        };
        Ok(Self {
            io,
            buffer: vec![0; buffer_len].into_boxed_slice(),
        })
    }
}

/// ICMP port unreachable surfaces as a receive error on the next read: on Windows for any UDP
/// socket, elsewhere for a connected one. The socket still works.
fn udp_survivable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "transport closed")
}

impl Transport for EndpointTransport {
    async fn recv(&mut self) -> io::Result<Inbound> {
        let buffer = &mut self.buffer;
        loop {
            let received = match &mut self.io {
                EndpointIo::UdpListen { socket, .. } => socket
                    .recv_from(buffer)
                    .await
                    .map(|(len, from)| (len, Some(from))),
                EndpointIo::UdpClient { socket, remote } => {
                    socket.recv(buffer).await.map(|len| (len, Some(*remote)))
                }
                EndpointIo::Tcp(stream) => match stream.read(buffer).await? {
                    0 => return Err(closed()),
                    len => Ok((len, None)),
                },
                EndpointIo::Serial(port) => match port.read(buffer).await? {
                    0 => return Err(closed()),
                    len => Ok((len, None)),
                },
            };
            match received {
                Ok((0, _)) => {}
                Ok((len, from)) => {
                    let bytes = buffer[..len].to_vec();
                    return Ok(match from {
                        Some(from) => Inbound::Datagram { bytes, from },
                        None => Inbound::Stream(bytes),
                    });
                }
                Err(error) if udp_survivable(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    async fn send(&mut self, bytes: &[u8], to: Destination) -> io::Result<()> {
        match &mut self.io {
            EndpointIo::UdpListen { socket, peers } => {
                let mut result = Ok(());
                for peer in peers.live(to, clock()) {
                    if let Err(error) = socket.send_to(bytes, peer).await {
                        result = Err(error);
                    }
                }
                result
            }
            EndpointIo::UdpClient { socket, .. } => socket.send(bytes).await.map(drop),
            EndpointIo::Tcp(stream) => stream.write_all(bytes).await,
            EndpointIo::Serial(port) => port.write_all(bytes).await,
        }
    }

    fn admit_peer(&mut self, from: SocketAddr, sysid: Sysid) {
        if let EndpointIo::UdpListen { peers, .. } = &mut self.io {
            peers.admit(from, sysid, clock());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn sysid(value: u8) -> Sysid {
        Sysid::new(value).unwrap()
    }

    #[test]
    fn udp_peers_expire_after_silence_and_are_capped() {
        let start = Instant::now();
        let mut peers = UdpPeers::default();
        peers.admit(addr(1), sysid(1), start);
        peers.admit(addr(2), sysid(2), start + Duration::from_secs(3));
        peers.admit(addr(1), sysid(1), start + Duration::from_secs(4));
        let at = start + Duration::from_secs(4);
        assert_eq!(peers.live(Destination::Everyone, at), [addr(1), addr(2)]);
        let just_after = at + HEARTBEAT_TIMEOUT;
        assert_eq!(
            peers.live(Destination::Everyone, just_after - Duration::from_millis(1)),
            [addr(1)]
        );
        assert_eq!(peers.live(Destination::Everyone, just_after), []);

        for port in 0..=u16::try_from(UDP_PEER_MAX).unwrap() {
            peers.admit(addr(1000 + port), sysid(1), just_after);
        }
        let live = peers.live(Destination::Everyone, just_after);
        assert_eq!(live.len(), UDP_PEER_MAX);
        assert!(
            !live.contains(&addr(1000 + 250)),
            "a full table refuses a newcomer"
        );
    }

    #[test]
    fn a_vehicle_frame_reaches_only_its_own_sources() {
        let now = Instant::now();
        let mut peers = UdpPeers::default();
        peers.admit(addr(1), sysid(11), now);
        peers.admit(addr(2), sysid(12), now);
        peers.admit(addr(3), sysid(11), now);
        assert_eq!(
            peers.live(Destination::Vehicle(sysid(11)), now),
            [addr(1), addr(3)]
        );
        assert_eq!(peers.live(Destination::Vehicle(sysid(12)), now), [addr(2)]);
        assert_eq!(peers.live(Destination::Vehicle(sysid(13)), now), []);
        assert_eq!(
            peers.live(Destination::Everyone, now),
            [addr(1), addr(2), addr(3)]
        );
    }
}

/// A serial port this PC has, as the operating system describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialPortInfo {
    pub device: String,
    pub description: Option<String>,
    pub manufacturer: Option<String>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
}

/// The serial ports this PC has, sorted by device name without case. Blocks while the system
/// enumerates them.
pub fn serial_ports() -> io::Result<Vec<SerialPortInfo>> {
    let mut ports: Vec<SerialPortInfo> = tokio_serial::available_ports()
        .map_err(io::Error::other)?
        .into_iter()
        .map(|port| match port.port_type {
            tokio_serial::SerialPortType::UsbPort(usb) => SerialPortInfo {
                device: port.port_name,
                description: usb.product,
                manufacturer: usb.manufacturer,
                vid: Some(usb.vid),
                pid: Some(usb.pid),
            },
            _ => SerialPortInfo {
                device: port.port_name,
                description: None,
                manufacturer: None,
                vid: None,
                pid: None,
            },
        })
        .collect();
    ports.sort_by_key(|port| port.device.to_lowercase());
    Ok(ports)
}
