//! Regressions from the independent review of the link manager: a command never reaches the
//! wrong drone, "accepted" always means the vehicle answered this command, and an unsigned or LAN
//! party never steers a signed or configured link.

mod support;

use std::net::IpAddr;
use std::time::Duration;

use ops_api::{
    IdentityState, LinkControl, LinkOrigin, LinkRole, LinkSigning, LinkUnavailable, ParamName,
    SendError, SigningKey, TargetComponent, VersionedKey,
};
use ops_link::{
    ACK_QUARANTINE, ACK_TIMEOUT, AGREEING_BEACONS, Beacon, DISCOVERED_EXPIRY, DiscoveryInput,
    HEARTBEAT_TIMEOUT, LinkManager,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    COMMAND_ACK_DATA, MavAutopilot, MavCmd, MavMessage, MavResult, MavType,
};
use simi_mavlink::{CommandLong, ParamType, ParamValue};
use support::fleet::*;
use support::*;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const KEY: [u8; 32] = [7; 32];
const UNITS_PER_S: u64 = 100_000;

fn send(m: &LinkManager, v: u8, c: CommandLong) -> JoinHandle<Result<(), SendError>> {
    let m = m.clone();
    tokio::spawn(async move {
        m.send_command_long(sysid(v), TargetComponent::Autopilot, c)
            .await
    })
}

fn hb() -> MavMessage {
    heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    )
}

fn signing() -> LinkSigning {
    LinkSigning {
        current: VersionedKey {
            key: SigningKey(KEY),
            version: 1,
        },
        pending: None,
        enforce_inbound: true,
    }
}

fn accepted_ack(vehicle: u8) -> Vec<u8> {
    command_ack(vehicle, 1, ARM, MavResult::MAV_RESULT_ACCEPTED, (255, 0))
}

/// ARM_DISARM commands from the operator sent on `fake` after `mark`.
fn arms_sent(fake: &FakeLink, mark: usize) -> usize {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, header, m)| {
            header.component_id == simi_mavlink::GCS_COMPONENT_ID
                && matches!(m, MavMessage::COMMAND_LONG(c) if c.command == ARM)
        })
        .count()
}

async fn two_links(roles: [LinkRole; 2]) -> (FakeNet, LinkManager, [FakeLink; 2]) {
    let net = FakeNet::default();
    let manager = net.manager();
    let eps = [endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550)];
    for (at, role) in eps.iter().zip(roles) {
        manager
            .add_link(spec(at.clone(), role, None))
            .await
            .unwrap();
    }
    settle_all().await;
    let fakes = [net.link(&eps[0]), net.link(&eps[1])];
    (net, manager, fakes)
}

fn with_discovery(net: &FakeNet) -> (LinkManager, mpsc::Sender<Beacon>) {
    let (beacons, rx) = mpsc::channel(64);
    let manager = net.manager_with(Some(DiscoveryInput {
        beacons: rx,
        link_port: port(14550),
    }));
    (manager, beacons)
}

/// Sends `AGREEING_BEACONS` beacons one second apart, so the run counts.
async fn beacon_run(beacons: &mpsc::Sender<Beacon>, vehicle: u8, host: [u8; 4]) {
    let beacon = Beacon {
        sysid: sysid(vehicle),
        host: IpAddr::from(host),
    };
    for _ in 0..AGREEING_BEACONS {
        beacons.send(beacon).await.unwrap();
        settle_all().await;
        run_until(now() + Duration::from_secs(1)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn ack_copy_on_another_link_does_not_answer_the_next_command() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Secondary]).await;
    for f in &fakes {
        f.deliver(autopilot_heartbeat(11));
    }
    settle_all().await;
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fakes[0].deliver(accepted_ack(11));
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Ok(()));
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    fakes[1].deliver(accepted_ack(11));
    settle_all().await;
    assert!(
        !disarm.is_finished(),
        "the ARM ACK's copy over the secondary link is not the disarm's ACK"
    );
    fakes[0].deliver(accepted_ack(11));
    settle_all().await;
    assert_eq!(disarm.await.unwrap(), Ok(()));
}

#[tokio::test(start_paused = true)]
async fn late_ack_after_timeout_is_quarantined() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Secondary]).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let t0 = now();
    let arm = send(&manager, 11, CommandLong::arm());
    run_until(t0 + ACK_TIMEOUT).await;
    settle_all().await;
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let held = manager
        .send_command_long(sysid(11), TargetComponent::Autopilot, CommandLong::disarm())
        .await;
    assert_eq!(
        held,
        Err(SendError::RequestInFlight),
        "the key is quarantined"
    );
    fakes[0].deliver(accepted_ack(11));
    settle_all().await;

    run_until(t0 + ACK_TIMEOUT + ACK_QUARANTINE).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let mark = fakes[0].sent().len();
    let disarm = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert_eq!(arms_sent(&fakes[0], mark), 1, "free after the quarantine");
    assert!(
        !disarm.is_finished(),
        "the absorbed late ACK answers nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn in_progress_holds_the_key_until_the_final_ack() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Secondary]).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let first = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fakes[0].deliver(command_ack(
        11,
        1,
        ARM,
        MavResult::MAV_RESULT_IN_PROGRESS,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(
        first.await.unwrap(),
        Ok(()),
        "IN_PROGRESS counts as accepted"
    );
    let second = manager
        .send_command_long(sysid(11), TargetComponent::Autopilot, CommandLong::disarm())
        .await;
    assert_eq!(second, Err(SendError::RequestInFlight));
    fakes[0].deliver(command_ack(
        11,
        1,
        ARM,
        MavResult::MAV_RESULT_FAILED,
        (255, 0),
    ));
    settle_all().await;
    let third = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert!(
        !third.is_finished(),
        "the final ACK freed the key and answered nothing else"
    );
}

#[tokio::test(start_paused = true)]
async fn in_progress_then_silence_is_quarantined() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Secondary]).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let first = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    let running = now();
    fakes[0].deliver(command_ack(
        11,
        1,
        ARM,
        MavResult::MAV_RESULT_IN_PROGRESS,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(first.await.unwrap(), Ok(()));
    run_until(running + ACK_TIMEOUT + ACK_QUARANTINE - Duration::from_millis(1)).await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    let held = manager
        .send_command_long(sysid(11), TargetComponent::Autopilot, CommandLong::disarm())
        .await;
    assert_eq!(held, Err(SendError::RequestInFlight));
    run_until(running + ACK_TIMEOUT + ACK_QUARANTINE).await;
    let free = send(&manager, 11, CommandLong::disarm());
    settle_all().await;
    assert!(
        !free.is_finished(),
        "sent and waiting once the quarantine ended"
    );
}

#[tokio::test(start_paused = true)]
async fn unsigned_link_cannot_put_a_signed_vehicle_in_conflict() {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.66", 14550));
    let real_id = manager
        .add_link(spec(a.clone(), LinkRole::Primary, Some(signing())))
        .await
        .unwrap();
    manager
        .add_link(spec(b.clone(), LinkRole::Recovery, None))
        .await
        .unwrap();
    settle_all().await;
    let (real, attacker) = (net.link(&a), net.link(&b));
    real.deliver(signed(11, 1, &hb(), KEY, 1_000));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), Some(real_id));

    // Not a route candidate: two boards on a link that never heard 11's autopilot.
    attacker.deliver(autopilot_version(11, 0xAAAA));
    attacker.deliver(autopilot_version(11, 0xBBBB));
    settle_all().await;
    assert_eq!(identity(&manager, sysid(11)), Some(IdentityState::Ok));

    // A route candidate, but unsigned while the vehicle has a signed route.
    attacker.deliver(autopilot_heartbeat(11));
    attacker.deliver(autopilot_version(11, 0xAAAA));
    attacker.deliver(autopilot_version(11, 0xBBBB));
    real.deliver(signed(
        11,
        1,
        &autopilot_version_message(0x1111),
        KEY,
        1_001,
    ));
    settle_all().await;
    assert_eq!(identity(&manager, sysid(11)), Some(IdentityState::Ok));
    let mark = real.sent().len();
    let _rtl = send(&manager, 11, CommandLong::rtl());
    settle_all().await;
    let rtl_sent = real.sent().into_iter().skip(mark).any(|(_, _, m)| {
        matches!(m, MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH)
    });
    assert!(rtl_sent, "the signed vehicle still takes commands");
}

#[tokio::test(start_paused = true)]
async fn identity_evidence_comes_only_from_route_candidates() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Recovery]).await;
    fakes[0].deliver(autopilot_heartbeat(12));
    fakes[0].deliver(autopilot_version(12, 1));
    fakes[1].deliver(autopilot_version(12, 2));
    settle_all().await;
    assert_eq!(
        identity(&manager, sysid(12)),
        Some(IdentityState::Ok),
        "a link that never heard 12's autopilot is no evidence about 12"
    );
}

fn autopilot_version_message(uid: u64) -> MavMessage {
    MavMessage::AUTOPILOT_VERSION(
        simi_mavlink::mavlink::dialects::ardupilotmega::AUTOPILOT_VERSION_DATA {
            uid,
            ..Default::default()
        },
    )
}

#[tokio::test(start_paused = true)]
async fn conflict_fails_pending_commands_and_ends_when_one_board_goes_silent() {
    let (_net, manager, fakes) = two_links([LinkRole::Primary, LinkRole::Primary]).await;
    for f in &fakes {
        f.deliver(autopilot_heartbeat(11));
    }
    fakes[0].deliver(autopilot_version(11, 1));
    settle_all().await;
    let pending = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    fakes[1].deliver(autopilot_version(11, 2));
    settle_all().await;
    assert!(matches!(
        identity(&manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    ));
    assert_eq!(
        pending.await.unwrap(),
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityConflict
        )),
        "a command in flight when the conflict starts fails"
    );

    // Board 2's link stops hearing sysid 11; board 1 keeps beating on its link.
    let quiet = now();
    for s in 1..=6u64 {
        run_until(quiet + Duration::from_secs(s)).await;
        fakes[0].deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    assert!(quiet + HEARTBEAT_TIMEOUT <= now());
    assert_eq!(identity(&manager, sysid(11)), Some(IdentityState::Ok));
    let refused = manager
        .send_command_long(sysid(11), TargetComponent::Autopilot, CommandLong::rtl())
        .await;
    assert_ne!(
        refused,
        Err(SendError::LinkUnavailable(
            LinkUnavailable::IdentityConflict
        ))
    );
}

#[tokio::test(start_paused = true)]
async fn signing_floor_survives_a_restart_and_stops_old_replays() {
    let net = FakeNet::default();
    let a = endpoint("10.0.0.1", 14550);
    let early = 1_000;
    let late = early + 120 * UNITS_PER_S;
    {
        let manager = net.manager();
        manager
            .add_link(spec(a.clone(), LinkRole::Primary, Some(signing())))
            .await
            .unwrap();
        settle_all().await;
        let link = net.link(&a);
        link.deliver(signed(11, 1, &hb(), KEY, early));
        link.deliver(signed(11, 1, &hb(), KEY, late));
        settle_all().await;
        assert!(route_link(&manager, sysid(11)).is_some());
    }
    settle_all().await;

    let manager = net.manager();
    manager
        .add_link(spec(a.clone(), LinkRole::Primary, Some(signing())))
        .await
        .unwrap();
    settle_all().await;
    let link = net.link(&a);
    link.deliver(signed(11, 1, &hb(), KEY, early));
    settle_all().await;
    assert_eq!(
        route_link(&manager, sysid(11)),
        None,
        "a frame recorded two minutes before the newest one stays a replay after a restart"
    );
    link.deliver(signed(11, 1, &hb(), KEY, late + 1));
    settle_all().await;
    assert!(route_link(&manager, sysid(11)).is_some());
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    let ack = MavMessage::COMMAND_ACK(COMMAND_ACK_DATA {
        command: ARM,
        result: MavResult::MAV_RESULT_ACCEPTED,
        target_system: 255,
        target_component: 0,
        ..COMMAND_ACK_DATA::DEFAULT
    });
    link.deliver(signed(11, 1, &ack, KEY, early + 1));
    settle_all().await;
    assert!(!arm.is_finished(), "a replayed ACK answers nothing");
}

#[tokio::test(start_paused = true)]
async fn discovered_link_cannot_take_a_route_from_a_configured_link() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let real_at = endpoint("10.0.0.1", 14551);
    let real_id = manager
        .add_link(spec(real_at.clone(), LinkRole::Secondary, None))
        .await
        .unwrap();
    settle_all().await;
    let real = net.link(&real_at);
    real.deliver(autopilot_heartbeat(11));
    settle_all().await;

    // A LAN party beacons as 99, then speaks for 11 on the discovered link.
    beacon_run(&beacons, 99, [10, 0, 0, 66]).await;
    let attacker = net.link(&endpoint("10.0.0.66", 14550));
    real.deliver(autopilot_heartbeat(11));
    attacker.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), Some(real_id));
    let mark = real.sent().len();
    let arm = send(&manager, 11, CommandLong::arm());
    settle_all().await;
    attacker.deliver(accepted_ack(11));
    settle_all().await;
    assert!(
        !arm.is_finished(),
        "an ACK from another link answers nothing"
    );
    assert_eq!(arms_sent(&real, mark), 1, "the real vehicle got the arm");

    // The configured link goes silent. A link bound to 99 never becomes 11's route.
    let silent = now();
    for s in 1..=6u64 {
        run_until(silent + Duration::from_secs(s)).await;
        attacker.deliver(autopilot_heartbeat(11));
        settle_all().await;
    }
    assert_eq!(route_link(&manager, sysid(11)), None);

    // Even beaconing as 11, the discovered link ranks below the configured one.
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    real.deliver(autopilot_heartbeat(11));
    attacker.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), Some(real_id));
}

#[tokio::test(start_paused = true)]
async fn beacons_never_remove_or_own_a_configured_link() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    let manual_at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(manual_at.clone(), LinkRole::Primary, None))
        .await
        .unwrap();
    settle_all().await;
    beacon_run(&beacons, 11, [10, 0, 0, 1]).await;
    assert_eq!(manager.link_statuses().len(), 1);

    // A flood from elsewhere counts once per 500 ms.
    let flood = Beacon {
        sysid: sysid(11),
        host: IpAddr::from([10, 0, 0, 66]),
    };
    for _ in 0..10 {
        beacons.send(flood).await.unwrap();
    }
    settle_all().await;
    assert_eq!(manager.link_statuses().len(), 1, "a burst is one beacon");

    run_until(now() + Duration::from_secs(20)).await;
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    let links: Vec<_> = manager
        .link_statuses()
        .into_iter()
        .map(|s| (s.endpoint, s.origin))
        .collect();
    assert!(
        links.contains(&(manual_at, LinkOrigin::Manual)),
        "the manual link stays: {links:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn discovered_link_closes_after_its_beacons_stop() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    beacon_run(&beacons, 11, [10, 0, 0, 5]).await;
    beacon_run(&beacons, 12, [10, 0, 0, 6]).await;
    assert_eq!(manager.link_statuses().len(), 2);
    let live = net.link(&endpoint("10.0.0.6", 14550));
    let start = now();
    for s in 1..=(DISCOVERED_EXPIRY.as_secs() + 10) {
        run_until(start + Duration::from_secs(s)).await;
        live.deliver(autopilot_heartbeat(12));
    }
    settle_all().await;
    let left: Vec<_> = manager
        .link_statuses()
        .into_iter()
        .map(|s| s.endpoint)
        .collect();
    assert_eq!(
        left,
        [endpoint("10.0.0.6", 14550)],
        "the silent one closed; the one that hears its vehicle stays"
    );
}

#[tokio::test(start_paused = true)]
async fn discovered_link_silence_counts_from_its_creation() {
    let net = FakeNet::default();
    let (manager, beacons) = with_discovery(&net);
    beacon_run(&beacons, 11, [10, 0, 0, 5]).await;
    let created = now();
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    let endpoints = |manager: &LinkManager| -> Vec<_> {
        manager
            .link_statuses()
            .into_iter()
            .map(|s| s.endpoint)
            .collect()
    };
    assert_eq!(
        endpoints(&manager),
        [endpoint("10.0.0.5", 14550)],
        "a link that never heard the vehicle is not 15 s silent yet"
    );
    run_until(created + ops_link::REPLACE_AFTER_SILENCE).await;
    beacon_run(&beacons, 11, [10, 0, 0, 66]).await;
    assert_eq!(endpoints(&manager), [endpoint("10.0.0.66", 14550)]);
}

#[tokio::test(start_paused = true)]
async fn dropped_fetch_frees_its_key() {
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
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    fetch.abort();
    run_until(now() + Duration::from_secs(3)).await;
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    let again = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    assert!(!again.is_finished(), "a new fetch runs");
}

#[tokio::test(start_paused = true)]
async fn fetch_copy_of_the_old_value_does_not_fail_a_write() {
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
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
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
    fake.deliver(param_value(11, "RTL_ALT", 1000.0, 7, 900));
    settle_all().await;
    assert!(
        !write.is_finished(),
        "the list stream's old value is not the echo"
    );
    fake.deliver(param_value(11, "RTL_ALT", 1500.0, 7, 900));
    settle_all().await;
    assert_eq!(
        write.await.unwrap().map(|reading| reading.value),
        Ok(ParamValue::Real(1500.0))
    );
    fetch.abort();
}

#[tokio::test(start_paused = true)]
async fn param_count_zero_does_not_finish_a_fetch() {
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
    let fetch = {
        let m = manager.clone();
        tokio::spawn(async move { m.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    fake.deliver(param_value(11, "RTL_ALT", 1000.0, 0, 0));
    settle_all().await;
    assert!(!fetch.is_finished());
    fake.deliver(param_value(11, "A", 1.0, 0, 1));
    settle_all().await;
    assert_eq!(fetch.await.unwrap().map(|params| params.len()), Ok(1));
}
