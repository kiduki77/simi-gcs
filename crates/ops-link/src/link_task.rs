//! One tokio task per link. It owns the transport, sends the GCS HEARTBEAT and stream requests,
//! and decides link and route death from silence alone (spec A-20). Send errors are never
//! evidence: a UDP send succeeds into nothing, and a radio can lose the uplink while the downlink
//! still works.
//!
//! The task never waits on its manager. Phase and route events queue inside the task until the
//! event channel has room; frames that find the channel full are dropped and counted. A stalled
//! manager therefore cannot stop the GCS HEARTBEAT, delay a death, or cause a false one.
//!
//! All timing reads tokio's clock, so a test with paused time drives every deadline exactly.

use std::collections::VecDeque;
use std::future::{Future, pending, ready};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ops_api::link::BoxFuture;
use ops_api::{LinkEndpoint, LinkId, LinkPhase, MavlinkFrame, Stamp, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    CAMERA_TRIGGER_DATA, COMMAND_LONG_DATA, HEARTBEAT_DATA, HOME_POSITION_DATA, MavAutopilot,
    MavCmd, MavMessage, MavModeFlag, MavState, MavType, SYSTEM_TIME_DATA,
};
use simi_mavlink::mavlink::error::MessageReadError;
use simi_mavlink::mavlink::{self, MavHeader, MavlinkReader, MessageData};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};
use tokio_serial::{SerialPortBuilderExt, SerialStream};

use crate::route_expiry::VehicleRoutes;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
pub const STREAM_REQUEST_INTERVAL: Duration = Duration::from_secs(30);
/// Silence after the last autopilot HEARTBEAT that kills a link, and on a shared link one
/// vehicle's route.
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
/// Silence after the transport first opens, before any HEARTBEAT, that kills a link. Longer
/// because a vehicle that is still booting looks the same as a dead one.
pub const FIRST_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);

/// Our identity on every link. Gimbal manager commands carry these values as parameters, and PX4
/// takes component 0 as primary control.
pub const GCS_SYSTEM_ID: u8 = 255;
pub const GCS_COMPONENT_ID: u8 = 0;

/// The component every autopilot is addressed at. An autopilot that sends from component 0 is
/// answered here too.
const AUTOPILOT_COMPONENT: u8 = 1;

const REOPEN_DELAY: Duration = Duration::from_secs(1);
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// A write stuck this long means the peer stopped reading. The partial frame corrupts the stream,
/// so the transport is reopened. The link phase does not change.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);
const CONTROL_QUEUE: usize = 256;
const DATAGRAM_MAX: usize = 65_536;
const STREAM_READ_MAX: usize = 4_096;
/// One UDP listen socket answers at most this many vehicles, one per valid sysid.
const UDP_PEER_MAX: usize = 250;
/// Reads already waiting that a deadline check takes in first, so a HEARTBEAT that arrived while
/// the task was not scheduled still counts.
const DRAIN_MAX: usize = 256;

/// Requested telemetry rate for MAV_DATA_STREAM_ALL, 1 to 50 Hz. ArduPilot follows it; PX4
/// streams by its own MAVLink instance settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRate(u8);

impl StreamRate {
    pub const fn new(hz: u8) -> Option<Self> {
        match hz {
            1..=50 => Some(Self(hz)),
            _ => None,
        }
    }

    pub const fn hz(self) -> u8 {
        self.0
    }
}

/// What a link task reports to its manager, in the order it happened.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every event is a frame; boxing would allocate once per frame"
)]
pub enum LinkEvent {
    /// A decoded frame, after the phase and route events it caused. Dropped, never delayed, when
    /// the event channel is full; [`LinkHandle::dropped_frames`] counts them.
    Frame(MavlinkFrame),
    /// Sent whenever the phase value changes, so `Alive` repeats with each autopilot HEARTBEAT.
    /// While the manager lags, queued `Alive` events collapse into the newest one.
    Phase { link: LinkId, phase: LinkPhase },
    /// A vehicle's autopilot was heard on this link for the first time since it last expired.
    VehicleHeard {
        link: LinkId,
        sysid: Sysid,
        autopilot_component: u8,
        at: Stamp,
    },
    /// The vehicle sent no autopilot HEARTBEAT on this link for [`HEARTBEAT_TIMEOUT`], whatever
    /// the other vehicles on the link did. Every vehicle on a dying link expires before the link
    /// reports `Dead`.
    VehicleExpired {
        link: LinkId,
        sysid: Sysid,
        last_heartbeat: Stamp,
    },
}

/// What one receive brought. A datagram is parsed on its own; stream bytes continue the frame
/// the previous read left unfinished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Stream(Vec<u8>),
    Datagram { bytes: Vec<u8>, from: SocketAddr },
}

/// A byte pipe to vehicles. The link task frames and parses; the transport only moves bytes.
pub trait Transport: Send + 'static {
    /// The next bytes received, never empty. Must be cancel safe. An error means the transport is
    /// down and the task will reopen it; errors a transport can live through are its own business.
    fn recv(&mut self) -> impl Future<Output = io::Result<Inbound>> + Send;

    /// Sends bytes holding whole frames. The task ignores the result apart from logging it.
    fn send(&mut self, bytes: &[u8]) -> impl Future<Output = io::Result<()>> + Send;

    /// The datagram source `from` just sent a valid autopilot HEARTBEAT. A transport that answers
    /// many sources on one socket answers it until it stays silent for [`HEARTBEAT_TIMEOUT`].
    fn admit_peer(&mut self, _from: SocketAddr) {}
}

/// Opens a fresh transport. Called at start, after the transport fails, and when a dead link is
/// reopened.
pub trait Connect: Send + 'static {
    type Transport: Transport;

    fn connect(&self) -> BoxFuture<'static, io::Result<Self::Transport>>;
}

/// The real transports: UDP server and client, TCP client, serial.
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
    /// A swarm shares one listen port from many source ports, so replies go to every admitted
    /// peer.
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
/// [`HEARTBEAT_TIMEOUT`]. Anything else that reaches the port hears nothing back. A full table
/// refuses newcomers rather than cut off a vehicle it already answers.
#[derive(Debug, Default)]
struct UdpPeers {
    last_heard: Vec<(SocketAddr, Instant)>,
}

impl UdpPeers {
    fn admit(&mut self, from: SocketAddr, now: Instant) {
        self.expire(now);
        if let Some((_, at)) = self.last_heard.iter_mut().find(|(addr, _)| *addr == from) {
            *at = now;
        } else if self.last_heard.len() < UDP_PEER_MAX {
            self.last_heard.push((from, now));
        }
    }

    fn live(&mut self, now: Instant) -> Vec<SocketAddr> {
        self.expire(now);
        self.last_heard.iter().map(|(addr, _)| *addr).collect()
    }

    fn expire(&mut self, now: Instant) {
        self.last_heard
            .retain(|(_, at)| now.saturating_duration_since(*at) < HEARTBEAT_TIMEOUT);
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

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.io {
            EndpointIo::UdpListen { socket, peers } => {
                let mut result = Ok(());
                for peer in peers.live(clock()) {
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

    fn admit_peer(&mut self, from: SocketAddr) {
        if let EndpointIo::UdpListen { peers, .. } = &mut self.io {
            peers.admit(from, clock());
        }
    }
}

/// The manager's side of a running link task. Dropping it stops the task and closes its socket
/// or port.
#[derive(Debug)]
pub struct LinkHandle {
    id: LinkId,
    outbound: mpsc::Sender<MavMessage>,
    stream_rate: watch::Sender<StreamRate>,
    dropped_frames: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// The task has not caught up with earlier messages.
    Full,
    /// The task has stopped because its event receiver was dropped.
    Closed,
}

impl LinkHandle {
    pub fn id(&self) -> LinkId {
        self.id
    }

    /// Queues a message to send with the GCS header. There is no delivery report: while the
    /// transport is down the message is dropped, and a vehicle's answer is the only evidence.
    pub fn send(&self, message: MavMessage) -> Result<(), QueueError> {
        self.outbound
            .try_send(message)
            .map_err(|error| match error {
                TrySendError::Full(_) => QueueError::Full,
                TrySendError::Closed(_) => QueueError::Closed,
            })
    }

    /// Takes effect at the next periodic stream request and for every vehicle heard after now.
    pub fn set_stream_rate(&self, rate: StreamRate) {
        self.stream_rate.send_replace(rate);
    }

    /// Frames this link dropped because the event channel was full.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Stops the task and waits until its socket or port is closed, so the endpoint can be
    /// opened again at once. A serial open still running on the blocking pool releases the port
    /// when it finishes.
    pub async fn close(mut self) {
        self.task.abort();
        // Cancelled, or a panic that already reached the panic hook.
        let _ = (&mut self.task).await;
    }
}

impl Drop for LinkHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a link task on the current tokio runtime. Several links may share one `events` sender.
pub fn spawn_link<C: Connect>(
    id: LinkId,
    connector: C,
    stream_rate: StreamRate,
    events: mpsc::Sender<LinkEvent>,
) -> LinkHandle {
    let (outbound, outbound_rx) = mpsc::channel(CONTROL_QUEUE);
    let (rate_tx, rate_rx) = watch::channel(stream_rate);
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let task = LinkTask::new(id, connector, rate_rx, events, dropped_frames.clone());
    let task = tokio::spawn(task.run(outbound_rx));
    LinkHandle {
        id,
        outbound,
        stream_rate: rate_tx,
        dropped_frames,
        task,
    }
}

/// The event receiver is gone; the task stops.
struct ManagerGone;

enum Slot<T> {
    Down { retry_at: Instant },
    Opening(BoxFuture<'static, io::Result<T>>),
    Up { transport: T, opened_at: Instant },
}

enum TransportWake<T> {
    Opened(io::Result<T>),
    Received(io::Result<Inbound>),
}

impl<T: Transport> Slot<T> {
    async fn next(&mut self) -> TransportWake<T> {
        match self {
            Slot::Down { .. } => pending().await,
            Slot::Opening(opening) => TransportWake::Opened(opening.await),
            Slot::Up { transport, .. } => TransportWake::Received(transport.recv().await),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "lives for one loop turn on the stack"
)]
enum Wake<T> {
    Timer,
    Outbound(Option<MavMessage>),
    Room(Result<mpsc::OwnedPermit<LinkEvent>, mpsc::error::SendError<()>>),
    Transport(TransportWake<T>),
}

struct LinkTask<C: Connect> {
    id: LinkId,
    connector: C,
    events: mpsc::Sender<LinkEvent>,
    /// Phase and route events waiting for room in `events`, oldest first. Frames never queue.
    backlog: VecDeque<LinkEvent>,
    dropped_frames: Arc<AtomicU64>,
    stream_rate: watch::Receiver<StreamRate>,
    phase: LinkPhase,
    /// When the transport first opened. The first-HEARTBEAT deadline counts from here.
    first_open: Option<Instant>,
    routes: VehicleRoutes,
    slot: Slot<C::Transport>,
    parser: FrameParser,
    sequence: u8,
    heartbeat_due: Instant,
    streams_due: Instant,
}

fn now() -> Stamp {
    Stamp {
        wall: SystemTime::now(),
        mono: clock(),
    }
}

/// The stamp of an earlier monotonic instant, with wall time moved back by the same amount.
fn stamp_at(at: Stamp, mono: Instant) -> Stamp {
    let ago = at.mono.saturating_duration_since(mono);
    Stamp {
        wall: at.wall.checked_sub(ago).unwrap_or(at.wall),
        mono,
    }
}

impl<C: Connect> LinkTask<C> {
    fn new(
        id: LinkId,
        connector: C,
        stream_rate: watch::Receiver<StreamRate>,
        events: mpsc::Sender<LinkEvent>,
        dropped_frames: Arc<AtomicU64>,
    ) -> Self {
        let start = now();
        Self {
            id,
            connector,
            events,
            backlog: VecDeque::new(),
            dropped_frames,
            stream_rate,
            phase: LinkPhase::Opening { since: start },
            first_open: None,
            routes: VehicleRoutes::default(),
            slot: Slot::Down {
                retry_at: start.mono,
            },
            parser: FrameParser::new(),
            sequence: 0,
            heartbeat_due: start.mono,
            streams_due: start.mono + STREAM_REQUEST_INTERVAL,
        }
    }

    async fn run(mut self, mut outbound: mpsc::Receiver<MavMessage>) {
        let phase = self.phase;
        self.report(LinkEvent::Phase {
            link: self.id,
            phase,
        });
        loop {
            if self.flush().is_err() {
                return;
            }
            let wake_at = tokio::time::Instant::from_std(self.next_wake());
            let backlogged = !self.backlog.is_empty();
            // Timers first: steady inbound traffic must not delay the GCS HEARTBEAT or a death.
            let wake = tokio::select! {
                biased;
                () = sleep_until(wake_at) => Wake::Timer,
                message = outbound.recv() => Wake::Outbound(message),
                permit = self.events.clone().reserve_owned(), if backlogged => Wake::Room(permit),
                woke = self.slot.next() => Wake::Transport(woke),
            };
            let at = now();
            let handled = match wake {
                Wake::Timer => self.on_timers(at).await,
                Wake::Outbound(Some(message)) => {
                    self.transmit(&message).await;
                    Ok(())
                }
                Wake::Outbound(None) => return,
                Wake::Room(Ok(permit)) => {
                    permit.send(self.backlog.pop_front().expect("backlog was not empty"));
                    Ok(())
                }
                Wake::Room(Err(_)) => return,
                Wake::Transport(TransportWake::Opened(Ok(transport))) => {
                    tracing::debug!(link = self.id.get(), "link transport open");
                    self.parser = FrameParser::new();
                    self.slot = Slot::Up {
                        transport,
                        opened_at: at.mono,
                    };
                    self.first_open.get_or_insert(at.mono);
                    self.heartbeat_due = at.mono;
                    Ok(())
                }
                Wake::Transport(TransportWake::Opened(Err(error))) => {
                    tracing::debug!(link = self.id.get(), %error, "link transport did not open");
                    self.close_transport(at.mono + REOPEN_DELAY);
                    Ok(())
                }
                Wake::Transport(TransportWake::Received(received)) => {
                    self.on_received(received, at).await
                }
            };
            if handled.is_err() {
                return;
            }
        }
    }

    fn death_deadline(&self) -> Option<Instant> {
        match self.phase {
            LinkPhase::Opening { .. } => self
                .first_open
                .map(|opened| opened + FIRST_HEARTBEAT_TIMEOUT),
            LinkPhase::Alive { last_heartbeat } => Some(last_heartbeat.mono + HEARTBEAT_TIMEOUT),
            LinkPhase::Dead { .. } => None,
        }
    }

    /// A dead link whose fresh transport stays silent gets another fresh one, for peers that
    /// accept a connection and never forward anything (a half-open router session).
    fn dead_reopen_at(&self) -> Option<Instant> {
        match (&self.phase, &self.slot) {
            (LinkPhase::Dead { .. }, Slot::Up { opened_at, .. }) => {
                Some(*opened_at + FIRST_HEARTBEAT_TIMEOUT)
            }
            _ => None,
        }
    }

    fn next_wake(&self) -> Instant {
        let retry_at = match self.slot {
            Slot::Down { retry_at } => Some(retry_at),
            _ => None,
        };
        [
            Some(self.heartbeat_due),
            Some(self.streams_due),
            self.routes.next_expiry(),
            self.death_deadline(),
            self.dead_reopen_at(),
            retry_at,
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("heartbeat_due is always set")
    }

    async fn on_timers(&mut self, at: Stamp) -> Result<(), ManagerGone> {
        let silence_due = [self.routes.next_expiry(), self.death_deadline()]
            .into_iter()
            .flatten()
            .any(|deadline| deadline <= at.mono);
        if silence_due {
            self.drain_ready(at).await?;
        }
        let link = self.id;
        for (sysid, seen) in self.routes.expire(at.mono) {
            self.report(LinkEvent::VehicleExpired {
                link,
                sysid,
                last_heartbeat: seen.last_heartbeat,
            });
        }
        if let Some(deadline) = self.death_deadline().filter(|due| *due <= at.mono) {
            self.set_phase(LinkPhase::Dead {
                since: stamp_at(at, deadline),
            });
            self.close_transport(at.mono);
        }
        if self.dead_reopen_at().is_some_and(|due| due <= at.mono) {
            self.close_transport(at.mono);
        }
        if let Slot::Down { retry_at } = self.slot
            && retry_at <= at.mono
        {
            let opening = self.connector.connect();
            self.slot = Slot::Opening(Box::pin(async move {
                timeout(OPEN_TIMEOUT, opening)
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
            }));
        }
        if self.heartbeat_due <= at.mono {
            self.heartbeat_due = at.mono + HEARTBEAT_INTERVAL;
            self.transmit(&gcs_heartbeat()).await;
        }
        if self.streams_due <= at.mono {
            self.streams_due = at.mono + STREAM_REQUEST_INTERVAL;
            let heard: Vec<_> = self.routes.iter().map(|(sysid, _)| sysid).collect();
            for sysid in heard {
                self.request_streams(sysid).await;
            }
        }
        Ok(())
    }

    /// Takes in what the transport already holds, without waiting.
    async fn drain_ready(&mut self, at: Stamp) -> Result<(), ManagerGone> {
        for _ in 0..DRAIN_MAX {
            let Slot::Up { transport, .. } = &mut self.slot else {
                return Ok(());
            };
            let waiting = tokio::select! {
                biased;
                received = transport.recv() => Some(received),
                () = ready(()) => None,
            };
            let Some(received) = waiting else {
                return Ok(());
            };
            self.on_received(received, at).await?;
        }
        Ok(())
    }

    async fn on_received(
        &mut self,
        received: io::Result<Inbound>,
        at: Stamp,
    ) -> Result<(), ManagerGone> {
        match received {
            Ok(inbound) => self.on_inbound(inbound, at).await,
            Err(error) => {
                tracing::debug!(link = self.id.get(), %error, "link transport failed");
                self.close_transport(at.mono + REOPEN_DELAY);
                Ok(())
            }
        }
    }

    async fn on_inbound(&mut self, inbound: Inbound, at: Stamp) -> Result<(), ManagerGone> {
        let frames = match inbound {
            Inbound::Stream(bytes) => self.parser.push(&bytes),
            Inbound::Datagram { bytes, from } => {
                let frames = FrameParser::new().push(&bytes);
                let from_autopilot = frames
                    .iter()
                    .any(|(header, message)| autopilot_heartbeat(header, message).is_some());
                if from_autopilot && let Slot::Up { transport, .. } = &mut self.slot {
                    transport.admit_peer(from);
                }
                frames
            }
        };
        for (header, message) in frames {
            if let Some(sysid) = autopilot_heartbeat(&header, &message) {
                self.set_phase(LinkPhase::Alive { last_heartbeat: at });
                if self.routes.heartbeat(sysid, at) {
                    self.report(LinkEvent::VehicleHeard {
                        link: self.id,
                        sysid,
                        autopilot_component: AUTOPILOT_COMPONENT,
                        at,
                    });
                    self.request_streams(sysid).await;
                }
            }
            self.frame(MavlinkFrame {
                link: self.id,
                header,
                message,
                received: at,
            })?;
        }
        Ok(())
    }

    fn set_phase(&mut self, phase: LinkPhase) {
        if self.phase == phase {
            return;
        }
        self.phase = phase;
        self.report(LinkEvent::Phase {
            link: self.id,
            phase,
        });
    }

    /// Queues an event the manager must not miss.
    fn report(&mut self, event: LinkEvent) {
        let alive = |event: &LinkEvent| {
            matches!(
                event,
                LinkEvent::Phase {
                    phase: LinkPhase::Alive { .. },
                    ..
                }
            )
        };
        match self.backlog.back_mut() {
            Some(last) if alive(last) && alive(&event) => *last = event,
            _ => self.backlog.push_back(event),
        }
    }

    /// Sends a frame now if the channel has room and nothing waits ahead of it, else drops it.
    fn frame(&mut self, frame: MavlinkFrame) -> Result<(), ManagerGone> {
        self.flush()?;
        let sent = if self.backlog.is_empty() {
            match self.events.try_send(LinkEvent::Frame(frame)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => false,
                Err(TrySendError::Closed(_)) => return Err(ManagerGone),
            }
        } else {
            false
        };
        if !sent {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Moves queued events into the channel while it has room.
    fn flush(&mut self) -> Result<(), ManagerGone> {
        while let Some(event) = self.backlog.pop_front() {
            match self.events.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    self.backlog.push_front(event);
                    return Ok(());
                }
                Err(TrySendError::Closed(_)) => return Err(ManagerGone),
            }
        }
        Ok(())
    }

    fn close_transport(&mut self, retry_at: Instant) {
        self.slot = Slot::Down { retry_at };
    }

    async fn request_streams(&mut self, sysid: Sysid) {
        let rate = *self.stream_rate.borrow();
        for message in stream_requests(sysid.get(), AUTOPILOT_COMPONENT, rate) {
            self.transmit(&message).await;
        }
    }

    async fn transmit(&mut self, message: &MavMessage) {
        let Slot::Up { transport, .. } = &mut self.slot else {
            return;
        };
        let header = MavHeader {
            system_id: u32::from(GCS_SYSTEM_ID),
            component_id: GCS_COMPONENT_ID,
            sequence: self.sequence,
        };
        self.sequence = self.sequence.wrapping_add(1);
        let mut bytes = Vec::new();
        if let Err(error) = mavlink::write_v2_msg(&mut bytes, header, message) {
            tracing::warn!(link = self.id.get(), ?error, "frame did not encode");
            return;
        }
        match timeout(SEND_TIMEOUT, transport.send(&bytes)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(link = self.id.get(), %error, "send failed");
            }
            Err(_) => {
                tracing::debug!(link = self.id.get(), "send stuck, reopening transport");
                self.close_transport(clock() + REOPEN_DELAY);
            }
        }
    }
}

/// A HEARTBEAT that keeps a link and a route alive: from an autopilot (not MAV_AUTOPILOT_INVALID,
/// not a GCS) at component 0 or 1, from a valid sysid. A companion computer that reports itself
/// as a generic autopilot from component 191 does not count.
fn autopilot_heartbeat(header: &MavHeader, message: &MavMessage) -> Option<Sysid> {
    let MavMessage::HEARTBEAT(heartbeat) = message else {
        return None;
    };
    if heartbeat.autopilot == MavAutopilot::MAV_AUTOPILOT_INVALID
        || heartbeat.mavtype == MavType::MAV_TYPE_GCS
        || !matches!(header.component_id, 0 | 1)
    {
        return None;
    }
    u8::try_from(header.system_id).ok().and_then(Sysid::new)
}

fn gcs_heartbeat() -> MavMessage {
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode: 0,
        mavtype: MavType::MAV_TYPE_GCS,
        autopilot: MavAutopilot::MAV_AUTOPILOT_INVALID,
        base_mode: MavModeFlag::empty(),
        system_status: MavState::MAV_STATE_ACTIVE,
        mavlink_version: 3,
    })
}

/// Everything a vehicle needs asked for before it streams telemetry. ArduPilot sends only
/// HEARTBEAT until asked and forgets on an autopilot reboot, so the request repeats. HOME_POSITION
/// and SYSTEM_TIME are not in MAV_DATA_STREAM_ALL, and PX4 does not send CAMERA_TRIGGER on the GCS
/// instance unless asked. AUTOPILOT_VERSION is asked again to catch a firmware change behind a
/// link that stayed up.
#[expect(
    deprecated,
    reason = "ArduPilot streams only on REQUEST_DATA_STREAM; capabilities are asked the way both firmwares answer"
)]
fn stream_requests(system: u8, component: u8, rate: StreamRate) -> [MavMessage; 5] {
    use simi_mavlink::mavlink::dialects::ardupilotmega::{MavDataStream, REQUEST_DATA_STREAM_DATA};

    let interval = |message_id: u32, interval_us: f32| {
        command_long(
            system,
            component,
            MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL,
            [message_id as f32, interval_us],
        )
    };
    [
        MavMessage::REQUEST_DATA_STREAM(REQUEST_DATA_STREAM_DATA {
            req_message_rate: u16::from(rate.hz()),
            target_system: system,
            target_component: component,
            req_stream_id: MavDataStream::MAV_DATA_STREAM_ALL,
            start_stop: 1,
        }),
        interval(HOME_POSITION_DATA::ID, 1_000_000.0),
        interval(SYSTEM_TIME_DATA::ID, 1_000_000.0),
        interval(CAMERA_TRIGGER_DATA::ID, 100_000.0),
        command_long(
            system,
            component,
            MavCmd::MAV_CMD_REQUEST_AUTOPILOT_CAPABILITIES,
            [1.0, 0.0],
        ),
    ]
}

fn command_long(
    system: u8,
    component: u8,
    command: MavCmd,
    [param1, param2]: [f32; 2],
) -> MavMessage {
    MavMessage::COMMAND_LONG(COMMAND_LONG_DATA {
        param1,
        param2,
        param3: 0.0,
        param4: 0.0,
        param5: 0.0,
        param6: 0.0,
        param7: 0.0,
        command,
        target_system: system,
        target_component: component,
        confirmation: 0,
    })
}

/// Turns received bytes into frames. Keeps a partial frame for the next chunk, skips frames that
/// fail CRC or are not in the dialect.
struct FrameParser {
    reader: MavlinkReader<VecDeque<u8>>,
}

impl FrameParser {
    fn new() -> Self {
        Self {
            reader: MavlinkReader::new(VecDeque::new()),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<(MavHeader, MavMessage)> {
        self.reader.get_mut().extend(bytes);
        let mut frames = Vec::new();
        loop {
            match self.reader.read_any_message::<MavMessage>() {
                Ok(frame) => frames.push(frame),
                Err(MessageReadError::Parse(_)) => {}
                Err(MessageReadError::Io(_)) => return frames,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(header: MavHeader, message: &MavMessage) -> Vec<u8> {
        let mut bytes = Vec::new();
        mavlink::write_v2_msg(&mut bytes, header, message).unwrap();
        bytes
    }

    #[test]
    fn parser_joins_split_frames_and_skips_garbage() {
        let header = MavHeader {
            system_id: 1,
            component_id: 1,
            sequence: 7,
        };
        let frame = encode(header, &gcs_heartbeat());
        let mut stream = vec![0xFD, 0x00, 0x42];
        stream.extend_from_slice(&frame);
        stream.extend_from_slice(&frame);
        let (first, rest) = stream.split_at(stream.len() - 5);

        let mut parser = FrameParser::new();
        assert_eq!(parser.push(first).len(), 1);
        let tail = parser.push(rest);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].0, header);
    }

    #[test]
    fn only_autopilot_heartbeats_count() {
        let heartbeat = |autopilot, mavtype| {
            MavMessage::HEARTBEAT(HEARTBEAT_DATA {
                autopilot,
                mavtype,
                ..HEARTBEAT_DATA::DEFAULT
            })
        };
        let from = |system_id, component_id| MavHeader {
            system_id,
            component_id,
            sequence: 0,
        };
        let ardupilot = heartbeat(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_QUADROTOR,
        );
        let sysid = Sysid::new(3);
        assert_eq!(autopilot_heartbeat(&from(3, 1), &ardupilot), sysid);
        assert_eq!(autopilot_heartbeat(&from(3, 0), &ardupilot), sysid);
        assert_eq!(autopilot_heartbeat(&from(3, 191), &ardupilot), None);
        assert_eq!(autopilot_heartbeat(&from(0, 1), &ardupilot), None);
        assert_eq!(autopilot_heartbeat(&from(255, 1), &ardupilot), None);
        let gcs = heartbeat(MavAutopilot::MAV_AUTOPILOT_INVALID, MavType::MAV_TYPE_GCS);
        assert_eq!(autopilot_heartbeat(&from(3, 1), &gcs), None);
        let gcs_claiming_autopilot = heartbeat(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_GCS,
        );
        assert_eq!(
            autopilot_heartbeat(&from(3, 1), &gcs_claiming_autopilot),
            None
        );
    }

    #[test]
    fn udp_peers_expire_after_silence_and_are_capped() {
        let start = Instant::now();
        let addr = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let mut peers = UdpPeers::default();
        peers.admit(addr(1), start);
        peers.admit(addr(2), start + Duration::from_secs(3));
        peers.admit(addr(1), start + Duration::from_secs(4));
        assert_eq!(
            peers.live(start + Duration::from_secs(4)),
            [addr(1), addr(2)]
        );
        let just_after = start + Duration::from_secs(4) + HEARTBEAT_TIMEOUT;
        assert_eq!(peers.live(just_after - Duration::from_millis(1)), [addr(1)]);
        assert_eq!(peers.live(just_after), []);

        for port in 0..=u16::try_from(UDP_PEER_MAX).unwrap() {
            peers.admit(addr(1000 + port), just_after);
        }
        let live = peers.live(just_after);
        assert_eq!(live.len(), UDP_PEER_MAX);
        assert!(
            !live.contains(&addr(1000 + 250)),
            "a full table refuses a newcomer"
        );
    }
}
