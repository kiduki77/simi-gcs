//! Issuing commands through `Commander` (spec OPS-06, appendix A-12, A-13, A-14, A-23, A-26),
//! against a recording link manager.

mod support;

use std::future::pending;
use std::num::NonZeroU8;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{
    Armed, ArmedBasis, ComponentAddress, GimbalPointing, IdentityState, RejectReason, SendError,
    Sysid, TargetComponent, TargetIntel, VehicleResult,
};
use ops_vehicle::{
    AltM, CONFIRM_WINDOW, Command, Confirmation, GimbalPitch, GimbalYaw, IssueError,
    LOG_YIELD_WAIT, Lat, LogYield, Lon,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use support::*;

const RTL: u32 = 6;
const TRACKER: u8 = 25;
const GIMBAL_MANAGER: u8 = 154;

/// An ArduCopter flying in GUIDED with home known, its identity trusted.
fn flying(rig: &Rig) {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, position(375_000_000));
}

/// An ArduCopter disarmed on the ground, its identity trusted.
fn on_ground(rig: &Rig) {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, ground());
}

fn ground() -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: 375_000_000,
        lon: 1_270_000_000,
        relative_alt: 0,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn address(component: u8) -> ComponentAddress {
    ComponentAddress {
        sysid: sysid(1),
        component: NonZeroU8::new(component).unwrap(),
    }
}

async fn tracker(rig: &Rig) {
    rig.fleet
        .target_intel(
            sysid(1),
            Some(TargetIntel {
                available: true,
                pointing: true,
                tracking_component: Some(address(TRACKER)),
                gimbal_manager: Some(address(GIMBAL_MANAGER)),
            }),
        )
        .await;
    settle().await;
}

fn point_at() -> Command {
    Command::PointGimbalAt {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
    }
}

fn gimbal() -> Command {
    Command::Gimbal {
        pitch: GimbalPitch::new(-30.0).unwrap(),
        yaw: GimbalYaw::new(10.0).unwrap(),
    }
}

fn id(component: u8) -> TargetComponent {
    TargetComponent::Id(NonZeroU8::new(component).unwrap())
}

fn long_command(message: &MavMessage) -> (MavCmd, [f32; 7]) {
    match message {
        MavMessage::COMMAND_LONG(data) => (
            data.command,
            [
                data.param1,
                data.param2,
                data.param3,
                data.param4,
                data.param5,
                data.param6,
                data.param7,
            ],
        ),
        other => panic!("not a COMMAND_LONG: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a12_coordinate_commands_use_command_int_1e7() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let outcome = commander
        .issue(
            sysid(1),
            Command::Goto {
                lat: Lat::new(37.123_456_75).unwrap(),
                lon: Lon::new(127.000_000_05).unwrap(),
                alt_m: AltM::new(30.0).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.confirmed_by, Confirmation::Ack);
    let [MavMessage::COMMAND_INT(goto)] = &link.messages()[..] else {
        panic!("one COMMAND_INT, got {:?}", link.messages());
    };
    assert_eq!(goto.command, MavCmd::MAV_CMD_DO_REPOSITION);
    assert_eq!(goto.x, 371_234_568, "1e7, ties to even");
    assert_eq!(goto.y, 1_270_000_000, "1e7, ties to even");
}

#[tokio::test(start_paused = true)]
async fn a13_tracking_only_reported_component() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    assert_eq!(
        commander.issue(sysid(1), point_at()).await,
        Err(IssueError::Rejected(RejectReason::NoTrackingComponent))
    );
    assert!(link.sent().is_empty(), "nothing goes to the autopilot");

    tracker(&rig).await;
    commander.issue(sysid(1), point_at()).await.unwrap();
    commander
        .issue(sysid(1), Command::StopTracking)
        .await
        .unwrap();
    let sent = link.sent();
    assert!(
        sent.iter().all(|sent| sent.component == id(TRACKER)),
        "{sent:?}"
    );
    settle().await;
    assert!(matches!(
        &link.messages()[0],
        MavMessage::COMMAND_INT(roi) if roi.command == MavCmd::MAV_CMD_DO_SET_ROI_LOCATION
    ));
    assert_eq!(rig.vehicle(1).pointing, GimbalPointing::Cleared);
}

#[tokio::test(start_paused = true)]
async fn a13_operator_gimbal_overrides_tracking() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    tracker(&rig).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    commander.issue(sysid(1), point_at()).await.unwrap();
    settle().await;
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));

    // The stop never answers; the operator's command goes out regardless and right after it.
    link.answer(None);
    let outcome = commander.issue(sysid(1), gimbal()).await.unwrap();
    assert_eq!(outcome.confirmed_by, Confirmation::Ack);
    let sent = link.sent();
    let [_, stop, angles] = &sent[..] else {
        panic!("point, stop, angles: {sent:?}");
    };
    assert_eq!(stop.component, id(TRACKER));
    assert_eq!(
        long_command(&stop.message()).0,
        MavCmd::MAV_CMD_CAMERA_STOP_TRACKING
    );
    assert_eq!(angles.component, id(GIMBAL_MANAGER));
    assert_eq!(
        long_command(&angles.message()).0,
        MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW
    );
    settle().await;
    assert_eq!(rig.vehicle(1).pointing, GimbalPointing::Overridden);
}

#[tokio::test(start_paused = true)]
async fn a14_gimbal_angles_only_rates_nan() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    commander.issue(sysid(1), gimbal()).await.unwrap();
    let [sent] = &link.sent()[..] else {
        panic!("one command");
    };
    assert_eq!(sent.component, id(100), "no gimbal manager announced");
    let (command, params) = long_command(&sent.message());
    assert_eq!(command, MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW);
    assert_eq!((params[0], params[1]), (-30.0, 10.0));
    assert!(
        params[2].is_nan() && params[3].is_nan(),
        "rates stay NaN: {params:?}"
    );
}

/// A companion that answers after `delay`, counting the asks.
struct Companion {
    delay: Option<Duration>,
    asked: AtomicUsize,
}

impl Companion {
    fn new(delay: Option<Duration>) -> Arc<Self> {
        Arc::new(Self {
            delay,
            asked: AtomicUsize::new(0),
        })
    }
}

impl LogYield for Companion {
    fn pause_log_download(&self, _: Sysid) -> BoxFuture<'_, bool> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay;
        Box::pin(async move {
            match delay {
                Some(delay) => {
                    tokio::time::sleep(delay).await;
                    true
                }
                None => pending().await,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a23_ardupilot_arm_waits_log_yield_2s_then_revalidates() {
    let rig = Rig::new();
    on_ground(&rig);
    settle().await;
    let link = FakeControl::default();

    // Paused in time: the arm goes out and says so.
    let quick = Companion::new(Some(Duration::from_millis(300)));
    let commander = commander(&rig, &link, Some(quick.clone()));
    let outcome = commander.issue(sysid(1), Command::Arm).await.unwrap();
    assert!(outcome.log_download_paused);
    assert_eq!(quick.asked.load(Ordering::SeqCst), 1);
    advance(Duration::from_millis(100)).await;
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;

    // Silent: the arm waits 2 s, then goes out anyway.
    let silent = Companion::new(None);
    let commander = commander_with(&rig, &link, silent.clone());
    let start = tokio::time::Instant::now();
    let outcome = commander.issue(sysid(1), Command::Arm).await.unwrap();
    assert!(!outcome.log_download_paused);
    assert_eq!(start.elapsed(), LOG_YIELD_WAIT);
    assert_eq!(link.sent().len(), 2);
    disarmed(&rig).await;

    // A command that arrives during the wait cancels the arm.
    let commander = commander_with(&rig, &link, silent.clone());
    let arming = tokio::spawn({
        let commander = commander.clone();
        async move { commander.issue(sysid(1), Command::Arm).await }
    });
    advance(Duration::from_millis(500)).await;
    commander.issue(sysid(1), Command::Rtl).await.unwrap();
    advance(LOG_YIELD_WAIT).await;
    assert_eq!(arming.await.unwrap(), Err(IssueError::ArmCancelled));
    let sent = link.messages();
    assert_eq!(
        long_command(sent.last().unwrap()).0,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
    );
    disarmed(&rig).await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Disarmed, ArmedBasis::Telemetry))
    );

    // The vehicle armed by itself during the wait: validated again, refused.
    let arming = tokio::spawn({
        let commander = commander.clone();
        async move { commander.issue(sysid(1), Command::Arm).await }
    });
    settle().await;
    rig.send(L1, 1, heartbeat(GUIDED, true));
    advance(LOG_YIELD_WAIT).await;
    assert_eq!(
        arming.await.unwrap(),
        Err(IssueError::Rejected(RejectReason::AlreadyArmed))
    );
    assert_eq!(link.sent().len(), 3, "no arm went out");
}

/// The vehicle reports itself disarmed, after anything this test made it accept.
async fn disarmed(rig: &Rig) {
    advance(Duration::from_millis(100)).await;
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
}

fn commander_with(rig: &Rig, link: &FakeControl, hook: Arc<Companion>) -> ops_vehicle::Commander {
    commander(rig, link, Some(hook))
}

#[tokio::test(start_paused = true)]
async fn px4_arms_without_asking_the_companion() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, px4_heartbeat(0, false));
    rig.send(L1, 1, ground());
    settle().await;
    let link = FakeControl::default();
    let companion = Companion::new(None);
    let commander = commander(&rig, &link, Some(companion.clone()));
    let outcome = commander.issue(sysid(1), Command::Arm).await.unwrap();
    assert!(!outcome.log_download_paused);
    assert_eq!(companion.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn an_accepted_arm_shows_armed_from_the_ack_until_telemetry_speaks() {
    let rig = Rig::new();
    on_ground(&rig);
    advance(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    commander(&rig, &link, None)
        .issue(sysid(1), Command::Arm)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Armed, ArmedBasis::CommandAck))
    );
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Disarmed, ArmedBasis::Telemetry))
    );
}

#[tokio::test(start_paused = true)]
async fn an_ambiguous_ack_is_never_success_without_the_mode() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    // A non-emergency verb has nothing to confirm it.
    link.answer(Some(Err(SendError::AckAmbiguous)));
    assert_eq!(
        commander
            .issue(
                sysid(1),
                Command::ChangeAltitude {
                    alt_m: AltM::new(40.0).unwrap()
                }
            )
            .await,
        Err(IssueError::Send(SendError::AckAmbiguous))
    );

    // RTL with no RTL mode reported within the window stays ambiguous.
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let start = tokio::time::Instant::now();
    assert_eq!(
        commander.issue(sysid(1), Command::Rtl).await,
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
    assert_eq!(start.elapsed(), CONFIRM_WINDOW);

    // RTL reported after the send confirms it.
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = tokio::spawn({
        let commander = commander.clone();
        async move { commander.issue(sysid(1), Command::Rtl).await }
    });
    advance(Duration::from_millis(400)).await;
    rig.send(L1, 1, heartbeat(RTL, true));
    settle().await;
    let outcome = rtl.await.unwrap().unwrap();
    assert_eq!(outcome.confirmed_by, Confirmation::ModeObserved);

    // RTL already reported before the send proves nothing.
    advance(Duration::from_secs(1)).await;
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = tokio::spawn({
        let commander = commander.clone();
        async move { commander.issue(sysid(1), Command::Rtl).await }
    });
    advance(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

/// The RTL report arrived after the send, and then the server learned two boards share the
/// sysid: the report may be the other board's.
#[tokio::test(start_paused = true)]
async fn an_untrusted_identity_never_confirms_by_telemetry() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    link.delay(Duration::from_secs(1));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = tokio::spawn({
        let commander = commander.clone();
        async move { commander.issue(sysid(1), Command::Rtl).await }
    });
    advance(Duration::from_millis(400)).await;
    rig.send(L1, 1, heartbeat(RTL, true));
    settle().await;
    rig.identity(
        1,
        IdentityState::Conflict {
            links: vec![L1, L2],
        },
    );
    advance(Duration::from_secs(1)).await;
    advance(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

#[tokio::test(start_paused = true)]
async fn link_results_reach_the_caller_as_they_are() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    for error in [
        SendError::NoAck,
        SendError::Superseded,
        SendError::RequestInFlight,
        SendError::VehicleRejected(VehicleResult::Denied),
    ] {
        link.answer(Some(Err(error)));
        assert_eq!(
            commander.issue(sysid(1), Command::Land).await,
            Err(IssueError::Send(error))
        );
    }
    assert_eq!(
        commander.issue(sysid(9), Command::Land).await,
        Err(IssueError::UnknownVehicle)
    );
}
