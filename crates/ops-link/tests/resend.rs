//! A command whose repeat means the same thing goes out again while it waits for its first ACK
//! (MAVLink command protocol). A router or radio that drops one COMMAND_ACK, or one COMMAND_LONG,
//! no longer turns a mode change the vehicle made into `ack_timeout`. Found by the swarm SITL
//! scenario: mavp2p drops frames when a channel's write queue is full, and under CI load it
//! dropped the ACK of a `set_mode GUIDED` the vehicle had carried out.
//!
//! A copy goes only while the vehicle's HEARTBEAT still shows the armed state and mode it showed
//! at the first send, so a copy never undoes a failsafe, an RC mode switch or an RC disarm. A copy
//! never goes after a later request to the same vehicle either, accepted or refused, so the GCS
//! never undoes the operator's latest command.

mod support;

use std::time::{Duration, Instant};

use ops_api::{
    BoardId, LinkAdmin, LinkControl, LinkRole, QueuedBy, SendError, TargetComponent, VehicleResult,
};
use ops_link::{ACK_TIMEOUT, LinkManager, RESEND_AFTER};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MavAutopilot, MavCmd, MavMessage, MavModeFlag, MavResult, MavType,
};
use simi_mavlink::{CommandLong, Firmware, mode_table};
use support::fleet::*;
use support::*;
use tokio::task::JoinHandle;

const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const SET_MODE: MavCmd = MavCmd::MAV_CMD_DO_SET_MODE;
const MISSION_START: MavCmd = MavCmd::MAV_CMD_MISSION_START;
const RTL: MavCmd = MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH;
const LAND: MavCmd = MavCmd::MAV_CMD_NAV_LAND;

fn send(m: &LinkManager, v: u8, c: CommandLong) -> JoinHandle<Result<(), SendError>> {
    let m = m.clone();
    tokio::spawn(async move {
        m.send_command(sysid(v), TargetComponent::Autopilot, c.into())
            .await
    })
}

const LOITER: u32 = 5;
const RTL_MODE: u32 = 6;

fn ack(vehicle: u8, command: MavCmd, result: MavResult) -> Vec<u8> {
    command_ack(vehicle, 1, command, result, (255, 0))
}

fn accepted(vehicle: u8, command: MavCmd) -> Vec<u8> {
    ack(vehicle, command, MavResult::MAV_RESULT_ACCEPTED)
}

fn failed(vehicle: u8, command: MavCmd) -> Vec<u8> {
    ack(vehicle, command, MavResult::MAV_RESULT_FAILED)
}

/// An ArduCopter HEARTBEAT from vehicle 11 in `custom_mode`, armed or not.
fn heartbeat(armed: bool, custom_mode: u32) -> Vec<u8> {
    let mut base_mode = MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED;
    if armed {
        base_mode |= MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED;
    }
    let message = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        base_mode,
        custom_mode,
        ..HEARTBEAT_DATA::DEFAULT
    });
    frame(11, 1, &message)
}

/// Runs the clock to `until` while the vehicle sends `beat` every 500 ms.
async fn beating_until(fake: &FakeLink, until: Instant, beat: &[u8]) {
    let step = Duration::from_millis(500);
    while now() + step <= until {
        fake.deliver(beat.to_vec());
        run_until(now() + step).await;
    }
    fake.deliver(beat.to_vec());
    run_until(until).await;
}

async fn one_link() -> (LinkManager, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let fake = net.link(&at);
    settle_all().await;
    fake.deliver(heartbeat(false, LOITER));
    settle_all().await;
    (manager, fake)
}

/// The `confirmation` of each operator COMMAND_LONG with `command` sent on `fake`, in order.
fn copies(fake: &FakeLink, command: MavCmd) -> Vec<u8> {
    fake.sent()
        .into_iter()
        .filter(|(_, header, _)| header.component_id == simi_mavlink::GCS_COMPONENT_ID)
        .filter_map(|(_, _, message)| match message {
            MavMessage::COMMAND_LONG(long) if long.command == command => Some(long.confirmation),
            _ => None,
        })
        .collect()
}

fn set_mode(name: &str) -> CommandLong {
    CommandLong::set_mode(mode_table(Firmware::ArduPilot).settable(name).unwrap())
}

fn guided() -> CommandLong {
    set_mode("GUIDED")
}

#[tokio::test(start_paused = true)]
async fn a_lost_ack_is_covered_by_the_next_copy() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let to_guided = send(&manager, 11, guided());
    run_until(t0 + RESEND_AFTER).await;
    assert_eq!(
        copies(&fake, SET_MODE),
        [0, 1],
        "the copy went out, counted in confirmation"
    );
    fake.deliver(accepted(11, SET_MODE));
    settle_all().await;
    assert_eq!(
        to_guided.await.unwrap(),
        Ok(()),
        "the copy's ACK answers the mode change"
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_vehicle_gets_three_copies_and_the_deadline_stays() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
    assert_eq!(copies(&fake, ARM), [0, 1, 2]);
}

#[tokio::test(start_paused = true)]
async fn a_command_whose_repeat_acts_again_goes_once() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let start = send(&manager, 11, CommandLong::mission_start(0));
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(start.await.unwrap(), Err(SendError::NoAck));
    assert_eq!(copies(&fake, MISSION_START), [0]);
}

#[tokio::test(start_paused = true)]
async fn the_other_copys_late_ack_never_confirms_the_next_command() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + RESEND_AFTER).await;
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(
        disarm.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the ACK may be the arm copy's"
    );
}

#[tokio::test(start_paused = true)]
async fn once_every_copy_is_answered_the_key_is_free_again() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + RESEND_AFTER).await;
    fake.deliver(accepted(11, ARM));
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(disarm.await.unwrap(), Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_refusal_never_hides_that_another_copy_was_accepted() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + RESEND_AFTER).await;
    assert_eq!(copies(&fake, ARM), [0, 1]);
    fake.deliver(failed(11, ARM));
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(
        arm.await.unwrap(),
        Ok(()),
        "the arming checks cleared before the second copy, and the vehicle armed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refusal_with_a_copy_unanswered_ends_ambiguous() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + RESEND_AFTER).await;
    fake.deliver(failed(11, ARM));
    settle_all().await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        arm.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the unanswered copy may have armed the vehicle"
    );
    assert_eq!(copies(&fake, ARM), [0, 1], "a refusal stops the resend");
}

#[tokio::test(start_paused = true)]
async fn every_copy_refused_is_a_refusal() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + RESEND_AFTER).await;
    fake.deliver(failed(11, ARM));
    fake.deliver(failed(11, ARM));
    settle_all().await;
    assert_eq!(
        arm.await.unwrap(),
        Err(SendError::VehicleRejected(VehicleResult::Failed))
    );
}

#[tokio::test(start_paused = true)]
async fn a_mode_change_between_copies_stops_the_resend() {
    let (manager, fake) = one_link().await;
    fake.deliver(heartbeat(true, LOITER));
    settle_all().await;
    let t0 = now();
    let to_guided = send(&manager, 11, guided());
    run_until(t0 + Duration::from_millis(500)).await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(true, RTL_MODE)).await;
    assert_eq!(
        copies(&fake, SET_MODE),
        [0],
        "a battery failsafe switched to RTL, and no GUIDED copy undoes it"
    );
    assert_eq!(to_guided.await.unwrap(), Err(SendError::NoAck));
}

#[tokio::test(start_paused = true)]
async fn an_armed_change_between_copies_stops_the_resend() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + Duration::from_millis(300)).await;
    fake.deliver(heartbeat(true, LOITER));
    run_until(t0 + Duration::from_millis(600)).await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        copies(&fake, ARM),
        [0],
        "the vehicle armed, its ACK was lost, the pilot disarmed by RC: no copy re-arms it"
    );
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
}

#[tokio::test(start_paused = true)]
async fn no_copy_goes_once_the_heartbeat_is_stale() {
    let (manager, fake) = one_link().await;
    run_until(now() + Duration::from_millis(500)).await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(
        copies(&fake, ARM),
        [0, 1],
        "the HEARTBEAT was 1.5 s old at the first copy and 2.5 s old at the second"
    );
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
}

/// The first command went out and its frame was lost. 300 ms later the operator sends `later`;
/// the HEARTBEAT keeps showing armed LOITER until the first command's deadline.
async fn later_command_over_a_lost_one(
    first: CommandLong,
    later: CommandLong,
) -> (FakeLink, JoinHandle<Result<(), SendError>>) {
    let (manager, fake) = one_link().await;
    fake.deliver(heartbeat(true, LOITER));
    settle_all().await;
    let t0 = now();
    let _first = send(&manager, 11, first);
    run_until(t0 + Duration::from_millis(300)).await;
    let later = send(&manager, 11, later);
    settle_all().await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(true, LOITER)).await;
    (fake, later)
}

#[tokio::test(start_paused = true)]
async fn an_accepted_later_command_stops_the_copies_of_an_earlier_one() {
    let (manager, fake) = one_link().await;
    fake.deliver(heartbeat(true, LOITER));
    settle_all().await;
    let t0 = now();
    let _to_guided = send(&manager, 11, guided());
    run_until(t0 + Duration::from_millis(300)).await;
    let rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    fake.deliver(accepted(11, RTL));
    settle_all().await;
    assert_eq!(rtl.await.unwrap(), Ok(()));
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(true, LOITER)).await;
    assert_eq!(
        copies(&fake, SET_MODE),
        [0],
        "no GUIDED copy undoes the RTL the operator sent after it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_later_command_still_stops_the_copies_of_an_earlier_one() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let _arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + Duration::from_millis(300)).await;
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert_eq!(
        disarm.await.unwrap(),
        Err(SendError::RequestInFlight {
            by: Some(QueuedBy::Operator)
        })
    );
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        copies(&fake, ARM),
        [0],
        "the operator aborted the arm, and no copy arms the vehicle after it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_refused_before_the_link_stops_the_copies_too() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let _arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + Duration::from_millis(300)).await;
    manager
        .stop_resends(sysid(11), Some(CommandLong::disarm().into()))
        .await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        copies(&fake, ARM),
        [0],
        "a disarm refused as already_disarmed still ends the arm's copies"
    );
}

#[tokio::test(start_paused = true)]
async fn a_repeat_refused_before_the_link_keeps_the_copies() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let _arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + Duration::from_millis(300)).await;
    manager
        .stop_resends(sysid(11), Some(CommandLong::arm().into()))
        .await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        copies(&fake, ARM),
        [0, 1, 2],
        "a second arm asks for what the copies carry"
    );
}

#[tokio::test(start_paused = true)]
async fn a_land_after_a_lost_mode_change_stops_its_copies() {
    let (fake, _land) = later_command_over_a_lost_one(guided(), CommandLong::land()).await;
    assert_eq!(
        copies(&fake, SET_MODE),
        [0],
        "no GUIDED copy lifts the land"
    );
    assert_eq!(
        copies(&fake, LAND),
        [0, 1, 2],
        "the land keeps its own copies"
    );
}

#[tokio::test(start_paused = true)]
async fn a_mode_change_after_a_lost_return_stops_its_copies() {
    let (fake, _loiter) =
        later_command_over_a_lost_one(CommandLong::rtl(), set_mode("LOITER")).await;
    assert_eq!(copies(&fake, RTL), [0], "no RTL copy undoes the LOITER");
    assert_eq!(copies(&fake, SET_MODE), [0, 1, 2]);
}

#[tokio::test(start_paused = true)]
async fn only_a_heartbeat_from_a_trusted_link_keeps_the_copies_going() {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    for (at, role) in [(&a, LinkRole::Primary), (&b, LinkRole::Secondary)] {
        manager.add_link(spec(at.clone(), role)).await.unwrap();
    }
    settle_all().await;
    let (dropped, kept) = (net.link(&a), net.link(&b));
    dropped.deliver(heartbeat(false, LOITER));
    kept.deliver(heartbeat(false, LOITER));
    settle_all().await;
    dropped.deliver(autopilot_version(11, 2));
    kept.deliver(autopilot_version(11, 1));
    settle_all().await;
    manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    beating_until(
        &dropped,
        now() + Duration::from_millis(1500),
        &heartbeat(false, LOITER),
    )
    .await;
    let t0 = now();
    let _arm = send(&manager, 11, CommandLong::arm());
    beating_until(&dropped, t0 + ACK_TIMEOUT, &heartbeat(false, LOITER)).await;
    assert_eq!(
        copies(&kept, ARM),
        [0],
        "the kept board went quiet; the dropped board's HEARTBEAT says nothing about it"
    );
}

/// The operator presses the same button twice: the first command's frame was lost, and the
/// repeat 300 ms later is refused as `request_in_flight` while the first waits for its ACK.
#[tokio::test(start_paused = true)]
async fn a_repeat_of_the_waiting_command_keeps_its_copies() {
    for (command, name) in [
        (CommandLong::rtl(), RTL),
        (CommandLong::land(), LAND),
        (guided(), SET_MODE),
        (CommandLong::arm(), ARM),
    ] {
        let (manager, fake) = one_link().await;
        let beat = heartbeat(name != ARM, LOITER);
        fake.deliver(beat.clone());
        settle_all().await;
        let t0 = now();
        let _first = send(&manager, 11, command);
        run_until(t0 + Duration::from_millis(300)).await;
        let repeat = send(&manager, 11, command);
        settle_all().await;
        assert_eq!(
            repeat.await.unwrap(),
            Err(SendError::RequestInFlight {
                by: Some(QueuedBy::Operator)
            }),
            "{name:?}"
        );
        beating_until(&fake, t0 + ACK_TIMEOUT, &beat).await;
        assert_eq!(
            copies(&fake, name),
            [0, 1, 2],
            "{name:?}: the repeat asked for the same thing, so the first command's copies go on"
        );
    }
}

/// Two boards answer as sysid 11 on two links, and nobody has acknowledged either (A-15). The
/// return goes out on both links and its frames are lost.
async fn conflicted_return() -> (FakeLink, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    for at in [&a, &b] {
        manager
            .add_link(spec(at.clone(), LinkRole::Primary))
            .await
            .unwrap();
    }
    settle_all().await;
    let (a, b) = (net.link(&a), net.link(&b));
    for (fake, uid) in [(&a, 1), (&b, 2)] {
        fake.deliver(heartbeat(true, LOITER));
        settle_all().await;
        fake.deliver(autopilot_version(11, uid));
        settle_all().await;
    }
    let _rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    (a, b)
}

#[tokio::test(start_paused = true)]
async fn during_an_identity_conflict_each_board_keeps_the_copies_going() {
    let (a, b) = conflicted_return().await;
    let t0 = now();
    let step = Duration::from_millis(500);
    while now() + step <= t0 + ACK_TIMEOUT {
        a.deliver(heartbeat(true, LOITER));
        b.deliver(heartbeat(true, LOITER));
        run_until(now() + step).await;
    }
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(copies(&a, RTL), [0, 1, 2], "board 1 still shows LOITER");
    assert_eq!(copies(&b, RTL), [0, 1, 2], "board 2 still shows LOITER");
}

#[tokio::test(start_paused = true)]
async fn during_an_identity_conflict_one_board_in_rtl_stops_every_copy() {
    let (a, b) = conflicted_return().await;
    let t0 = now();
    a.deliver(heartbeat(true, LOITER));
    b.deliver(heartbeat(true, LOITER));
    run_until(t0 + Duration::from_millis(1200)).await;
    assert_eq!(copies(&a, RTL), [0, 1]);
    assert_eq!(copies(&b, RTL), [0, 1]);
    let step = Duration::from_millis(500);
    while now() + step <= t0 + ACK_TIMEOUT {
        a.deliver(heartbeat(true, LOITER));
        b.deliver(heartbeat(true, RTL_MODE));
        run_until(now() + step).await;
    }
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(
        copies(&a, RTL),
        [0, 1],
        "board 2 shows RTL, so no copy goes to either board"
    );
    assert_eq!(copies(&b, RTL), [0, 1]);
}

#[tokio::test(start_paused = true)]
async fn a_camera_command_keeps_the_copies_of_a_flight_command() {
    let (manager, fake) = one_link().await;
    fake.deliver(heartbeat(true, LOITER));
    settle_all().await;
    let t0 = now();
    let _rtl = send(&manager, 11, CommandLong::rtl());
    run_until(t0 + Duration::from_millis(300)).await;
    let camera = TargetComponent::Id(std::num::NonZeroU8::new(100).unwrap());
    let capture = manager.clone();
    tokio::spawn(async move {
        capture
            .send_command(sysid(11), camera, CommandLong::image_capture().into())
            .await
    });
    settle_all().await;
    beating_until(&fake, t0 + ACK_TIMEOUT, &heartbeat(true, LOITER)).await;
    assert_eq!(
        copies(&fake, RTL),
        [0, 1, 2],
        "a photo cannot contradict the return"
    );
}
