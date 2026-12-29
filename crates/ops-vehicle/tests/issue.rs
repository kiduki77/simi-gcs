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
    Armed, ArmedBasis, ComponentAddress, GimbalPointing, IdentityState, QueuedBy, RejectReason,
    SendError, Sysid, TargetComponent, TargetIntel, VehicleResult,
};
use ops_vehicle::{
    AckGap, AfterItem, AltM, CONFIRM_WINDOW, Command, CommandSource, Confirmation, GimbalPitch,
    GimbalYaw, IssueError, LOG_YIELD_WAIT, Lat, LogYield, Lon, Mps, StartStage,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_mavlink::{Firmware, Mode, mode_table};
use support::*;
use tokio::task::JoinHandle;

const AUTO: u32 = 3;
const LOITER: u32 = 5;
const RTL: u32 = 6;
const LAND: u32 = 9;
const BRAKE: u32 = 17;
const SMART_RTL: u32 = 21;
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
                permit: None,
            },
            CommandSource::Operator,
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
        commander
            .issue(sysid(1), point_at(), CommandSource::Operator)
            .await,
        Err(IssueError::Rejected(RejectReason::NoTrackingComponent))
    );
    assert!(link.sent().is_empty(), "nothing goes to the autopilot");

    tracker(&rig).await;
    commander
        .issue(sysid(1), point_at(), CommandSource::Operator)
        .await
        .unwrap();
    commander
        .issue(sysid(1), Command::StopTracking, CommandSource::Operator)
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
    commander
        .issue(sysid(1), point_at(), CommandSource::Operator)
        .await
        .unwrap();
    settle().await;
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));

    // The stop never answers; the operator's command goes out regardless and right after it.
    link.answer(None);
    let outcome = commander
        .issue(sysid(1), gimbal(), CommandSource::Operator)
        .await
        .unwrap();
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
    commander
        .issue(sysid(1), gimbal(), CommandSource::Operator)
        .await
        .unwrap();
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
    let outcome = commander
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
        .await
        .unwrap();
    assert!(outcome.log_download_paused);
    assert_eq!(quick.asked.load(Ordering::SeqCst), 1);
    advance(Duration::from_millis(100)).await;
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;

    // Silent: the arm waits 2 s, then goes out anyway.
    let silent = Companion::new(None);
    let commander = commander_with(&rig, &link, silent.clone());
    let start = tokio::time::Instant::now();
    let outcome = commander
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
        .await
        .unwrap();
    assert!(!outcome.log_download_paused);
    assert_eq!(start.elapsed(), LOG_YIELD_WAIT);
    assert_eq!(link.sent().len(), 2);
    disarmed(&rig).await;

    // A command that arrives during the wait cancels the arm.
    let commander = commander_with(&rig, &link, silent.clone());
    let arming = tokio::spawn({
        let commander = commander.clone();
        async move {
            commander
                .issue(sysid(1), Command::Arm, CommandSource::Operator)
                .await
        }
    });
    advance(Duration::from_millis(500)).await;
    commander
        .issue(sysid(1), Command::Rtl, CommandSource::Operator)
        .await
        .unwrap();
    advance(LOG_YIELD_WAIT).await;
    assert_eq!(arming.await.unwrap(), Err(IssueError::Overtaken));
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
        async move {
            commander
                .issue(sysid(1), Command::Arm, CommandSource::Operator)
                .await
        }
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
    let outcome = commander
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
        .await
        .unwrap();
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
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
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

/// An ArduCopter flying in `custom_mode` with home known, its identity trusted, heartbeating
/// once a second.
async fn pulsing(rig: &Rig, custom_mode: u32) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, position(375_000_000));
    let pulse = rig.pulse(L1, 1, custom_mode);
    settle().await;
    pulse
}

fn issue_later(
    commander: &ops_vehicle::Commander,
    command: Command,
) -> tokio::task::JoinHandle<Result<ops_vehicle::CommandOutcome, IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move {
        commander
            .issue(sysid(1), command, CommandSource::Operator)
            .await
    })
}

fn set_mode(name: &str) -> Command {
    Command::SetMode {
        mode: ops_vehicle::ModeName::new(name).unwrap(),
    }
}

const AMBIGUOUS: Result<Confirmation, IssueError> = Err(IssueError::Send(SendError::AckAmbiguous));
const SEEN_AFTER_AMBIGUOUS: Result<Confirmation, IssueError> = Ok(Confirmation::Telemetry {
    ack: AckGap::Ambiguous,
});

/// Issues `command` with an ambiguous ACK from a vehicle heartbeating in `before`, which switches
/// to `after` 400 ms after the send, and answers how the command ended.
async fn ambiguous_then(
    before: u32,
    command: Command,
    after: u32,
) -> Result<Confirmation, IssueError> {
    let rig = Rig::new();
    let pulse = pulsing(&rig, before).await;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    let _mission = rig.mission_reports(&link, 1, 5);
    settle().await;
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let task = issue_later(&commander(&rig, &link, None), command);
    run_for(Duration::from_millis(400)).await;
    pulse.set(after);
    run_for(CONFIRM_WINDOW).await;
    task.await.unwrap().map(|outcome| outcome.confirmed_by)
}

/// Spec A-26: the vehicle's own mode change after the send confirms an ambiguous emergency
/// command. The 1 Hz heartbeat that keeps reporting the mode it was already in proves nothing.
#[tokio::test(start_paused = true)]
async fn a26_only_a_change_into_the_requested_mode_confirms() {
    for (before, command, after, expected) in [
        (GUIDED, Command::Rtl, RTL, SEEN_AFTER_AMBIGUOUS),
        (GUIDED, Command::Land, LAND, SEEN_AFTER_AMBIGUOUS),
        (
            GUIDED,
            Command::Land,
            RTL,
            elsewhere(AckGap::Ambiguous, "RTL"),
        ),
        (GUIDED, Command::Pause, BRAKE, SEEN_AFTER_AMBIGUOUS),
        (
            GUIDED,
            Command::Pause,
            LOITER,
            elsewhere(AckGap::Ambiguous, "LOITER"),
        ),
        (BRAKE, Command::Continue, AUTO, SEEN_AFTER_AMBIGUOUS),
        (GUIDED, set_mode("LOITER"), LOITER, SEEN_AFTER_AMBIGUOUS),
        (
            GUIDED,
            set_mode("LOITER"),
            RTL,
            elsewhere(AckGap::Ambiguous, "RTL"),
        ),
        (GUIDED, set_mode("LOITER"), GUIDED, AMBIGUOUS),
        // Already there before the send.
        (RTL, Command::Rtl, RTL, AMBIGUOUS),
        (SMART_RTL, Command::Rtl, SMART_RTL, AMBIGUOUS),
        (SMART_RTL, Command::Rtl, RTL, AMBIGUOUS),
        (LOITER, set_mode("LOITER"), LOITER, AMBIGUOUS),
        // A speed change shows in no mode.
        (
            GUIDED,
            Command::ChangeSpeed {
                mps: Mps::new(5.0).unwrap(),
            },
            RTL,
            AMBIGUOUS,
        ),
    ] {
        let label = format!("{before} {command:?} {after}");
        assert_eq!(
            ambiguous_then(before, command, after).await,
            expected,
            "{label}"
        );
    }
}

const SEEN_AFTER_NO_ACK: Result<Confirmation, IssueError> =
    Ok(Confirmation::Telemetry { ack: AckGap::NoAck });
const NO_ACK: Result<Confirmation, IssueError> = Err(IssueError::Send(SendError::NoAck));

/// The link starts its ACK deadline when it sends, a moment after the issuer reads the clock.
const LINK_DEADLINE: Duration = Duration::from_millis(3_010);

/// Telemetry shows `mode`, neither the requested mode nor the one before the send.
fn elsewhere(ack: AckGap, mode: &str) -> Result<Confirmation, IssueError> {
    let mode = mode_table(Firmware::ArduPilot).by_name(mode).unwrap();
    Err(IssueError::OtherMode {
        ack,
        mode: Mode::Known(mode),
    })
}

/// Issues `command` to `rig`'s vehicle 100 ms from now. The link never gets the ACK and answers
/// `NoAck` at its deadline. `change` tells the pulse what to show 400 ms after the send.
async fn ack_lost(
    rig: &Rig,
    pulse: &Pulse,
    command: Command,
    change: impl FnOnce(&Pulse),
) -> Result<Confirmation, IssueError> {
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let task = issue_later(&commander(rig, &link, None), command);
    run_for(Duration::from_millis(400)).await;
    change(pulse);
    run_for(LINK_DEADLINE + Duration::from_secs(1)).await;
    task.await.unwrap().map(|outcome| outcome.confirmed_by)
}

/// An ArduCopter on the ground in LOITER with home known, its identity trusted, heartbeating
/// once a second with `armed`.
async fn standing(rig: &Rig, armed: bool) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, ground());
    let pulse = rig.pulse(L1, 1, LOITER);
    pulse.set_armed(armed);
    settle().await;
    pulse
}

/// Spec A-19. The vehicle carried out the command and only its ACK was lost, as mavp2p dropped
/// it under load in CI. The mode the vehicle changed into after the send confirms it; the mode it
/// was already in proves nothing.
#[tokio::test(start_paused = true)]
async fn a19_a_lost_ack_is_confirmed_by_the_mode_change_telemetry_shows() {
    for (before, command, after, expected) in [
        (LOITER, set_mode("GUIDED"), GUIDED, SEEN_AFTER_NO_ACK),
        (GUIDED, Command::Rtl, RTL, SEEN_AFTER_NO_ACK),
        (GUIDED, Command::Pause, BRAKE, SEEN_AFTER_NO_ACK),
        (LOITER, set_mode("GUIDED"), LOITER, NO_ACK),
        // Already there before the send.
        (GUIDED, set_mode("GUIDED"), GUIDED, NO_ACK),
        (RTL, Command::Rtl, RTL, NO_ACK),
        // A failsafe took the vehicle elsewhere.
        (
            LOITER,
            set_mode("GUIDED"),
            RTL,
            elsewhere(AckGap::NoAck, "RTL"),
        ),
    ] {
        let label = format!("{before} {command:?} {after}");
        let rig = Rig::new();
        let pulse = pulsing(&rig, before).await;
        let result = ack_lost(&rig, &pulse, command, |pulse| pulse.set(after)).await;
        assert_eq!(result, expected, "{label}");
    }
}

/// GUIDED showed after the send, then a failsafe RTL inside the window. The vehicle is not where
/// the operator asked, so the command is not reported done.
#[tokio::test(start_paused = true)]
async fn a19_a_failsafe_after_the_change_is_not_success() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, LOITER).await;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let guided = issue_later(&commander(&rig, &link, None), set_mode("GUIDED"));
    run_for(Duration::from_millis(400)).await;
    pulse.set(GUIDED);
    run_for(Duration::from_secs(1)).await;
    assert_eq!(
        rig.vehicle(1).mode.value().and_then(|m| m.name()),
        Some("GUIDED")
    );
    pulse.set(RTL);
    run_for(Duration::from_secs(3)).await;
    assert_eq!(
        guided.await.unwrap().map(|outcome| outcome.confirmed_by),
        elsewhere(AckGap::NoAck, "RTL")
    );
}

/// The link may answer after the window. A report inside the window still counts, even when a
/// newer one outside it reached the snapshot first.
#[tokio::test(start_paused = true)]
async fn a19_a_report_inside_the_window_counts_however_late_the_link_answers() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, LOITER).await;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.delay(Duration::from_millis(4_800));
    link.answer(Some(Err(SendError::NoAck)));
    let guided = issue_later(&commander(&rig, &link, None), set_mode("GUIDED"));
    run_for(Duration::from_millis(400)).await;
    pulse.set(GUIDED);
    run_for(Duration::from_secs(5)).await;
    assert_eq!(
        guided.await.unwrap().map(|outcome| outcome.confirmed_by),
        SEEN_AFTER_NO_ACK
    );
}

/// The link was lost and came back during the wait: the GUIDED report may be another board's.
#[tokio::test(start_paused = true)]
async fn a19_a_new_link_epoch_during_the_wait_confirms_nothing() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, LOITER).await;
    let epoch = rig.vehicle(1).link_epoch;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let guided = issue_later(&commander(&rig, &link, None), set_mode("GUIDED"));
    run_for(Duration::from_millis(200)).await;
    rig.lost(1);
    run_for(Duration::from_millis(200)).await;
    rig.identity(1, IdentityState::Ok);
    pulse.set(GUIDED);
    run_for(LINK_DEADLINE).await;
    assert_ne!(rig.vehicle(1).link_epoch, epoch);
    assert_eq!(
        guided.await.unwrap().map(|outcome| outcome.confirmed_by),
        NO_ACK
    );
}

/// Spec A-19 for arm and disarm: the armed bit changing after the send confirms a lost or
/// ambiguous ACK; an unchanged bit does not.
#[tokio::test(start_paused = true)]
async fn a19_arm_and_disarm_are_confirmed_by_the_armed_bit() {
    for (armed, command, after, expected) in [
        (false, Command::Arm, true, SEEN_AFTER_NO_ACK),
        (false, Command::Arm, false, NO_ACK),
        (true, Command::Disarm, false, SEEN_AFTER_NO_ACK),
        (true, Command::Disarm, true, NO_ACK),
    ] {
        let label = format!("{armed} {command:?} {after}");
        let rig = Rig::new();
        let pulse = standing(&rig, armed).await;
        let result = ack_lost(&rig, &pulse, command, |pulse| pulse.set_armed(after)).await;
        assert_eq!(result, expected, "{label}");
    }
}

/// A late ACK of an earlier arm copy makes the disarm's ACK ambiguous. The vehicle disarming
/// after the send confirms it.
#[tokio::test(start_paused = true)]
async fn a19_an_ambiguous_disarm_is_confirmed_by_the_armed_bit() {
    let rig = Rig::new();
    let pulse = standing(&rig, true).await;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let disarm = issue_later(&commander(&rig, &link, None), Command::Disarm);
    run_for(Duration::from_millis(400)).await;
    pulse.set_armed(false);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        disarm.await.unwrap().map(|outcome| outcome.confirmed_by),
        SEEN_AFTER_AMBIGUOUS
    );
}

/// Paused in BRAKE, the operator pauses again and the ACK is ambiguous: it may be the late ACK of
/// an earlier continue. The vehicle keeps reporting BRAKE, then shows AUTO.
#[tokio::test(start_paused = true)]
async fn a26_pause_while_braking_is_not_confirmed_by_the_brake_heartbeat() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, BRAKE).await;
    run_for(Duration::from_millis(700)).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let pause = issue_later(&commander(&rig, &link, None), Command::Pause);
    run_for(Duration::from_millis(1_500)).await;
    pulse.set(AUTO);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        pause.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

#[tokio::test(start_paused = true)]
async fn a26_a_mode_unknown_or_stale_before_the_send_confirms_nothing() {
    // Stale: the last heartbeat is older than STALE_AFTER at the send.
    let rig = Rig::new();
    flying(&rig);
    run_for(Duration::from_secs(4)).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    let _pulse = rig.pulse(L1, 1, RTL);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );

    // Unknown: no heartbeat before the send.
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    let _pulse = rig.pulse(L1, 1, RTL);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
    // Design 111 P4: the armed bit is stale at the send. A heartbeat after it shows armed.
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(LOITER, false));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, ground());
    run_for(Duration::from_secs(4)).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let arm = issue_later(&commander(&rig, &link, None), Command::Arm);
    run_for(Duration::from_millis(400)).await;
    let _pulse = rig.pulse(L1, 1, LOITER);
    run_for(Duration::from_secs(6)).await;
    assert_eq!(arm.await.unwrap(), Err(IssueError::Send(SendError::NoAck)));

    // Design 111 P5: a PX4 takeoff with the altitude unknown, then stale, at the send.
    for stale in [false, true] {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, home(375_000_000));
        if stale {
            rig.send(L1, 1, altitude(0.0));
        }
        let pulse = rig.pulse_px4(L1, 1, PX4_LOITER);
        settle().await;
        run_for(Duration::from_secs(if stale { 4 } else { 0 }) + Duration::from_millis(100)).await;
        let link = FakeControl::default();
        link.delay(LINK_DEADLINE);
        link.answer(Some(Err(SendError::NoAck)));
        let task = issue_later(&commander(&rig, &link, None), takeoff(15.0));
        run_for(Duration::from_millis(400)).await;
        pulse.set(PX4_TAKEOFF);
        rig.send(L1, 1, altitude(0.5));
        run_for(Duration::from_secs(6)).await;
        assert_eq!(
            task.await.unwrap().map(|outcome| outcome.confirmed_by),
            NO_ACK,
            "PX4 takeoff, altitude stale: {stale}"
        );
    }
}

/// The window is 4.5 s from the send, however long the ambiguous answer took (amendment 111-A1).
#[tokio::test(start_paused = true)]
async fn a26_the_window_counts_from_the_send() {
    async fn rtl_shown(
        ack_after: Duration,
        rtl_from: Duration,
    ) -> Result<Confirmation, IssueError> {
        let rig = Rig::new();
        let pulse = pulsing(&rig, GUIDED).await;
        run_for(Duration::from_millis(100)).await;
        let link = FakeControl::default();
        link.delay(ack_after);
        link.answer(Some(Err(SendError::AckAmbiguous)));
        let task = issue_later(&commander(&rig, &link, None), Command::Rtl);
        run_for(rtl_from).await;
        pulse.set(RTL);
        run_for(Duration::from_secs(6)).await;
        task.await.unwrap().map(|outcome| outcome.confirmed_by)
    }
    let rig = Rig::new();
    let _pulse = pulsing(&rig, GUIDED).await;
    let link = FakeControl::default();
    link.delay(Duration::from_millis(2_900));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(4_450)).await;
    assert!(!rtl.is_finished(), "still waiting at 4.45 s");
    run_for(Duration::from_millis(100)).await;
    assert!(
        rtl.is_finished(),
        "done at 4.5 s from the send, not from the answer"
    );

    assert_eq!(
        rtl_shown(Duration::from_millis(2_900), Duration::from_millis(1_500)).await,
        SEEN_AFTER_AMBIGUOUS,
        "RTL from 1.9 s, answer at 2.9 s"
    );
    assert_eq!(
        rtl_shown(Duration::from_millis(2_900), Duration::from_millis(5_000)).await,
        AMBIGUOUS,
        "RTL from 5.9 s, answer at 2.9 s"
    );
    assert_eq!(
        rtl_shown(Duration::from_millis(4_400), Duration::from_millis(3_200)).await,
        SEEN_AFTER_AMBIGUOUS,
        "RTL from 3.9 s, answer at 4.4 s"
    );
    assert_eq!(
        rtl_shown(Duration::from_millis(5_000), Duration::from_millis(4_000)).await,
        AMBIGUOUS,
        "RTL from 4.9 s, answer at 5.0 s"
    );
}

/// The RTL report arrived after the send, and then the server learned two boards share the
/// sysid: the report may be the other board's.
#[tokio::test(start_paused = true)]
async fn a26_an_untrusted_identity_never_confirms_by_telemetry() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, GUIDED).await;
    let link = FakeControl::default();
    link.delay(Duration::from_secs(1));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    pulse.set(RTL);
    rig.send(L1, 1, heartbeat(RTL, true));
    settle().await;
    rig.identity(
        1,
        IdentityState::Conflict {
            links: vec![L1, L2],
        },
    );
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

/// Spec A-15. RTL was seen on L2 while the identity was open. Then L2 turned out to carry another
/// board, and the kept board on L1 shows RTL too. The identity changed during the wait, so which
/// board switched is unknown.
#[tokio::test(start_paused = true)]
async fn a15_an_identity_change_during_the_wait_confirms_nothing() {
    let rig = Rig::new();
    let pulse = pulsing(&rig, GUIDED).await;
    let link = FakeControl::default();
    link.delay(Duration::from_secs(1));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    rig.send(L2, 1, heartbeat(RTL, true));
    settle().await;
    rig.identity(1, restricted_to_l1());
    pulse.set(RTL);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
    // Design 111 D4: one board kept, and the links it may be routed by change during the wait.
    let rig = Rig::new();
    let pulse = pulsing(&rig, GUIDED).await;
    rig.identity(1, restricted_to_l1());
    settle().await;
    let link = FakeControl::default();
    link.delay(Duration::from_secs(1));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    rig.identity(
        1,
        IdentityState::Restricted {
            kept: ops_api::BoardId::Uid(1),
            routable: vec![L1, L2],
        },
    );
    pulse.set(RTL);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );

    // Design 111 D5: the vehicle is heard on a second link too, its identity unchanged.
    let rig = Rig::new();
    let pulse = pulsing(&rig, GUIDED).await;
    let link = FakeControl::default();
    link.delay(Duration::from_secs(1));
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    pulse.set(RTL);
    rig.send(L2, 1, heartbeat(RTL, true));
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap().map(|outcome| outcome.confirmed_by),
        SEEN_AFTER_AMBIGUOUS
    );
}

/// Spec A-15. One board kept on L1; the RTL report comes only from L2.
#[tokio::test(start_paused = true)]
async fn a15_a_report_from_an_unroutable_link_confirms_nothing() {
    let rig = Rig::new();
    let _pulse = pulsing(&rig, GUIDED).await;
    rig.identity(1, restricted_to_l1());
    settle().await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(400)).await;
    let _other = rig.pulse(L2, 1, RTL);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

/// An RTL report the link received before the send, delivered after it, says the vehicle was in
/// RTL before the command could reach it.
#[tokio::test(start_paused = true)]
async fn a26_a_report_received_before_the_send_confirms_nothing() {
    let rig = Rig::new();
    let _pulse = pulsing(&rig, GUIDED).await;
    run_for(Duration::from_millis(300)).await;
    let received = now();
    run_for(Duration::from_millis(50)).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    run_for(Duration::from_millis(100)).await;
    rig.send_late(L1, 1, heartbeat(RTL, true), received);
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

/// Spec A-15. In a conflict MAVLink feeds nothing, but the companion still reports. A mode it
/// reports then may be either board's.
#[tokio::test(start_paused = true)]
async fn a15_a_conflict_at_the_send_confirms_nothing() {
    let rig = Rig::new();
    let _pulse = pulsing(&rig, GUIDED).await;
    rig.identity(
        1,
        IdentityState::Conflict {
            links: vec![L1, L2],
        },
    );
    let report = |mode: &str| {
        rig.fleet
            .companion(
                sysid(1),
                now(),
                vec![ops_vehicle::DecodedTelemetry::CompanionMode(
                    mode.to_owned(),
                )],
            )
            .unwrap();
    };
    report("GUIDED");
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let rtl = issue_later(&commander(&rig, &link, None), Command::Rtl);
    for _ in 0..4 {
        run_for(Duration::from_millis(500)).await;
        report("RTL");
    }
    run_for(CONFIRM_WINDOW).await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
}

fn restricted_to_l1() -> IdentityState {
    IdentityState::Restricted {
        kept: ops_api::BoardId::Uid(1),
        routable: vec![L1],
    }
}

#[tokio::test(start_paused = true)]
async fn an_ambiguous_ack_is_never_success_for_a_verb_telemetry_cannot_show() {
    let rig = Rig::new();
    let _pulse = pulsing(&rig, GUIDED).await;
    let link = FakeControl::default();
    link.answer(Some(Err(SendError::AckAmbiguous)));
    let start = tokio::time::Instant::now();
    assert_eq!(
        commander(&rig, &link, None)
            .issue(
                sysid(1),
                Command::ChangeAltitude {
                    alt_m: AltM::new(40.0).unwrap(),
                    permit: None,
                },
                CommandSource::Operator,
            )
            .await,
        Err(IssueError::Send(SendError::AckAmbiguous))
    );
    assert_eq!(start.elapsed(), Duration::ZERO, "nothing to wait for");
}

#[tokio::test(start_paused = true)]
async fn an_accepted_disarm_shows_disarmed_from_the_ack() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, ground());
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    commander(&rig, &link, None)
        .issue(sysid(1), Command::Disarm, CommandSource::Operator)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Disarmed, ArmedBasis::CommandAck))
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
        SendError::RequestInFlight {
            by: Some(QueuedBy::Operator),
        },
        SendError::VehicleRejected(VehicleResult::Denied),
    ] {
        link.answer(Some(Err(error)));
        assert_eq!(
            commander
                .issue(sysid(1), Command::Land, CommandSource::Operator)
                .await,
            Err(IssueError::Send(error))
        );
    }
    assert_eq!(
        commander
            .issue(sysid(9), Command::Land, CommandSource::Operator)
            .await,
        Err(IssueError::UnknownVehicle)
    );
}

/// A range-checked value must still be itself once it is a MAVLink f32: never inf, never 0.
#[test]
fn every_accepted_altitude_and_speed_survives_f32() {
    for value in [1e39, 1e-50, f64::from(f32::MAX) * 2.0, 1e5] {
        assert!(AltM::new(value).is_err(), "alt_m {value}");
        assert!(Mps::new(value).is_err(), "mps {value}");
    }
    for value in [0.5, 120.0, AltM::MAX] {
        let alt = AltM::new(value).unwrap();
        assert!((alt.get() as f32).is_finite() && alt.get() as f32 > 0.0);
    }
    for value in [0.5, 15.0, Mps::MAX] {
        let mps = Mps::new(value).unwrap();
        assert!((mps.get() as f32).is_finite() && mps.get() as f32 > 0.0);
    }
    assert!(AltM::new(AltM::MAX * 1.001).is_err());
    assert!(Mps::new(Mps::MAX * 1.001).is_err());
}

/// Freshness is judged at the send, not when the actor last published the snapshot.
#[tokio::test(start_paused = true)]
async fn validation_reads_freshness_at_the_send() {
    let rig = Rig::new();
    on_ground(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    assert_eq!(
        commander
            .issue(sysid(1), Command::Disarm, CommandSource::Operator)
            .await,
        Err(IssueError::Rejected(RejectReason::AlreadyDisarmed))
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert!(
        rig.vehicle(1).updated.mono < now().mono,
        "the snapshot predates the send"
    );
    commander
        .issue(sysid(1), Command::Disarm, CommandSource::Operator)
        .await
        .unwrap();
}

/// A keep-in square 200 m across, centred where `flying` puts the vehicle.
fn square_field() -> ops_vehicle::fence::Fence {
    use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};
    let c = to_utmk(LonLat {
        lon: 127.0,
        lat: 37.5,
    });
    let ring = [
        (-100.0, -100.0),
        (100.0, -100.0),
        (100.0, 100.0),
        (-100.0, 100.0),
    ]
    .iter()
    .map(|(u, v)| {
        from_utmk(Utmk {
            x: c.x + u,
            y: c.y + v,
        })
    })
    .collect();
    ops_vehicle::fence::Fence::new(
        ops_api::FenceName::new("field").unwrap(),
        ops_api::FenceKind::KeepIn,
        ValidPolygon::from_ring(ring).unwrap(),
        ops_vehicle::fence::AppliesTo::All,
        1,
        "test".to_owned(),
        0,
    )
}

#[tokio::test(start_paused = true)]
async fn a06_a_command_is_judged_by_the_registry_as_it_stands() {
    use ops_vehicle::Fences;
    use ops_vehicle::fence::FenceSet;

    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = ops_vehicle::Commander::new(
        rig.fleet.clone(),
        Arc::new(link.clone()),
        rig.fences.subscribe(),
        None,
        Arc::new(FakeSafety::default()),
        Arc::new(FakeAltitude::default()),
        Arc::new(FakeTransfer::default()),
    );
    let east = || Command::Goto {
        lat: Lat::new(37.5).unwrap(),
        lon: Lon::new(127.01).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
        permit: None,
    };

    assert!(matches!(
        commander
            .issue(sysid(1), east(), CommandSource::Operator)
            .await,
        Err(IssueError::Rejected(RejectReason::GeofenceUnknown))
    ));
    assert!(link.messages().is_empty());

    rig.fences
        .send_replace(Fences::Loaded(Arc::new(FenceSet::new([square_field()]))));
    let outcome = commander
        .issue(sysid(1), east(), CommandSource::Operator)
        .await
        .unwrap();
    let clamp = outcome.adjusted.expect("pulled back to the field");
    assert_eq!(clamp.fence.as_str(), "field");
    let [MavMessage::COMMAND_INT(goto)] = &link.messages()[..] else {
        panic!("one COMMAND_INT, got {:?}", link.messages());
    };
    assert_eq!(goto.y, (clamp.applied.lon_deg * 1e7).round() as i32);
    assert!(clamp.applied.lon_deg < 127.0012, "95 m east, not 880 m");
}

/// Spec A-19. A goto waits for its fence clamp on a blocking thread before it goes out. A return
/// the operator sends meanwhile goes first, and the goto never follows it onto the wire: it would
/// take the vehicle out of RTL.
#[tokio::test(start_paused = true)]
async fn a19_a_request_overtaken_while_it_waits_never_goes_out() {
    let rig = Rig::new();
    flying(&rig);
    settle().await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let goto = tokio::spawn({
        let commander = commander.clone();
        async move {
            let goto = Command::Goto {
                lat: Lat::new(37.51).unwrap(),
                lon: Lon::new(127.01).unwrap(),
                alt_m: AltM::new(30.0).unwrap(),
                permit: None,
            };
            commander
                .issue(sysid(1), goto, CommandSource::Operator)
                .await
        }
    });
    tokio::task::yield_now().await;
    commander
        .issue(sysid(1), Command::Rtl, CommandSource::Operator)
        .await
        .unwrap();
    assert_eq!(goto.await.unwrap(), Err(IssueError::Overtaken));
    let sent = link.messages();
    assert_eq!(sent.len(), 1, "only the return went out: {sent:?}");
    assert_eq!(
        long_command(&sent[0]).0,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
    );
}

/// Spec A-19. The telemetry witness starts when the command is queued, not when it was asked
/// for. An arm waits for its turn behind a photo after the log download paused; meanwhile the
/// pilot arms by RC. That report came before the arm went out, so it confirms nothing.
#[tokio::test(start_paused = true)]
async fn a19_the_witness_starts_when_the_command_is_queued() {
    let rig = Rig::new();
    on_ground(&rig);
    settle().await;
    let link = FakeControl::default();
    let quick = Companion::new(Some(Duration::from_millis(300)));
    let commander = commander(&rig, &link, Some(quick));
    link.answer(Some(Ok(())));
    link.answer(Some(Err(SendError::NoAck)));
    let arming = issue_later(&commander, Command::Arm);
    settle().await;

    let turn = link.hold_queue(sysid(1));
    let photo = issue_later(&commander, Command::Capture);
    settle().await;
    assert!(turn.reached(), "the photo holds the vehicle's turn");
    advance(Duration::from_millis(300)).await;
    advance(Duration::from_millis(500)).await;
    rig.send(L1, 1, heartbeat(GUIDED, true));
    settle().await;
    advance(Duration::from_millis(200)).await;
    turn.release();
    settle().await;

    photo.await.unwrap().unwrap();
    assert_eq!(
        arming.await.unwrap(),
        Err(IssueError::Send(SendError::NoAck)),
        "armed before the arm was queued: telemetry cannot tell"
    );
    assert_eq!(
        link.sent()
            .iter()
            .map(|sent| sent.command.command())
            .collect::<Vec<_>>(),
        [
            MavCmd::MAV_CMD_IMAGE_START_CAPTURE,
            MavCmd::MAV_CMD_COMPONENT_ARM_DISARM
        ]
    );
}

// Design 111: what telemetry may confirm when the ACK is lost, and for how long it is read.

const THROW: u32 = 18;
const PX4_POSCTL: u32 = 3 << 16;
const PX4_TAKEOFF: u32 = (4 << 16) | (2 << 24);
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
const PX4_MISSION: u32 = (4 << 16) | (4 << 24);
const PX4_RTL: u32 = (4 << 16) | (5 << 24);
const PX4_LAND: u32 = (4 << 16) | (6 << 24);

/// A position report over home, `alt_m` above it.
fn altitude(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: 375_000_000,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0).round() as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn px4_elsewhere(ack: AckGap, mode: &str) -> Result<Confirmation, IssueError> {
    let mode = mode_table(Firmware::Px4).by_name(mode).unwrap();
    Err(IssueError::OtherMode {
        ack,
        mode: Mode::Known(mode),
    })
}

/// What the vehicle reports from some moment on.
#[derive(Debug, Clone, Copy)]
enum Shows {
    Mode(u32),
    Armed(bool),
    Alt(f64),
}

/// What the vehicle reports after the send, each at that many milliseconds.
type Script<'a> = &'a [(u64, Shows)];

/// Vehicle 1 with its identity trusted and home known, heartbeating once a second.
struct Vehicle {
    pulse: Pulse,
    beat: fn(u32, bool) -> MavMessage,
    mode: u32,
    armed: bool,
}

impl Vehicle {
    /// Starts heartbeating in `mode` and reports `alt_m` once, then lets 100 ms pass.
    async fn start(rig: &Rig, firmware: Firmware, mode: u32, armed: bool, alt_m: f64) -> Self {
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, home(375_000_000));
        rig.send(L1, 1, altitude(alt_m));
        let (pulse, beat): (Pulse, fn(u32, bool) -> MavMessage) = match firmware {
            Firmware::ArduPilot => (rig.pulse(L1, 1, mode), heartbeat),
            Firmware::Px4 => (rig.pulse_px4(L1, 1, mode), px4_heartbeat),
        };
        pulse.set_armed(armed);
        settle().await;
        run_for(Duration::from_millis(100)).await;
        Self {
            pulse,
            beat,
            mode,
            armed,
        }
    }

    /// The vehicle reports `shows` now, and its heartbeat keeps saying so.
    fn show(&mut self, rig: &Rig, shows: Shows) {
        match shows {
            Shows::Mode(mode) => {
                self.mode = mode;
                self.pulse.set(mode);
            }
            Shows::Armed(armed) => {
                self.armed = armed;
                self.pulse.set_armed(armed);
            }
            Shows::Alt(alt_m) => {
                rig.send(L1, 1, altitude(alt_m));
                return;
            }
        }
        rig.send(L1, 1, (self.beat)(self.mode, self.armed));
    }
}

type Timed = (Result<Confirmation, IssueError>, Duration);

/// Issues `command` now, on a task of its own that also tells how long the issue took.
fn issue_timed(commander: &ops_vehicle::Commander, command: Command) -> JoinHandle<Timed> {
    let commander = commander.clone();
    tokio::spawn(async move {
        let start = tokio::time::Instant::now();
        let result = commander
            .issue(sysid(1), command, CommandSource::Operator)
            .await
            .map(|outcome| outcome.confirmed_by);
        (result, start.elapsed())
    })
}

/// Lets the issue run, a fence clamp on a blocking thread included, until its command is with
/// the link, without moving the clock.
async fn went_out(link: &FakeControl, task: &JoinHandle<Timed>) {
    for _ in 0..2_000 {
        if !link.sent().is_empty() {
            return;
        }
        assert!(!task.is_finished(), "refused before the send");
        std::thread::sleep(Duration::from_millis(1));
        settle().await;
    }
    panic!("the command never went out");
}

/// Issues `command` now. The link answers `answer` `answer_after` the send; each `(ms, shows)`
/// reaches the fleet that many milliseconds after the send. Answers how the command ended and
/// how long after the send.
async fn scripted(
    rig: &Rig,
    vehicle: &mut Vehicle,
    command: Command,
    answer: SendError,
    answer_after: Duration,
    script: &[(u64, Shows)],
) -> Timed {
    let link = FakeControl::default();
    link.delay(answer_after);
    link.answer(Some(Err(answer)));
    let task = issue_timed(&commander(rig, &link, None), command);
    went_out(&link, &task).await;
    let mut at = 0;
    for &(ms, shows) in script {
        run_for(Duration::from_millis(ms - at)).await;
        at = ms;
        vehicle.show(rig, shows);
        settle().await;
    }
    run_for(Duration::from_secs(6)).await;
    task.await.unwrap()
}

/// As [`scripted`], with the ACK lost: the link answers `NoAck` at its deadline.
async fn lost(
    rig: &Rig,
    vehicle: &mut Vehicle,
    command: Command,
    script: &[(u64, Shows)],
) -> Result<Confirmation, IssueError> {
    scripted(
        rig,
        vehicle,
        command,
        SendError::NoAck,
        LINK_DEADLINE,
        script,
    )
    .await
    .0
}

fn takeoff(alt_m: f64) -> Command {
    Command::Takeoff {
        alt_m: AltM::new(alt_m).unwrap(),
        permit: None,
    }
}

/// Design 111 V3. Every mode verb, on both firmwares, is confirmed by the mode it asks for: a
/// return by any return mode, a pause by the firmware's hold mode, a continue by its mission mode.
#[tokio::test(start_paused = true)]
async fn a19_every_mode_verb_is_confirmed_by_the_mode_it_asks_for() {
    for (firmware, before, command, after) in [
        (Firmware::ArduPilot, GUIDED, Command::Rtl, SMART_RTL),
        (Firmware::Px4, PX4_MISSION, Command::Rtl, PX4_RTL),
        (Firmware::Px4, PX4_MISSION, Command::Pause, PX4_LOITER),
        (Firmware::Px4, PX4_LOITER, Command::Continue, PX4_MISSION),
        (Firmware::Px4, PX4_MISSION, Command::Land, PX4_LAND),
        (Firmware::Px4, PX4_MISSION, set_mode("POSCTL"), PX4_POSCTL),
    ] {
        let label = format!("{firmware:?} {before} {command:?} {after}");
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, firmware, before, true, 20.0).await;
        let result = lost(&rig, &mut vehicle, command, &[(800, Shows::Mode(after))]).await;
        assert_eq!(result, SEEN_AFTER_NO_ACK, "{label}");
    }
}

/// Design 111 decision after review 2. An ArduCopter climb in GUIDED does not prove a takeoff
/// command was taken: another controller's attitude target or an earlier takeoff still climbing
/// looks the same. A lost takeoff ACK on ArduCopter keeps the link's answer, whatever the vehicle
/// shows, and never reads as another mode.
#[tokio::test(start_paused = true)]
async fn a19_a_lost_arducopter_takeoff_ack_keeps_the_link_answer() {
    let climb = [
        (1_000, Shows::Alt(0.35)),
        (1_500, Shows::Alt(1.0)),
        (2_000, Shows::Alt(1.8)),
        (2_500, Shows::Alt(2.6)),
        (3_000, Shows::Alt(4.0)),
    ];
    let cases: [(&str, f64, f64, Script); 7] = [
        ("climbs", 0.2, 15.0, &climb),
        ("throw", 0.2, 15.0, &[(1_000, Shows::Mode(THROW))]),
        ("failsafe land", 0.2, 15.0, &[(1_000, Shows::Mode(LAND))]),
        (
            "pilot climbs in loiter",
            0.2,
            15.0,
            &[(800, Shows::Mode(LOITER)), (1_500, Shows::Alt(3.0))],
        ),
        ("low target", 0.2, 1.5, &climb),
        (
            "pre-arm drift",
            -1.6,
            15.0,
            &[(1_000, Shows::Alt(0.0)), (2_000, Shows::Alt(0.1))],
        ),
        ("stays on the ground", 0.2, 15.0, &[]),
    ];
    for (label, before_m, alt_m, script) in cases {
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, GUIDED, true, before_m).await;
        let (result, took) = scripted(
            &rig,
            &mut vehicle,
            takeoff(alt_m),
            SendError::NoAck,
            LINK_DEADLINE,
            script,
        )
        .await;
        assert_eq!(result, NO_ACK, "{label}");
        assert!(took < Duration::from_millis(3_100), "{label}: {took:?}");
    }

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, GUIDED, true, 0.2).await;
    let (result, _) = scripted(
        &rig,
        &mut vehicle,
        takeoff(15.0),
        SendError::AckAmbiguous,
        Duration::from_millis(50),
        &climb,
    )
    .await;
    assert_eq!(result, AMBIGUOUS, "ambiguous, then a climb");
}

/// Design 111 V9 to V12, P2, P6, A7. PX4 accepts a takeoff by switching to TAKEOFF, and switches
/// to LOITER when the takeoff ends in the air. TAKEOFF shown after the send confirms the command;
/// a later hold report keeps it confirmed; any other later mode is reported as that mode.
#[tokio::test(start_paused = true)]
async fn a19_a_lost_px4_takeoff_ack_is_confirmed_by_the_takeoff_mode() {
    let cases: [(&str, u32, f64, f64, Script, _); 8] = [
        (
            "takeoff mode",
            PX4_LOITER,
            0.0,
            15.0,
            &[(800, Shows::Mode(PX4_TAKEOFF))],
            SEEN_AFTER_NO_ACK,
        ),
        (
            "short takeoff ends in hold",
            PX4_LOITER,
            0.0,
            1.8,
            &[
                (800, Shows::Mode(PX4_TAKEOFF)),
                (2_000, Shows::Alt(1.8)),
                (2_200, Shows::Mode(PX4_LOITER)),
            ],
            SEEN_AFTER_NO_ACK,
        ),
        (
            "aborted into land",
            PX4_LOITER,
            0.0,
            15.0,
            &[
                (800, Shows::Mode(PX4_TAKEOFF)),
                (2_000, Shows::Mode(PX4_LAND)),
            ],
            px4_elsewhere(AckGap::NoAck, "LAND"),
        ),
        (
            "ended without a climb",
            PX4_LOITER,
            0.0,
            15.0,
            &[
                (800, Shows::Mode(PX4_TAKEOFF)),
                (1_400, Shows::Alt(0.1)),
                (1_500, Shows::Mode(PX4_LOITER)),
            ],
            SEEN_AFTER_NO_ACK,
        ),
        (
            "aborted, then hold",
            PX4_LOITER,
            0.0,
            15.0,
            &[
                (800, Shows::Mode(PX4_TAKEOFF)),
                (1_800, Shows::Mode(PX4_LAND)),
                (2_800, Shows::Mode(PX4_LOITER)),
            ],
            px4_elsewhere(AckGap::NoAck, "LOITER"),
        ),
        ("already taking off", PX4_TAKEOFF, 0.0, 15.0, &[], NO_ACK),
        (
            "in the air",
            PX4_LOITER,
            5.0,
            15.0,
            &[(800, Shows::Mode(PX4_TAKEOFF))],
            NO_ACK,
        ),
        (
            "pilot climbs in position mode",
            PX4_POSCTL,
            0.0,
            15.0,
            &[(1_000, Shows::Alt(1.0)), (2_000, Shows::Alt(3.0))],
            NO_ACK,
        ),
    ];
    for (label, before, before_m, alt_m, script, expected) in cases {
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, Firmware::Px4, before, true, before_m).await;
        let result = lost(&rig, &mut vehicle, takeoff(alt_m), script).await;
        assert_eq!(result, expected, "{label}");
    }

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::Px4, PX4_LOITER, true, 0.0).await;
    let (result, _) = scripted(
        &rig,
        &mut vehicle,
        takeoff(15.0),
        SendError::AckAmbiguous,
        Duration::from_millis(50),
        &[(1_200, Shows::Mode(PX4_TAKEOFF))],
    )
    .await;
    assert_eq!(result, SEEN_AFTER_AMBIGUOUS, "ambiguous, then TAKEOFF");
}

/// Design 111 V14, V16. mission_start, a move and a motor test have no telemetry proof: a lost ACK
/// is the link's answer at the link's deadline, whatever the vehicle shows. ArduCopter ignores
/// mission_start's first item, and the mission mode looks the same after a continue. A PX4 start
/// (#126 M57) moves its item with a message first: an item MISSION_CURRENT never shows ends it
/// at `set_current`, and a lost ACK of its start frame stays the link's answer.
#[tokio::test(start_paused = true)]
async fn a19_a_verb_without_a_proof_keeps_the_link_answer() {
    let goto = Command::Goto {
        lat: Lat::new(37.5005).unwrap(),
        lon: Lon::new(127.0).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
        permit: None,
    };
    let motor_test = Command::MotorTest {
        motor: ops_vehicle::MotorNo::new(1).unwrap(),
        throttle_pct: ops_vehicle::ThrottlePct::new(10.0).unwrap(),
        duration: ops_vehicle::TestSecs::new(1.0).unwrap(),
    };
    let mission_start = Command::MissionStart {
        first_item: ops_vehicle::ItemNo(0),
    };
    // 125-A1: ArduCopter's mission_start is two frames, and the first one lost its ACK.
    let item_lost = Err(IssueError::PartlySent {
        stage: StartStage::SetCurrent,
        cause: AfterItem::Send(SendError::NoAck),
    });
    type Case<'a> = (
        &'a str,
        Firmware,
        u32,
        bool,
        f64,
        Command,
        Script<'a>,
        Result<Confirmation, IssueError>,
    );
    let cases: [Case; 3] = [
        (
            "mission_start, ArduCopter AUTO",
            Firmware::ArduPilot,
            LOITER,
            true,
            20.0,
            mission_start.clone(),
            &[(600, Shows::Mode(AUTO))],
            item_lost.clone(),
        ),
        (
            "goto",
            Firmware::ArduPilot,
            GUIDED,
            true,
            20.0,
            goto,
            &[(600, Shows::Mode(RTL)), (800, Shows::Alt(25.0))],
            NO_ACK,
        ),
        (
            "motor_test",
            Firmware::ArduPilot,
            LOITER,
            false,
            0.0,
            motor_test,
            &[(600, Shows::Armed(true))],
            NO_ACK,
        ),
    ];
    for (label, firmware, before, armed, alt_m, command, script, expected) in cases {
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, firmware, before, armed, alt_m).await;
        let (result, took) = scripted(
            &rig,
            &mut vehicle,
            command,
            SendError::NoAck,
            LINK_DEADLINE,
            script,
        )
        .await;
        assert_eq!(result, expected, "{label}");
        assert!(
            took < Duration::from_millis(3_100),
            "{label}: answered at the link's deadline, not {took:?}"
        );
    }

    let start_lost = Err(IssueError::PartlySent {
        stage: StartStage::Start,
        cause: AfterItem::Send(SendError::NoAck),
    });
    for (label, shows_item, expected) in [
        ("mission_start, PX4, its item never shown", false, item_lost),
        (
            "mission_start, PX4 MISSION, start frame lost",
            true,
            start_lost,
        ),
    ] {
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, Firmware::Px4, PX4_LOITER, true, 20.0).await;
        let link = FakeControl::default();
        link.delay(LINK_DEADLINE);
        link.answer(Some(Err(SendError::NoAck)));
        let transfer = if shows_item {
            FakeTransfer::taking(&rig, L1)
        } else {
            FakeTransfer::default()
        };
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);
        let task = issue_timed(&commander, mission_start.clone());
        tokio::time::timeout(Duration::from_secs(60), transfer.until_called(1))
            .await
            .unwrap_or_else(|_| panic!("{label}: MISSION_SET_CURRENT never came"));
        run_for(Duration::from_millis(600)).await;
        vehicle.show(&rig, Shows::Mode(PX4_MISSION));
        settle().await;
        run_for(Duration::from_secs(6)).await;
        let (result, _) = task.await.unwrap();
        assert_eq!(result, expected, "{label}");
        let frames: Vec<_> = link.messages().iter().map(long_command).collect();
        let starts = if shows_item { 1 } else { 0 };
        assert_eq!(frames.len(), starts, "{label}: {frames:?}");
        for (command, params) in frames {
            assert_eq!(command, MavCmd::MAV_CMD_DO_SET_MODE, "{label}");
            assert_eq!((params[1], params[2]), (4.0, 4.0), "{label}: PX4 MISSION");
        }
    }
}

/// Design 111 P9. An armed state the server knows only from the arm's ACK still anchors the
/// disarm's witness: the next heartbeat showing disarmed confirms a lost disarm.
#[tokio::test(start_paused = true)]
async fn a19_a_state_known_from_an_ack_still_anchors_the_witness() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, false, 0.0).await;
    let link = FakeControl::default();
    commander(&rig, &link, None)
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Armed, ArmedBasis::CommandAck))
    );
    run_for(Duration::from_millis(300)).await;
    let result = lost(&rig, &mut vehicle, Command::Disarm, &[]).await;
    assert_eq!(
        result, SEEN_AFTER_NO_ACK,
        "the 1 Hz heartbeat shows disarmed"
    );
}

/// Design 111 W1 to W3. The link sends its last copy 2 s after the first. A report showing that
/// copy's effect after the link's 3 s deadline still confirms the command, up to 4.5 s after the
/// send, both ends included.
#[tokio::test(start_paused = true)]
async fn a19_a_report_after_the_last_copy_still_confirms() {
    for (ms, expected) in [
        (3_400, SEEN_AFTER_NO_ACK),
        (4_499, SEEN_AFTER_NO_ACK),
        (4_501, NO_ACK),
        (4_600, NO_ACK),
    ] {
        let rig = Rig::new();
        let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, true, 20.0).await;
        let result = lost(
            &rig,
            &mut vehicle,
            set_mode("GUIDED"),
            &[(ms, Shows::Mode(GUIDED))],
        )
        .await;
        assert_eq!(result, expected, "GUIDED shown {ms} ms after the send");
    }
}

/// Design 111 W4 to W6. An operator's command telemetry does not confirm answers when the window
/// ends, 4.5 s from the send. One it confirms answers with the link, or at the first report after
/// an ambiguous answer.
#[tokio::test(start_paused = true)]
async fn a19_an_unconfirmed_command_answers_when_the_window_ends() {
    let between = |took: Duration, from: u64, to: u64| {
        took > Duration::from_millis(from) && took <= Duration::from_millis(to)
    };

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, true, 20.0).await;
    let (result, took) = scripted(
        &rig,
        &mut vehicle,
        set_mode("GUIDED"),
        SendError::NoAck,
        LINK_DEADLINE,
        &[],
    )
    .await;
    assert_eq!(result, NO_ACK, "unchanged");
    assert!(between(took, 4_450, 4_550), "unchanged: {took:?}");

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, true, 20.0).await;
    let (result, took) = scripted(
        &rig,
        &mut vehicle,
        set_mode("GUIDED"),
        SendError::NoAck,
        LINK_DEADLINE,
        &[(800, Shows::Mode(GUIDED))],
    )
    .await;
    assert_eq!(result, SEEN_AFTER_NO_ACK, "shown early");
    assert!(between(took, 3_000, 3_060), "shown early: {took:?}");

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, true, 20.0).await;
    let (result, took) = scripted(
        &rig,
        &mut vehicle,
        set_mode("GUIDED"),
        SendError::AckAmbiguous,
        Duration::from_millis(50),
        &[(1_200, Shows::Mode(GUIDED))],
    )
    .await;
    assert_eq!(result, SEEN_AFTER_AMBIGUOUS, "ambiguous");
    assert!(between(took, 1_150, 1_250), "ambiguous: {took:?}");
}

/// Design 111 D8. A vehicle dropped from the fleet during the window confirms nothing, even after
/// a report showed the requested mode: whose reports come next cannot be told.
#[tokio::test(start_paused = true)]
async fn a19_a_vehicle_forgotten_during_the_window_confirms_nothing() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, true, 20.0).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let guided = issue_timed(&commander(&rig, &link, None), set_mode("GUIDED"));
    settle().await;
    run_for(Duration::from_millis(500)).await;
    vehicle.show(&rig, Shows::Mode(GUIDED));
    settle().await;
    assert_eq!(
        rig.vehicle(1).mode.value().and_then(|m| m.name()),
        Some("GUIDED")
    );
    run_for(Duration::from_millis(500)).await;
    drop(vehicle);
    rig.links.send_modify(|views| {
        views.remove(&sysid(1));
    });
    rig.fleet.forget(sysid(1)).await;
    settle().await;
    assert!(rig.snapshot(1).is_none(), "the fleet dropped the vehicle");
    run_for(Duration::from_secs(5)).await;
    assert_eq!(guided.await.unwrap().0, NO_ACK);
}

/// Design 111 A1, A2. A failsafe return or an auto-disarm after landing puts the vehicle in the
/// requested state by itself. The answer says telemetry confirmed it, never the ACK.
#[tokio::test(start_paused = true)]
async fn a19_a_change_the_vehicle_made_itself_is_reported_as_telemetry() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, GUIDED, true, 20.0).await;
    let result = lost(
        &rig,
        &mut vehicle,
        Command::Rtl,
        &[(1_000, Shows::Mode(RTL))],
    )
    .await;
    assert_eq!(result, SEEN_AFTER_NO_ACK, "failsafe return");

    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LAND, true, 0.3).await;
    let result = lost(
        &rig,
        &mut vehicle,
        Command::Disarm,
        &[(1_000, Shows::Armed(false))],
    )
    .await;
    assert_eq!(result, SEEN_AFTER_NO_ACK, "auto-disarm after landing");
}

/// Design 111 A5. Armed after the send, then disarmed again inside the window (an arming check
/// tripped): the latest report is the state before the send.
#[tokio::test(start_paused = true)]
async fn a19_arm_then_disarm_inside_the_window_is_not_success() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, false, 0.0).await;
    let result = lost(
        &rig,
        &mut vehicle,
        Command::Arm,
        &[(500, Shows::Armed(true)), (2_000, Shows::Armed(false))],
    )
    .await;
    assert_eq!(result, NO_ACK);
}

/// Design 111 A9, A10. A later command that asks for the same state confirms the earlier one:
/// the state is the whole outcome. On PX4 a set_mode TAKEOFF confirms a lost takeoff, though
/// the vehicle climbs to its own takeoff height (documented residual T12).
#[tokio::test(start_paused = true)]
async fn a19_a_later_command_with_the_same_target_confirms_the_earlier_one() {
    for (firmware, before, first, second, shown) in [
        (
            Firmware::ArduPilot,
            GUIDED,
            Command::Rtl,
            set_mode("RTL"),
            RTL,
        ),
        (
            Firmware::Px4,
            PX4_LOITER,
            takeoff(15.0),
            set_mode("TAKEOFF"),
            PX4_TAKEOFF,
        ),
    ] {
        let label = format!("{firmware:?} {first:?}");
        let rig = Rig::new();
        let alt_m = if firmware == Firmware::Px4 { 0.0 } else { 20.0 };
        let mut vehicle = Vehicle::start(&rig, firmware, before, true, alt_m).await;
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        link.delay(LINK_DEADLINE);
        link.answer(Some(Err(SendError::NoAck)));
        let earlier = issue_timed(&commander, first);
        settle().await;
        run_for(Duration::from_secs(1)).await;
        link.delay(Duration::ZERO);
        let later = issue_timed(&commander, second);
        settle().await;
        vehicle.show(&rig, Shows::Mode(shown));
        run_for(Duration::from_secs(5)).await;
        assert_eq!(later.await.unwrap().0, Ok(Confirmation::Ack), "{label}");
        assert_eq!(earlier.await.unwrap().0, SEEN_AFTER_NO_ACK, "{label}");
    }
}

/// Design 111 O9. A mode change and an arm wait for telemetry on one vehicle at once. Each reads
/// only its own field.
#[tokio::test(start_paused = true)]
async fn a19_two_witnesses_on_one_vehicle_stay_apart() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, LOITER, false, 0.0).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    link.answer(Some(Err(SendError::NoAck)));
    let guided = issue_timed(&commander, set_mode("GUIDED"));
    settle().await;
    run_for(Duration::from_millis(100)).await;
    let arm = issue_timed(&commander, Command::Arm);
    settle().await;
    run_for(Duration::from_millis(600)).await;
    vehicle.show(&rig, Shows::Mode(GUIDED));
    settle().await;
    run_for(Duration::from_millis(300)).await;
    vehicle.show(&rig, Shows::Armed(true));
    run_for(Duration::from_secs(5)).await;
    assert_eq!(link.sent().len(), 2, "both went out");
    assert_eq!(guided.await.unwrap().0, SEEN_AFTER_NO_ACK, "set_mode");
    assert_eq!(arm.await.unwrap().0, SEEN_AFTER_NO_ACK, "arm");
}

/// Design 111 O13, contract "Order". A lost set_mode LOITER waits for telemetry while a later
/// set_mode GUIDED gets its ACK. The later request answers first; the earlier one answers last,
/// with the mode the vehicle is in now.
#[tokio::test(start_paused = true)]
async fn a19_an_earlier_request_can_answer_after_a_later_one() {
    let rig = Rig::new();
    let mut vehicle = Vehicle::start(&rig, Firmware::ArduPilot, AUTO, true, 20.0).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let loiter = issue_timed(&commander, set_mode("LOITER"));
    settle().await;
    run_for(Duration::from_millis(500)).await;
    vehicle.show(&rig, Shows::Mode(LOITER));
    settle().await;
    run_for(Duration::from_millis(500)).await;
    link.delay(Duration::from_millis(200));
    let guided = issue_timed(&commander, set_mode("GUIDED"));
    settle().await;
    run_for(Duration::from_millis(500)).await;
    vehicle.show(&rig, Shows::Mode(GUIDED));
    settle().await;
    assert!(guided.is_finished(), "GUIDED answered at its ACK");
    assert!(!loiter.is_finished(), "LOITER still waits");
    assert_eq!(guided.await.unwrap().0, Ok(Confirmation::Ack));
    run_for(Duration::from_secs(5)).await;
    let (result, took) = loiter.await.unwrap();
    assert_eq!(result, elsewhere(AckGap::NoAck, "GUIDED"));
    assert!(took > Duration::from_millis(1_200), "{took:?}");
}

/// #126 M2. A PX4 start right after the operator's arm: the arm's clean ACK records the vehicle
/// armed before any HEARTBEAT shows it, and that counts as seen armed just now while MAVLink leads,
/// so the start goes.
#[tokio::test(start_paused = true)]
async fn a11_px4_mission_start_right_after_arm_ack() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, px4_heartbeat(PX4_LOITER, false));
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, ground());
    advance(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::taking(&rig, L1);
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    commander
        .issue(sysid(1), Command::Arm, CommandSource::Operator)
        .await
        .expect("the arm's clean ACK");
    settle().await;
    assert_eq!(
        rig.vehicle(1).armed.value(),
        Some(&(Armed::Armed, ArmedBasis::CommandAck))
    );
    let outcome = commander
        .issue(
            sysid(1),
            Command::MissionStart {
                first_item: ops_vehicle::ItemNo(1),
            },
            CommandSource::Operator,
        )
        .await
        .expect("the start goes");
    assert_eq!(outcome.confirmed_by, Confirmation::Ack);
    assert_eq!(transfer.calls(), [(sysid(1), 1)]);
    let frames: Vec<_> = link.messages().iter().map(long_command).collect();
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0].0, MavCmd::MAV_CMD_COMPONENT_ARM_DISARM);
    assert_eq!(frames[1].0, MavCmd::MAV_CMD_DO_SET_MODE);
    assert_eq!((frames[1].1[1], frames[1].1[2]), (4.0, 4.0), "PX4 MISSION");
}

/// #126 M38. An operator arm whose first frame went unanswered still waits for its ACK when a PX4
/// start comes. The start's arrival stops the arm's copies. The start is judged as the vehicle
/// shows itself, seen disarmed or gone stale, refused, and sends nothing. The arm ends by its own
/// answer.
#[tokio::test(start_paused = true)]
async fn a11_px4_start_over_an_unanswered_arm() {
    for (case, stale, expected) in [
        ("seen disarmed", false, RejectReason::Disarmed),
        (
            "gone stale",
            true,
            RejectReason::Stale(ops_api::FieldGroup::Armed),
        ),
    ] {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, px4_heartbeat(PX4_POSCTL, false));
        rig.send(L1, 1, home(375_000_000));
        rig.send(L1, 1, ground());
        settle().await;
        let link = FakeControl::default();
        let arm_answer = link.answer_held(Some(Ok(())));
        let safety = FakeSafety::default();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &safety, &transfer);

        let arm = issue_later(&commander, Command::Arm);
        tokio::time::timeout(Duration::from_secs(60), link.until_queued(1))
            .await
            .unwrap_or_else(|_| panic!("{case}: the arm never went out"));
        assert_eq!(
            link.copies(sysid(1)).len(),
            1,
            "{case}: the arm's copies go on"
        );
        if stale {
            run_for(Duration::from_secs(3)).await;
        } else {
            rig.send(L1, 1, px4_heartbeat(PX4_POSCTL, false));
            settle().await;
        }
        let started = commander
            .issue(
                sysid(1),
                Command::MissionStart {
                    first_item: ops_vehicle::ItemNo(1),
                },
                CommandSource::Operator,
            )
            .await
            .map(drop);
        assert_eq!(started, Err(IssueError::Rejected(expected)), "{case}");
        assert!(
            link.copies(sysid(1)).is_empty(),
            "{case}: the start's arrival stopped the arm's copies"
        );
        assert_eq!(link.sent().len(), 1, "{case}: only the arm went out");
        assert!(transfer.calls().is_empty(), "{case}: no message");
        assert!(safety.calls().is_empty(), "{case}: no safety check");
        arm_answer.release();
        assert!(
            arm.await.unwrap().is_ok(),
            "{case}: the arm ends by its own answer"
        );
    }
}
