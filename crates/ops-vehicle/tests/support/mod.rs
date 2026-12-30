#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    AglLimit, AltitudeLimit, BoardId, Downloaded, EarlierCopies, IdentityState, LimitUnreadable,
    LinkAdminError, LinkControl, LinkId, LinkSpec, LinkState, LinkStatus, MavlinkFrame,
    MissionError, MissionTransfer, ParamError, ParamName, ParamReading, Priority, QueuedBy,
    RouteSummary, SafetyVerify, SendError, Stamp, Sysid, TargetComponent, UnverifiedCause,
    VehicleSnapshot, VehicleStates, VerifyReuse,
};
use ops_vehicle::fence::FenceSet;
use ops_vehicle::{Commander, Fences, Fleet, LinkView, LinkViews, LogYield};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, HEARTBEAT_DATA, HOME_POSITION_DATA, MISSION_CURRENT_DATA,
    MavAutopilot, MavCmd, MavMessage, MavModeFlag, MavType, MissionState,
};
use simi_mavlink::{FencePolygon, MavCommand, ParamType, Target, Wire};
use tokio::sync::{Notify, broadcast, oneshot, watch};

pub const L1: LinkId = LinkId::new(1);
pub const L2: LinkId = LinkId::new(2);
pub const L3: LinkId = LinkId::new(3);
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
                    sole_boards: BTreeMap::new(),
                },
            );
        });
    }

    /// The link manager lists `id` alive with `identity`, and names the board each link in
    /// `sole_boards` alone heard as `id` (spec A-15, issue #130).
    pub fn attributed(&self, id: u8, identity: IdentityState, sole_boards: &[(LinkId, BoardId)]) {
        self.links.send_modify(|views| {
            views.insert(
                sysid(id),
                LinkView {
                    link: alive(),
                    identity,
                    sim: false,
                    sole_boards: sole_boards.iter().copied().collect(),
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
                    sole_boards: BTreeMap::new(),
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
        self.pulse_of(link, id, custom_mode, heartbeat)
    }

    /// As [`Rig::pulse`], from a PX4 autopilot.
    pub fn pulse_px4(&self, link: LinkId, id: u8, custom_mode: u32) -> Pulse {
        self.pulse_of(link, id, custom_mode, px4_heartbeat)
    }

    fn pulse_of(
        &self,
        link: LinkId,
        id: u8,
        custom_mode: u32,
        heartbeat: fn(u32, bool) -> MavMessage,
    ) -> Pulse {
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

    /// #136. ArduCopter `id` reports its mission at item `seq` once a second, and at once when a
    /// command to it goes out on `link`. The mission shows running while the last mode change sent
    /// to it was AUTO, and stopped otherwise, so a resume finds the item it stopped at.
    pub fn mission_reports(&self, link: &FakeControl, id: u8, seq: u16) -> MissionReports {
        const AUTO: f32 = 3.0;
        let frames = self.frames.clone();
        let link = link.clone();
        let task = tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(1));
            loop {
                let queued = link.queued.notified();
                tokio::select! {
                    _ = ticks.tick() => {}
                    () = queued => {}
                }
                let in_auto = link
                    .sent()
                    .iter()
                    .filter(|sent| sent.sysid == sysid(id))
                    .filter_map(|sent| match sent.message() {
                        MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                            Some(c.param2 == AUTO)
                        }
                        _ => None,
                    })
                    .next_back()
                    .unwrap_or(false);
                let mission_state = if in_auto {
                    MissionState::MISSION_STATE_ACTIVE
                } else {
                    MissionState::MISSION_STATE_NOT_STARTED
                };
                let report = MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
                    seq,
                    total: 8,
                    mission_state,
                    ..MISSION_CURRENT_DATA::DEFAULT
                });
                // The fleet may already be gone at the end of a test.
                let _ = frames.send(frame(L1, id, 1, report));
            }
        });
        MissionReports { task }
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

/// Running mission reports. Dropping them stops the reports.
pub struct MissionReports {
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MissionReports {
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

/// MISSION_CURRENT showing item `seq` of a paused mission of eight.
pub fn mission_at(seq: u16) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total: 8,
        mission_state: MissionState::MISSION_STATE_PAUSED,
        ..MISSION_CURRENT_DATA::DEFAULT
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
    pub by: QueuedBy,
    pub earlier: EarlierCopies,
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

/// What the issuer asked the link manager, in the order each call completed.
#[derive(Debug, Clone)]
pub enum Call {
    Stop { sysid: Sysid, keep: Option<Wire> },
    Queue(Sent),
}

/// A scripted result; `None` never answers.
pub type Answer = Option<Result<(), SendError>>;

/// A scripted result, and the gate it waits behind when held.
type Scripted = (Answer, Option<Gate>);

/// One call to the fake link manager kept from completing until [`Hold::release`]. Dropping it
/// releases the call too, so a failed test never hangs on it.
pub struct Hold {
    reached: Arc<AtomicBool>,
    arrived: Arc<Notify>,
    release: Option<oneshot::Sender<()>>,
}

impl Hold {
    /// The held call was made and waits.
    pub fn reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    /// Waits until the held call was made.
    pub async fn until_reached(&self) {
        if !self.reached() {
            self.arrived.notified().await;
        }
    }

    pub fn release(mut self) {
        self.open();
    }

    fn open(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.open();
    }
}

/// The waiting end of a [`Hold`].
struct Gate {
    reached: Arc<AtomicBool>,
    arrived: Arc<Notify>,
    release: oneshot::Receiver<()>,
}

impl Gate {
    async fn pass(self) {
        self.reached.store(true, Ordering::SeqCst);
        self.arrived.notify_one();
        let _ = self.release.await;
    }
}

/// A gate and the hold that opens it.
fn gate() -> (Gate, Hold) {
    let reached = Arc::new(AtomicBool::new(false));
    let arrived = Arc::new(Notify::new());
    let (release, waiting) = oneshot::channel();
    let gate = Gate {
        reached: Arc::clone(&reached),
        arrived: Arc::clone(&arrived),
        release: waiting,
    };
    let hold = Hold {
        reached,
        arrived,
        release: Some(release),
    };
    (gate, hold)
}

/// Waits until `done` holds, checked again at each `changed` notification.
async fn until(changed: &Notify, done: impl Fn() -> bool) {
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if done() {
            return;
        }
        notified.await;
    }
}

#[derive(Default)]
struct Holds {
    stops: HashMap<Sysid, VecDeque<Gate>>,
    queues: HashMap<Sysid, VecDeque<Gate>>,
    panics: HashMap<Sysid, usize>,
}

/// A link manager that records each command and answers with the next scripted result, `Ok`
/// once the script runs out. A result scripted as `None` never answers, like a vehicle that
/// stays silent.
///
/// It keeps the copies the real link manager would still send (spec A-19): a command to the
/// autopilot whose repeat means the same thing has copies once it goes out. A command queued
/// with [`EarlierCopies::Stop`] ends every other command's copies, refused or not; one queued
/// with [`EarlierCopies::Keep`] leaves them. `stop_resends` ends every copy but those of `keep`.
#[derive(Clone, Default)]
pub struct FakeControl {
    calls: Arc<Mutex<Vec<Call>>>,
    resending: Arc<Mutex<HashMap<Sysid, Vec<Wire>>>>,
    answers: Arc<Mutex<VecDeque<Scripted>>>,
    delay: Arc<Mutex<Duration>>,
    holds: Arc<Mutex<Holds>>,
    queued: Arc<Notify>,
}

const RESENDABLE: [MavCmd; 5] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
];

fn hold(gates: &mut HashMap<Sysid, VecDeque<Gate>>, sysid: Sysid) -> Hold {
    let (gate, hold) = gate();
    gates.entry(sysid).or_default().push_back(gate);
    hold
}

impl FakeControl {
    pub fn answer(&self, result: Answer) {
        self.answers.lock().unwrap().push_back((result, None));
    }

    /// Scripts the next result as [`FakeControl::answer`] does, but the command waiting for it
    /// gets it only once the returned hold is released. The command is in the queue meanwhile.
    pub fn answer_held(&self, result: Answer) -> Hold {
        let (gate, hold) = gate();
        self.answers.lock().unwrap().push_back((result, Some(gate)));
        hold
    }

    /// Every later answer comes `delay` after the send.
    pub fn delay(&self, delay: Duration) {
        *self.delay.lock().unwrap() = delay;
    }

    /// Every command queued, refused ones included, in the order each was queued.
    pub fn sent(&self) -> Vec<Sent> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| match call {
                Call::Queue(sent) => Some(sent.clone()),
                Call::Stop { .. } => None,
            })
            .collect()
    }

    pub fn messages(&self) -> Vec<MavMessage> {
        self.sent().iter().map(Sent::message).collect()
    }

    /// Waits until `count` commands were queued, refused ones included.
    pub async fn until_queued(&self, count: usize) {
        until(&self.queued, || self.sent().len() >= count).await;
    }

    /// Every call that completed, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// The command whose copies the link manager would still send to `sysid`, the newest when
    /// several have copies.
    pub fn resending(&self, sysid: Sysid) -> Option<Wire> {
        self.copies(sysid).last().copied()
    }

    /// Every command whose copies the link manager would still send to `sysid`, oldest first.
    pub fn copies(&self, sysid: Sysid) -> Vec<Wire> {
        self.resending
            .lock()
            .unwrap()
            .get(&sysid)
            .cloned()
            .unwrap_or_default()
    }

    /// The next `queue_command` to `sysid` waits before the command is in the queue.
    pub fn hold_queue(&self, sysid: Sysid) -> Hold {
        hold(&mut self.holds.lock().unwrap().queues, sysid)
    }

    /// The next `stop_resends` for `sysid` waits before any copy stops.
    pub fn hold_stop(&self, sysid: Sysid) -> Hold {
        hold(&mut self.holds.lock().unwrap().stops, sysid)
    }

    /// The next `stop_resends` for `sysid` panics, as a bug in the link manager would.
    pub fn panic_on_stop(&self, sysid: Sysid) {
        *self.holds.lock().unwrap().panics.entry(sysid).or_default() += 1;
    }

    fn keep_only(&self, sysid: Sysid, keep: Option<Wire>) {
        let mut resending = self.resending.lock().unwrap();
        if let Some(wires) = resending.get_mut(&sysid) {
            wires.retain(|wire| Some(*wire) == keep);
        }
    }

    fn queued(&self, sent: Sent) -> Scripted {
        let (answer, held) = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or((Some(Ok(())), None));
        let wire = sent.command.wire();
        let refused = matches!(
            answer,
            Some(Err(
                SendError::RequestInFlight { .. } | SendError::LinkUnavailable(_)
            ))
        );
        if sent.earlier == EarlierCopies::Stop {
            self.keep_only(sent.sysid, Some(wire));
        }
        let resends = sent.component == TargetComponent::Autopilot
            && RESENDABLE.contains(&sent.command.command());
        if resends && !refused {
            let mut resending = self.resending.lock().unwrap();
            let wires = resending.entry(sent.sysid).or_default();
            wires.retain(|earlier| *earlier != wire);
            wires.push(wire);
        }
        self.calls.lock().unwrap().push(Call::Queue(sent));
        self.queued.notify_waiters();
        (answer, held)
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

    #[expect(
        clippy::async_yields_async,
        reason = "resolves once queued; the answer is awaited apart"
    )]
    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        let gate = self
            .holds
            .lock()
            .unwrap()
            .queues
            .get_mut(&sysid)
            .and_then(VecDeque::pop_front);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.pass().await;
            }
            let (answer, held) = self.queued(Sent {
                sysid,
                component,
                command,
                by,
                earlier,
            });
            let delay = *self.delay.lock().unwrap();
            let answer: CommandAnswer = Box::pin(async move {
                if let Some(gate) = held {
                    gate.pass().await;
                }
                tokio::time::sleep(delay).await;
                match answer {
                    Some(result) => result,
                    None => std::future::pending().await,
                }
            });
            answer
        })
    }

    fn stop_resends(&self, sysid: Sysid, keep: Option<MavCommand>) -> BoxFuture<'_, ()> {
        let (gate, panics) = {
            let mut holds = self.holds.lock().unwrap();
            let gate = holds.stops.get_mut(&sysid).and_then(VecDeque::pop_front);
            let panics = holds.panics.get_mut(&sysid).is_some_and(|left| {
                let due = *left > 0;
                *left = left.saturating_sub(1);
                due
            });
            (gate, panics)
        };
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.pass().await;
            }
            assert!(!panics, "the link manager panicked in stop_resends");
            let keep = keep.map(|command| command.wire());
            self.keep_only(sysid, keep);
            self.calls.lock().unwrap().push(Call::Stop { sysid, keep });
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
    called: Arc<Notify>,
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

    /// Waits until the check was called `count` times.
    pub async fn until_calls(&self, count: usize) {
        until(&self.called, || self.calls().len() >= count).await;
    }
}

impl SafetyVerify for FakeSafety {
    fn verify(
        &self,
        sysid: Sysid,
        reuse: VerifyReuse,
    ) -> BoxFuture<'_, Result<(), UnverifiedCause>> {
        self.calls.lock().unwrap().push(Verified { sysid, reuse });
        self.called.notify_waiters();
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

/// A mission transfer that records each MISSION_SET_CURRENT and answers with the next scripted
/// fault, `Ok` once the script runs out. The vehicle shows nothing unless built with
/// [`FakeTransfer::taking`]: then every message it queues shows in the vehicle's MISSION_CURRENT
/// right after, as an autopilot that took it.
#[derive(Clone, Default)]
pub struct FakeTransfer {
    calls: Arc<Mutex<Vec<(Sysid, u16)>>>,
    called: Arc<Notify>,
    faults: Arc<Mutex<VecDeque<MissionError>>>,
    takes: Option<(broadcast::Sender<MavlinkFrame>, LinkId)>,
}

impl FakeTransfer {
    /// The vehicle on `link` shows each item queued for it.
    pub fn taking(rig: &Rig, link: LinkId) -> Self {
        Self {
            takes: Some((rig.frames.clone(), link)),
            ..Self::default()
        }
    }

    pub fn calls(&self) -> Vec<(Sysid, u16)> {
        self.calls.lock().unwrap().clone()
    }

    /// The next call fails with `fault`.
    pub fn fail(&self, fault: MissionError) {
        self.faults.lock().unwrap().push_back(fault);
    }

    /// Waits until MISSION_SET_CURRENT was asked for `count` times.
    pub async fn until_called(&self, count: usize) {
        until(&self.called, || self.calls().len() >= count).await;
    }
}

impl MissionTransfer for FakeTransfer {
    fn upload_fence(
        &self,
        _: Sysid,
        _: Vec<FencePolygon>,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        unimplemented!("the current item only")
    }

    fn download_fence(
        &self,
        _: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<FencePolygon>>, MissionError>> {
        unimplemented!("the current item only")
    }

    fn clear_fence(&self, _: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        unimplemented!("the current item only")
    }

    fn set_mission_current(
        &self,
        sysid: Sysid,
        seq: u16,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        self.calls.lock().unwrap().push((sysid, seq));
        self.called.notify_waiters();
        let fault = self.faults.lock().unwrap().pop_front();
        if fault.is_none()
            && let Some((frames, link)) = &self.takes
        {
            let _ = frames.send(frame(*link, sysid.get(), 1, mission_at(seq)));
        }
        Box::pin(async move { fault.map_or(Ok(()), Err) })
    }
}

/// The altitude limit the issuer reads (spec C-9): a scripted answer, every read counted. While a
/// hold waits, the next read waits until it is released.
#[derive(Clone)]
pub struct FakeAltitude {
    answer: Arc<Mutex<Result<AglLimit, LimitUnreadable>>>,
    reads: Arc<AtomicUsize>,
    holds: Arc<Mutex<VecDeque<Gate>>>,
}

impl Default for FakeAltitude {
    /// The highest limit an altitude can reach, so no command of an older test is refused by it.
    fn default() -> Self {
        Self::limit(10_000)
    }
}

impl FakeAltitude {
    pub fn limit(metres: u32) -> Self {
        Self::answering(Ok(AglLimit::new(metres).expect("a limit above 0")))
    }

    /// The settings cannot be read.
    pub fn unreadable() -> Self {
        Self::answering(Err(LimitUnreadable))
    }

    fn answering(answer: Result<AglLimit, LimitUnreadable>) -> Self {
        Self {
            answer: Arc::new(Mutex::new(answer)),
            reads: Arc::default(),
            holds: Arc::default(),
        }
    }

    /// How often the limit was read.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// The next read waits before it answers.
    pub fn hold(&self) -> Hold {
        let (gate, hold) = gate();
        self.holds.lock().unwrap().push_back(gate);
        hold
    }
}

impl AltitudeLimit for FakeAltitude {
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let gate = self.holds.lock().unwrap().pop_front();
        let answer = *self.answer.lock().unwrap();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.pass().await;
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
    issuer(
        rig,
        link,
        log_yield,
        safety,
        &FakeAltitude::default(),
        &FakeTransfer::default(),
    )
}

/// [`commander`] reading its altitude limit from `altitude`.
pub fn commander_altitude(rig: &Rig, link: &FakeControl, altitude: &FakeAltitude) -> Commander {
    issuer(
        rig,
        link,
        None,
        &FakeSafety::default(),
        altitude,
        &FakeTransfer::default(),
    )
}

/// [`commander_safety`] moving a PX4 start's current item through `transfer` (#126).
pub fn commander_transfer(
    rig: &Rig,
    link: &FakeControl,
    safety: &FakeSafety,
    transfer: &FakeTransfer,
) -> Commander {
    issuer(rig, link, None, safety, &FakeAltitude::default(), transfer)
}

fn issuer(
    rig: &Rig,
    link: &FakeControl,
    log_yield: Option<Arc<dyn LogYield>>,
    safety: &FakeSafety,
    altitude: &FakeAltitude,
    transfer: &FakeTransfer,
) -> Commander {
    let no_fences = Fences::Loaded(Arc::new(FenceSet::default()));
    Commander::new(
        rig.fleet.clone(),
        Arc::new(link.clone()),
        watch::Sender::new(no_fences).subscribe(),
        log_yield,
        Arc::new(safety.clone()),
        Arc::new(altitude.clone()),
        Arc::new(transfer.clone()),
    )
}

pub fn px4_heartbeat(custom_mode: u32, armed: bool) -> MavMessage {
    let MavMessage::HEARTBEAT(mut data) = heartbeat(custom_mode, armed) else {
        unreachable!()
    };
    data.autopilot = MavAutopilot::MAV_AUTOPILOT_PX4;
    MavMessage::HEARTBEAT(data)
}
