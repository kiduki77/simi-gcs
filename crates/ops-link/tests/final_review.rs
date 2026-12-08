//! Regressions from the final review of the link manager, each first reproduced on a paused
//! clock. The link manager never commands the wrong drone, never reports a false "accepted", never
//! lets an old key holder steer a signed link, and always keeps emergency control.

mod support;

use std::time::Duration;

use ops_api::{
    BoardId, IdentityState, LinkAdmin, LinkControl, LinkId, LinkRole, LinkSigning, LinkUnavailable,
    SendError, SigningKey, TargetComponent, VersionedKey,
};
use ops_link::{HEARTBEAT_TIMEOUT, LinkManager, PROMOTE_AFTER_SILENCE, PROMOTE_DEADLINE};
use simi_mavlink::CommandLong;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavCmd, MavMessage, MavResult, MavType,
};
use support::fleet::*;
use support::*;
use tokio::task::JoinHandle;

const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const OLD: [u8; 32] = [7; 32];
const NEW: [u8; 32] = [9; 32];

fn send(m: &LinkManager, v: u8, c: CommandLong) -> JoinHandle<Result<(), SendError>> {
    let m = m.clone();
    tokio::spawn(async move {
        m.send_command(sysid(v), TargetComponent::Autopilot, c.into())
            .await
    })
}

fn ack(vehicle: u8, command: MavCmd, result: MavResult) -> Vec<u8> {
    command_ack(vehicle, 1, command, result, (255, 0))
}

fn arm_sent(fake: &FakeLink, mark: usize) -> usize {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, header, m)| {
            header.component_id == simi_mavlink::GCS_COMPONENT_ID
                && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == ARM)
        })
        .count()
}

fn conflicted(manager: &LinkManager) -> bool {
    matches!(
        identity(manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    )
}

/// Sysid 11 heard on a primary and a secondary link, with board 2 answering on the primary and
/// board 1 on the secondary.
async fn two_boards() -> (LinkManager, FakeLink, FakeLink, LinkId) {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    manager
        .add_link(spec(a.clone(), LinkRole::Primary, None))
        .await
        .unwrap();
    let secondary = manager
        .add_link(spec(b.clone(), LinkRole::Secondary, None))
        .await
        .unwrap();
    settle_all().await;
    let (primary, second) = (net.link(&a), net.link(&b));
    primary.deliver(autopilot_heartbeat(11));
    second.deliver(autopilot_heartbeat(11));
    settle_all().await;
    primary.deliver(autopilot_version(11, 2));
    second.deliver(autopilot_version(11, 1));
    settle_all().await;
    assert!(conflicted(&manager));
    (manager, primary, second, secondary)
}

#[tokio::test(start_paused = true)]
async fn an_acknowledged_board_is_commanded_only_where_it_was_heard() {
    let (manager, primary, second, secondary) = two_boards().await;
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(1))
            .await,
        Ok(())
    );
    let (p, s) = (primary.sent().len(), second.sent().len());
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(
        arm_sent(&primary, p),
        0,
        "never to the board that was dropped"
    );
    assert_eq!(arm_sent(&second, s), 1, "to the board that was kept");
    assert_eq!(route_link(&manager, sysid(11)), Some(secondary));
    second.deliver(ack(11, ARM, MavResult::MAV_RESULT_ACCEPTED));
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));

    primary.deliver(autopilot_version(11, 1));
    settle_all().await;
    let p = primary.sent().len();
    let _disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert_eq!(
        arm_sent(&primary, p),
        1,
        "the primary reported the kept board, so it carries the route again"
    );
    assert_ne!(route_link(&manager, sysid(11)), Some(secondary));
}

#[tokio::test(start_paused = true)]
async fn the_dropped_board_never_gets_a_command_once_the_kept_one_goes_quiet() {
    let (manager, primary, second, _secondary) = two_boards().await;
    manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    let start = now();
    let quiet = HEARTBEAT_TIMEOUT.as_secs() + 2;
    for second_ in 1..=quiet {
        run_until(start + Duration::from_secs(second_)).await;
        primary.deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    let p = primary.sent().len();
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(arm_sent(&primary, p), 0);
    assert_eq!(
        arm.await.unwrap(),
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityRestricted
        )),
        "only the dropped board is heard"
    );
    drop(second);
}

#[tokio::test(start_paused = true)]
async fn a_board_dropped_for_silence_is_never_commanded_on_its_link() {
    let (manager, primary, second, secondary) = two_boards().await;
    let start = now();
    for s in 1..=35u64 {
        run_until(start + Duration::from_secs(s)).await;
        primary.deliver(autopilot_heartbeat(11));
        second.deliver(autopilot_heartbeat(11));
        if s % 10 == 0 {
            second.deliver(autopilot_version(11, 1));
        }
        settle_all().await;
    }
    assert_eq!(
        identity(&manager, sysid(11)),
        Some(IdentityState::Restricted {
            kept: BoardId::Uid(1),
            routable: vec![secondary]
        })
    );
    assert_eq!(
        vehicle(&manager, sysid(11)).unwrap().boards,
        [BoardId::Uid(1)]
    );
    let (p, s) = (primary.sent().len(), second.sent().len());
    let _arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(arm_sent(&primary, p), 0, "board 2 is still on the primary");
    assert_eq!(arm_sent(&second, s), 1);
    assert_eq!(route_link(&manager, sysid(11)), Some(secondary));
}

#[tokio::test(start_paused = true)]
async fn a_late_conflict_gives_both_boards_a_full_window() {
    let (_net, manager, mut fakes) = {
        let net = FakeNet::default();
        let manager = net.manager();
        let at = endpoint("10.0.0.1", 14550);
        manager
            .add_link(spec(at.clone(), LinkRole::Primary, None))
            .await
            .unwrap();
        settle_all().await;
        let fake = net.link(&at);
        (net, manager, vec![fake])
    };
    let fake = fakes.remove(0);
    fake.deliver(autopilot_heartbeat(11));
    fake.deliver(autopilot_version(11, 1));
    settle_all().await;
    let start = now();
    for s in 1..=31u64 {
        run_until(start + Duration::from_secs(s)).await;
        fake.deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    assert!(
        conflicted(&manager),
        "board 1 was not asked yet, so it cannot have failed to answer"
    );
    let begun = now();
    for s in 1..=29u64 {
        run_until(begun + Duration::from_secs(s)).await;
        fake.deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    assert!(conflicted(&manager), "neither board answered a probe yet");
}

#[tokio::test(start_paused = true)]
async fn a_stale_in_progress_never_accepts_a_later_command() {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary, None))
        .await
        .unwrap();
    settle_all().await;
    let fake = net.link(&at);
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let in_progress = || ack(11, ARM, MavResult::MAV_RESULT_IN_PROGRESS);

    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fake.deliver(in_progress());
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(in_progress());
    settle_all().await;
    assert_eq!(disarm.await.unwrap(), Err(SendError::AckAmbiguous));

    let start = now();
    for s in 1..=8u64 {
        run_until(start + Duration::from_secs(s)).await;
        fake.deliver(autopilot_heartbeat(11));
        fake.deliver(in_progress());
        settle_all().await;
    }
    let later = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(in_progress());
    settle_all().await;
    assert_eq!(
        later.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the arm still running may have sent it"
    );
}

fn versioned(key: [u8; 32], version: u32) -> VersionedKey {
    VersionedKey {
        key: SigningKey(key),
        version,
    }
}

fn hb() -> MavMessage {
    heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    )
}

/// The keys of frames the GCS sent to `vehicle` after `mark`: (old, new).
fn keys_to(link: &FakeLink, vehicle: u8, mark: usize) -> Vec<(bool, bool)> {
    link.io_log()
        .into_iter()
        .filter_map(|(_, io)| match io {
            Io::Sent(bytes) => Some(bytes),
            Io::Received => None,
        })
        .skip(mark)
        .filter(|bytes| {
            decode(bytes)
                .iter()
                .any(|(_, m)| simi_mavlink::mavlink::Message::target_system_id(m) == Some(vehicle))
        })
        .map(|bytes| (signed_with(&bytes, OLD), signed_with(&bytes, NEW)))
        .collect()
}

fn sent_frames(link: &FakeLink) -> usize {
    link.io_log()
        .iter()
        .filter(|(_, io)| matches!(io, Io::Sent(_)))
        .count()
}

/// 11 signs with the new key, 13 with the old one.
fn tick(link: &FakeLink, ts: &mut u64) {
    *ts += 2;
    link.deliver(signed(13, 1, &hb(), OLD, *ts - 1));
    link.deliver(signed(11, 1, &hb(), NEW, *ts));
}

#[tokio::test(start_paused = true)]
async fn an_old_key_holder_neither_pulls_a_vehicle_back_nor_stalls_the_rollout() {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    let signing = LinkSigning {
        current: versioned(OLD, 1),
        pending: Some(versioned(NEW, 2)),
        enforce_inbound: true,
    };
    manager
        .add_link(spec(at.clone(), LinkRole::Primary, Some(signing)))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    let keys = || manager.link_statuses()[0].signing.clone().unwrap();

    let mut ts = 1_000u64;
    tick(&link, &mut ts);
    settle_all().await;
    ts += 1;
    link.deliver(signed(11, 1, &hb(), OLD, ts));
    settle_all().await;
    let mark = sent_frames(&link);
    let _arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    let sent = keys_to(&link, 11, mark);
    assert!(
        sent.contains(&(false, true)) && sent.iter().all(|keys| *keys != (false, false)),
        "a frame on the old key does not move 11 back: {sent:?}"
    );
    assert_eq!(keys().pending, Some(2));
    assert_eq!(
        keys().behind,
        [sysid(11), sysid(13)],
        "11 signed with the old key lately and 13 holds the rollout"
    );

    assert_eq!(PROMOTE_DEADLINE, Duration::from_secs(10 * 60));
    let start = now();
    let step = Duration::from_secs(2);
    assert!(step < PROMOTE_AFTER_SILENCE && step < HEARTBEAT_TIMEOUT);
    let mut at = start;
    while at + step < start + PROMOTE_DEADLINE {
        at += step;
        run_until(at).await;
        tick(&link, &mut ts);
        settle_all().await;
    }
    assert_eq!(
        keys().pending,
        Some(2),
        "promotion waits up to the deadline"
    );
    run_until(start + PROMOTE_DEADLINE).await;
    tick(&link, &mut ts);
    settle_all().await;
    let after = keys();
    assert_eq!(
        (after.current, after.pending, after.retired),
        (2, None, Some(1)),
        "promoted at the deadline anyway"
    );
    assert_eq!(
        after.behind,
        [sysid(13)],
        "13 still lags, on the retired key"
    );
    assert!(
        route_link(&manager, sysid(13)).is_some(),
        "the retired key stays valid inbound"
    );
}
