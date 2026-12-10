//! A command whose repeat means the same thing goes out again while it waits for its first ACK
//! (MAVLink command protocol). A router or radio that drops one COMMAND_ACK, or one COMMAND_LONG,
//! no longer turns a mode change the vehicle made into `ack_timeout`. Found by the swarm SITL
//! scenario: mavp2p drops frames when a channel's write queue is full, and under CI load it
//! dropped the ACK of a `set_mode GUIDED` the vehicle had carried out.
//!
//! A copy goes only while the vehicle's HEARTBEAT still shows the armed state and mode it showed
//! at the first send, so a copy never undoes a failsafe, an RC mode switch or an RC disarm.

mod support;

use std::time::{Duration, Instant};

use ops_api::{LinkControl, LinkRole, SendError, TargetComponent, VehicleResult};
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

fn guided() -> CommandLong {
    CommandLong::set_mode(mode_table(Firmware::ArduPilot).settable("GUIDED").unwrap())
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
