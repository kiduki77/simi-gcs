#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ops_api::link::BoxFuture;
use ops_api::{
    IdentityState, LinkAdminError, LinkControl, LinkId, LinkSpec, LinkState, LinkStatus,
    MavlinkFrame, ParamError, ParamName, ParamReading, Priority, RouteSummary, SafetyVerify,
    SendError, Stamp, Sysid, TargetComponent, UnverifiedCause, VehicleSnapshot, VehicleStates,
    VerifyReuse,
};
use ops_vehicle::fence::FenceSet;
use ops_vehicle::{Commander, Fences, Fleet, LinkView, LinkViews, LogYield};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, HEARTBEAT_DATA, HOME_POSITION_DATA, MavAutopilot, MavMessage,
    MavModeFlag, MavType,
};
use simi_mavlink::{MavCommand, ParamType, Target};
use tokio::sync::{Notify, broadcast, watch};

pub const L1: LinkId = LinkId::new(1);
pub const L2: LinkId = LinkId::new(2);
pub const GUIDED: u32 = 4;

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

/// The time the fleet's actors read, so a paused test clock moves both.
pub fn now() -> Stamp {
    Stamp {
        wall: SystemTime::now(),
        mono: tokio::time::Instant::now().into_std(),
    }
}

pub struct Rig {
    pub frames: broadcast::Sender<MavlinkFrame>,
    pub links: watch::Sender<LinkViews>,
    pub fences: watch::Sender<Fences>,
    pub fleet: Fleet,
}

impl Rig {
    pub fn new() -> Self {
        let (frames, frames_rx) = broadcast::channel(4_096);
        let (links, links_rx) = watch::channel(LinkViews::new());
        let (fences, fences_rx) = watch::channel(Fences::NotLoaded);
        let fleet = Fleet::spawn(frames_rx, links_rx, LinkViews::clone, fences_rx);
        Self {
            frames,
            links,
            fences,
            fleet,
        }
    }

    pub fn identity(&self, id: u8, identity: IdentityState) {
        self.view(id, identity, false);
    }

    /// The manager lists the vehicle alive; `sim` when only sim links ever heard it.
    pub fn view(&self, id: u8, identity: IdentityState, sim: bool) {
        self.links.send_modify(|views| {
            views.insert(
                sysid(id),
                LinkView {
                    link: alive(),
                    identity,
                    sim,
                },
            );
        });
    }

    /// The link manager loses `id`.
    pub fn lost(&self, id: u8) {
        let LinkState::Alive { route, .. } = alive() else {
            unreachable!("alive() is alive")
        };
        self.links.send_modify(|views| {
            views.insert(
                sysid(id),
                LinkView {
                    link: LinkState::Lost {
                        since: now(),
                        last_route: route,
                    },
                    identity: IdentityState::Ok,
                    sim: false,
                },
            );
        });
    }

    pub fn send(&self, link: LinkId, id: u8, message: MavMessage) {
        self.send_from(link, id, 1, message);
    }

    pub fn send_from(&self, link: LinkId, id: u8, component: u8, message: MavMessage) {
        self.frames
            .send(frame(link, id, component, message))
            .unwrap();
    }

    /// A frame the link received at `received`, delivered only now.
    pub fn send_late(&self, link: LinkId, id: u8, message: MavMessage, received: Stamp) {
        let mut frame = frame(link, id, 1, message);
        frame.received = received;
        self.frames.send(frame).unwrap();
    }

    /// `id` heartbeats armed on `link` once a second from now on, as a real vehicle does.
    pub fn pulse(&self, link: LinkId, id: u8, custom_mode: u32) -> Pulse {
        let mode = Arc::new(AtomicU32::new(custom_mode));
        let frames = self.frames.clone();
        let task = tokio::spawn({
            let mode = Arc::clone(&mode);
            async move {
                let mut ticks = tokio::time::interval(Duration::from_secs(1));
                loop {
                    ticks.tick().await;
                    let beat = heartbeat(mode.load(Ordering::SeqCst), true);
                    // The fleet may already be gone at the end of a test.
                    let _ = frames.send(frame(link, id, 1, beat));
                }
            }
        });
        Pulse { mode, task }
    }

    pub fn snapshot(&self, id: u8) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.snapshot(sysid(id))
    }

    pub fn vehicle(&self, id: u8) -> Arc<VehicleSnapshot> {
        self.snapshot(id).expect("vehicle in the fleet")
    }
}

pub fn frame(link: LinkId, id: u8, component: u8, message: MavMessage) -> MavlinkFrame {
    MavlinkFrame {
        link,
        header: MavHeader {
            system_id: u32::from(id),
            component_id: component,
            sequence: 0,
        },
        message,
        signed: false,
        received: now(),
    }
}

/// A running 1 Hz heartbeat. Dropping it silences the vehicle.
pub struct Pulse {
    mode: Arc<AtomicU32>,
    task: tokio::task::JoinHandle<()>,
}

impl Pulse {
    /// The next heartbeat reports `custom_mode`.
    pub fn set(&self, custom_mode: u32) {
        self.mode.store(custom_mode, Ordering::SeqCst);
    }
}

impl Drop for Pulse {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Lets every spawned task run to idle without moving the clock.
pub async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

pub async fn advance(by: Duration) {
    tokio::time::advance(by).await;
    settle().await;
}

/// Moves the clock in 50 ms steps, so periodic tasks run at their own times rather than all at
/// the end.
pub async fn run_for(span: Duration) {
    let step = Duration::from_millis(50);
    let mut left = span;
    while !left.is_zero() {
        let by = left.min(step);
        advance(by).await;
        left -= by;
    }
}

pub fn alive() -> LinkState {
    LinkState::Alive {
        route: RouteSummary {
            link: L1,
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
        last_heartbeat: now(),
    }
}

pub fn heartbeat(custom_mode: u32, armed: bool) -> MavMessage {
    let mut base_mode = MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED;
    if armed {
        base_mode |= MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED;
    }
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        base_mode,
        ..HEARTBEAT_DATA::DEFAULT
    })
}

/// A position report `lat_e7` north, 20 m above home.
pub fn position(lat_e7: i32) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: lat_e7,
        lon: 1_270_000_000,
        relative_alt: 20_000,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

pub fn home(lat_e7: i32) -> MavMessage {
    MavMessage::HOME_POSITION(HOME_POSITION_DATA {
        latitude: lat_e7,
        longitude: 1_270_000_000,
        altitude: 38_000,
        ..HOME_POSITION_DATA::DEFAULT
    })
}

pub fn lat_e7(snapshot: &VehicleSnapshot) -> Option<i64> {
    snapshot
        .position
        .value()
        .map(|position| (position.lat_deg * 1e7).round() as i64)
}

/// One command the issuer handed to the link manager.
#[derive(Debug, Clone)]
pub struct Sent {
    pub sysid: Sysid,
    pub component: TargetComponent,
    pub command: MavCommand,
}

impl Sent {
    /// The message as it goes on the wire to `sysid`'s autopilot component 1.
    pub fn message(&self) -> MavMessage {
        let component = match self.component {
            TargetComponent::Autopilot => 1,
            TargetComponent::Id(id) => id.get(),
        };
        self.command.to_message(Target {
            system: self.sysid.get(),
            component,
        })
    }
}

/// A scripted result; `None` never answers.
pub type Answer = Option<Result<(), SendError>>;

/// A link manager that records each command and answers with the next scripted result, `Ok`
/// once the script runs out. A result scripted as `None` never answers, like a vehicle that
/// stays silent.
#[derive(Clone, Default)]
pub struct FakeControl {
    sent: Arc<Mutex<Vec<Sent>>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    delay: Arc<Mutex<Duration>>,
}

impl FakeControl {
    pub fn answer(&self, result: Answer) {
        self.answers.lock().unwrap().push_back(result);
    }

    /// Every later answer comes `delay` after the send.
    pub fn delay(&self, delay: Duration) {
        *self.delay.lock().unwrap() = delay;
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    pub fn messages(&self) -> Vec<MavMessage> {
        self.sent().iter().map(Sent::message).collect()
    }
}

impl LinkControl for FakeControl {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unimplemented!("commands only")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unimplemented!("commands only")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn send_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
    ) -> BoxFuture<'_, Result<(), SendError>> {
        self.sent.lock().unwrap().push(Sent {
            sysid,
            component,
            command,
        });
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Some(Ok(())));
        let delay = *self.delay.lock().unwrap();
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            match answer {
                Some(result) => result,
                None => std::future::pending().await,
            }
        })
    }

    fn read_param(
        &self,
        _: Sysid,
        _: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unimplemented!("commands only")
    }

    fn write_param(
        &self,
        _: Sysid,
        _: ParamName,
        _: f64,
        _: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unimplemented!("commands only")
    }

    fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        unimplemented!("commands only")
    }
}

/// One call of the mission entry check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verified {
    pub sysid: Sysid,
    pub reuse: VerifyReuse,
}

/// A mission entry check that records each call and answers with the next scripted result, a
/// pass once the script runs out. While held, every call waits for `release`.
#[derive(Clone, Default)]
pub struct FakeSafety {
    calls: Arc<Mutex<Vec<Verified>>>,
    answers: Arc<Mutex<VecDeque<Result<(), UnverifiedCause>>>>,
    held: Arc<Mutex<Option<Arc<Notify>>>>,
}

impl FakeSafety {
    pub fn answer(&self, result: Result<(), UnverifiedCause>) {
        self.answers.lock().unwrap().push_back(result);
    }

    /// Every later answer is `result`.
    pub fn always(&self, result: Result<(), UnverifiedCause>) {
        let mut answers = self.answers.lock().unwrap();
        answers.clear();
        answers.extend(std::iter::repeat_n(result, 10_000));
    }

    /// Later calls wait until the returned notify is notified.
    pub fn hold(&self) -> Arc<Notify> {
        let release = Arc::new(Notify::new());
        *self.held.lock().unwrap() = Some(Arc::clone(&release));
        release
    }

    pub fn calls(&self) -> Vec<Verified> {
        self.calls.lock().unwrap().clone()
    }
}

impl SafetyVerify for FakeSafety {
    fn verify(
        &self,
        sysid: Sysid,
        reuse: VerifyReuse,
    ) -> BoxFuture<'_, Result<(), UnverifiedCause>> {
        self.calls.lock().unwrap().push(Verified { sysid, reuse });
        let answer = self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()));
        let held = self.held.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(release) = held {
                release.notified().await;
            }
            answer
        })
    }
}

/// The issuer over `rig`'s fleet and `link`, judged by a read registry with no fences. Every
/// mission entry check passes.
pub fn commander(rig: &Rig, link: &FakeControl, log_yield: Option<Arc<dyn LogYield>>) -> Commander {
    commander_safety(rig, link, log_yield, &FakeSafety::default())
}

pub fn commander_safety(
    rig: &Rig,
    link: &FakeControl,
    log_yield: Option<Arc<dyn LogYield>>,
    safety: &FakeSafety,
) -> Commander {
    let no_fences = Fences::Loaded(Arc::new(FenceSet::default()));
    Commander::new(
        rig.fleet.clone(),
        Arc::new(link.clone()),
        watch::Sender::new(no_fences).subscribe(),
        log_yield,
        Arc::new(safety.clone()),
    )
}

pub fn px4_heartbeat(custom_mode: u32, armed: bool) -> MavMessage {
    let MavMessage::HEARTBEAT(mut data) = heartbeat(custom_mode, armed) else {
        unreachable!()
    };
    data.autopilot = MavAutopilot::MAV_AUTOPILOT_PX4;
    MavMessage::HEARTBEAT(data)
}
