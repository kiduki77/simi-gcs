#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    IdentityState, LinkAdminError, LinkControl, LinkId, LinkSpec, LinkState, LinkStatus,
    MavlinkFrame, ParamError, ParamName, ParamReading, Priority, RouteSummary, SendError, Stamp,
    Sysid, TargetComponent, VehicleSnapshot, VehicleStates,
};
use ops_vehicle::fence::FenceSet;
use ops_vehicle::{Commander, Fences, Fleet, LinkView, LinkViews, LogYield};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, HEARTBEAT_DATA, HOME_POSITION_DATA, MavAutopilot, MavCmd, MavMessage,
    MavModeFlag, MavType,
};
use simi_mavlink::{MavCommand, ParamType, Target, Wire};
use tokio::sync::{broadcast, watch};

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

    /// `id` heartbeats on `link` once a second from now on, as a real vehicle does, armed until
    /// told otherwise.
    pub fn pulse(&self, link: LinkId, id: u8, custom_mode: u32) -> Pulse {
        let mode = Arc::new(AtomicU32::new(custom_mode));
        let armed = Arc::new(AtomicBool::new(true));
        let frames = self.frames.clone();
        let task = tokio::spawn({
            let mode = Arc::clone(&mode);
            let armed = Arc::clone(&armed);
            async move {
                let mut ticks = tokio::time::interval(Duration::from_secs(1));
                loop {
                    ticks.tick().await;
                    let beat = heartbeat(mode.load(Ordering::SeqCst), armed.load(Ordering::SeqCst));
                    // The fleet may already be gone at the end of a test.
                    let _ = frames.send(frame(link, id, 1, beat));
                }
            }
        });
        Pulse { mode, armed, task }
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
    armed: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Pulse {
    /// The next heartbeat reports `custom_mode`.
    pub fn set(&self, custom_mode: u32) {
        self.mode.store(custom_mode, Ordering::SeqCst);
    }

    /// The next heartbeat reports `armed`.
    pub fn set_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::SeqCst);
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

/// Lets spawned tasks run until `link` has `count` commands, waiting out blocking threads (a
/// fence clamp) without moving the clock.
pub async fn until_sent(link: &FakeControl, count: usize) {
    while link.sent().len() < count {
        std::thread::sleep(Duration::from_millis(1));
        settle().await;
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
///
/// It keeps the copies the real link manager would still send (spec A-19): a command to the
/// autopilot whose repeat means the same thing has copies once it goes out, a later command to
/// the autopilot ends them, and one refused before it went out ends every copy but those of the
/// same command.
#[derive(Clone, Default)]
pub struct FakeControl {
    sent: Arc<Mutex<Vec<Sent>>>,
    resending: Arc<Mutex<HashMap<Sysid, Wire>>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    delay: Arc<Mutex<Duration>>,
}

const RESENDABLE: [MavCmd; 5] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
];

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

    /// The command whose copies the link manager would still send to `sysid`.
    pub fn resending(&self, sysid: Sysid) -> Option<Wire> {
        self.resending.lock().unwrap().get(&sysid).copied()
    }

    fn keep_resending(&self, sysid: Sysid, keep: Option<Wire>) {
        let mut resending = self.resending.lock().unwrap();
        if resending.get(&sysid).copied() != keep {
            resending.remove(&sysid);
        }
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

    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
    ) -> BoxFuture<'_, CommandAnswer> {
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
        let wire = command.wire();
        match answer {
            _ if component != TargetComponent::Autopilot => {}
            Some(Err(SendError::RequestInFlight | SendError::LinkUnavailable(_))) => {
                self.keep_resending(sysid, Some(wire));
            }
            _ if RESENDABLE.contains(&command.command()) => {
                self.resending.lock().unwrap().insert(sysid, wire);
            }
            _ => self.keep_resending(sysid, None),
        }
        let delay = *self.delay.lock().unwrap();
        let answer: CommandAnswer = Box::pin(async move {
            tokio::time::sleep(delay).await;
            match answer {
                Some(result) => result,
                None => std::future::pending().await,
            }
        });
        Box::pin(std::future::ready(answer))
    }

    fn stop_resends(&self, sysid: Sysid, keep: Option<MavCommand>) -> BoxFuture<'_, ()> {
        self.keep_resending(sysid, keep.map(|command| command.wire()));
        Box::pin(std::future::ready(()))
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

/// The issuer over `rig`'s fleet and `link`, judged by a read registry with no fences.
pub fn commander(rig: &Rig, link: &FakeControl, log_yield: Option<Arc<dyn LogYield>>) -> Commander {
    let no_fences = Fences::Loaded(Arc::new(FenceSet::default()));
    Commander::new(
        rig.fleet.clone(),
        Arc::new(link.clone()),
        watch::Sender::new(no_fences).subscribe(),
        log_yield,
    )
}

pub fn px4_heartbeat(custom_mode: u32, armed: bool) -> MavMessage {
    let MavMessage::HEARTBEAT(mut data) = heartbeat(custom_mode, armed) else {
        unreachable!()
    };
    data.autopilot = MavAutopilot::MAV_AUTOPILOT_PX4;
    MavMessage::HEARTBEAT(data)
}
