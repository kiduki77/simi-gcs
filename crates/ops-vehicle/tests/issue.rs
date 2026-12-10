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
    AckGap, AltM, CONFIRM_WINDOW, Command, CommandSource, Confirmation, GimbalPitch, GimbalYaw,
    IssueError, LOG_YIELD_WAIT, Lat, LogYield, Lon, Mps,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_mavlink::{Firmware, Mode, mode_table};
use support::*;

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
    link.delay(Duration::from_millis(4_200));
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
}

/// The window is 3 s from the send, however long the ambiguous answer took.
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
    run_for(Duration::from_millis(2_950)).await;
    assert!(!rtl.is_finished(), "still waiting at 2.95 s");
    run_for(Duration::from_millis(100)).await;
    assert!(
        rtl.is_finished(),
        "done at 3 s from the send, not from the answer"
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
        rtl_shown(Duration::from_millis(4_500), Duration::from_millis(3_200)).await,
        AMBIGUOUS,
        "RTL from 3.9 s, answer at 4.5 s"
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
                    alt_m: AltM::new(40.0).unwrap()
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
    );
    let east = || Command::Goto {
        lat: Lat::new(37.5).unwrap(),
        lon: Lon::new(127.01).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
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
