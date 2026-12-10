//! Regressions from the second independent review of the link manager. The link manager never
//! sends a command to the wrong drone, never reports "accepted" for a command that did not run,
//! never lets an unsigned or LAN party steer a signed or configured link, and always leaves the
//! operator emergency control of a flying drone.

mod support;

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    BoardId, IdentityState, LinkAdmin, LinkAdminError, LinkControl, LinkEndpoint, LinkRole,
    LinkUnavailable, ParamError, ParamName, QueuedBy, SendError, SigningFloors, SigningSave,
    SigningTimestampStore, TargetComponent, VehicleKeys, VehicleSigning,
};
use ops_link::{
    ACK_QUARANTINE, ACK_TIMEOUT, AGREEING_BEACONS, ANSWER_WINDOW, BEACON_MIN_GAP, Beacon,
    DISCOVERED_EXPIRY, DiscoveryInput, HEARTBEAT_TIMEOUT, KEY_IN_USE, LINK_TASK_COMPONENT_ID,
    LinkManager, MAX_DISCOVERED_LINKS, MAX_SYSIDS_PER_DISCOVERED_LINK, ManagerConfig, PROBE_EVERY,
    SIGNING_SAVE_EVERY,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavCmd, MavMessage, MavResult, MavType,
};
use simi_mavlink::{CommandLong, Firmware, ParamType, mode_table};
use support::fleet::*;
use support::*;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const RTL: MavCmd = MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH;
const SET_MODE: MavCmd = MavCmd::MAV_CMD_DO_SET_MODE;
const OLD: [u8; 32] = [7; 32];
const NEW: [u8; 32] = [9; 32];
const NEWER: [u8; 32] = [5; 32];
const U: u64 = 100_000;

fn send(m: &LinkManager, v: u8, c: CommandLong) -> JoinHandle<Result<(), SendError>> {
    let m = m.clone();
    tokio::spawn(async move {
        m.send_command(sysid(v), TargetComponent::Autopilot, c.into())
            .await
    })
}

fn hb() -> MavMessage {
    heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    )
}

/// A vehicle on the old key, moving to the new one when `pending`. It enforces signing.
fn keys(pending: bool) -> VehicleSigning {
    vehicle_keys(OLD, pending.then_some(NEW), true)
}

fn ack(vehicle: u8, command: MavCmd, result: MavResult) -> Vec<u8> {
    command_ack(vehicle, 1, command, result, (255, 0))
}

fn accepted(vehicle: u8, command: MavCmd) -> Vec<u8> {
    ack(vehicle, command, MavResult::MAV_RESULT_ACCEPTED)
}

fn conflict() -> SendError {
    SendError::LinkUnavailable(LinkUnavailable::IdentityConflict)
}

/// Operator COMMAND_LONGs with `command` sent on `fake` after `mark`.
fn commands_sent(fake: &FakeLink, command: MavCmd, mark: usize) -> usize {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, header, m)| {
            header.component_id == simi_mavlink::GCS_COMPONENT_ID
                && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == command)
        })
        .count()
}

/// Identity probes the manager sent on `fake` after `mark`.
fn probes_sent(fake: &FakeLink, mark: usize) -> usize {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, header, m)| {
            let probe = MavCmd::MAV_CMD_REQUEST_MESSAGE;
            header.component_id == LINK_TASK_COMPONENT_ID
                && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == probe)
        })
        .count()
}

async fn links(roles: &[LinkRole]) -> (FakeNet, LinkManager, Vec<FakeLink>) {
    let net = FakeNet::default();
    let manager = net.manager();
    let mut fakes = Vec::new();
    for (index, role) in roles.iter().enumerate() {
        let at = endpoint(&format!("10.0.0.{}", index + 1), 14550);
        manager.add_link(spec(at.clone(), *role)).await.unwrap();
        fakes.push(net.link(&at));
    }
    settle_all().await;
    (net, manager, fakes)
}

async fn one_link() -> (LinkManager, FakeLink) {
    let (_net, manager, mut fakes) = links(&[LinkRole::Primary]).await;
    let fake = fakes.remove(0);
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    (manager, fake)
}

fn with_discovery(net: &FakeNet) -> (LinkManager, mpsc::Sender<Beacon>) {
    let (beacons, rx) = mpsc::channel(256);
    let manager = net.manager_with(Some(DiscoveryInput {
        beacons: rx,
        link_port: port(14550),
    }));
    (manager, beacons)
}

fn beacon(vehicle: u8, host: [u8; 4]) -> Beacon {
    Beacon {
        signed: None,
        sysid: sysid(vehicle),
        host: IpAddr::from(host),
    }
}

async fn beacon_run(beacons: &mpsc::Sender<Beacon>, vehicle: u8, host: [u8; 4]) {
    for _ in 0..AGREEING_BEACONS {
        beacons.send(beacon(vehicle, host)).await.unwrap();
        settle_all().await;
        run_until(now() + Duration::from_secs(1)).await;
    }
}

fn discovered_ids(manager: &LinkManager) -> Vec<ops_api::LinkId> {
    manager
        .link_statuses()
        .iter()
        .filter(|status| status.origin == ops_api::LinkOrigin::Discovered)
        .map(|status| status.id)
        .collect()
}

fn discovered(manager: &LinkManager) -> usize {
    discovered_ids(manager).len()
}

// D1: one ambiguity rule, emergency commands never blocked.

#[tokio::test(start_paused = true)]
async fn an_identical_retry_supersedes_the_quarantine_and_resolves_normally() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let first = send(&manager, 11, CommandLong::rtl());
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(first.await.unwrap(), Err(SendError::NoAck));
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let mark = fake.sent().len();
    let retry = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    assert_eq!(commands_sent(&fake, RTL, mark), 1, "the retry went out");
    fake.deliver(accepted(11, RTL));
    settle_all().await;
    assert_eq!(
        retry.await.unwrap(),
        Ok(()),
        "an ACK for either copy says the same RTL was accepted"
    );

    let arm = send(&manager, 11, CommandLong::arm());
    run_until(now() + ACK_TIMEOUT).await;
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let disarm = manager
        .send_command(
            sysid(11),
            TargetComponent::Autopilot,
            CommandLong::disarm().into(),
        )
        .await;
    assert_eq!(
        disarm,
        Err(SendError::RequestInFlight {
            by: Some(QueuedBy::Operator)
        }),
        "a different, non-emergency command waits out the quarantine"
    );
    let mark = fake.sent().len();
    let again = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(commands_sent(&fake, ARM, mark), 1);
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(again.await.unwrap(), Ok(()));
}

#[tokio::test(start_paused = true)]
async fn hold_goes_out_through_a_quarantined_mode_change_and_is_never_clean() {
    let (manager, fake) = one_link().await;
    let table = mode_table(Firmware::ArduPilot);
    let guided = table.settable("GUIDED").unwrap();
    let brake = table.hold().unwrap();
    let t0 = now();
    let to_guided = send(&manager, 11, CommandLong::set_mode(guided));
    run_until(t0 + ACK_TIMEOUT).await;
    assert_eq!(to_guided.await.unwrap(), Err(SendError::NoAck));
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let mark = fake.sent().len();
    let hold = send(&manager, 11, CommandLong::set_mode(brake));
    settle_all().await;
    assert_eq!(
        commands_sent(&fake, SET_MODE, mark),
        1,
        "HOLD is never refused for the key's quarantine"
    );
    fake.deliver(accepted(11, SET_MODE));
    settle_all().await;
    assert_eq!(
        hold.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the ACK may be GUIDED's"
    );
}

#[tokio::test(start_paused = true)]
async fn an_emergency_command_supersedes_a_waiting_one() {
    let (manager, fake) = one_link().await;
    let table = mode_table(Firmware::ArduPilot);
    let to_guided = send(
        &manager,
        11,
        CommandLong::set_mode(table.settable("GUIDED").unwrap()),
    );
    settle_all().await;
    let mark = fake.sent().len();
    let hold = send(&manager, 11, CommandLong::set_mode(table.hold().unwrap()));
    settle_all().await;
    assert_eq!(commands_sent(&fake, SET_MODE, mark), 1);
    assert_eq!(to_guided.await.unwrap(), Err(SendError::Superseded));
    let same_hold = manager
        .send_command(
            sysid(11),
            TargetComponent::Autopilot,
            CommandLong::set_mode(table.hold().unwrap()).into(),
        )
        .await;
    assert_eq!(
        same_hold,
        Err(SendError::RequestInFlight {
            by: Some(QueuedBy::Operator)
        }),
        "the same HOLD is still waiting for its answer"
    );
    fake.deliver(accepted(11, SET_MODE));
    settle_all().await;
    assert_eq!(hold.await.unwrap(), Err(SendError::AckAmbiguous));
    fake.deliver(accepted(11, SET_MODE));
    settle_all().await;
    let mark = fake.sent().len();
    let next = send(
        &manager,
        11,
        CommandLong::set_mode(table.settable("LOITER").unwrap()),
    );
    settle_all().await;
    assert_eq!(
        commands_sent(&fake, SET_MODE, mark),
        1,
        "a mode change is an emergency command and goes out"
    );
    assert!(!next.is_finished(), "the absorbed ACK answered nothing");
}

#[tokio::test(start_paused = true)]
async fn in_progress_frees_the_key_and_a_later_final_ack_is_ambiguous() {
    let (manager, fake) = one_link().await;
    let first = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fake.deliver(ack(11, ARM, MavResult::MAV_RESULT_IN_PROGRESS));
    settle_all().await;
    assert_eq!(
        first.await.unwrap(),
        Ok(()),
        "IN_PROGRESS counts as accepted"
    );
    let mark = fake.sent().len();
    let second = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert_eq!(commands_sent(&fake, ARM, mark), 1, "the key is free (A-19)");
    fake.deliver(ack(11, ARM, MavResult::MAV_RESULT_FAILED));
    settle_all().await;
    assert_eq!(
        second.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the final ACK may be the first command's"
    );
}

#[tokio::test(start_paused = true)]
async fn each_in_progress_keeps_the_running_command_on_its_key() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let first = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fake.deliver(ack(11, ARM, MavResult::MAV_RESULT_IN_PROGRESS));
    settle_all().await;
    assert_eq!(first.await.unwrap(), Ok(()));
    run_until(t0 + Duration::from_secs(5)).await;
    fake.deliver(autopilot_heartbeat(11));
    fake.deliver(ack(11, ARM, MavResult::MAV_RESULT_IN_PROGRESS));
    settle_all().await;
    run_until(t0 + Duration::from_secs(7)).await;
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let second = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(
        second.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "the second IN_PROGRESS kept the first command answerable past its first deadline"
    );

    run_until(now() + ACK_TIMEOUT + ACK_QUARANTINE).await;
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let third = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fake.deliver(accepted(11, ARM));
    settle_all().await;
    assert_eq!(
        third.await.unwrap(),
        Ok(()),
        "silence ended the running command"
    );
}

// H1: a PARAM_VALUE answers only the link the request went out on.

#[tokio::test(start_paused = true)]
async fn a_param_value_from_another_link_answers_nothing() {
    let (_net, manager, fakes) = links(&[LinkRole::Primary, LinkRole::Secondary]).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let write = {
        let m = manager.clone();
        tokio::spawn(async move {
            m.write_param(
                sysid(11),
                ParamName::new("RTL_ALT").unwrap(),
                1500.0,
                ParamType::Real32,
            )
            .await
        })
    };
    settle_all().await;
    fakes[1].deliver(param_value(11, "RTL_ALT", 1500.0, 7, 900));
    settle_all().await;
    assert!(
        !write.is_finished(),
        "a foreign link's echo is not the write's"
    );
    fakes[0].deliver(param_value(11, "RTL_ALT", 1500.0, 7, 900));
    settle_all().await;
    assert!(write.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_fetch_takes_values_only_from_its_own_link() {
    let (_net, manager, fakes) = links(&[LinkRole::Primary, LinkRole::Secondary]).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    fakes[1].deliver(param_value(11, "RTL_ALT", 1500.0, 0, 1));
    settle_all().await;
    assert!(
        !fetch.is_finished(),
        "a foreign link's values are not the fetch's"
    );
    fakes[0].deliver(param_value(11, "RTL_ALT", 1500.0, 0, 1));
    settle_all().await;
    assert!(fetch.await.unwrap().is_ok());
}

// D2: identity conflict.

#[tokio::test(start_paused = true)]
async fn a_spoofed_board_stops_counting_once_only_the_real_one_answers() {
    let (manager, fake) = one_link().await;
    fake.deliver(autopilot_version(11, 1));
    settle_all().await;
    let start = now();
    let mark = fake.sent().len();
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    assert!(matches!(
        identity(&manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    ));
    assert_eq!(probes_sent(&fake, mark), 1, "asked at once, past the mute");
    let rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    assert_eq!(commands_sent(&fake, RTL, mark), 1, "RTL still goes out");
    drop(rtl);

    let mut cleared_at = None;
    for second in 1..=45u64 {
        run_until(start + Duration::from_secs(second)).await;
        fake.deliver(autopilot_heartbeat(11));
        if second % 10 == 0 {
            fake.deliver(autopilot_version(11, 1));
        }
        settle_all().await;
        if second == 29 {
            assert_eq!(probes_sent(&fake, mark), 3, "every 10 s while in conflict");
        }
        let in_conflict = matches!(
            identity(&manager, sysid(11)),
            Some(IdentityState::Conflict { .. })
        );
        if cleared_at.is_none() && !in_conflict {
            cleared_at = Some(second);
        }
    }
    assert_eq!(
        cleared_at,
        Some(ANSWER_WINDOW.as_secs()),
        "board 2 has not answered for 30 s while board 1 did"
    );
    assert_eq!(
        vehicle(&manager, sysid(11)).unwrap().boards,
        [BoardId::Uid(1)]
    );
}

#[tokio::test(start_paused = true)]
async fn the_conflict_lasts_while_both_boards_answer_or_neither_does() {
    let (manager, fake) = one_link().await;
    fake.deliver(autopilot_version(11, 1));
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    let start = now();
    for second in 1..=2 * ANSWER_WINDOW.as_secs() {
        run_until(start + Duration::from_secs(second)).await;
        fake.deliver(autopilot_heartbeat(11));
        if second == ANSWER_WINDOW.as_secs() / 2 {
            fake.deliver(autopilot_version(11, 1));
            fake.deliver(autopilot_version(11, 2));
        }
        settle_all().await;
    }
    assert!(matches!(
        identity(&manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    ));
    assert_eq!(PROBE_EVERY, Duration::from_secs(10));
}

#[tokio::test(start_paused = true)]
async fn an_acknowledged_board_stays_trusted_through_silence_everywhere() {
    let (manager, fake) = one_link().await;
    fake.deliver(autopilot_version(11, 1));
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(3))
            .await,
        Err(LinkAdminError::UnknownBoard)
    );
    assert_eq!(
        manager
            .acknowledge_identity(sysid(11), BoardId::Uid(2))
            .await,
        Ok(())
    );
    let link = route_link(&manager, sysid(11)).unwrap();
    let trusted = |routable: Vec<_>| {
        Some(IdentityState::Restricted {
            kept: BoardId::Uid(2),
            routable,
        })
    };
    assert_eq!(identity(&manager, sysid(11)), trusted(vec![link]));
    fake.deliver(autopilot_version(11, 1));
    settle_all().await;
    assert_eq!(
        identity(&manager, sysid(11)),
        trusted(vec![]),
        "the other board starts no conflict, but its link last named it"
    );
    let mark = fake.sent().len();
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(commands_sent(&fake, ARM, mark), 0);
    assert_eq!(
        arm.await.unwrap(),
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityRestricted
        ))
    );
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    let _arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(commands_sent(&fake, ARM, mark), 1);

    run_until(now() + HEARTBEAT_TIMEOUT + Duration::from_secs(1)).await;
    fake.deliver(autopilot_heartbeat(11));
    fake.deliver(autopilot_version(11, 1));
    fake.deliver(autopilot_version(11, 3));
    settle_all().await;
    assert_eq!(
        identity(&manager, sysid(11)),
        trusted(vec![]),
        "silence everywhere keeps the trust, and the link last named another board"
    );
    let mark = fake.sent().len();
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    assert_eq!(commands_sent(&fake, ARM, mark), 0);
    assert_eq!(
        arm.await.unwrap(),
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityRestricted
        ))
    );
}

#[tokio::test(start_paused = true)]
async fn params_pending_when_a_conflict_starts_fail() {
    let (manager, fake) = one_link().await;
    fake.deliver(autopilot_version(11, 1));
    settle_all().await;
    let write = {
        let m = manager.clone();
        tokio::spawn(async move {
            m.write_param(
                sysid(11),
                ParamName::new("RTL_ALT").unwrap(),
                1500.0,
                ParamType::Real32,
            )
            .await
        })
    };
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    fake.deliver(autopilot_version(11, 2));
    settle_all().await;
    let failed = ParamError::LinkUnavailable(LinkUnavailable::IdentityConflict);
    assert_eq!(write.await.unwrap(), Err(failed.clone()));
    assert_eq!(fetch.await.unwrap(), Err(failed));
}

#[tokio::test(start_paused = true)]
async fn only_emergency_commands_pass_a_conflict() {
    let (_net, manager, fakes) = links(&[LinkRole::Primary, LinkRole::Secondary]).await;
    for fake in &fakes {
        fake.deliver(autopilot_heartbeat(11));
    }
    fakes[0].deliver(autopilot_version(11, 1));
    fakes[1].deliver(autopilot_version(11, 2));
    settle_all().await;
    for command in [CommandLong::arm(), CommandLong::mission_start(0)] {
        assert_eq!(
            manager
                .send_command(sysid(11), TargetComponent::Autopilot, command.into())
                .await,
            Err(conflict())
        );
    }
    let marks: Vec<usize> = fakes.iter().map(|fake| fake.sent().len()).collect();
    let land = send(&manager, 11, CommandLong::land());
    let speed = send(&manager, 11, CommandLong::change_speed(3.0));
    settle_all().await;
    for (fake, mark) in fakes.iter().zip(&marks) {
        assert_eq!(commands_sent(fake, MavCmd::MAV_CMD_NAV_LAND, *mark), 1);
        assert_eq!(
            commands_sent(fake, MavCmd::MAV_CMD_DO_CHANGE_SPEED, *mark),
            1
        );
    }
    run_until(now() + ACK_TIMEOUT).await;
    assert_eq!(land.await.unwrap(), Err(SendError::NoAck));
    assert_eq!(speed.await.unwrap(), Err(SendError::NoAck));
}

// H2: discovered links.

#[tokio::test(start_paused = true)]
async fn a_discovered_link_never_serves_a_vehicle_a_configured_link_heard() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let real_at = endpoint("10.0.0.1", 14551);
    manager
        .add_link(spec(real_at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let real = net.link(&real_at);
    real.deliver(autopilot_heartbeat(11));
    settle_all().await;
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    assert_eq!(discovered(&manager), 0, "the beacon opened nothing");
    let attacker = net.link(&endpoint("10.0.0.66", 14550));
    let silent = now();
    for s in 1..=7u64 {
        run_until(silent + Duration::from_secs(s)).await;
        attacker.deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    assert_eq!(route_link(&manager, sysid(11)), None);
    assert_eq!(
        manager
            .send_command(
                sysid(11),
                TargetComponent::Autopilot,
                CommandLong::rtl().into()
            )
            .await,
        Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute))
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_signed_vehicle_is_never_handed_to_discovery() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let real_at = endpoint("10.0.0.1", 14551);
    sign_vehicles(&manager, &[(11, keys(false))]).await;
    manager
        .add_link(spec(real_at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    net.link(&real_at).deliver(signed(11, 1, &hb(), OLD, 1_000));
    settle_all().await;
    run_until(now() + HEARTBEAT_TIMEOUT + Duration::from_secs(1)).await;
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    assert_eq!(discovered(&manager), 0);
    assert_eq!(route_link(&manager, sysid(11)), None);
}

#[tokio::test(start_paused = true)]
async fn discovered_frames_are_never_identity_evidence() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    beacon_run(&beacons, 12, [10, 0, 0, 66]).await;
    let found = net.link(&endpoint("10.0.0.66", 14550));
    found.deliver(autopilot_heartbeat(12));
    found.deliver(autopilot_version(12, 1));
    found.deliver(autopilot_version(12, 2));
    settle_all().await;
    assert!(route_link(&manager, sysid(12)).is_some());
    assert_eq!(identity(&manager, sysid(12)), Some(IdentityState::Ok));
    assert!(vehicle(&manager, sysid(12)).unwrap().boards.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_configured_link_takes_a_discovered_vehicle_for_good() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    beacon_run(&beacons, 12, [10, 0, 0, 66]).await;
    let found = net.link(&endpoint("10.0.0.66", 14550));
    found.deliver(autopilot_heartbeat(12));
    settle_all().await;
    assert_eq!(discovered(&manager), 1);
    let real_at = endpoint("10.0.0.1", 14551);
    let real_id = manager
        .add_link(spec(real_at.clone(), LinkRole::Recovery))
        .await
        .unwrap();
    settle_all().await;
    net.link(&real_at).deliver(autopilot_heartbeat(12));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(12)), Some(real_id));
    assert_eq!(
        discovered(&manager),
        0,
        "the discovered link served nobody else"
    );
    beacon_run(&beacons, 12, [10, 0, 0, 67]).await;
    assert_eq!(discovered(&manager), 0, "a configured link has heard 12");
}

#[tokio::test(start_paused = true)]
async fn beacons_from_unusable_addresses_open_nothing() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    for (vehicle, host) in [
        (11, [127, 0, 0, 1]),
        (12, [0, 0, 0, 0]),
        (13, [255, 255, 255, 255]),
        (14, [224, 0, 0, 1]),
    ] {
        beacon_run(&beacons, vehicle, host).await;
    }
    assert_eq!(discovered(&manager), 0);
    beacon_run(&beacons, 15, [10, 0, 0, 9]).await;
    assert_eq!(discovered(&manager), 1);
}

#[tokio::test(start_paused = true)]
async fn discovery_opens_at_most_32_links() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let hosts = u8::try_from(MAX_DISCOVERED_LINKS).unwrap() + 1;
    for _ in 0..AGREEING_BEACONS {
        for host in 1..=hosts {
            beacons.send(beacon(host, [10, 0, 1, host])).await.unwrap();
        }
        settle_all().await;
        run_until(now() + Duration::from_secs(1)).await;
    }
    assert_eq!(MAX_DISCOVERED_LINKS, 32);
    assert_eq!(discovered(&manager), MAX_DISCOVERED_LINKS);
}

#[tokio::test(start_paused = true)]
async fn one_address_serves_at_most_16_sysids() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let sysids = u8::try_from(MAX_SYSIDS_PER_DISCOVERED_LINK).unwrap() + 1;
    for _ in 0..AGREEING_BEACONS {
        for vehicle in 1..=sysids {
            beacons.send(beacon(vehicle, [10, 0, 0, 66])).await.unwrap();
        }
        settle_all().await;
        run_until(now() + Duration::from_secs(1)).await;
    }
    let found = net.link(&endpoint("10.0.0.66", 14550));
    for vehicle in 1..=sysids {
        found.deliver(autopilot_heartbeat(vehicle));
    }
    settle_all().await;
    let routed = (1..=sysids)
        .filter(|vehicle| route_link(&manager, sysid(*vehicle)).is_some())
        .count();
    assert_eq!(MAX_SYSIDS_PER_DISCOVERED_LINK, 16);
    assert_eq!(routed, MAX_SYSIDS_PER_DISCOVERED_LINK);
}

#[tokio::test(start_paused = true)]
async fn beacons_closer_than_500_ms_count_once() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let gap = BEACON_MIN_GAP;
    assert_eq!(gap, Duration::from_millis(500));
    let start = now();
    for at in [
        Duration::ZERO,
        gap - Duration::from_millis(1),
        2 * gap - Duration::from_millis(2),
    ] {
        run_until(start + at).await;
        beacons.send(beacon(12, [10, 0, 0, 66])).await.unwrap();
        settle_all().await;
    }
    assert_eq!(
        discovered(&manager),
        0,
        "the second beacon counted once with the first"
    );

    let start = now() + Duration::from_secs(5);
    for step in 0..3u32 {
        run_until(start + gap * step).await;
        beacons.send(beacon(13, [10, 0, 0, 67])).await.unwrap();
        settle_all().await;
    }
    assert_eq!(
        discovered(&manager),
        1,
        "500 ms apart, three beacons count three"
    );
}

#[tokio::test(start_paused = true)]
async fn a_discovered_link_stays_while_any_of_its_sysids_beacons() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    for _ in 0..AGREEING_BEACONS {
        beacons.send(beacon(12, [10, 0, 0, 66])).await.unwrap();
        beacons.send(beacon(13, [10, 0, 0, 66])).await.unwrap();
        settle_all().await;
        run_until(now() + Duration::from_secs(1)).await;
    }
    let opened = discovered_ids(&manager);
    assert_eq!(opened.len(), 1);
    let start = now();
    let mut second = 0;
    while second <= DISCOVERED_EXPIRY.as_secs() + 10 {
        second += 1;
        run_until(start + Duration::from_secs(second)).await;
        beacons.send(beacon(13, [10, 0, 0, 66])).await.unwrap();
        settle_all().await;
        assert_eq!(
            discovered_ids(&manager),
            opened,
            "13 still beacons for the link 12 stopped beaconing for"
        );
    }
}

// M2, M3: key change, per vehicle.

/// A manager whose `vehicles` all have `keys`, with one primary link.
async fn signed_vehicles(
    vehicles: &[u8],
    keys: VehicleSigning,
) -> (FakeNet, LinkManager, LinkEndpoint, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    let table: Vec<_> = vehicles.iter().map(|v| (*v, keys.clone())).collect();
    sign_vehicles(&manager, &table).await;
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    (net, manager, at, link)
}

/// GCS HEARTBEATs sent after `mark`: (signed with OLD, signed with NEW, unsigned).
fn heartbeats_since(link: &FakeLink, mark: usize) -> (usize, usize, usize) {
    let (mut old, mut new, mut unsigned) = (0, 0, 0);
    for (_, io) in link.io_log().into_iter().skip(mark) {
        if let Io::Sent(bytes) = io
            && decode(&bytes)
                .iter()
                .any(|(_, m)| matches!(m, MavMessage::HEARTBEAT(_)))
        {
            old += usize::from(signed_with(&bytes, OLD));
            new += usize::from(signed_with(&bytes, NEW));
            unsigned += usize::from(bytes[2] & 1 == 0);
        }
    }
    (old, new, unsigned)
}

/// Frames the GCS sent to `vehicle` after `mark`, and the keys they were signed with.
fn frames_to(link: &FakeLink, vehicle: u8, mark: usize) -> Vec<(bool, bool)> {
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

#[tokio::test(start_paused = true)]
async fn a_retired_key_works_for_its_vehicle_until_an_admin_retires_it() {
    let (_net, manager, _at, link) = signed_vehicles(&[11, 12], keys(true)).await;
    let start = now();
    let mut ts = 1_000u64;
    link.deliver(signed(11, 1, &hb(), OLD, ts));
    link.deliver(signed(12, 1, &hb(), OLD, ts));
    settle_all().await;
    for s in 1..=3u64 {
        run_until(start + Duration::from_secs(s)).await;
        ts += U;
        link.deliver(signed(11, 1, &hb(), NEW, ts));
        link.deliver(signed(12, 1, &hb(), OLD, ts));
        settle_all().await;
    }
    ts += U;
    link.deliver(signed(11, 1, &hb(), OLD, ts));
    tokio::time::sleep(ops_link::SIGNING_OBSERVATIONS_EVERY).await;
    settle_all().await;
    assert_eq!(
        observed(&manager, 11).signed_with.map(|(key, _)| key),
        Some(1),
        "11 moved to the new key and its old key is still accepted"
    );
    let mark = sent_frames(&link);
    let _arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    let mut copies = frames_to(&link, 11, mark);
    copies.sort_unstable();
    assert_eq!(
        copies,
        [(false, true), (true, false)],
        "one copy under each key 11 signed with lately"
    );

    manager.retire_signing_key(sysid(11), 1).await.unwrap();
    settle_all().await;
    let before = observed(&manager, 11).counts.bad_signature;
    ts += U;
    link.deliver(signed(11, 1, &hb(), OLD, ts));
    link.deliver(signed(12, 1, &hb(), OLD, ts));
    tokio::time::sleep(ops_link::SIGNING_OBSERVATIONS_EVERY).await;
    settle_all().await;
    assert_eq!(
        observed(&manager, 11).counts.bad_signature,
        before + 1,
        "11's retired key is gone"
    );
    assert_eq!(
        observed(&manager, 12).counts.bad_signature,
        0,
        "12 has not moved: the same key is its current one"
    );
    let mark = sent_frames(&link);
    let _rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    let after = frames_to(&link, 11, mark);
    assert!(
        !after.is_empty() && after.iter().all(|keys| *keys == (false, true)),
        "after the retirement everything goes out under the new key: {after:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn new_keys_after_a_promotion_keep_the_old_key_retired() {
    let (_net, manager, _at, link) = signed_vehicles(&[11], keys(true)).await;
    link.deliver(signed(11, 1, &hb(), NEW, 1_000));
    settle_all().await;
    let next = VehicleSigning::Keys(VehicleKeys {
        current: versioned(NEW, 2),
        pending: Some(versioned(NEWER, 3)),
        enforce_inbound: true,
        require_signed_beacon: false,
    });
    sign_vehicles(&manager, &[(11, next)]).await;
    link.deliver(signed(11, 1, &hb(), OLD, 1_001));
    link.deliver(signed(11, 1, &hb(), NEWER, 1_002));
    tokio::time::sleep(ops_link::SIGNING_OBSERVATIONS_EVERY).await;
    settle_all().await;
    let seen = observed(&manager, 11);
    assert_eq!(
        (seen.counts.verified, seen.counts.bad_signature),
        (3, 0),
        "the retired key and the next pending key both verify"
    );
    assert_eq!(seen.signed_with.map(|(key, _)| key), Some(3));
}

#[tokio::test(start_paused = true)]
async fn the_broadcast_heartbeat_goes_out_once_per_key_in_use() {
    let (_net, _manager, _at, link) = signed_vehicles(&[11, 12], keys(true)).await;
    let start = now();
    link.deliver(signed(12, 1, &hb(), OLD, 1_000));
    link.deliver(signed(11, 1, &hb(), NEW, 1_000));
    settle_all().await;
    let mark = sent_frames(&link);
    run_until(start + Duration::from_secs(3)).await;
    let (old, new, unsigned) = heartbeats_since(&link, mark);
    assert!(old >= 2 && old == new, "old {old}, new {new}");
    assert_eq!(unsigned, 0, "every vehicle heard is signed");

    for s in 4..=8u64 {
        run_until(start + Duration::from_secs(s)).await;
        link.deliver(signed(11, 1, &hb(), NEW, 1_000 + s * U));
        settle_all().await;
    }
    let mark = sent_frames(&link);
    run_until(start + Duration::from_secs(11)).await;
    let (old, new, _) = heartbeats_since(&link, mark);
    assert_eq!(old, 0, "12 has been silent for more than 5 s");
    assert!(new >= 2, "new {new}");
}

#[tokio::test(start_paused = true)]
async fn the_heartbeat_goes_out_unsigned_while_no_signed_vehicle_is_heard() {
    let (_net, _manager, _at, link) = signed_vehicles(&[11, 12], keys(true)).await;
    let start = now();
    run_until(start + Duration::from_secs(2)).await;
    let (old, new, unsigned) = heartbeats_since(&link, 0);
    assert_eq!((old, new), (0, 0), "nobody heard yet");
    assert!(unsigned >= 2, "unsigned {unsigned}");

    link.deliver(signed(12, 1, &hb(), OLD, 1_000));
    link.deliver(signed(11, 1, &hb(), NEW, 1_000));
    link.deliver(autopilot_heartbeat(13));
    settle_all().await;
    let mark = sent_frames(&link);
    run_until(start + Duration::from_secs(4)).await;
    let (old, new, unsigned) = heartbeats_since(&link, mark);
    assert!(
        old >= 2 && old == new && new == unsigned,
        "one copy per key and one for the unsigned vehicle 13: {old} {new} {unsigned}"
    );

    assert!(Duration::from_secs(6) > KEY_IN_USE);
    run_until(start + Duration::from_secs(8)).await;
    let mark = sent_frames(&link);
    run_until(start + Duration::from_secs(11)).await;
    let (old, new, unsigned) = heartbeats_since(&link, mark);
    assert_eq!((old, new), (0, 0), "every signed vehicle has gone silent");
    assert!(unsigned >= 2, "unsigned {unsigned}");
}

// M4, M6: the replay floor.

#[tokio::test(start_paused = true)]
async fn a_frame_accepted_a_second_before_a_crash_stays_a_replay() {
    let net = FakeNet::default();
    let at = endpoint("10.0.0.1", 14550);
    let a = 1_000 * U;
    let b = a + 25 * U;
    {
        let manager = net.manager();
        sign_vehicles(&manager, &[(11, keys(false))]).await;
        manager
            .add_link(spec(at.clone(), LinkRole::Primary))
            .await
            .unwrap();
        settle_all().await;
        let link = net.link(&at);
        link.deliver(signed(11, 1, &hb(), OLD, a));
        settle_all().await;
        link.deliver(signed(11, 1, &hb(), OLD, b));
        settle_all().await;
        assert_eq!(SIGNING_SAVE_EVERY, Duration::from_secs(1));
        run_until(now() + Duration::from_secs(1)).await;
        store_settled().await;
        std::mem::forget(manager);
    }
    let manager = net.manager();
    sign_vehicles(&manager, &[(11, keys(false))]).await;
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&at);
    link.deliver(signed(11, 1, &hb(), OLD, b));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "replayed after a crash"
    );
}

#[tokio::test(start_paused = true)]
async fn known_streams_move_forward_and_new_ones_get_60_s_after_a_restart() {
    let net = FakeNet::default();
    let at = endpoint("10.0.0.1", 14550);
    let a = 1_000 * U;
    {
        let manager = net.manager();
        sign_vehicles(&manager, &[(11, keys(false))]).await;
        manager
            .add_link(spec(at.clone(), LinkRole::Primary))
            .await
            .unwrap();
        settle_all().await;
        net.link(&at).deliver(signed(11, 1, &hb(), OLD, a));
        settle_all().await;
        manager.save_signing_timestamps().await.unwrap();
    }
    store_settled().await;
    let manager = net.manager();
    sign_vehicles(&manager, &[(11, keys(false)), (12, keys(false))]).await;
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let floor = a + units(ops_link::LOAD_MARGIN);
    let link = net.link(&at);
    link.deliver(signed(11, 1, &hb(), OLD, a - 59 * U));
    link.deliver(signed_on(1, 11, 1, &hb(), OLD, floor + 1));
    link.deliver(signed_on(2, 11, 1, &hb(), OLD, floor - 60 * U - 1));
    link.deliver(signed(12, 1, &hb(), OLD, a - 60 * U - 1));
    tokio::time::sleep(ops_link::SIGNING_OBSERVATIONS_EVERY).await;
    settle_all().await;
    let counts = observed(&manager, 11).counts;
    assert_eq!(
        (counts.verified, counts.replay),
        (1, 2),
        "a known stream gets no window; a new one of the same vehicle no more than 60 s"
    );
    assert_eq!(
        observed(&manager, 12).counts.verified,
        1,
        "vehicle 11's timestamps bound no other vehicle"
    );
}

fn units(duration: Duration) -> u64 {
    simi_mavlink::keyring::units(duration)
}

/// A store whose calls block, once the test closes its gate, until the test opens it again.
#[derive(Default)]
struct GatedStore {
    gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    saved: Mutex<SigningFloors>,
}

impl GatedStore {
    fn wait(&self) {
        if let Some(gate) = self.gate.lock().unwrap().as_ref() {
            let _ = gate.recv();
        }
    }
}

impl SigningTimestampStore for GatedStore {
    fn save(&self, floors: &SigningFloors, _: SigningSave) {
        self.wait();
        self.saved.lock().unwrap().merge(floors);
    }
}

#[tokio::test]
async fn a_stuck_store_never_stops_the_manager() {
    let store = Arc::new(GatedStore::default());
    let net = FakeNet::default();
    let connect = net.clone();
    let manager = LinkManager::spawn_with(
        ManagerConfig {
            stream_rates: ops_link::StreamRates::DEFAULT,
            discovery: None,
            signing: Default::default(),
            signing_floors: Default::default(),
            signing_timestamps: store.clone(),
        },
        move |endpoint: &LinkEndpoint| connect.link(endpoint),
    );
    let at = endpoint("10.0.0.1", 14550);
    manager
        .set_signing(signing_table(&[(11, keys(false))]))
        .await
        .unwrap();
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let link = net.link(&at);
    let ts = 1_000 * U;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (open, gate) = std::sync::mpsc::channel::<()>();
    *store.gate.lock().unwrap() = Some(gate);
    link.deliver(signed(11, 1, &hb(), OLD, ts));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let other = manager.clone();
    let adding = tokio::spawn(async move {
        other
            .add_link(spec(endpoint("10.0.0.2", 14550), LinkRole::Secondary))
            .await
    });
    let rtl = tokio::time::timeout(
        Duration::from_secs(1),
        manager.send_command(
            sysid(11),
            TargetComponent::Autopilot,
            CommandLong::rtl().into(),
        ),
    );
    let mark = link.sent().len();
    let answered = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if commands_sent(&link, RTL, mark) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let (_, sent) = tokio::join!(rtl, answered);
    assert!(
        sent.is_ok(),
        "the manager sent RTL while the store was stuck"
    );
    assert!(
        adding.is_finished(),
        "a new link waits for nothing from the store"
    );
    drop(open);
    assert!(adding.await.unwrap().is_ok());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let saved = store.saved.lock().unwrap().streams.values().max().copied();
    assert_eq!(saved, Some(signing_base() + ts));
}
