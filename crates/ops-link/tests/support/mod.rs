#![allow(dead_code)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ops_api::LinkId;
use ops_api::link::BoxFuture;
use ops_link::{Connect, LinkEvent, LinkHandle, StreamRate, Transport, spawn_link};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    ATTITUDE_DATA, HEARTBEAT_DATA, MavAutopilot, MavMessage, MavType,
};
use simi_mavlink::mavlink::{self, MavHeader, MavlinkReader};
use tokio::sync::mpsc;

pub const LINK: LinkId = LinkId::new(7);

/// The vehicle side of a fake link. Each connect makes a fresh pipe; the test talks to the newest.
#[derive(Clone, Default)]
pub struct FakeLink {
    shared: Arc<Mutex<Shared>>,
}

#[derive(Default)]
struct Shared {
    inbound: Option<mpsc::UnboundedSender<io::Result<Vec<u8>>>>,
    sent: Vec<(Instant, Vec<u8>)>,
    connects: usize,
    fail_sends: bool,
}

pub struct FakeTransport {
    inbound: mpsc::UnboundedReceiver<io::Result<Vec<u8>>>,
    shared: Arc<Mutex<Shared>>,
}

impl Transport for FakeTransport {
    async fn recv(&mut self) -> io::Result<Vec<u8>> {
        match self.inbound.recv().await {
            Some(result) => result,
            None => std::future::pending().await,
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut shared = self.shared.lock().unwrap();
        shared.sent.push((now(), bytes.to_vec()));
        if shared.fail_sends {
            Err(io::ErrorKind::BrokenPipe.into())
        } else {
            Ok(())
        }
    }
}

impl Connect for FakeLink {
    type Transport = FakeTransport;

    fn connect(&self) -> BoxFuture<'static, io::Result<FakeTransport>> {
        let (tx, inbound) = mpsc::unbounded_channel();
        let mut shared = self.shared.lock().unwrap();
        shared.inbound = Some(tx);
        shared.connects += 1;
        let transport = FakeTransport {
            inbound,
            shared: self.shared.clone(),
        };
        Box::pin(async move { Ok(transport) })
    }
}

impl FakeLink {
    pub fn deliver(&self, bytes: Vec<u8>) {
        let shared = self.shared.lock().unwrap();
        if let Some(inbound) = &shared.inbound {
            let _ = inbound.send(Ok(bytes));
        }
    }

    /// The current transport reports a read error, as a closed TCP socket does.
    pub fn break_transport(&self) {
        let shared = self.shared.lock().unwrap();
        if let Some(inbound) = &shared.inbound {
            let _ = inbound.send(Err(io::ErrorKind::ConnectionAborted.into()));
        }
    }

    pub fn fail_sends(&self) {
        self.shared.lock().unwrap().fail_sends = true;
    }

    pub fn connects(&self) -> usize {
        self.shared.lock().unwrap().connects
    }

    /// Every frame the task tried to send, with when, including failed sends.
    pub fn sent(&self) -> Vec<(Instant, MavHeader, MavMessage)> {
        let shared = self.shared.lock().unwrap();
        shared
            .sent
            .iter()
            .flat_map(|(at, bytes)| decode(bytes).into_iter().map(|(h, m)| (*at, h, m)))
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

pub fn spawn(fake: &FakeLink) -> (LinkHandle, mpsc::Receiver<LinkEvent>) {
    let (events, rx) = mpsc::channel(1024);
    (spawn_link(LINK, fake.clone(), rate(10), events), rx)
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
