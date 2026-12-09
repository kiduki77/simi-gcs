#![allow(dead_code)]

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ops_api::LinkId;
use ops_api::link::BoxFuture;
use ops_link::{
    Connect, Destination, Inbound, LinkConfig, LinkEvent, LinkHandle, StreamRate, Transport,
    spawn_link,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    ATTITUDE_DATA, HEARTBEAT_DATA, MavAutopilot, MavMessage, MavType,
};
use simi_mavlink::mavlink::{self, MavHeader, MavlinkReader};
use tokio::sync::mpsc;

pub mod fleet;

pub const LINK: LinkId = LinkId::new(7);

/// The vehicle side of a fake link. Each connect makes a fresh pipe; the test talks to the newest.
#[derive(Clone, Default)]
pub struct FakeLink {
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    inbound: Option<mpsc::UnboundedSender<io::Result<Inbound>>>,
    log: Vec<(Instant, Io)>,
    connects: usize,
    refuse_connects: usize,
    fail_sends: bool,
    hang_sends: bool,
    flood: Option<(Duration, Vec<u8>)>,
}

/// What the link task did with a fake transport, in order.
#[derive(Debug, Clone)]
pub enum Io {
    Received,
    Sent(Vec<u8>),
}

pub struct FakeTransport {
    inbound: mpsc::UnboundedReceiver<io::Result<Inbound>>,
    shared: Arc<Mutex<Shared>>,
    flood: Option<Flood>,
}

/// Chunks on a fixed schedule counted from when the transport opened.
struct Flood {
    every: Duration,
    bytes: Vec<u8>,
    next: Instant,
}

impl Transport for FakeTransport {
    async fn recv(&mut self) -> io::Result<Inbound> {
        let received = match &mut self.flood {
            Some(flood) => {
                tokio::time::sleep_until(flood.next.into()).await;
                flood.next += flood.every;
                Ok(Inbound::Stream(flood.bytes.clone()))
            }
            None => match self.inbound.recv().await {
                Some(result) => result,
                None => std::future::pending().await,
            },
        };
        self.shared.lock().unwrap().log.push((now(), Io::Received));
        received
    }

    async fn send(&mut self, bytes: &[u8], _to: Destination) -> io::Result<()> {
        let hang = {
            let mut shared = self.shared.lock().unwrap();
            shared.log.push((now(), Io::Sent(bytes.to_vec())));
            if shared.fail_sends {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            shared.hang_sends
        };
        if hang {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

impl Connect for FakeLink {
    type Transport = FakeTransport;

    fn connect(&self) -> BoxFuture<'static, io::Result<FakeTransport>> {
        let mut shared = self.shared.lock().unwrap();
        if shared.refuse_connects > 0 {
            shared.refuse_connects -= 1;
            return Box::pin(async { Err(io::ErrorKind::ConnectionRefused.into()) });
        }
        let (tx, inbound) = mpsc::unbounded_channel();
        shared.inbound = Some(tx);
        shared.connects += 1;
        let flood = shared.flood.clone().map(|(every, bytes)| Flood {
            every,
            bytes,
            next: now() + every,
        });
        let transport = FakeTransport {
            inbound,
            shared: self.shared.clone(),
            flood,
        };
        Box::pin(async move { Ok(transport) })
    }
}

impl FakeLink {
    /// A link whose every transport receives `bytes` each `every` after it opens, forever.
    pub fn flooding(every: Duration, bytes: Vec<u8>) -> Self {
        let fake = Self::default();
        fake.shared.lock().unwrap().flood = Some((every, bytes));
        fake
    }

    pub fn deliver(&self, bytes: Vec<u8>) {
        self.push(Ok(Inbound::Stream(bytes)));
    }

    pub fn deliver_datagram(&self, bytes: Vec<u8>, from: SocketAddr) {
        self.push(Ok(Inbound::Datagram { bytes, from }));
    }

    /// The current transport reports a read error, as a closed TCP socket does.
    pub fn break_transport(&self) {
        self.push(Err(io::ErrorKind::ConnectionAborted.into()));
    }

    fn push(&self, received: io::Result<Inbound>) {
        let shared = self.shared.lock().unwrap();
        if let Some(inbound) = &shared.inbound {
            let _ = inbound.send(received);
        }
    }

    pub fn fail_sends(&self) {
        self.shared.lock().unwrap().fail_sends = true;
    }

    /// Every send from now on never completes, as on a peer that stopped reading.
    pub fn hang_sends(&self) {
        self.shared.lock().unwrap().hang_sends = true;
    }

    /// The next `count` connects fail.
    pub fn refuse_connects(&self, count: usize) {
        self.shared.lock().unwrap().refuse_connects = count;
    }

    /// Transports opened so far.
    pub fn connects(&self) -> usize {
        self.shared.lock().unwrap().connects
    }

    /// True while the link task still holds the connector or a transport.
    pub fn in_use(&self) -> bool {
        Arc::strong_count(&self.shared) > 1
    }

    pub fn io_log(&self) -> Vec<(Instant, Io)> {
        self.shared.lock().unwrap().log.clone()
    }

    /// Every frame the task tried to send, with when, including failed sends.
    pub fn sent(&self) -> Vec<(Instant, MavHeader, MavMessage)> {
        self.io_log()
            .into_iter()
            .filter_map(|(at, io)| match io {
                Io::Sent(bytes) => Some((at, bytes)),
                Io::Received => None,
            })
            .flat_map(|(at, bytes)| decode(&bytes).into_iter().map(move |(h, m)| (at, h, m)))
            .collect()
    }
}

pub fn decode(bytes: &[u8]) -> Vec<(MavHeader, MavMessage)> {
    let mut reader = MavlinkReader::new(bytes);
    let mut frames = Vec::new();
    while let Ok(frame) = reader.read_any_message::<MavMessage>() {
        frames.push(frame);
    }
    frames
}

pub fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

pub fn rate(hz: u8) -> StreamRate {
    StreamRate::new(hz).unwrap()
}

/// 10 Hz streams, no signing.
pub fn config() -> LinkConfig {
    LinkConfig {
        stream_rate: rate(10),
        signing: Default::default(),
        timestamps: Default::default(),
        accept_from: None,
    }
}

pub fn spawn(fake: &FakeLink) -> (LinkHandle, mpsc::Receiver<LinkEvent>) {
    let (events, rx) = mpsc::channel(1024);
    (spawn_link(LINK, fake.clone(), config(), events), rx)
}

pub fn frame(system_id: u8, component_id: u8, message: &MavMessage) -> Vec<u8> {
    let header = MavHeader {
        system_id: u32::from(system_id),
        component_id,
        sequence: 0,
    };
    let mut bytes = Vec::new();
    mavlink::write_v2_msg(&mut bytes, header, message).unwrap();
    bytes
}

pub fn heartbeat_from(autopilot: MavAutopilot, mavtype: MavType) -> MavMessage {
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        autopilot,
        mavtype,
        ..HEARTBEAT_DATA::DEFAULT
    })
}

/// An ArduCopter autopilot HEARTBEAT from `sysid`, component 1.
pub fn autopilot_heartbeat(sysid: u8) -> Vec<u8> {
    let message = heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    );
    frame(sysid, 1, &message)
}

pub fn attitude(sysid: u8) -> Vec<u8> {
    frame(sysid, 1, &MavMessage::ATTITUDE(ATTITUDE_DATA::DEFAULT))
}

#[expect(deprecated, reason = "REQUEST_DATA_STREAM is what ArduPilot follows")]
pub fn is_stream_request_to(message: &MavMessage, system: u8) -> bool {
    matches!(message, MavMessage::REQUEST_DATA_STREAM(r) if r.target_system == system)
}

/// The stream rate a REQUEST_DATA_STREAM asks for.
#[expect(deprecated, reason = "REQUEST_DATA_STREAM is what ArduPilot follows")]
pub fn requested_rate(message: &MavMessage) -> Option<u16> {
    match message {
        MavMessage::REQUEST_DATA_STREAM(r) => Some(r.req_message_rate),
        _ => None,
    }
}

/// Lets the link task handle everything already delivered without moving the paused clock past
/// the next deadline.
pub async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// Sleeps on the paused clock until `at`, letting the link task run every timer on the way.
pub async fn run_until(at: Instant) {
    tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
    settle().await;
}

pub fn drain(rx: &mut mpsc::Receiver<LinkEvent>) -> Vec<LinkEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

/// Reads events until the task has nothing more to hand over, letting it refill the channel from
/// its backlog between reads.
pub async fn drain_all(rx: &mut mpsc::Receiver<LinkEvent>) -> Vec<LinkEvent> {
    let mut all = Vec::new();
    loop {
        settle().await;
        let batch = drain(rx);
        if batch.is_empty() {
            return all;
        }
        all.extend(batch);
    }
}

/// Fails the test instead of hanging it. On the paused clock the limit passes in moments.
pub async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(600), future)
        .await
        .expect("finished in time")
}

pub fn secs(value: f64) -> Duration {
    Duration::from_secs_f64(value)
}

/// Steps the paused clock from now to `until` in 100 ms steps. At each step it delivers what
/// `frames_at` returns for that offset, then records every event the task sent, tagged with the
/// offset. A timer event lands on the step of its deadline.
pub async fn script(
    fake: &FakeLink,
    rx: &mut mpsc::Receiver<LinkEvent>,
    until: Duration,
    mut frames_at: impl FnMut(Duration) -> Vec<Vec<u8>>,
) -> Vec<(Duration, LinkEvent)> {
    let start = now();
    let mut timeline = Vec::new();
    let mut offset = Duration::ZERO;
    while offset <= until {
        run_until(start + offset).await;
        for bytes in frames_at(offset) {
            fake.deliver(bytes);
        }
        settle().await;
        timeline.extend(drain(rx).into_iter().map(|event| (offset, event)));
        offset += Duration::from_millis(100);
    }
    timeline
}

/// The whole second of a script offset, or `None` between seconds.
pub fn whole_second(offset: Duration) -> Option<u64> {
    (offset.subsec_millis() == 0).then_some(offset.as_secs())
}
