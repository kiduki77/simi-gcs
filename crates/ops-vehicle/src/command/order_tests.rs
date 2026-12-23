//! Spec A-5, A-13, A-22. Commands the server sends on its own meet the operator's requests at one
//! admission point per vehicle (design 104, sections 3.3 and 3.6). These tests build a pad-order
//! step or a land_here landing directly, as the sequencers do, or stall the fleet's input queue.

use std::num::NonZeroU8;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{ComponentAddress, GimbalPointing, IdentityState, PadOrderId, TargetIntel};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use tokio::sync::watch;

use crate::actor::Input;
use crate::command::issue::{CommandSource, Commander, Internal, IssueError};
use crate::command::lane::InternalKind;
use crate::command::types::{Command, GimbalPitch, GimbalYaw, Lat, Lon};
use crate::fence::{FenceSet, Fences};
use crate::sequencer::land_here::Generation;
use crate::sequencer::pad_order::Layer;

#[path = "../../tests/support/mod.rs"]
mod support;

use support::{FakeControl, L1, Pulse, Rig, commander, heartbeat, home, settle, sysid, until_sent};

const HOME_LAT_E7: i32 = 375_000_000;
/// About 55.7 m north of home.
const TARGET_LAT_E7: i32 = HOME_LAT_E7 + 5_000;
const GUIDED: u32 = 4;
const RTL: u32 = 6;
const LAND: u32 = 9;
const AUTO: u32 = 3;
const BRAKE: u32 = 17;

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

/// An order of vehicle `id` alone at a 40 m layer. At 20 m it is below its layer, so the order
/// sends nothing of its own.
fn alone_on_a_pad(commander: &Commander, id: u8) -> PadOrderId {
    commander.register_pad_order(
        &[Layer {
            sysid: sysid(id),
            layer_m: 40.0,
        }],
        15.0,
    )
}

fn pad_step(order: PadOrderId) -> CommandSource {
    CommandSource::Internal(Internal(InternalKind::PadOrder { order }))
}

fn landing(wait: Generation) -> CommandSource {
    CommandSource::Internal(Internal(InternalKind::LandHere { wait }))
}

async fn operator(commander: &Commander, id: u8, command: Command) -> Result<(), IssueError> {
    commander
        .issue(sysid(id), command, CommandSource::Operator)
        .await
        .map(drop)
}

fn land_here() -> Command {
    Command::LandHere {
        lat: Lat::new(f64::from(TARGET_LAT_E7) / 1e7).unwrap(),
        lon: Lon::new(127.0).unwrap(),
    }
}

fn verbs(link: &FakeControl) -> Vec<MavCmd> {
    link.sent()
        .iter()
        .map(|sent| sent.command.command())
        .collect()
}

fn set_modes(link: &FakeControl) -> Vec<u32> {
    link.messages()
        .iter()
        .filter_map(|message| match message {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect()
}

fn in_order(rig: &Rig, id: u8) -> bool {
    rig.vehicle(id).pending.pad_order.is_some()
}

fn waiting(rig: &Rig, id: u8) -> bool {
    rig.vehicle(id).pending.land_here.is_some()
}

/// Spec A-22, A-19. The operator's return released the vehicle while a pad pause was decided. The
/// pause is dropped at admission, and it neither goes out nor stops the return's copies.
#[tokio::test(start_paused = true)]
async fn a22_a_released_pad_step_never_stops_the_operators_copies() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
    settle().await;
    let order = alone_on_a_pad(&commander, 1);
    settle().await;
    assert!(in_order(&rig, 1));

    link.answer(None);
    let returning = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 1, Command::Rtl).await }
    });
    until_sent(&link, 1).await;
    settle().await;
    assert!(!in_order(&rig, 1), "the return released the vehicle");
    let rtl = link.sent()[0].command.wire();
    let calls = link.calls().len();

    assert_eq!(
        commander
            .issue(sysid(1), Command::Pause, pad_step(order))
            .await,
        Err(IssueError::SequencerReleased)
    );
    assert_eq!(
        link.calls().len(),
        calls,
        "no copy stop and no pause after the return"
    );
    assert_eq!(link.copies(sysid(1)), [rtl], "the return keeps its copies");
    assert!(!returning.is_finished());
}

/// Spec A-5, A-22. A pad step that finds its vehicle released never ends the land_here wait the
/// operator started: the vehicle still lands where the operator chose.
#[tokio::test(start_paused = true)]
async fn a22_a_released_pad_step_never_cancels_a_land_here_wait() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
    settle().await;
    let order = alone_on_a_pad(&commander, 1);
    settle().await;

    operator(&commander, 1, land_here()).await.unwrap();
    settle().await;
    assert!(waiting(&rig, 1));
    assert!(!in_order(&rig, 1), "the land_here released the vehicle");

    assert_eq!(
        commander
            .issue(sysid(1), Command::Pause, pad_step(order))
            .await,
        Err(IssueError::SequencerReleased)
    );
    settle().await;
    assert!(waiting(&rig, 1), "the wait goes on");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0));
    settle().await;
    assert_eq!(
        verbs(&link),
        [MavCmd::MAV_CMD_DO_REPOSITION, MavCmd::MAV_CMD_NAV_LAND],
        "landed on arrival, and no pause went out"
    );
}

/// Spec A-22. A step checks its own order. A vehicle a newer registration took, or whose order was
/// deleted, gets nothing from the old order.
#[tokio::test(start_paused = true)]
async fn a22_a_step_of_a_replaced_order_never_goes_out() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
    settle().await;

    let first = alone_on_a_pad(&commander, 1);
    let second = alone_on_a_pad(&commander, 1);
    settle().await;
    assert_eq!(
        commander
            .issue(sysid(1), Command::Pause, pad_step(first))
            .await,
        Err(IssueError::SequencerReleased),
        "the second order took the vehicle"
    );
    assert!(link.sent().is_empty());

    assert!(commander.delete_pad_order(second));
    settle().await;
    assert_eq!(
        commander
            .issue(sysid(1), Command::Pause, pad_step(second))
            .await,
        Err(IssueError::SequencerReleased),
        "the order was deleted"
    );
    assert!(link.sent().is_empty(), "no step of either order went out");
}

/// Spec A-22. A pad step is judged again on the snapshot of the moment it goes. The vehicle shows
/// a failsafe return, or the pilot's land, after the step was decided and while it waited for the
/// vehicle's turn: the step is dropped and the order lets the vehicle go.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_step_is_judged_again_at_admission() {
    for (step, taken_by) in [(Command::Continue, RTL), (Command::Pause, LAND)] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        let pulse = flying(&rig, 1);
        settle().await;
        let order = alone_on_a_pad(&commander, 1);
        settle().await;

        // A photo holds the vehicle's turn while its enqueue waits.
        let turn = link.hold_queue(sysid(1));
        let photo = tokio::spawn({
            let commander = commander.clone();
            async move { operator(&commander, 1, Command::Capture).await }
        });
        settle().await;
        assert!(turn.reached());
        let sent_step = tokio::spawn({
            let commander = commander.clone();
            let step = step.clone();
            async move { commander.issue(sysid(1), step, pad_step(order)).await }
        });
        settle().await;

        pulse.set(taken_by);
        rig.send(L1, 1, heartbeat(taken_by, true));
        turn.release();
        settle().await;

        photo.await.unwrap().unwrap();
        assert_eq!(
            sent_step.await.unwrap(),
            Err(IssueError::SequencerReleased),
            "{step:?} after mode {taken_by}"
        );
        assert!(
            !set_modes(&link)
                .iter()
                .any(|mode| [AUTO, BRAKE].contains(mode)),
            "{step:?}: nothing from the order after the takeover"
        );
        assert!(
            !in_order(&rig, 1),
            "{step:?}: released to the pilot or failsafe"
        );
    }
}

/// Spec A-5. A landing that has not gone out yet is dropped by any later input to the vehicle: a
/// flight request, a payload request, a request that does not parse, or a pad order that takes the
/// vehicle.
#[tokio::test(start_paused = true)]
async fn a05_an_operator_request_at_arrival_drops_the_landing() {
    for input in ["rtl", "capture", "unparsed", "registration"] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        let _pulse = flying(&rig, 1);
        settle().await;

        let wait = commander.land_here().generation(sysid(1));
        match input {
            "rtl" => operator(&commander, 1, Command::Rtl).await.unwrap(),
            "capture" => operator(&commander, 1, Command::Capture).await.unwrap(),
            "unparsed" => commander.interrupt(sysid(1)).await,
            _ => drop(alone_on_a_pad(&commander, 1)),
        }
        settle().await;
        let before = link.sent().len();
        assert_eq!(
            commander
                .issue(sysid(1), Command::Land, landing(wait))
                .await,
            Err(IssueError::Overtaken),
            "{input}"
        );
        assert_eq!(link.sent().len(), before, "{input}: no landing went out");
    }
}

fn address(component: u8) -> ComponentAddress {
    ComponentAddress {
        sysid: sysid(1),
        component: NonZeroU8::new(component).unwrap(),
    }
}

/// Spec A-13. The gimbal take-back marks the pointing overridden before its stop goes out. When
/// the fleet cannot take that mark within the bound, nothing goes out: the gimbal request answers
/// `vehicle_busy` and the map pointing stays as it was.
#[tokio::test(start_paused = true)]
async fn a13_a_take_back_never_sends_without_marking_the_override() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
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
    let point_at = Command::PointGimbalAt {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
    };
    operator(&commander, 1, point_at).await.unwrap();
    settle().await;
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));

    let (stalled, mut queue) = rig.fleet.stalled();
    let no_fences = Fences::Loaded(Arc::new(FenceSet::default()));
    let stalled = Commander::new(
        stalled,
        Arc::new(link.clone()),
        watch::Sender::new(no_fences).subscribe(),
        None,
        Arc::new(support::FakeSafety::default()),
        Arc::new(support::FakeAltitude::default()),
        Arc::new(support::FakeTransfer::default()),
    );
    let sent = link.sent().len();
    let gimbal = Command::Gimbal {
        pitch: GimbalPitch::new(-30.0).unwrap(),
        yaw: GimbalYaw::new(10.0).unwrap(),
    };
    let answered = tokio::time::timeout(
        Duration::from_secs(1),
        stalled.issue(sysid(1), gimbal, CommandSource::Operator),
    )
    .await;
    assert_eq!(
        answered.map(|issued| issued.map(drop)),
        Ok(Err(IssueError::Busy)),
        "answered within the bound"
    );
    assert_eq!(link.sent().len(), sent, "no stop and no angles went out");
    let overridden = queue
        .vehicle_inputs()
        .into_iter()
        .any(|(_, input)| matches!(input, Input::Pointing(GimbalPointing::Overridden)));
    assert!(!overridden, "no override reached the fleet");
    assert!(matches!(
        rig.vehicle(1).pointing,
        GimbalPointing::Active { .. }
    ));
}

// Design 111 O4 to O8: a pad order's and a land_here's own commands whose ACK was lost.

/// The link starts its ACK deadline when it sends, a moment after the issuer reads the clock.
const LINK_DEADLINE: Duration = Duration::from_millis(3_010);

/// Vehicle 1 flies the higher layer at 40 m and vehicle 2 the lower at 20 m. Vehicle 2 reaches
/// its layer while vehicle 1 is still at 25 m, so the order pauses vehicle 2 now.
async fn pad_pause_due(rig: &Rig, commander: &Commander) -> (Pulse, Pulse) {
    let pulses = (flying(rig, 1), flying(rig, 2));
    rig.send(L1, 1, report(HOME_LAT_E7, 5.0));
    rig.send(L1, 2, report(HOME_LAT_E7, 5.0));
    settle().await;
    commander.register_pad_order(
        &[
            Layer {
                sysid: sysid(1),
                layer_m: 40.0,
            },
            Layer {
                sysid: sysid(2),
                layer_m: 20.0,
            },
        ],
        15.0,
    );
    settle().await;
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0));
    settle().await;
    pulses
}

/// The set_mode custom modes sent to vehicle 2, each with when it went out after `start`.
fn modes_to_2(link: &FakeControl, sent: &mut Vec<(u32, Duration)>, start: tokio::time::Instant) {
    let modes: Vec<u32> = link
        .sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(2))
        .filter_map(|sent| match sent.message() {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect();
    for mode in &modes[sent.len()..] {
        sent.push((*mode, start.elapsed()));
    }
}

/// Moves the clock `span` in 50 ms steps, each vehicle reporting its altitude every step as a
/// real one does, and records each set_mode to vehicle 2 as it goes out.
async fn fly(
    rig: &Rig,
    link: &FakeControl,
    span: Duration,
    alt_m: (f64, f64),
    sent: &mut Vec<(u32, Duration)>,
    start: tokio::time::Instant,
) {
    let step = Duration::from_millis(50);
    let mut left = span;
    while !left.is_zero() {
        support::advance(step.min(left)).await;
        left = left.saturating_sub(step);
        rig.send(L1, 1, report(HOME_LAT_E7, alt_m.0));
        rig.send(L1, 2, report(HOME_LAT_E7, alt_m.1));
        settle().await;
        modes_to_2(link, sent, start);
    }
}

fn pad_hold(rig: &Rig, id: u8) -> Option<ops_api::PadHold> {
    rig.vehicle(id).pending.pad_order.and_then(|wait| wait.hold)
}

/// Design 111 O4, O6, O7 (R10). A pad pause the link has no answer for fails when the link gives
/// up, not after the 4.5 s telemetry window, and the next judgment sends it again: the vehicle
/// keeps climbing toward the layer above meanwhile. A resume keeps the window: the vehicle holds
/// in BRAKE while it waits.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_pause_with_no_answer_is_retried_when_the_link_gives_up() {
    let between = |at: Duration, from: u64, to: u64| {
        at > Duration::from_millis(from) && at <= Duration::from_millis(to)
    };

    for brake_late in [false, true] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        link.delay(LINK_DEADLINE);
        link.answer(Some(Err(ops_api::SendError::NoAck)));
        let start = tokio::time::Instant::now();
        let (_high, low) = pad_pause_due(&rig, &commander).await;
        let mut sent = Vec::new();
        modes_to_2(&link, &mut sent, start);
        assert_eq!(
            sent,
            [(BRAKE, Duration::ZERO)],
            "the order paused vehicle 2"
        );
        link.delay(Duration::ZERO);
        let first = sent.len();
        fly(
            &rig,
            &link,
            Duration::from_millis(3_400),
            (25.0, 18.0),
            &mut sent,
            start,
        )
        .await;
        if brake_late {
            low.set(BRAKE);
            rig.send(L1, 2, heartbeat(BRAKE, true));
        }
        fly(
            &rig,
            &link,
            Duration::from_millis(1_600),
            (25.0, 18.0),
            &mut sent,
            start,
        )
        .await;
        let label = if brake_late {
            "BRAKE at 3.4 s"
        } else {
            "BRAKE never shown"
        };
        assert_eq!(
            sent.len(),
            first + 1,
            "{label}: paused again once: {sent:?}"
        );
        let (mode, at) = sent[first];
        assert_eq!(mode, BRAKE, "{label}");
        assert!(between(at, 3_000, 3_300), "{label}: paused again at {at:?}");
        assert_eq!(
            pad_hold(&rig, 2),
            Some(ops_api::PadHold::Held),
            "{label}: the second pause's ACK holds the vehicle"
        );
    }

    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let start = tokio::time::Instant::now();
    let (_high, _low) = pad_pause_due(&rig, &commander).await;
    let mut sent = Vec::new();
    fly(
        &rig,
        &link,
        Duration::from_millis(100),
        (25.0, 18.0),
        &mut sent,
        start,
    )
    .await;
    assert_eq!(pad_hold(&rig, 2), Some(ops_api::PadHold::Held));
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let paused = sent.len();
    fly(
        &rig,
        &link,
        Duration::from_millis(50),
        (36.0, 18.0),
        &mut sent,
        start,
    )
    .await;
    assert_eq!(
        sent.len(),
        paused + 1,
        "the order resumed vehicle 2: {sent:?}"
    );
    let (mode, resumed_at) = sent[paused];
    assert_eq!(mode, AUTO);
    link.delay(Duration::ZERO);
    fly(
        &rig,
        &link,
        Duration::from_secs(5),
        (36.0, 18.0),
        &mut sent,
        start,
    )
    .await;
    assert_eq!(sent.len(), paused + 2, "resumed again once: {sent:?}");
    let (mode, at) = sent[paused + 1];
    assert_eq!(mode, AUTO);
    let gap = at - resumed_at;
    assert!(
        gap >= Duration::from_millis(4_450) && gap <= Duration::from_millis(4_700),
        "the resume waited the window before it went again: {gap:?}"
    );
}

/// Design 111 O5, and review 2 N1. A pad pause whose ACK was lost, or came ambiguous, is
/// confirmed by BRAKE shown after the send: the order holds the vehicle and sends nothing more.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_step_with_a_lost_ack_is_confirmed_by_telemetry() {
    for (answer, after) in [
        (ops_api::SendError::NoAck, LINK_DEADLINE),
        (ops_api::SendError::AckAmbiguous, Duration::from_millis(300)),
    ] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        link.delay(after);
        link.answer(Some(Err(answer)));
        let start = tokio::time::Instant::now();
        let (_high, low) = pad_pause_due(&rig, &commander).await;
        let mut sent = Vec::new();
        modes_to_2(&link, &mut sent, start);
        assert_eq!(sent.len(), 1, "{answer:?}: the order paused vehicle 2");
        fly(
            &rig,
            &link,
            Duration::from_millis(1_000),
            (25.0, 18.0),
            &mut sent,
            start,
        )
        .await;
        low.set(BRAKE);
        rig.send(L1, 2, heartbeat(BRAKE, true));
        fly(
            &rig,
            &link,
            Duration::from_millis(4_000),
            (25.0, 18.0),
            &mut sent,
            start,
        )
        .await;
        assert_eq!(
            sent,
            [(BRAKE, Duration::ZERO)],
            "{answer:?}: no second pause"
        );
        assert_eq!(
            pad_hold(&rig, 2),
            Some(ops_api::PadHold::Held),
            "{answer:?}: BRAKE confirmed the pause"
        );
    }
}

/// Design 111 O8. A land_here's own landing whose ACK was lost is confirmed by LAND shown after
/// the send, as an ACK would.
#[tokio::test(start_paused = true)]
async fn a05_a_landing_with_a_lost_ack_is_confirmed_by_telemetry() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let pulse = flying(&rig, 1);
    settle().await;
    let wait = commander.land_here().generation(sysid(1));
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let landing = tokio::spawn({
        let commander = commander.clone();
        async move {
            commander
                .issue(sysid(1), Command::Land, self::landing(wait))
                .await
        }
    });
    settle().await;
    support::run_for(Duration::from_millis(500)).await;
    pulse.set(LAND);
    rig.send(L1, 1, heartbeat(LAND, true));
    support::run_for(Duration::from_secs(5)).await;
    assert_eq!(
        landing.await.unwrap().map(|outcome| outcome.confirmed_by),
        Ok(crate::command::issue::Confirmation::Telemetry {
            ack: crate::command::issue::AckGap::NoAck
        })
    );
}
