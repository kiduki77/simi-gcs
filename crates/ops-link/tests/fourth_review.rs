//! Regressions from the fourth review of the link manager, each first reproduced on a paused
//! clock. Once one board is kept for a sysid, a normal command goes only on a link whose last
//! AUTOPILOT_VERSION named that board, an emergency command still reaches every link that hears
//! the sysid, and an ACK from a link that did not name the kept board is never a clean accept.

mod support;

use std::time::Duration;

use ops_api::{
    BoardId, IdentityState, LinkAdmin, LinkControl, LinkId, LinkRole, LinkSigning, LinkUnavailable,
    ParamError, SendError, SigningKey, TargetComponent, VersionedKey,
};
use ops_link::{HEARTBEAT_TIMEOUT, LinkManager};
use simi_mavlink::CommandLong;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavCmd, MavMessage, MavResult, MavType,
};
use support::fleet::*;
use support::*;
use tokio::task::JoinHandle;

const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const RTL: MavCmd = MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH;
const OLD: [u8; 32] = [7; 32];
const NEW: [u8; 32] = [9; 32];
const RESTRICTED: SendError = SendError::LinkUnavailable(LinkUnavailable::IdentityRestricted);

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

fn accepted(command: MavCmd) -> Vec<u8> {
    ack(11, command, MavResult::MAV_RESULT_ACCEPTED)
}

fn sent(fake: &FakeLink, mark: usize, command: MavCmd) -> usize {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, header, m)| {
            header.component_id == simi_mavlink::GCS_COMPONENT_ID
                && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == command)
        })
        .count()
}

async fn result<T>(task: JoinHandle<T>) -> Option<T> {
    if task.is_finished() {
        Some(task.await.unwrap())
    } else {
        task.abort();
        None
    }
}

fn restricted(kept: u64, routable: Vec<LinkId>) -> Option<IdentityState> {
    Some(IdentityState::Restricted {
        kept: BoardId::Uid(kept),
        routable,
    })
}

struct TwoBoards {
    manager: LinkManager,
    primary: FakeLink,
    second: FakeLink,
    primary_id: LinkId,
    secondary_id: LinkId,
}

/// Sysid 11 heard on a primary and a secondary link, board 2 answering on the primary and board 1
/// on the secondary.
async fn two_boards() -> TwoBoards {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    let primary_id = manager
        .add_link(spec(a.clone(), LinkRole::Primary, None))
        .await
        .unwrap();
    let secondary_id = manager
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
    assert!(matches!(
        identity(&manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    ));
    TwoBoards {
        manager,
        primary,
        second,
        primary_id,
        secondary_id,
    }
}

/// Runs `seconds` of one-second steps, `each` delivering what the vehicles send that second.
async fn seconds(count: u64, mut each: impl FnMut(u64)) {
    let start = now();
    for s in 1..=count {
        run_until(start + Duration::from_secs(s)).await;
        each(s);
        settle_all().await;
    }
}

/// Board 1 (secondary) answers the probes and board 2 (primary) only heartbeats, so board 2 is
/// dropped and board 1 kept.
async fn drop_board_two_for_silence(fleet: &TwoBoards) {
    seconds(35, |s| {
        fleet.primary.deliver(autopilot_heartbeat(11));
        fleet.second.deliver(autopilot_heartbeat(11));
        if s % 10 == 0 {
            fleet.second.deliver(autopilot_version(11, 1));
        }
    })
    .await;
    assert_eq!(
        identity(&fleet.manager, sysid(11)),
        restricted(1, vec![fleet.secondary_id])
    );
}

/// The kept board's link goes quiet: only the primary, where board 2 is, still hears 11.
async fn quiet_secondary(fleet: &TwoBoards) {
    seconds(HEARTBEAT_TIMEOUT.as_secs() + 2, |_| {
        fleet.primary.deliver(autopilot_heartbeat(11));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn emergency_control_survives_when_only_the_dropped_board_is_heard() {
    let fleet = two_boards().await;
    drop_board_two_for_silence(&fleet).await;
    quiet_secondary(&fleet).await;
    let (manager, primary) = (&fleet.manager, &fleet.primary);
    assert_eq!(identity(manager, sysid(11)), restricted(1, vec![]));

    let p = primary.sent().len();
    let rtl = send(manager, 11, CommandLong::rtl());
    let arm = send(manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(
        sent(primary, p, RTL),
        1,
        "RTL reaches every link that hears 11"
    );
    assert_eq!(
        sent(primary, p, ARM),
        0,
        "ARM never goes to the dropped board"
    );
    assert_eq!(result(arm).await, Some(Err(RESTRICTED)));
    primary.deliver(accepted(RTL));
    settle_all().await;
    assert_eq!(
        result(rtl).await,
        Some(Err(SendError::AckAmbiguous)),
        "the dropped board's ACK alone never confirms RTL"
    );

    primary.deliver(autopilot_version(11, 2));
    settle_all().await;
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(2))
            .await,
        Ok(())
    );
    assert_eq!(
        identity(manager, sysid(11)),
        restricted(2, vec![fleet.primary_id])
    );
    seconds(4, |_| primary.deliver(autopilot_heartbeat(11))).await;
    let p = primary.sent().len();
    let rtl = send(manager, 11, CommandLong::rtl());
    let arm = send(manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!((sent(primary, p, RTL), sent(primary, p, ARM)), (1, 1));
    primary.deliver(accepted(RTL));
    primary.deliver(accepted(ARM));
    settle_all().await;
    assert_eq!(
        result(rtl).await,
        Some(Ok(())),
        "the trusted board answered"
    );
    assert_eq!(result(arm).await, Some(Ok(())));
}

#[tokio::test(start_paused = true)]
async fn an_admin_moves_trust_to_the_board_that_is_left() {
    let fleet = two_boards().await;
    let (manager, primary) = (&fleet.manager, &fleet.primary);
    manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    seconds(60, |s| {
        primary.deliver(autopilot_heartbeat(11));
        if s % 10 == 0 {
            primary.deliver(autopilot_version(11, 2));
        }
    })
    .await;
    assert_eq!(identity(manager, sysid(11)), restricted(1, vec![]));
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(3))
            .await,
        Err(ops_api::LinkAdminError::UnknownBoard),
        "a board never heard is refused"
    );
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(2))
            .await,
        Ok(())
    );
    let p = primary.sent().len();
    let arm = send(manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(sent(primary, p, ARM), 1);
    primary.deliver(accepted(ARM));
    settle_all().await;
    assert_eq!(result(arm).await, Some(Ok(())));
}

#[tokio::test(start_paused = true)]
async fn a_link_back_from_silence_carries_nothing_until_it_names_the_kept_board() {
    let fleet = two_boards().await;
    drop_board_two_for_silence(&fleet).await;
    a_quiet_primary_comes_back_unroutable(&fleet).await;
}

#[tokio::test(start_paused = true)]
async fn a_trusted_board_keeps_a_link_back_from_silence_unroutable() {
    let fleet = two_boards().await;
    fleet
        .manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    a_quiet_primary_comes_back_unroutable(&fleet).await;
}

/// The primary, where only board 2 was heard, misses heartbeats past the timeout and then hears 11
/// again. Board 2 never answers AUTOPILOT_VERSION.
async fn a_quiet_primary_comes_back_unroutable(fleet: &TwoBoards) {
    let (manager, primary, second) = (&fleet.manager, &fleet.primary, &fleet.second);
    seconds(HEARTBEAT_TIMEOUT.as_secs() + 2, |_| {
        second.deliver(autopilot_heartbeat(11));
    })
    .await;
    seconds(3, |_| {
        primary.deliver(autopilot_heartbeat(11));
        second.deliver(autopilot_heartbeat(11));
    })
    .await;
    assert_eq!(
        identity(manager, sysid(11)),
        restricted(1, vec![fleet.secondary_id])
    );
    let restricted_on = |link: LinkId| {
        manager
            .link_statuses()
            .into_iter()
            .find(|status| status.id == link)
            .map(|status| status.restricted)
    };
    assert_eq!(restricted_on(fleet.primary_id), Some(vec![sysid(11)]));
    assert_eq!(restricted_on(fleet.secondary_id), Some(vec![]));
    let (p, s) = (primary.sent().len(), second.sent().len());
    let arm = send(manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(sent(primary, p, ARM), 0, "board 2 may be on the primary");
    assert_eq!(sent(second, s, ARM), 1);
    assert_eq!(route_link(manager, sysid(11)), Some(fleet.secondary_id));
    second.deliver(accepted(ARM));
    settle_all().await;
    assert_eq!(result(arm).await, Some(Ok(())));

    let (p, s) = (primary.sent().len(), second.sent().len());
    let rtl = send(manager, 11, CommandLong::rtl());
    settle_all().await;
    assert_eq!(
        (sent(primary, p, RTL), sent(second, s, RTL)),
        (1, 1),
        "an emergency command also goes where the kept board is unconfirmed"
    );
    second.deliver(accepted(RTL));
    settle_all().await;
    assert_eq!(
        result(rtl).await,
        Some(Ok(())),
        "only the kept board's link answered"
    );

    primary.deliver(autopilot_version(11, 1));
    settle_all().await;
    let p = primary.sent().len();
    let _disarm = send(manager, 11, CommandLong::disarm());
    settle_all().await;
    assert_eq!(sent(primary, p, ARM), 1, "the primary named board 1");
}

#[tokio::test(start_paused = true)]
async fn an_emergency_ack_from_an_unconfirmed_link_is_never_clean() {
    let fleet = two_boards().await;
    drop_board_two_for_silence(&fleet).await;
    let (manager, primary, second) = (&fleet.manager, &fleet.primary, &fleet.second);
    let (p, s) = (primary.sent().len(), second.sent().len());
    let rtl = send(manager, 11, CommandLong::rtl());
    settle_all().await;
    assert_eq!((sent(primary, p, RTL), sent(second, s, RTL)), (1, 1));
    primary.deliver(accepted(RTL));
    settle_all().await;
    assert_eq!(result(rtl).await, Some(Err(SendError::AckAmbiguous)));
}

#[tokio::test(start_paused = true)]
async fn the_route_is_the_best_link_naming_the_kept_board() {
    let net = FakeNet::default();
    let manager = net.manager();
    let ends = [
        endpoint("10.0.0.1", 14550),
        endpoint("10.0.0.2", 14550),
        endpoint("10.0.0.3", 14550),
    ];
    let roles = [LinkRole::Primary, LinkRole::Recovery, LinkRole::Secondary];
    let mut ids = Vec::new();
    for (end, role) in ends.iter().zip(roles) {
        ids.push(
            manager
                .add_link(spec(end.clone(), role, None))
                .await
                .unwrap(),
        );
    }
    settle_all().await;
    let fakes: Vec<FakeLink> = ends.iter().map(|end| net.link(end)).collect();
    for fake in &fakes {
        fake.deliver(autopilot_heartbeat(11));
    }
    settle_all().await;
    fakes[0].deliver(autopilot_version(11, 2));
    fakes[1].deliver(autopilot_version(11, 1));
    fakes[2].deliver(autopilot_version(11, 1));
    settle_all().await;
    manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    assert_eq!(
        route_link(&manager, sysid(11)),
        Some(ids[2]),
        "the secondary outranks the recovery link"
    );
    let marks: Vec<usize> = fakes.iter().map(|fake| fake.sent().len()).collect();
    let _arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    let counts: Vec<usize> = fakes
        .iter()
        .zip(&marks)
        .map(|(fake, mark)| sent(fake, *mark, ARM))
        .collect();
    assert_eq!(counts, [0, 0, 1]);
}

#[tokio::test(start_paused = true)]
async fn exchanges_pinned_to_a_link_that_stops_naming_the_kept_board_fail() {
    let fleet = two_boards().await;
    let (manager, primary) = (&fleet.manager, &fleet.primary);
    manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    primary.deliver(autopilot_version(11, 1));
    settle_all().await;
    assert_eq!(route_link(manager, sysid(11)), Some(fleet.primary_id));
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    let read = {
        let m = manager.clone();
        let name = ops_api::ParamName::new("RTL_ALT").unwrap();
        tokio::spawn(async move { m.read_param(sysid(11), name).await })
    };
    let mission = manager.begin_mission(sysid(11)).await.unwrap();
    assert_eq!(mission.link(), fleet.primary_id);
    settle_all().await;
    assert_eq!(mission.ended(), None);

    primary.deliver(autopilot_version(11, 2));
    settle_all().await;
    let failed = ParamError::LinkUnavailable(LinkUnavailable::IdentityRestricted);
    assert_eq!(result(fetch).await, Some(Err(failed.clone())));
    assert_eq!(result(read).await.map(|r| r.map(|_| ())), Some(Err(failed)));
    assert_eq!(mission.ended(), Some(RESTRICTED));
}

#[tokio::test(start_paused = true)]
async fn a_final_ack_for_a_running_command_never_answers_a_later_one() {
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
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fake.deliver(ack(11, ARM, MavResult::MAV_RESULT_IN_PROGRESS));
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));
    let t0 = now();
    seconds(5, |_| fake.deliver(autopilot_heartbeat(11))).await;
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    run_until(t0 + Duration::from_millis(6_500)).await;
    fake.deliver(autopilot_heartbeat(11));
    fake.deliver(accepted(ARM));
    settle_all().await;
    assert_eq!(
        result(disarm).await,
        Some(Err(SendError::AckAmbiguous)),
        "the ARM still running may have sent it"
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

/// The keys of RTL frames the GCS sent to `vehicle` after `mark`: (old, new).
fn rtl_keys(link: &FakeLink, vehicle: u8, mark: usize) -> Vec<(bool, bool)> {
    link.io_log()
        .into_iter()
        .filter_map(|(_, io)| match io {
            Io::Sent(bytes) => Some(bytes),
            Io::Received => None,
        })
        .skip(mark)
        .filter(|bytes| {
            decode(bytes).iter().any(|(_, m)| {
                simi_mavlink::mavlink::Message::target_system_id(m) == Some(vehicle)
                    && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == RTL)
            })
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

#[tokio::test(start_paused = true)]
async fn a_vehicle_back_on_the_old_key_still_gets_its_commands() {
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
    ts += 1;
    link.deliver(signed(11, 1, &hb(), NEW, ts));
    settle_all().await;
    seconds(60, |_| {
        ts += 1;
        link.deliver(signed(11, 1, &hb(), OLD, ts));
    })
    .await;
    assert_eq!(keys().behind, [sysid(11)], "11 signs with the old key");
    let mark = sent_frames(&link);
    let _rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    let mut copies = rtl_keys(&link, 11, mark);
    copies.sort_unstable();
    assert_eq!(
        copies,
        [(false, true), (true, false)],
        "one copy under each key 11 signed with lately"
    );

    seconds(PROMOTE_AFTER_SILENCE_SECS + 1, |_| {
        ts += 1;
        link.deliver(signed(11, 1, &hb(), NEW, ts));
    })
    .await;
    assert!(keys().behind.is_empty(), "11 left the old key");
    let mark = sent_frames(&link);
    let _rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    assert_eq!(rtl_keys(&link, 11, mark), [(false, true)]);
}

const PROMOTE_AFTER_SILENCE_SECS: u64 = ops_link::PROMOTE_AFTER_SILENCE.as_secs();

#[tokio::test(start_paused = true)]
async fn silence_on_every_link_never_hands_the_vehicle_to_the_dropped_board() {
    for trusted in [false, true] {
        let fleet = two_boards().await;
        if trusted {
            fleet
                .manager
                .acknowledge_identity(sysid(11), BoardId::Uid(1))
                .await
                .unwrap();
        } else {
            drop_board_two_for_silence(&fleet).await;
        }
        let (manager, primary, second) = (&fleet.manager, &fleet.primary, &fleet.second);
        seconds(HEARTBEAT_TIMEOUT.as_secs() + 2, |_| {}).await;
        assert_eq!(identity(manager, sysid(11)), restricted(1, vec![]));
        seconds(3, |_| {
            primary.deliver(autopilot_heartbeat(11));
            second.deliver(autopilot_heartbeat(11));
        })
        .await;
        assert_eq!(identity(manager, sysid(11)), restricted(1, vec![]));
        let (p, s) = (primary.sent().len(), second.sent().len());
        let arm = send(manager, 11, CommandLong::arm());
        settle_all().await;
        assert_eq!((sent(primary, p, ARM), sent(second, s, ARM)), (0, 0));
        assert_eq!(result(arm).await, Some(Err(RESTRICTED)));

        let (p, s) = (primary.sent().len(), second.sent().len());
        let rtl = send(manager, 11, CommandLong::rtl());
        settle_all().await;
        assert_eq!((sent(primary, p, RTL), sent(second, s, RTL)), (1, 1));
        primary.deliver(accepted(RTL));
        settle_all().await;
        assert_eq!(
            result(rtl).await,
            Some(Err(SendError::AckAmbiguous)),
            "board 2's ACK alone never confirms"
        );

        second.deliver(autopilot_version(11, 1));
        settle_all().await;
        assert_eq!(
            identity(manager, sysid(11)),
            restricted(1, vec![fleet.secondary_id])
        );
        let s = second.sent().len();
        let _arm = send(manager, 11, CommandLong::arm());
        settle_all().await;
        assert_eq!(sent(second, s, ARM), 1);
    }
}

/// Round-4 follow-up 1. A command goes out on a link that names the kept board, and the link
/// names another board before the ACK arrives. That ACK may be the other board's.
#[tokio::test(start_paused = true)]
async fn an_ack_from_a_link_that_stopped_naming_the_kept_board_is_never_clean() {
    let fleet = two_boards().await;
    fleet
        .manager
        .acknowledge_identity(sysid(11), BoardId::Uid(1))
        .await
        .unwrap();
    settle_all().await;
    assert_eq!(
        identity(&fleet.manager, sysid(11)),
        restricted(1, vec![fleet.secondary_id])
    );
    let mark = fleet.second.sent().len();
    let arm = send(&fleet.manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(sent(&fleet.second, mark, ARM), 1);
    fleet.second.deliver(autopilot_version(11, 2));
    settle_all().await;
    assert_eq!(identity(&fleet.manager, sysid(11)), restricted(1, vec![]));
    fleet.second.deliver(accepted(ARM));
    settle_all().await;
    assert_eq!(result(arm).await, Some(Err(SendError::AckAmbiguous)));
}
