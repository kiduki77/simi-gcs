//! A command whose repeat means the same thing goes out again while it waits for its first ACK
//! (MAVLink command protocol). A router or radio that drops one COMMAND_ACK, or one COMMAND_LONG,
//! no longer turns a mode change the vehicle made into `ack_timeout`. Found by the swarm SITL
//! scenario: mavp2p drops frames when a channel's write queue is full, and under CI load it
//! dropped the ACK of a `set_mode GUIDED` the vehicle had carried out.

mod support;

use ops_api::{LinkControl, LinkRole, SendError, TargetComponent};
use ops_link::{ACK_TIMEOUT, LinkManager, RESEND_AFTER};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavMessage, MavResult};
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

fn accepted(vehicle: u8, command: MavCmd) -> Vec<u8> {
    command_ack(
        vehicle,
        1,
        command,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    )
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
    fake.deliver(autopilot_heartbeat(11));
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
    run_until(t0 + ACK_TIMEOUT).await;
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
