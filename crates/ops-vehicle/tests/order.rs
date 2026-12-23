//! Who may order, cancel and stop copies of a vehicle command (design 104; spec A-5, A-13, A-17,
//! A-19, A-22, A-23, A-26), through the public `Commander` against a recording link manager.
//!
//! Only an operator request is new intent. The server's own commands (a pad-order step, a
//! land_here landing, a gimbal take-back) go out only if no operator input that contradicts them
//! came first, and an emergency command waits only for its own vehicle's turn. Interleavings are
//! made by holding one call to the link manager (`FakeControl::hold_stop`, `hold_queue`), which
//! keeps the vehicle's turn while the next request lines up behind it.

mod support;

use std::sync::Arc;
use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{
    EarlierCopies, GimbalPointing, IdentityState, PadHold, QueuedBy, RejectReason, SendError,
    Sysid, TargetIntel,
};
use ops_vehicle::fence::FenceSet;
use ops_vehicle::{
    AltM, Command, CommandOutcome, CommandSource, Commander, Fences, GimbalPitch, GimbalYaw,
    IssueError, LOG_YIELD_WAIT, Lat, Layer, LogYield, Lon, Mps,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_mavlink::{CommandLong, MavCommand};
use support::*;
use tokio::task::JoinHandle;

const HOME_LAT_E7: i32 = 375_000_000;
/// About 55.7 m north of home.
const TARGET_LAT_E7: i32 = HOME_LAT_E7 + 5_000;
const BRAKE: u32 = 17;

type Issued = Result<CommandOutcome, IssueError>;

fn report(lat_e7: i32, alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: lat_e7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// Vehicle `id` flies in GUIDED 20 m above home, heartbeating once a second.
fn flying(rig: &Rig, id: u8) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, GUIDED);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(HOME_LAT_E7, 20.0));
    pulse
}

/// Vehicle 1 disarmed on the ground in GUIDED.
fn on_ground(rig: &Rig) {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7, 0.0));
}

fn issue(commander: &Commander, id: u8, command: Command) -> JoinHandle<Issued> {
    let commander = commander.clone();
    tokio::spawn(async move {
        commander
            .issue(sysid(id), command, CommandSource::Operator)
            .await
    })
}

async fn operator(commander: &Commander, id: u8, command: Command) -> Issued {
    commander
        .issue(sysid(id), command, CommandSource::Operator)
        .await
}

fn goto() -> Command {
    Command::Goto {
        lat: Lat::new(37.5003).unwrap(),
        lon: Lon::new(127.0).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
        permit: None,
    }
}

fn land_here() -> Command {
    Command::LandHere {
        lat: Lat::new(f64::from(TARGET_LAT_E7) / 1e7).unwrap(),
        lon: Lon::new(127.0).unwrap(),
    }
}

fn change_speed() -> Command {
    Command::ChangeSpeed {
        mps: Mps::new(3.0).unwrap(),
    }
}

fn gimbal() -> Command {
    Command::Gimbal {
        pitch: GimbalPitch::new(-30.0).unwrap(),
        yaw: GimbalYaw::new(10.0).unwrap(),
    }
}

fn point_at() -> Command {
    Command::PointGimbalAt {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
    }
}

/// The issuer over `rig`'s fleet judged by `rig`'s fence registry, loaded with no fences.
fn fenced_commander(rig: &Rig, link: &FakeControl) -> Commander {
    rig.fences
        .send_replace(Fences::Loaded(Arc::new(FenceSet::default())));
    Commander::new(
        rig.fleet.clone(),
        Arc::new(link.clone()),
        rig.fences.subscribe(),
        None,
        Arc::new(FakeSafety::default()),
        Arc::new(FakeAltitude::default()),
        Arc::new(FakeTransfer::default()),
    )
}

/// The command ids queued to vehicle `id`, refused ones included, in order.
fn verbs(link: &FakeControl, id: u8) -> Vec<MavCmd> {
    link.sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(id))
        .map(|sent| sent.command.command())
        .collect()
}

fn queued(link: &FakeControl, id: u8, command: MavCmd) -> Vec<Sent> {
    link.sent()
        .into_iter()
        .filter(|sent| sent.sysid == sysid(id) && sent.command.command() == command)
        .collect()
}

fn set_modes(link: &FakeControl, id: u8) -> Vec<u32> {
    link.sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(id))
        .filter_map(|sent| match sent.message() {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect()
}

fn stops(link: &FakeControl) -> usize {
    link.calls()
        .iter()
        .filter(|call| matches!(call, Call::Stop { .. }))
        .count()
}

fn waiting(rig: &Rig, id: u8) -> bool {
    rig.vehicle(id).pending.land_here.is_some()
}

fn in_order(rig: &Rig, id: u8) -> bool {
    rig.vehicle(id).pending.pad_order.is_some()
}

fn hold(rig: &Rig, id: u8) -> Option<PadHold> {
    rig.vehicle(id).pending.pad_order.and_then(|wait| wait.hold)
}

/// Lets spawned tasks run, blocking threads (a fence clamp) included, until `link` has `count`
/// commands. False if that never happens within two seconds.
async fn sent_soon(link: &FakeControl, count: usize) -> bool {
    for _ in 0..2_000 {
        if link.sent().len() >= count {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
        settle().await;
    }
    false
}

/// A companion whose log download never pauses: an ArduPilot arm waits the whole 2 s.
struct SilentCompanion;

impl LogYield for SilentCompanion {
    fn pause_log_download(&self, _: Sysid) -> BoxFuture<'_, bool> {
        Box::pin(std::future::pending())
    }
}

/// Vehicle 1 flies the higher layer at 40 m, vehicle 2 the lower at 20 m, both 5 m up.
async fn two_on_one_pad(rig: &Rig, commander: &Commander) -> (Pulse, Pulse) {
    let pulses = (flying(rig, 1), flying(rig, 2));
    rig.send(L1, 1, report(HOME_LAT_E7, 5.0));
    rig.send(L1, 2, report(HOME_LAT_E7, 5.0));
    settle().await;
    let layers = [
        Layer {
            sysid: sysid(1),
            layer_m: 40.0,
        },
        Layer {
            sysid: sysid(2),
            layer_m: 20.0,
        },
    ];
    commander.register_pad_order(&layers, 15.0);
    settle().await;
    pulses
}

/// The low vehicle reaches its layer while the high one is still below 35 m: the order pauses
/// vehicle 2.
async fn pad_pause_due(rig: &Rig) {
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0));
    settle().await;
}

/// The runtime of `#[tokio::test(start_paused = true)]` with a single blocking thread, so a test
/// that takes that thread keeps a fence clamp waiting until it lets go.
fn one_blocking_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap()
}

/// The runtime's only blocking thread, held until [`BlockingThread::free`].
struct BlockingThread {
    free: std::sync::mpsc::Sender<()>,
    held: JoinHandle<()>,
}

impl BlockingThread {
    /// Returns once the thread is taken.
    fn take() -> Self {
        let (taken, on_taken) = std::sync::mpsc::channel();
        let (free, on_free) = std::sync::mpsc::channel();
        let held = tokio::task::spawn_blocking(move || {
            taken.send(()).unwrap();
            let _ = on_free.recv();
        });
        on_taken.recv().unwrap();
        Self { free, held }
    }

    async fn free(self) {
        drop(self.free);
        self.held.await.unwrap();
    }
}

/// Spec A-17, A-19. The operator presses the same button twice while the first request still
/// waits to go out (the log download pause, a fence clamp). The repeat answers
/// `request_in_flight` at once and takes nothing from the first request, which goes out as
/// decided, or ends with its own reason.
#[test]
fn order_an_identical_repeat_of_a_waiting_request_never_overtakes_it() {
    one_blocking_thread().block_on(async {
        // An ArduPilot arm waits for the companion's log download.
        let rig = Rig::new();
        on_ground(&rig);
        settle().await;
        let link = FakeControl::default();
        let commander = support::commander(&rig, &link, Some(Arc::new(SilentCompanion)));
        let first = issue(&commander, 1, Command::Arm);
        settle().await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            operator(&commander, 1, Command::Arm).await,
            Err(IssueError::Repeat)
        );
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "the repeat is answered at once"
        );
        advance(LOG_YIELD_WAIT).await;
        assert!(
            first.await.unwrap().is_ok(),
            "the first arm goes out after the wait"
        );
        assert_eq!(verbs(&link, 1), [MavCmd::MAV_CMD_COMPONENT_ARM_DISARM]);

        // A goto waits for its fence clamp.
        let rig = Rig::new();
        let _pulse = flying(&rig, 1);
        settle().await;
        let link = FakeControl::default();
        let commander = support::commander(&rig, &link, None);
        let arrival = link.hold_stop(sysid(1));
        let first = issue(&commander, 1, goto());
        settle().await;
        assert!(arrival.reached());
        let repeat = issue(&commander, 1, goto());
        settle().await;
        arrival.release();
        assert!(sent_soon(&link, 1).await, "the first goto went out");
        assert_eq!(repeat.await.unwrap(), Err(IssueError::Repeat));
        assert!(first.await.unwrap().is_ok());
        assert_eq!(verbs(&link, 1), [MavCmd::MAV_CMD_DO_REPOSITION]);

        // The goto then fails its own validation: the fence registry was lost during the wait.
        let rig = Rig::new();
        let _pulse = flying(&rig, 1);
        settle().await;
        let link = FakeControl::default();
        let commander = fenced_commander(&rig, &link);
        let arrival = link.hold_stop(sysid(1));
        let first = issue(&commander, 1, goto());
        settle().await;
        assert!(arrival.reached());
        let repeat = issue(&commander, 1, goto());
        settle().await;
        rig.fences.send_replace(Fences::NotLoaded);
        let clamp = BlockingThread::take();
        arrival.release();
        settle().await;
        assert_eq!(repeat.await.unwrap(), Err(IssueError::Repeat));
        assert!(
            !first.is_finished(),
            "the first goto still waits for its clamp"
        );
        clamp.free().await;
        assert_eq!(
            first.await.unwrap(),
            Err(IssueError::Rejected(RejectReason::GeofenceUnknown))
        );
        assert!(link.sent().is_empty(), "nothing went out");
    });
}

/// After a goto overtaken by a different request, the same goto again is a new request: it takes
/// its own turn and goes out after its clamp, and the first answers `overtaken`.
#[tokio::test(start_paused = true)]
async fn order_a_repeat_after_a_different_request_takes_its_own_turn() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let arrival = link.hold_stop(sysid(1));
    let first = issue(&commander, 1, goto());
    settle().await;
    assert!(arrival.reached());
    let speed = issue(&commander, 1, change_speed());
    let again = issue(&commander, 1, goto());
    settle().await;
    arrival.release();
    assert!(sent_soon(&link, 2).await, "the speed change and one goto");
    assert_eq!(first.await.unwrap(), Err(IssueError::Overtaken));
    assert!(speed.await.unwrap().is_ok());
    assert!(
        again.await.unwrap().is_ok(),
        "not a repeat of an overtaken goto"
    );
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_DO_CHANGE_SPEED,
            MavCmd::MAV_CMD_DO_REPOSITION
        ]
    );
}

/// Spec A-26. An emergency command never waits for the ACK of a command before it: an operator
/// goto, a photo, or a pad order's pause.
#[tokio::test(start_paused = true)]
async fn a26_an_emergency_command_never_waits_for_an_earlier_ack() {
    for earlier in ["goto", "capture"] {
        let rig = Rig::new();
        let _pulse = flying(&rig, 1);
        settle().await;
        let link = FakeControl::default();
        let commander = support::commander(&rig, &link, None);
        link.delay(Duration::from_secs(3));
        let slow = issue(
            &commander,
            1,
            if earlier == "goto" {
                goto()
            } else {
                Command::Capture
            },
        );
        assert!(sent_soon(&link, 1).await);
        link.delay(Duration::ZERO);
        let start = tokio::time::Instant::now();
        assert!(operator(&commander, 1, Command::Rtl).await.is_ok());
        assert_eq!(start.elapsed(), Duration::ZERO, "{earlier}: the rtl waited");
        assert!(!slow.is_finished(), "{earlier}");
        run_for(Duration::from_secs(3)).await;
        assert!(slow.await.unwrap().is_ok(), "{earlier}: its own answer");
    }

    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.delay(Duration::from_secs(3));
    pad_pause_due(&rig).await;
    assert_eq!(set_modes(&link, 2), [BRAKE]);
    link.delay(Duration::ZERO);
    let start = tokio::time::Instant::now();
    assert!(operator(&commander, 2, Command::Rtl).await.is_ok());
    assert_eq!(start.elapsed(), Duration::ZERO, "pad pause: the rtl waited");
}

/// A request runs to its end even when its caller goes away, so a request that took its place in
/// the vehicle's order is never lost, and the next request is decided as usual.
#[tokio::test(start_paused = true)]
async fn order_a_dropped_request_still_goes_out() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let arrival = link.hold_stop(sysid(1));
    let dropped = issue(&commander, 1, goto());
    settle().await;
    assert!(arrival.reached());
    dropped.abort();
    settle().await;
    arrival.release();
    assert!(sent_soon(&link, 1).await, "the goto still went out");
    assert!(operator(&commander, 1, Command::Rtl).await.is_ok());
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_DO_REPOSITION,
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
        ]
    );
}

/// Spec A-26. An emergency command is dropped only by a later request already queued to the link,
/// never by one that is refused in the GCS or does not parse. A later land that goes out follows
/// the return on the wire and stops its copies.
#[tokio::test(start_paused = true)]
async fn a26_an_emergency_request_is_never_dropped_for_a_later_refused_one() {
    for later in ["refused goto", "unparsed", "land"] {
        let rig = Rig::new();
        let _pulse = flying(&rig, 1);
        settle().await;
        let link = FakeControl::default();
        let commander = fenced_commander(&rig, &link);
        link.answer(None);
        let arrival = link.hold_stop(sysid(1));
        let rtl = issue(&commander, 1, Command::Rtl);
        settle().await;
        assert!(arrival.reached(), "{later}");
        let next: JoinHandle<Option<Issued>> = match later {
            "refused goto" => {
                rig.fences.send_replace(Fences::NotLoaded);
                let goto = issue(&commander, 1, goto());
                tokio::spawn(async move { Some(goto.await.unwrap()) })
            }
            "unparsed" => {
                let commander = commander.clone();
                tokio::spawn(async move {
                    commander.interrupt(sysid(1)).await;
                    None
                })
            }
            _ => {
                let land = issue(&commander, 1, Command::Land);
                tokio::spawn(async move { Some(land.await.unwrap()) })
            }
        };
        settle().await;
        arrival.release();
        let expected = if later == "land" { 2 } else { 1 };
        assert!(sent_soon(&link, expected).await, "{later}");
        settle().await;
        let next = next.await.unwrap();
        let rtl_wire = queued(&link, 1, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH);
        assert_eq!(rtl_wire.len(), 1, "{later}: the return went out");
        assert!(!rtl.is_finished(), "{later}: the return waits for its ACK");
        match later {
            "refused goto" => assert_eq!(
                next.map(|issued| issued.map(drop)),
                Some(Err(IssueError::Rejected(RejectReason::GeofenceUnknown)))
            ),
            "unparsed" => assert_eq!(link.copies(sysid(1)), []),
            _ => {
                assert_eq!(
                    verbs(&link, 1),
                    [
                        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
                        MavCmd::MAV_CMD_NAV_LAND
                    ]
                );
                assert!(next.unwrap().is_ok());
                let land = queued(&link, 1, MavCmd::MAV_CMD_NAV_LAND)[0].command.wire();
                assert_eq!(
                    link.copies(sysid(1)),
                    [land],
                    "the land stopped the return's copies"
                );
            }
        }
    }
}

/// Spec A-23, A-13. A photo cannot contradict an arm, so it never cancels an arm waiting for the
/// log download.
#[tokio::test(start_paused = true)]
async fn a23_a_payload_request_never_cancels_a_waiting_arm() {
    let rig = Rig::new();
    on_ground(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, Some(Arc::new(SilentCompanion)));
    let arm = issue(&commander, 1, Command::Arm);
    settle().await;
    assert!(operator(&commander, 1, Command::Capture).await.is_ok());
    advance(LOG_YIELD_WAIT).await;
    assert!(arm.await.unwrap().is_ok());
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_IMAGE_START_CAPTURE,
            MavCmd::MAV_CMD_COMPONENT_ARM_DISARM
        ]
    );
}

/// Spec A-5, A-13. Any request to the vehicle is the operator's later intent, a photo included: a
/// land_here whose ACK comes after the photo starts no wait.
#[tokio::test(start_paused = true)]
async fn a05_a_payload_request_cancels_land_here() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    link.delay(Duration::from_secs(2));
    let moving = issue(&commander, 1, land_here());
    until_sent(&link, 1).await;
    link.delay(Duration::ZERO);
    assert!(operator(&commander, 1, Command::Capture).await.is_ok());
    run_for(Duration::from_secs(2)).await;
    assert!(moving.await.unwrap().is_ok());
    assert!(!waiting(&rig, 1), "no wait after the ACK");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0));
    settle().await;
    assert!(queued(&link, 1, MavCmd::MAV_CMD_NAV_LAND).is_empty());
}

async fn tracking(rig: &Rig) {
    let address = |component| ops_api::ComponentAddress {
        sysid: sysid(1),
        component: std::num::NonZeroU8::new(component).unwrap(),
    };
    rig.fleet
        .target_intel(
            sysid(1),
            Some(TargetIntel {
                available: true,
                pointing: true,
                tracking_component: Some(address(25)),
                gimbal_manager: Some(address(154)),
            }),
        )
        .await;
    settle().await;
}

/// Spec A-13. The operator's gimbal takes the gimbal back from the map pointing, and a pointing
/// the operator sends after it still wins: the stop and the angles reach the vehicle before the
/// new pointing, and the pointing ends active.
#[tokio::test(start_paused = true)]
async fn a13_a_later_pointing_survives_an_earlier_take_back() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    tracking(&rig).await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    assert!(operator(&commander, 1, point_at()).await.is_ok());
    settle().await;
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));

    let stop = link.hold_queue(sysid(1));
    let angles = issue(&commander, 1, gimbal());
    settle().await;
    assert!(stop.reached(), "the take-back's stop waits in the enqueue");
    let pointing = issue(&commander, 1, point_at());
    settle().await;
    stop.release();
    settle().await;
    assert!(angles.await.unwrap().is_ok());
    assert!(pointing.await.unwrap().is_ok());
    assert_eq!(
        verbs(&link, 1)[1..],
        [
            MavCmd::MAV_CMD_CAMERA_STOP_TRACKING,
            MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW,
            MavCmd::MAV_CMD_DO_SET_ROI_LOCATION
        ]
    );
    settle().await;
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));
}

/// Waits on a runtime with worker threads until `done`, for at most ten seconds.
async fn within_10s(done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !done() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Spec A-13. Payload requests reach the vehicle in the order they took its turn, on a runtime
/// that runs tasks on several threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a13_payload_requests_keep_their_order() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    within_10s(|| {
        rig.snapshot(1)
            .is_some_and(|v| v.position.value().is_some() && v.mode.value().is_some())
    })
    .await;
    let first = link.hold_queue(sysid(1));
    let photo = issue(&commander, 1, Command::Capture);
    within_10s(|| first.reached() || photo.is_finished()).await;
    if photo.is_finished() {
        panic!("the photo ended before its enqueue: {:?}", photo.await);
    }
    let angles = issue(&commander, 1, gimbal());
    first.release();
    assert!(photo.await.unwrap().is_ok());
    assert!(angles.await.unwrap().is_ok());
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_IMAGE_START_CAPTURE,
            MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW
        ]
    );
}

/// Spec A-22. A pad pause decided while the operator's goto waits for its clamp goes out first
/// and never overtakes the goto. The goto then releases the vehicle and stops the pause's copies.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_step_never_overtakes_a_waiting_operator_request() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.answer(None);
    let arrival = link.hold_stop(sysid(2));
    let goto = issue(&commander, 2, goto());
    settle().await;
    assert!(arrival.reached());
    pad_pause_due(&rig).await;
    assert_eq!(
        hold(&rig, 2),
        Some(PadHold::Pausing),
        "the pause is decided"
    );
    arrival.release();
    assert!(sent_soon(&link, 2).await, "the pause and the goto");
    assert!(goto.await.unwrap().is_ok(), "the goto is not overtaken");
    assert_eq!(
        verbs(&link, 2),
        [MavCmd::MAV_CMD_DO_SET_MODE, MavCmd::MAV_CMD_DO_REPOSITION]
    );
    let [pause, goto] = &link.sent()[..] else {
        unreachable!("two commands")
    };
    assert_eq!(
        (pause.by, pause.earlier),
        (QueuedBy::PadOrder, EarlierCopies::Keep)
    );
    assert_eq!(
        (goto.by, goto.earlier),
        (QueuedBy::Operator, EarlierCopies::Stop)
    );
    assert_eq!(
        link.copies(sysid(2)),
        [],
        "the goto stopped the pause's copies"
    );
    settle().await;
    assert!(!in_order(&rig, 2), "the goto released the vehicle");
}

/// Spec A-22, A-19. An operator return that comes while a pad pause is being queued, or while the
/// pause's frame is lost and its copies are due, goes out after the pause, stops its copies and
/// releases the vehicle.
#[tokio::test(start_paused = true)]
async fn a22_an_operator_command_after_a_pad_step_wins() {
    for phase in ["queueing", "copies due"] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = support::commander(&rig, &link, None);
        let _pulses = two_on_one_pad(&rig, &commander).await;
        link.answer(None);
        let enqueue = (phase == "queueing").then(|| link.hold_queue(sysid(2)));
        pad_pause_due(&rig).await;
        let rtl = issue(&commander, 2, Command::Rtl);
        settle().await;
        if let Some(enqueue) = enqueue {
            assert!(enqueue.reached(), "{phase}");
            enqueue.release();
        }
        settle().await;
        assert!(rtl.await.unwrap().is_ok(), "{phase}");
        assert_eq!(
            verbs(&link, 2),
            [
                MavCmd::MAV_CMD_DO_SET_MODE,
                MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
            ],
            "{phase}"
        );
        let rtl = queued(&link, 2, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH)[0]
            .command
            .wire();
        assert_eq!(
            link.copies(sysid(2)),
            [rtl],
            "{phase}: no pause copy after the rtl"
        );
        assert!(!in_order(&rig, 2), "{phase}");
    }
}

/// Spec A-17, A-22. The operator pauses a vehicle whose pad pause lost its frame. The vehicle
/// gets the same command either way, so the link refuses the repeat and names the pad order as
/// the sender. The pause's copies go on, and the operator now flies the vehicle.
#[tokio::test(start_paused = true)]
async fn a22_an_operator_pause_over_a_pad_pause_keeps_its_copies() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.answer(None);
    pad_pause_due(&rig).await;
    let pause = queued(&link, 2, MavCmd::MAV_CMD_DO_SET_MODE);
    assert_eq!(
        (pause[0].by, pause[0].earlier),
        (QueuedBy::PadOrder, EarlierCopies::Keep)
    );
    let pad_pause = pause[0].command.wire();

    let in_flight = SendError::RequestInFlight {
        by: Some(QueuedBy::PadOrder),
    };
    link.answer(Some(Err(in_flight)));
    assert_eq!(
        operator(&commander, 2, Command::Pause).await,
        Err(IssueError::Send(in_flight))
    );
    let pauses = queued(&link, 2, MavCmd::MAV_CMD_DO_SET_MODE);
    assert_eq!(pauses.len(), 2);
    assert_eq!(pauses[1].command.wire(), pad_pause, "the same wire");
    assert_eq!(
        (pauses[1].by, pauses[1].earlier),
        (QueuedBy::Operator, EarlierCopies::Stop)
    );
    assert_eq!(
        link.copies(sysid(2)),
        [pad_pause],
        "the pause's copies go on"
    );
    settle().await;
    assert!(!in_order(&rig, 2), "released to the operator");
}

/// Spec A-22. A speed change neither climbs nor turns, so it never takes the vehicle from its
/// order: a pause decided before it still goes out after it.
#[tokio::test(start_paused = true)]
async fn a22_a_neutral_request_keeps_the_pad_step() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    let arrival = link.hold_stop(sysid(2));
    let speed = issue(&commander, 2, change_speed());
    settle().await;
    assert!(arrival.reached());
    pad_pause_due(&rig).await;
    arrival.release();
    settle().await;
    assert!(
        speed.await.unwrap().is_ok(),
        "the speed change is not overtaken"
    );
    assert_eq!(
        verbs(&link, 2),
        [MavCmd::MAV_CMD_DO_CHANGE_SPEED, MavCmd::MAV_CMD_DO_SET_MODE]
    );
    assert_eq!(hold(&rig, 2), Some(PadHold::Held), "still in the order");
}

/// Spec A-19, A-22. A speed change stops the copies of a pad pause whose frame was lost. The pause
/// then ends without an answer, and the order pauses the vehicle again.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_pause_whose_copies_stopped_is_sent_again() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.delay(Duration::from_secs(3));
    link.answer(Some(Err(SendError::NoAck)));
    pad_pause_due(&rig).await;
    link.delay(Duration::ZERO);
    assert!(operator(&commander, 2, change_speed()).await.is_ok());
    let speed = queued(&link, 2, MavCmd::MAV_CMD_DO_CHANGE_SPEED)[0]
        .command
        .wire();
    assert_eq!(link.copies(sysid(2)), [speed], "the pause's copies stopped");
    for _ in 0..80 {
        advance(Duration::from_millis(50)).await;
        rig.send(L1, 1, report(HOME_LAT_E7, 25.0));
        rig.send(L1, 2, report(HOME_LAT_E7, 18.0));
        settle().await;
    }
    assert_eq!(set_modes(&link, 2), [BRAKE, BRAKE], "paused again");
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));
}

/// Spec A-19, A-22. A pad pause never stops the copies of the operator's speed change.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_step_keeps_the_copies_of_a_neutral_operator_command() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.answer(None);
    let _speed = issue(&commander, 2, change_speed());
    settle().await;
    let speed = queued(&link, 2, MavCmd::MAV_CMD_DO_CHANGE_SPEED)[0]
        .command
        .wire();
    pad_pause_due(&rig).await;
    let pause = queued(&link, 2, MavCmd::MAV_CMD_DO_SET_MODE);
    assert_eq!(pause.len(), 1);
    assert_eq!(pause[0].earlier, EarlierCopies::Keep);
    assert_eq!(
        link.copies(sysid(2)),
        [speed, pause[0].command.wire()],
        "both keep their copies"
    );
}

/// Spec A-5, A-19, A-22. A request that does not parse stops copies, but it asks for nothing, so
/// it never takes the vehicle from its order.
#[tokio::test(start_paused = true)]
async fn a22_an_unparsed_request_never_releases_the_vehicle() {
    // The pause is decided while the unparsed request holds the turn.
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    let arrival = link.hold_stop(sysid(2));
    let unparsed = tokio::spawn({
        let commander = commander.clone();
        async move { commander.interrupt(sysid(2)).await }
    });
    settle().await;
    assert!(arrival.reached());
    pad_pause_due(&rig).await;
    arrival.release();
    settle().await;
    unparsed.await.unwrap();
    assert_eq!(set_modes(&link, 2), [BRAKE], "the pause still went out");
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));

    // The pause's frame was lost: the unparsed request stops its copies, and the order keeps it.
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    link.answer(None);
    pad_pause_due(&rig).await;
    assert_eq!(link.copies(sysid(2)).len(), 1);
    commander.interrupt(sysid(2)).await;
    assert_eq!(link.copies(sysid(2)), []);
    settle().await;
    assert!(in_order(&rig, 2), "still in the order");
}

/// Spec A-22, A-19. A goto overtaken while it waits for its clamp never reached the vehicle, so it
/// never takes the vehicle from its order either.
#[tokio::test(start_paused = true)]
async fn a22_an_overtaken_request_never_releases_the_vehicle() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    let arrival = link.hold_stop(sysid(2));
    let goto = issue(&commander, 2, goto());
    settle().await;
    assert!(arrival.reached());
    let speed = issue(&commander, 2, change_speed());
    settle().await;
    arrival.release();
    assert!(sent_soon(&link, 1).await);
    settle().await;
    assert!(speed.await.unwrap().is_ok());
    assert_eq!(goto.await.unwrap(), Err(IssueError::Overtaken));
    assert_eq!(verbs(&link, 2), [MavCmd::MAV_CMD_DO_CHANGE_SPEED]);
    assert!(in_order(&rig, 2), "still in the order");
}

/// The land_here wait of vehicle 1 ends on arrival with a landing whose frame is lost.
async fn landing_with_copies(rig: &Rig, link: &FakeControl, commander: &Commander) -> Sent {
    assert!(operator(commander, 1, land_here()).await.is_ok());
    settle().await;
    assert!(waiting(rig, 1));
    link.answer(None);
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0));
    settle().await;
    let landing = queued(link, 1, MavCmd::MAV_CMD_NAV_LAND);
    assert_eq!(landing.len(), 1, "landed on arrival");
    landing[0].clone()
}

/// Spec A-5, A-19, A-17. A return after the land_here landing stops the landing's copies. The same
/// land from the operator is refused by the link as already in flight, names the land_here as
/// the sender, and leaves the landing's copies going.
#[tokio::test(start_paused = true)]
async fn a05_an_operator_request_after_the_landing_stops_its_copies() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let landing = landing_with_copies(&rig, &link, &commander).await;
    assert_eq!(
        (landing.by, landing.earlier),
        (QueuedBy::LandHere, EarlierCopies::Keep)
    );
    assert!(operator(&commander, 1, Command::Rtl).await.is_ok());
    let rtl = queued(&link, 1, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH)[0]
        .command
        .wire();
    assert_eq!(
        link.copies(sysid(1)),
        [rtl],
        "no landing copy after the return"
    );

    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let landing = landing_with_copies(&rig, &link, &commander).await;
    let in_flight = SendError::RequestInFlight {
        by: Some(QueuedBy::LandHere),
    };
    link.answer(Some(Err(in_flight)));
    assert_eq!(
        operator(&commander, 1, Command::Land).await,
        Err(IssueError::Send(in_flight))
    );
    assert_eq!(
        link.copies(sysid(1)),
        [landing.command.wire()],
        "the landing's copies go on"
    );
}

/// Spec A-5, A-22. Registering a pad order with a vehicle ends its land_here wait, and keeps a
/// land_here still waiting for its ACK from starting one: a vehicle is never both sequenced and
/// waiting to land.
#[tokio::test(start_paused = true)]
async fn a22_registering_a_pad_order_ends_a_land_here_wait() {
    let alone = [Layer {
        sysid: sysid(1),
        layer_m: 40.0,
    }];

    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    assert!(operator(&commander, 1, land_here()).await.is_ok());
    settle().await;
    assert!(waiting(&rig, 1));
    commander.register_pad_order(&alone, 15.0);
    settle().await;
    assert!(!waiting(&rig, 1), "the registration ended the wait");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0));
    settle().await;
    assert!(queued(&link, 1, MavCmd::MAV_CMD_NAV_LAND).is_empty());

    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    commander.register_pad_order(&alone, 15.0);
    settle().await;
    link.delay(Duration::from_secs(2));
    let moving = issue(&commander, 1, land_here());
    until_sent(&link, 1).await;
    settle().await;
    assert!(!in_order(&rig, 1), "the land_here released the vehicle");
    commander.register_pad_order(&alone, 15.0);
    run_for(Duration::from_secs(2)).await;
    assert!(moving.await.unwrap().is_ok());
    settle().await;
    assert!(!waiting(&rig, 1), "no wait after the ACK");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0));
    settle().await;
    assert!(queued(&link, 1, MavCmd::MAV_CMD_NAV_LAND).is_empty());
}

/// Spec A-26. One vehicle's turn never holds another's: a return to vehicle 2 goes out while a
/// request to vehicle 1 is stuck in its copy stop.
#[tokio::test(start_paused = true)]
async fn a26_one_vehicles_turn_never_holds_another() {
    let rig = Rig::new();
    let _pulses = (flying(&rig, 1), flying(&rig, 2));
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let stuck = link.hold_stop(sysid(1));
    let _first = issue(&commander, 1, Command::Rtl);
    settle().await;
    assert!(stuck.reached());
    let answered = tokio::time::timeout(
        Duration::from_secs(1),
        operator(&commander, 2, Command::Rtl),
    )
    .await;
    assert!(
        matches!(answered, Ok(Ok(_))),
        "vehicle 2's return waited for vehicle 1: {answered:?}"
    );
    assert_eq!(verbs(&link, 2), [MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH]);
}

/// Spec A-26. At most 16 non-emergency requests wait for one vehicle's turn; more answer
/// `vehicle_busy` at once and cancel nothing. A return is never refused and goes out behind at
/// most those 16.
#[tokio::test(start_paused = true)]
async fn a26_the_queue_ahead_of_an_rtl_is_bounded() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let turn = link.hold_queue(sysid(1));
    let photo = issue(&commander, 1, Command::Capture);
    settle().await;
    assert!(turn.reached(), "the photo holds the turn");
    let waiting: Vec<_> = (0..20)
        .map(|_| issue(&commander, 1, Command::HoldYaw))
        .collect();
    settle().await;
    let rtl = issue(&commander, 1, Command::Rtl);
    settle().await;
    turn.release();
    settle().await;

    assert!(photo.await.unwrap().is_ok());
    let mut busy = 0;
    for request in waiting {
        match request.await.unwrap() {
            Ok(_) => {}
            Err(IssueError::Busy) => busy += 1,
            Err(other) => panic!("a waiting request ended {other:?}"),
        }
    }
    assert_eq!(busy, 4, "16 wait, 4 are refused");
    assert!(rtl.await.unwrap().is_ok(), "the return is never refused");
    assert_eq!(
        stops(&link),
        17,
        "the 16 that waited and the return stop copies; the refused ones stop nothing"
    );
    let sent = verbs(&link, 1);
    assert_eq!(sent.len(), 18, "the photo, 16 yaw holds and the return");
    assert_eq!(sent[17], MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH);
}

/// Spec A-19. Requests wait for the vehicle's turn in the order they came, and a request's copy
/// stop runs while it is the newest: a return and then a land lined up behind a photo end on the
/// land, and no stop of the return runs after the land's.
#[tokio::test(start_paused = true)]
async fn a_requests_stop_runs_while_it_is_the_newest() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let turn = link.hold_queue(sysid(1));
    let _photo = issue(&commander, 1, Command::Capture);
    settle().await;
    assert!(turn.reached());
    link.answer(Some(Ok(())));
    link.answer(None);
    link.answer(None);
    let rtl = issue(&commander, 1, Command::Rtl);
    let land = issue(&commander, 1, Command::Land);
    settle().await;
    turn.release();
    settle().await;

    let rtl_wire = MavCommand::Long(CommandLong::rtl()).wire();
    let land_wire = MavCommand::Long(CommandLong::land()).wire();
    let order: Vec<String> = link
        .calls()
        .iter()
        .map(|call| match call {
            Call::Stop { keep, .. } if *keep == Some(rtl_wire) => "stop keep rtl",
            Call::Stop { keep, .. } if *keep == Some(land_wire) => "stop keep land",
            Call::Stop { .. } => "stop",
            Call::Queue(sent) if sent.command.command() == MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH => {
                "queue rtl"
            }
            Call::Queue(sent) if sent.command.command() == MavCmd::MAV_CMD_NAV_LAND => "queue land",
            Call::Queue(_) => "queue photo",
        })
        .map(str::to_owned)
        .collect();
    assert_eq!(
        order,
        [
            "queue photo",
            "stop keep rtl",
            "queue rtl",
            "stop keep land",
            "queue land"
        ]
    );
    assert!(!rtl.is_finished() && !land.is_finished());
    assert_eq!(
        link.copies(sysid(1)),
        [land_wire],
        "the vehicle ends on the land"
    );
}

/// A request task that panics while it holds the vehicle's turn gives the turn back, and its place
/// in the waiting count: the next requests are decided as usual and none is refused busy.
#[tokio::test(start_paused = true)]
async fn a_panic_under_the_turn_releases_it() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    for _ in 0..17 {
        link.panic_on_stop(sysid(1));
    }
    for _ in 0..17 {
        let panicked = issue(&commander, 1, Command::HoldYaw).await;
        assert!(panicked.is_err_and(|error| error.is_panic()));
    }
    assert!(operator(&commander, 1, Command::HoldYaw).await.is_ok());
    assert!(operator(&commander, 1, Command::Rtl).await.is_ok());
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_CONDITION_YAW,
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
        ]
    );
}

const LOITER: u32 = 5;
const RTL: u32 = 6;
/// The link starts its ACK deadline when it sends, a moment after the issuer reads the clock.
const LINK_DEADLINE: Duration = Duration::from_millis(3_010);

/// Design 111 O1, spec A-26. A lost set_mode waits for telemetry after the link gave up on its ACK.
/// The operator's return meanwhile goes out at once: no verdict holds the vehicle's turn. The
/// set_mode then answers with the mode the vehicle went to.
#[tokio::test(start_paused = true)]
async fn a26_an_emergency_command_never_waits_for_an_earlier_verdict() {
    let rig = Rig::new();
    let pulse = flying(&rig, 1);
    settle().await;
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let loiter = issue(
        &commander,
        1,
        Command::SetMode {
            mode: ops_vehicle::ModeName::new("LOITER").unwrap(),
        },
    );
    assert!(sent_soon(&link, 1).await);
    run_for(Duration::from_millis(3_500)).await;
    assert!(
        !loiter.is_finished(),
        "the set_mode still reads telemetry 3.5 s after the send"
    );

    link.delay(Duration::ZERO);
    let start = tokio::time::Instant::now();
    assert!(operator(&commander, 1, Command::Rtl).await.is_ok());
    assert_eq!(start.elapsed(), Duration::ZERO, "the rtl waited");
    assert_eq!(
        verbs(&link, 1),
        [
            MavCmd::MAV_CMD_DO_SET_MODE,
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
        ]
    );
    pulse.set(RTL);
    rig.send(L1, 1, heartbeat(RTL, true));
    run_for(Duration::from_secs(2)).await;
    let rtl = simi_mavlink::mode_table(simi_mavlink::Firmware::ArduPilot)
        .by_name("RTL")
        .unwrap();
    assert_eq!(
        loiter.await.unwrap().map(|outcome| outcome.confirmed_by),
        Err(IssueError::OtherMode {
            ack: ops_vehicle::AckGap::NoAck,
            mode: simi_mavlink::Mode::Known(rtl),
        })
    );
}

/// Design 111 O3, spec A-19. A return was overtaken by a set_mode GUIDED, and the operator sends
/// the return again. The late ACK of the first return makes the repeat's answer ambiguous. Only
/// RTL shown inside the repeat's own 4.5 s window confirms it.
#[tokio::test(start_paused = true)]
async fn a19_an_overtaken_repeat_is_confirmed_only_by_its_own_mode() {
    for (rtl_after, expected) in [
        (
            Duration::from_millis(3_900),
            Ok(ops_vehicle::Confirmation::Telemetry {
                ack: ops_vehicle::AckGap::Ambiguous,
            }),
        ),
        (
            Duration::from_millis(4_900),
            Err(IssueError::Send(SendError::AckAmbiguous)),
        ),
    ] {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        let pulse = rig.pulse(L1, 1, LOITER);
        rig.send(L1, 1, home(HOME_LAT_E7));
        rig.send(L1, 1, report(HOME_LAT_E7, 20.0));
        settle().await;
        let link = FakeControl::default();
        let commander = support::commander(&rig, &link, None);
        link.answer(None);
        let _first = issue(&commander, 1, Command::Rtl);
        assert!(sent_soon(&link, 1).await);
        let guided = Command::SetMode {
            mode: ops_vehicle::ModeName::new("GUIDED").unwrap(),
        };
        assert!(operator(&commander, 1, guided).await.is_ok());
        pulse.set(GUIDED);
        rig.send(L1, 1, heartbeat(GUIDED, true));
        settle().await;

        link.delay(Duration::from_secs(1));
        link.answer(Some(Err(SendError::AckAmbiguous)));
        let repeat = issue(&commander, 1, Command::Rtl);
        assert!(sent_soon(&link, 3).await);
        run_for(rtl_after).await;
        pulse.set(RTL);
        rig.send(L1, 1, heartbeat(RTL, true));
        run_for(Duration::from_secs(3)).await;
        assert_eq!(
            repeat.await.unwrap().map(|outcome| outcome.confirmed_by),
            expected,
            "RTL shown {rtl_after:?} after the repeat"
        );
    }
}
