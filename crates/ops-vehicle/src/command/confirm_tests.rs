//! Design 111. Which verbs the vehicle's telemetry may confirm, the window a report must fall in,
//! and which link answers are read from telemetry at all (spec A-19, A-26).

use std::time::{Duration, Instant};

use ops_api::{IdentityState, LinkUnavailable, QueuedBy, SendError, VehicleResult, Verb};
use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::{GLOBAL_POSITION_INT_DATA, MavMessage};

use crate::command::confirm::{CONFIRM_WINDOW, Witness, in_window};
use crate::command::issue::{AckGap, CommandSource, Confirmation, IssueError};
use crate::command::samples::every_command;
use crate::command::types::{Command, ModeName};

#[path = "../../tests/support/mod.rs"]
mod support;

use support::{
    FakeControl, L1, Rig, commander, heartbeat, home, now, px4_heartbeat, run_for, settle, sysid,
};

const GUIDED: u32 = 4;
const LOITER: u32 = 5;
const PX4_POSCTL: u32 = 3 << 16;

fn altitude(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: 375_000_000,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// Section 7.2. Decided per verb; a new verb does not compile here until it is decided.
fn has_proof(verb: Verb, firmware: Firmware) -> bool {
    match verb {
        Verb::SetMode
        | Verb::Pause
        | Verb::Continue
        | Verb::Rtl
        | Verb::Land
        | Verb::Arm
        | Verb::Disarm => true,
        // PX4 shows its TAKEOFF mode for the whole climb. An ArduCopter climb in GUIDED can come
        // from another controller or an earlier takeoff, so it proves nothing.
        Verb::Takeoff => firmware == Firmware::Px4,
        Verb::MissionStart
        | Verb::ChangeSpeed
        | Verb::Goto
        | Verb::LandHere
        | Verb::ChangeAltitude
        | Verb::SetCurrent
        | Verb::SetYaw
        | Verb::HoldYaw
        | Verb::Capture
        | Verb::Gimbal
        | Verb::PointGimbalAt
        | Verb::PointGimbalClear
        | Verb::StopTracking
        | Verb::MotorTest
        | Verb::MotorStop => false,
    }
}

/// A vehicle whose state differs from what `verb` asks for: disarmed for an arm, armed on the
/// ground for a takeoff, armed in the air in a mode no mode verb asks for otherwise.
async fn before(firmware: Firmware, verb: Verb) -> Rig {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, home(375_000_000));
    let armed = verb != Verb::Arm;
    let mode = match firmware {
        Firmware::ArduPilot => {
            rig.send(L1, 1, heartbeat(GUIDED, armed));
            "GUIDED"
        }
        Firmware::Px4 => {
            rig.send(L1, 1, px4_heartbeat(PX4_POSCTL, armed));
            "POSCTL"
        }
    };
    let on_ground = matches!(verb, Verb::Arm | Verb::Takeoff);
    rig.send(L1, 1, altitude(if on_ground { 0.2 } else { 20.0 }));
    settle().await;
    assert_eq!(
        rig.vehicle(1).mode.value().and_then(|m| m.name()),
        Some(mode),
        "{firmware:?} {verb:?}: the before mode reached the snapshot"
    );
    rig
}

#[tokio::test(start_paused = true)]
async fn every_verb_has_a_decided_proof() {
    for firmware in [Firmware::ArduPilot, Firmware::Px4] {
        // The set_mode sample asks for LOITER, settable on both firmwares and neither before mode.
        for command in every_command() {
            let verb = command.verb();
            let rig = before(firmware, verb).await;
            let vehicle = rig.vehicle(1);
            let witness = Witness::before_send(&rig.fleet, &vehicle, &command, now().mono);
            assert_eq!(
                witness.is_some(),
                has_proof(verb, firmware),
                "{firmware:?} {verb:?}"
            );
        }
    }
}

#[test]
fn the_window_bound_is_inclusive() {
    let sent = Instant::now();
    let end = sent + Duration::from_millis(4_500);
    let tick = Duration::from_nanos(1);
    assert!(in_window(sent, sent), "the send itself");
    assert!(in_window(sent, end), "4.5 s after the send");
    assert!(
        in_window(sent, sent + Duration::from_millis(3_400)),
        "after the link's ACK deadline"
    );
    assert!(!in_window(sent, end + tick), "past 4.5 s");
    assert!(!in_window(sent + tick, sent), "before the send");
    assert_eq!(sent + CONFIRM_WINDOW, end);
}

/// Design 111 O12, spec A-19. Telemetry reads only an answer that leaves the outcome unknown. A
/// clean ACK, the vehicle's refusal, a later emergency command with the same key and every
/// link-stage refusal are the answer as they are, whatever the vehicle shows after the send.
#[tokio::test(start_paused = true)]
async fn only_a_lost_or_ambiguous_ack_is_witnessed() {
    let witnessed = |ack| Ok(Confirmation::Telemetry { ack });
    let mut cases = vec![
        (Ok(()), Ok(Confirmation::Ack)),
        (Err(SendError::NoAck), witnessed(AckGap::NoAck)),
        (Err(SendError::AckAmbiguous), witnessed(AckGap::Ambiguous)),
        (
            Err(SendError::Superseded),
            Err(IssueError::Send(SendError::Superseded)),
        ),
    ];
    for by in [None, Some(QueuedBy::Operator), Some(QueuedBy::PadOrder)] {
        let error = SendError::RequestInFlight { by };
        cases.push((Err(error), Err(IssueError::Send(error))));
    }
    for result in [
        VehicleResult::TemporarilyRejected,
        VehicleResult::Denied,
        VehicleResult::Unsupported,
        VehicleResult::Failed,
        VehicleResult::Cancelled,
    ] {
        let error = SendError::VehicleRejected(result);
        cases.push((Err(error), Err(IssueError::Send(error))));
    }
    for unavailable in [
        LinkUnavailable::NoRoute,
        LinkUnavailable::IdentityConflict,
        LinkUnavailable::IdentityRestricted,
        LinkUnavailable::SigningPending,
        LinkUnavailable::Congested,
    ] {
        let error = SendError::LinkUnavailable(unavailable);
        cases.push((Err(error), Err(IssueError::Send(error))));
    }

    for (answer, expected) in cases {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, home(375_000_000));
        rig.send(L1, 1, altitude(20.0));
        let pulse = rig.pulse(L1, 1, LOITER);
        settle().await;
        run_for(Duration::from_millis(100)).await;
        let link = FakeControl::default();
        link.delay(Duration::from_millis(300));
        link.answer(Some(answer));
        let task = tokio::spawn({
            let commander = commander(&rig, &link, None);
            async move {
                let guided = Command::SetMode {
                    mode: ModeName::new("GUIDED").unwrap(),
                };
                commander
                    .issue(sysid(1), guided, CommandSource::Operator)
                    .await
            }
        });
        settle().await;
        run_for(Duration::from_millis(100)).await;
        pulse.set(GUIDED);
        rig.send(L1, 1, heartbeat(GUIDED, true));
        run_for(Duration::from_millis(250)).await;
        assert!(task.is_finished(), "{answer:?}: answered with the link");
        assert_eq!(
            task.await.unwrap().map(|outcome| outcome.confirmed_by),
            expected,
            "{answer:?}"
        );
    }
}

/// Issue #119. The link manager stops listing the vehicle after GUIDED showed, and the fleet keeps
/// its actor. The router forgets its HEARTBEATs, so whose report GUIDED was cannot be told.
#[tokio::test(start_paused = true)]
async fn a19_a_vehicle_no_longer_listed_during_the_wait_confirms_nothing() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, home(375_000_000));
    rig.send(L1, 1, altitude(20.0));
    rig.send(L1, 1, heartbeat(LOITER, true));
    settle().await;
    run_for(Duration::from_millis(100)).await;
    let link = FakeControl::default();
    link.delay(Duration::from_millis(3_010));
    link.answer(Some(Err(SendError::NoAck)));
    let task = tokio::spawn({
        let commander = commander(&rig, &link, None);
        async move {
            let guided = Command::SetMode {
                mode: ModeName::new("GUIDED").unwrap(),
            };
            commander
                .issue(sysid(1), guided, CommandSource::Operator)
                .await
        }
    });
    settle().await;
    run_for(Duration::from_millis(300)).await;
    rig.send(L1, 1, heartbeat(GUIDED, true));
    run_for(Duration::from_millis(200)).await;
    rig.links.send_modify(|views| {
        views.remove(&sysid(1));
    });
    run_for(CONFIRM_WINDOW).await;
    assert!(rig.snapshot(1).is_some(), "the fleet keeps the vehicle");
    assert_eq!(
        task.await.unwrap().map(|outcome| outcome.confirmed_by),
        Err(IssueError::Send(SendError::NoAck))
    );
}
