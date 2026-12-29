//! Spec appendix A rules owned by `ops-link`. Time is tokio's paused clock, so every deadline is
//! exact, except for the beacon port test, which needs real loopback sockets.

mod support;

use std::net::IpAddr;
use std::num::NonZeroU8;
use std::time::Duration;

use ops_api::{
    BeaconRejection, IdentityState, LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkPhase,
    LinkRole, LinkUnavailable, ParamError, ParamName, QueuedBy, SendError, TargetComponent,
    VehicleKeys, VehicleResult, VehicleSigning,
};
use ops_link::{
    ACK_TIMEOUT, Beacon, DiscoveryInput, HEARTBEAT_TIMEOUT, LINK_TASK_COMPONENT_ID, LinkEvent,
    LinkManager, ManagerConfig, SIGNING_PENDING, listen_beacons,
};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::Message;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavCmd, MavMessage, MavResult, MavType,
};
use simi_mavlink::{CommandLong, GCS_COMPONENT_ID, ParamType, ParamValue};
use support::fleet::*;
use support::*;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

fn secs_u(value: u64) -> Duration {
    Duration::from_secs(value)
}

fn phase_times(timeline: &[(Duration, LinkEvent)]) -> Vec<(Duration, &'static str)> {
    timeline
        .iter()
        .filter_map(|(at, event)| match event {
            LinkEvent::Phase { phase, .. } => Some((
                *at,
                match phase {
                    LinkPhase::Opening { .. } => "opening",
                    LinkPhase::Alive { .. } => "alive",
                    LinkPhase::Dead { .. } => "dead",
                },
            )),
            _ => None,
        })
        .collect()
}

fn first_dead(timeline: &[(Duration, LinkEvent)]) -> Option<Duration> {
    phase_times(timeline)
        .into_iter()
        .find_map(|(at, phase)| (phase == "dead").then_some(at))
}

#[tokio::test(start_paused = true)]
async fn a20_link_death_by_silence_only() {
    let fake = FakeLink::default();
    fake.fail_sends();
    let (_link, mut rx) = spawn(&fake);
    let companion = frame(
        1,
        191,
        &heartbeat_from(
            MavAutopilot::MAV_AUTOPILOT_GENERIC,
            MavType::MAV_TYPE_ONBOARD_CONTROLLER,
        ),
    );
    let other_gcs = frame(
        250,
        190,
        &heartbeat_from(MavAutopilot::MAV_AUTOPILOT_INVALID, MavType::MAV_TYPE_GCS),
    );

    // The autopilot beats for 0..=9 s. Telemetry, a companion HEARTBEAT and another GCS keep the
    // link busy every 100 ms until 30 s, and every send the GCS makes fails.
    let timeline = script(&fake, &mut rx, secs_u(30), |offset| {
        let mut frames = vec![attitude(1), companion.clone(), other_gcs.clone()];
        if whole_second(offset).is_some_and(|s| s <= 9) {
            frames.push(autopilot_heartbeat(1));
        }
        frames
    })
    .await;

    let phases = phase_times(&timeline);
    let alive: Vec<_> = phases.iter().filter(|(_, p)| *p == "alive").collect();
    assert_eq!(
        alive.len(),
        10,
        "Alive repeats once per autopilot HEARTBEAT"
    );
    assert_eq!(
        first_dead(&timeline),
        Some(secs_u(14)),
        "dead exactly 5 s after the last autopilot HEARTBEAT, not before"
    );
    assert_eq!(
        phases.last().map(|(_, p)| *p),
        Some("dead"),
        "busy traffic does not revive it"
    );

    let failed_heartbeats = fake
        .sent()
        .into_iter()
        .filter(|(_, _, m)| matches!(m, MavMessage::HEARTBEAT(_)))
        .count();
    assert!(
        failed_heartbeats >= 14,
        "the task kept sending through failures ({failed_heartbeats})"
    );
}

#[tokio::test(start_paused = true)]
async fn a20_first_heartbeat_deadline_is_15s() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);

    let timeline = script(&fake, &mut rx, secs_u(22), |offset| {
        let mut frames = vec![attitude(1)];
        if whole_second(offset).is_some_and(|s| s >= 20) {
            frames.push(autopilot_heartbeat(1));
        }
        frames
    })
    .await;

    assert_eq!(
        phase_times(&timeline)[..3],
        [
            (Duration::ZERO, "opening"),
            (secs_u(15), "dead"),
            (secs_u(20), "alive")
        ],
        "a link that never heard a HEARTBEAT dies at 15 s and recovers on the first one"
    );
}

#[tokio::test(start_paused = true)]
async fn a20_transport_loss_alone_is_not_death() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);
    let broken = fake.clone();

    // The transport fails at 2.5 s and the task reopens it 1 s later. The autopilot never stops
    // more than 5 s, so neither the link nor the route dies.
    let timeline = script(&fake, &mut rx, secs_u(12), |offset| {
        if offset == secs(2.5) {
            broken.break_transport();
        }
        match whole_second(offset) {
            Some(s) if s <= 2 || s >= 4 => vec![autopilot_heartbeat(1)],
            _ => Vec::new(),
        }
    })
    .await;

    assert_eq!(first_dead(&timeline), None);
    assert!(
        !timeline
            .iter()
            .any(|(_, e)| matches!(e, LinkEvent::VehicleExpired { .. }))
    );
    assert_eq!(fake.connects(), 2, "the failed transport was reopened once");
}

#[tokio::test(start_paused = true)]
async fn a20_route_expires_per_vehicle() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);

    // Vehicle 11 beats 0..=20 s. Vehicle 12 shares the link and beats 0..=3 s and 10..=12 s.
    let timeline = script(&fake, &mut rx, secs_u(30), |offset| {
        let Some(s) = whole_second(offset) else {
            return Vec::new();
        };
        let mut frames = Vec::new();
        if s <= 20 {
            frames.push(autopilot_heartbeat(11));
        }
        if s <= 3 || (10..=12).contains(&s) {
            frames.push(autopilot_heartbeat(12));
        }
        frames
    })
    .await;

    let heard: Vec<_> = timeline
        .iter()
        .filter_map(|(at, e)| match e {
            LinkEvent::VehicleHeard { sysid, .. } => Some((*at, sysid.get())),
            _ => None,
        })
        .collect();
    assert_eq!(heard, [(secs_u(0), 11), (secs_u(0), 12), (secs_u(10), 12)]);

    let expired: Vec<_> = timeline
        .iter()
        .filter_map(|(at, e)| match e {
            LinkEvent::VehicleExpired {
                sysid,
                last_heartbeat,
                ..
            } => Some((*at, sysid.get(), last_heartbeat.mono)),
            _ => None,
        })
        .collect();
    let at = |e: &(Duration, u8, _)| (e.0, e.1);
    assert_eq!(
        expired.iter().map(at).collect::<Vec<_>>(),
        [(secs_u(8), 12), (secs_u(17), 12), (secs_u(25), 11)],
        "each vehicle expires 5 s after its own last HEARTBEAT"
    );

    assert_eq!(
        first_dead(&timeline),
        Some(secs_u(25)),
        "the link lives while any vehicle beats"
    );
    let order: Vec<_> = timeline
        .iter()
        .filter(|(at, _)| *at == secs_u(25))
        .filter_map(|(_, e)| match e {
            LinkEvent::VehicleExpired { .. } => Some("expired"),
            LinkEvent::Phase { .. } => Some("phase"),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        ["expired", "phase"],
        "routes expire before the link dies"
    );

    let stream_requests_to_12 = fake
        .sent()
        .into_iter()
        .filter(|(_, _, m)| is_stream_request_to(m, 12))
        .count();
    assert_eq!(
        stream_requests_to_12, 2,
        "a returning vehicle is asked for its streams again"
    );
}

#[tokio::test(start_paused = true)]
async fn a20_first_heartbeat_deadline_counts_from_transport_open() {
    let fake = FakeLink::default();
    fake.refuse_connects(3);
    let (_link, mut rx) = spawn(&fake);

    // Connects at 0, 1 and 2 s fail; the transport opens at 3 s and stays silent.
    let timeline = script(&fake, &mut rx, secs_u(20), |_| Vec::new()).await;
    assert_eq!(first_dead(&timeline), Some(secs_u(18)));
}

#[tokio::test(start_paused = true)]
async fn a20_death_gets_a_fresh_transport_at_once() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);
    let broken = fake.clone();

    // The transport fails at 2.5 s and reopens at 3.5 s. The autopilot beats 0..=4 s, then stops.
    let timeline = script(&fake, &mut rx, secs_u(9), |offset| {
        if offset == secs(2.5) {
            broken.break_transport();
        }
        match whole_second(offset) {
            Some(s) if s <= 4 => vec![autopilot_heartbeat(1)],
            _ => Vec::new(),
        }
    })
    .await;

    assert_eq!(first_dead(&timeline), Some(secs_u(9)));
    assert_eq!(
        fake.connects(),
        3,
        "the dead link reopened at the moment it died"
    );
}

fn heartbeat_message() -> MavMessage {
    heartbeat_from(
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        MavType::MAV_TYPE_QUADROTOR,
    )
}

fn send(
    manager: &LinkManager,
    vehicle: u8,
    component: TargetComponent,
    command: CommandLong,
) -> JoinHandle<Result<(), SendError>> {
    let manager = manager.clone();
    tokio::spawn(async move {
        manager
            .send_command(sysid(vehicle), component, command.into())
            .await
    })
}

/// How many frames the GCS has sent on `fake` so far.
fn mark(fake: &FakeLink) -> usize {
    fake.sent().len()
}

/// Frames the GCS sent on `fake` after `mark` that are addressed to `vehicle`.
fn sent_to(fake: &FakeLink, vehicle: u8, mark: usize) -> Vec<(MavHeader, MavMessage)> {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter(|(_, _, message)| message.target_system_id() == Some(vehicle))
        .map(|(_, header, message)| (header, message))
        .collect()
}

/// Operator commands (from the GCS component, not the link task) sent after `mark`.
fn command_longs_to(fake: &FakeLink, vehicle: u8, mark: usize) -> Vec<(MavCmd, u8)> {
    sent_to(fake, vehicle, mark)
        .into_iter()
        .filter_map(|(header, message)| match message {
            MavMessage::COMMAND_LONG(command) if header.component_id == GCS_COMPONENT_ID => {
                Some((command.command, command.target_component))
            }
            _ => None,
        })
        .collect()
}

/// A manager with one primary link on which `vehicle` is heard.
async fn one_vehicle(vehicle: u8) -> (FakeNet, LinkManager, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let fake = net.link(&at);
    fake.deliver(autopilot_heartbeat(vehicle));
    settle_all().await;
    assert!(route_link(&manager, sysid(vehicle)).is_some());
    (net, manager, fake)
}

#[tokio::test(start_paused = true)]
async fn a21_route_moves_only_dead_or_strictly_higher() {
    let net = FakeNet::default();
    let manager = net.manager();
    let endpoints = [
        endpoint("10.0.0.1", 14550),
        endpoint("10.0.0.2", 14550),
        endpoint("10.0.0.3", 14550),
    ];
    let roles = [LinkRole::Secondary, LinkRole::Secondary, LinkRole::Primary];
    let mut ids = Vec::new();
    for (at, role) in endpoints.iter().zip(roles) {
        ids.push(manager.add_link(spec(at.clone(), role)).await.unwrap());
    }
    let fakes: Vec<FakeLink> = endpoints.iter().map(|at| net.link(at)).collect();
    settle_all().await;

    // B (secondary) beats throughout, A (secondary, lower id) 1..=12 s, C (primary) 4..=6 s.
    let start = now();
    let mut routes = Vec::new();
    for second in 0..=20u64 {
        run_until(start + secs_u(second)).await;
        let beating = [(1..=12).contains(&second), true, (4..=6).contains(&second)];
        for (fake, beats) in fakes.iter().zip(beating) {
            if beats {
                fake.deliver(autopilot_heartbeat(11));
            }
        }
        settle_all().await;
        routes.push(route_link(&manager, sysid(11)));
    }

    let (a, b, c) = (Some(ids[0]), Some(ids[1]), Some(ids[2]));
    let expected: Vec<_> = (0..=20)
        .map(|second| match second {
            0..=3 => b,
            4..=10 => c,
            11..=16 => a,
            _ => b,
        })
        .collect();
    assert_eq!(
        routes, expected,
        "an equal link never takes the route; a primary takes it at once; a route moves only when its link stops hearing the vehicle, to the best link left"
    );
}

#[tokio::test(start_paused = true)]
async fn a18_ack_key_includes_component_payload_strict() {
    let (_net, manager, fake) = one_vehicle(11).await;
    let capture = MavCmd::MAV_CMD_IMAGE_START_CAPTURE;
    let camera = TargetComponent::Id(NonZeroU8::new(100).unwrap());
    let since = mark(&fake);
    let to_camera = send(&manager, 11, camera, CommandLong::image_capture());
    let to_autopilot = send(
        &manager,
        11,
        TargetComponent::Autopilot,
        CommandLong::image_capture(),
    );
    settle_all().await;
    assert_eq!(
        command_longs_to(&fake, 11, since),
        [(capture, 100), (capture, 1)],
        "same command, two components, both in flight"
    );

    fake.deliver(command_ack(
        11,
        0,
        capture,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    settle_all().await;
    assert!(
        to_autopilot.is_finished(),
        "component 0 answers for the autopilot"
    );
    assert_eq!(to_autopilot.await.unwrap(), Ok(()));
    assert!(
        !to_camera.is_finished(),
        "an autopilot ACK never answers a payload"
    );

    for requester in [(255, LINK_TASK_COMPONENT_ID), (250, 0), (255, 190)] {
        fake.deliver(command_ack(
            11,
            100,
            capture,
            MavResult::MAV_RESULT_ACCEPTED,
            requester,
        ));
    }
    settle_all().await;
    assert!(
        !to_camera.is_finished(),
        "an ACK addressed to someone else answers nothing"
    );

    fake.deliver(command_ack(
        11,
        100,
        capture,
        MavResult::MAV_RESULT_DENIED,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(
        to_camera.await.unwrap(),
        Err(SendError::VehicleRejected(VehicleResult::Denied))
    );

    let sent_at = now();
    let arm = send(&manager, 11, TargetComponent::Autopilot, CommandLong::arm());
    settle_all().await;
    let land = MavCmd::MAV_CMD_NAV_LAND;
    fake.deliver(command_ack(
        11,
        1,
        land,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    fake.deliver(command_ack(
        12,
        1,
        MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    fake.deliver(command_ack(
        11,
        100,
        MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    run_until(sent_at + ACK_TIMEOUT - Duration::from_millis(1)).await;
    assert!(
        !arm.is_finished(),
        "another command's, another vehicle's or a payload's ACK answers nothing"
    );
    run_until(sent_at + ACK_TIMEOUT).await;
    assert_eq!(arm.await.unwrap(), Err(SendError::NoAck));
}

#[tokio::test(start_paused = true)]
async fn a17_single_flight_command_param_mission() {
    let (_net, manager, fake) = one_vehicle(11).await;
    let vehicle = sysid(11);
    let arm = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
    let camera = TargetComponent::Id(NonZeroU8::new(100).unwrap());

    let first = send(&manager, 11, TargetComponent::Autopilot, CommandLong::arm());
    settle_all().await;
    let duplicate = manager
        .send_command(
            vehicle,
            TargetComponent::Autopilot,
            CommandLong::disarm().into(),
        )
        .await;
    assert_eq!(
        duplicate,
        Err(SendError::RequestInFlight {
            by: Some(QueuedBy::Operator)
        })
    );
    let other_component = send(&manager, 11, camera, CommandLong::arm());
    settle_all().await;
    assert!(
        !other_component.is_finished(),
        "another component is another key"
    );
    fake.deliver(command_ack(
        11,
        1,
        arm,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(first.await.unwrap(), Ok(()));
    let again = send(
        &manager,
        11,
        TargetComponent::Autopilot,
        CommandLong::disarm(),
    );
    settle_all().await;
    assert!(!again.is_finished(), "the key is free once its ACK arrived");

    let name = |value: &str| ParamName::new(value).unwrap();
    let read = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.read_param(vehicle, name("FS_GCS_ENABLE")).await })
    };
    settle_all().await;
    let write = manager
        .write_param(vehicle, name("FS_GCS_ENABLE"), 1.0, ParamType::Real32)
        .await;
    assert_eq!(write, Err(ParamError::RequestInFlight));
    let other_param = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.read_param(vehicle, name("RTL_ALT")).await })
    };
    settle_all().await;
    assert!(
        !other_param.is_finished(),
        "another parameter is another key"
    );
    fake.deliver(param_value(11, "FS_GCS_ENABLE", 1.0, 3, 900));
    settle_all().await;
    let reading = read.await.unwrap().unwrap();
    assert_eq!(reading.value, ParamValue::Real(1.0));

    let fetch = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.fetch_params(vehicle).await })
    };
    settle_all().await;
    assert!(!fetch.is_finished());
    assert_eq!(
        manager.fetch_params(vehicle).await,
        Err(ParamError::RequestInFlight)
    );

    let mission = manager.begin_mission(vehicle).await.unwrap();
    assert_eq!(mission.sysid(), vehicle);
    assert!(matches!(
        manager.begin_mission(vehicle).await,
        Err(SendError::RequestInFlight { by: None })
    ));
    drop(mission);
    assert!(manager.begin_mission(vehicle).await.is_ok());
}

/// Spec A-19 as decided: IN_PROGRESS answers the caller as accepted and frees the key, so a
/// different command with the same command id (a disarm after an arm) goes out at once.
#[tokio::test(start_paused = true)]
async fn a19_in_progress_counts_as_accepted() {
    let (_net, manager, fake) = one_vehicle(11).await;
    let arm = send(&manager, 11, TargetComponent::Autopilot, CommandLong::arm());
    settle_all().await;
    fake.deliver(command_ack(
        11,
        1,
        MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        MavResult::MAV_RESULT_IN_PROGRESS,
        (255, 0),
    ));
    settle_all().await;
    assert!(arm.is_finished(), "IN_PROGRESS answers at once");
    assert_eq!(arm.await.unwrap(), Ok(()), "IN_PROGRESS counts as accepted");

    let before = mark(&fake);
    let disarm = send(
        &manager,
        11,
        TargetComponent::Autopilot,
        CommandLong::disarm(),
    );
    settle_all().await;
    assert_eq!(
        command_longs_to(&fake, 11, before),
        [(MavCmd::MAV_CMD_COMPONENT_ARM_DISARM, 1)],
        "the key is free: the disarm went out, not request_in_flight"
    );
    disarm.abort();
}

#[tokio::test(start_paused = true)]
async fn a15_identity_conflict_blocks_all_sends() {
    let net = FakeNet::default();
    let manager = net.manager();
    let endpoints = [endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550)];
    let mut ids = Vec::new();
    for at in &endpoints {
        let link = spec(at.clone(), LinkRole::Primary);
        ids.push(manager.add_link(link).await.unwrap());
    }
    let fakes: Vec<FakeLink> = endpoints.iter().map(|at| net.link(at)).collect();
    settle_all().await;
    let vehicle = sysid(11);
    for fake in &fakes {
        fake.deliver(autopilot_heartbeat(11));
    }
    settle_all().await;
    assert!(
        fakes.iter().all(|fake| !sent_to(fake, 11, 0).is_empty()),
        "both links asked the vehicle for streams"
    );

    // The same board on both links is failover. A second board is a second aircraft.
    fakes[0].deliver(autopilot_version(11, 1));
    fakes[1].deliver(autopilot_version(11, 1));
    settle_all().await;
    assert_eq!(identity(&manager, vehicle), Some(IdentityState::Ok));
    fakes[1].deliver(autopilot_version(11, 2));
    settle_all().await;
    assert_eq!(
        identity(&manager, vehicle),
        Some(IdentityState::Conflict { links: ids.clone() })
    );

    let conflict = SendError::LinkUnavailable(LinkUnavailable::IdentityConflict);
    let refused = manager
        .send_command(
            vehicle,
            TargetComponent::Autopilot,
            CommandLong::arm().into(),
        )
        .await;
    assert_eq!(refused, Err(conflict));
    let param = ParamName::new("RTL_ALT").unwrap();
    assert_eq!(
        manager.read_param(vehicle, param.clone()).await,
        Err(ParamError::LinkUnavailable(
            LinkUnavailable::IdentityConflict
        ))
    );
    assert!(matches!(manager.begin_mission(vehicle).await, Err(error) if error == conflict));

    // Decision 2026-12-08: RTL, LAND and HOLD still go out, to both devices.
    let before: Vec<usize> = fakes.iter().map(mark).collect();
    let rtl = send(&manager, 11, TargetComponent::Autopilot, CommandLong::rtl());
    settle_all().await;
    for (fake, mark) in fakes.iter().zip(&before) {
        assert_eq!(
            command_longs_to(fake, 11, *mark),
            [(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, 1)],
            "the emergency command reached both devices"
        );
    }
    fakes[0].deliver(command_ack(
        11,
        1,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(
        rtl.await.unwrap(),
        Err(SendError::AckAmbiguous),
        "either device may have sent the ACK"
    );

    // Both aircraft keep beating past the 30 s stream re-request.
    let marks: Vec<usize> = fakes.iter().map(mark).collect();
    let muted_from = now();
    for second in 1..=31u64 {
        run_until(muted_from + secs_u(second)).await;
        for fake in &fakes {
            fake.deliver(autopilot_heartbeat(11));
        }
    }
    settle_all().await;
    for (fake, mark) in fakes.iter().zip(marks) {
        let sent = sent_to(fake, 11, mark);
        let probe = MavCmd::MAV_CMD_REQUEST_MESSAGE;
        let probes = sent
            .iter()
            .filter(|(header, message)| {
                header.component_id == LINK_TASK_COMPONENT_ID
                    && matches!(message, MavMessage::COMMAND_LONG(command)
                        if command.command == probe)
            })
            .count();
        assert_eq!(
            probes,
            sent.len(),
            "only the identity probe is addressed to the sysid; streams stay muted"
        );
        assert_eq!(probes, 3, "the identity probe goes out every 10 s");
    }

    // Silent on every link, the record is forgotten; heard again, the vehicle is reachable.
    let silent_from = now();
    run_until(silent_from + HEARTBEAT_TIMEOUT).await;
    settle_all().await;
    fakes[0].deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(identity(&manager, vehicle), Some(IdentityState::Ok));
    let resumed = mark(&fakes[0]);
    let _rtl = send(&manager, 11, TargetComponent::Autopilot, CommandLong::rtl());
    settle_all().await;
    assert_eq!(
        command_longs_to(&fakes[0], 11, resumed)
            .into_iter()
            .filter(|(command, _)| *command == MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH)
            .count(),
        1
    );
}

const KEY: [u8; 32] = [7; 32];

fn phase_of(manager: &LinkManager, link: LinkId) -> Option<LinkPhase> {
    manager
        .link_statuses()
        .into_iter()
        .find(|status| status.id == link)
        .map(|status| status.phase)
}

#[tokio::test(start_paused = true)]
async fn a16_signed_link_rejects_until_fc_time_known() {
    let net = FakeNet::default();
    let manager = net.manager();

    // Vehicle 11 enforces signing, vehicle 12 does not. An unsigned HEARTBEAT from vehicle 11
    // keeps nothing alive, and once its autopilot is verified every frame to it is signed.
    sign_vehicles(
        &manager,
        &[
            (11, vehicle_keys(KEY, None, true)),
            (12, vehicle_keys(KEY, None, false)),
        ],
    )
    .await;
    let enforced_at = endpoint("10.0.0.1", 14550);
    let enforced = manager
        .add_link(spec(enforced_at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let fake = net.link(&enforced_at);
    fake.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), None);
    assert!(matches!(
        phase_of(&manager, enforced),
        Some(LinkPhase::Opening { .. })
    ));
    fake.deliver(signed(11, 1, &heartbeat_message(), KEY, 1_000));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), Some(enforced));
    let verified_at = mark(&fake);
    let _arm = send(&manager, 11, TargetComponent::Autopilot, CommandLong::arm());
    settle_all().await;
    assert_eq!(
        command_longs_to(&fake, 11, verified_at).len(),
        1,
        "a verified FC clock holds nothing"
    );
    let sent_bytes = |fake: &FakeLink| -> Vec<Vec<u8>> {
        let sent = fake.io_log().into_iter().filter_map(|(_, io)| match io {
            Io::Sent(bytes) => Some(bytes),
            Io::Received => None,
        });
        sent.collect()
    };
    let before_heartbeat = sent_bytes(&fake).len();
    tokio::time::sleep(ops_link::HEARTBEAT_INTERVAL).await;
    settle_all().await;
    let since_verified = &sent_bytes(&fake)[verified_at..];
    assert!(since_verified.len() > before_heartbeat - verified_at);
    assert!(
        since_verified.iter().all(|bytes| signed_with(bytes, KEY)),
        "the command and the GCS HEARTBEAT that followed are signed with the vehicle's key"
    );

    // A vehicle that does not enforce and whose FC frames fail the check: its clock stays
    // unknown, so commands wait up to 5 s after the transport opened.
    let lax_at = endpoint("10.0.0.2", 14550);
    manager
        .add_link(spec(lax_at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let opened = now();
    settle_all().await;
    let lax = net.link(&lax_at);
    let foreign = signed(12, 1, &heartbeat_message(), [9; 32], 1_000);
    let pending = Err(SendError::LinkUnavailable(LinkUnavailable::SigningPending));
    for second in 0..=4u64 {
        run_until(opened + secs_u(second)).await;
        lax.deliver(foreign.clone());
        settle_all().await;
        assert!(route_link(&manager, sysid(12)).is_some());
        let held = manager
            .send_command(
                sysid(12),
                TargetComponent::Autopilot,
                CommandLong::arm().into(),
            )
            .await;
        assert_eq!(held, pending, "held at {second} s");
    }
    run_until(opened + SIGNING_PENDING - Duration::from_millis(1)).await;
    let held = manager
        .send_command(
            sysid(12),
            TargetComponent::Autopilot,
            CommandLong::arm().into(),
        )
        .await;
    assert_eq!(held, pending);
    run_until(opened + SIGNING_PENDING).await;
    lax.deliver(foreign);
    settle_all().await;
    let released_at = mark(&lax);
    let _arm = send(&manager, 12, TargetComponent::Autopilot, CommandLong::arm());
    settle_all().await;
    assert_eq!(
        command_longs_to(&lax, 12, released_at).len(),
        1,
        "sent once the 5 s wait is over"
    );
}

#[tokio::test(start_paused = true)]
async fn a25_discovered_switch_needs_15s_silence_3_beacons() {
    let net = FakeNet::default();
    let (beacons, beacon_rx) = mpsc::channel(16);
    let link_port = 14550;
    let manager = net.manager_with(Some(DiscoveryInput {
        beacons: beacon_rx,
        link_port: port(link_port),
    }));
    let beacon = |host: [u8; 4]| Beacon {
        sysid: sysid(11),
        host: IpAddr::from(host),
        signed: None,
    };
    let (old_host, new_host) = ([10, 0, 0, 1], [10, 0, 0, 2]);
    let endpoints = |manager: &LinkManager| -> Vec<LinkEndpoint> {
        manager
            .link_statuses()
            .into_iter()
            .map(|status| status.endpoint)
            .collect()
    };
    let old_endpoint = endpoint("10.0.0.1", link_port);
    let new_endpoint = endpoint("10.0.0.2", link_port);

    let start = now();
    let at = |second: u64| start + secs_u(second);
    for second in 0..2 {
        run_until(at(second)).await;
        beacons.send(beacon(old_host)).await.unwrap();
        settle_all().await;
        assert_eq!(
            endpoints(&manager),
            [],
            "a link opens only on 3 agreeing beacons"
        );
    }
    run_until(at(2)).await;
    beacons.send(beacon(old_host)).await.unwrap();
    settle_all().await;
    assert_eq!(endpoints(&manager), std::slice::from_ref(&old_endpoint));
    let statuses = manager.link_statuses();
    assert_eq!(statuses[0].origin, LinkOrigin::Discovered);

    // The old link hears the vehicle until 7 s.
    let old = net.link(&old_endpoint);
    for second in 2..=7u64 {
        run_until(at(second)).await;
        old.deliver(autopilot_heartbeat(11));
    }
    let script = [
        (8, new_host, "agreeing beacons alone do not move it"),
        (9, new_host, "agreeing beacons alone do not move it"),
        (10, new_host, "agreeing beacons alone do not move it"),
        (21, new_host, "14 s of silence is not enough"),
        (22, old_host, "the old address speaks again"),
        (23, new_host, "the count restarted"),
        (24, new_host, "the count restarted"),
    ];
    for (second, host, why) in script {
        run_until(at(second)).await;
        beacons.send(beacon(host)).await.unwrap();
        settle_all().await;
        assert_eq!(
            endpoints(&manager),
            std::slice::from_ref(&old_endpoint),
            "{why}"
        );
    }
    run_until(at(25)).await;
    beacons.send(beacon(new_host)).await.unwrap();
    settle_all().await;
    assert_eq!(
        endpoints(&manager),
        [new_endpoint],
        "15 s of silence and 3 agreeing beacons move the link"
    );
}

/// Spec A-25 as decided 2026-12-08: a sysid seen for the first time gets a discovered link only
/// after 3 consecutive beacons from one host. A beacon from another host restarts the run, and
/// beacons closer together than `BEACON_MIN_GAP` count once.
#[tokio::test(start_paused = true)]
async fn a25_first_add_needs_3_beacons() {
    let net = FakeNet::default();
    let (beacons, beacon_rx) = mpsc::channel(16);
    let manager = net.manager_with(Some(DiscoveryInput {
        beacons: beacon_rx,
        link_port: port(14550),
    }));
    let beacon = |host: [u8; 4]| Beacon {
        sysid: sysid(11),
        host: IpAddr::from(host),
        signed: None,
    };
    let (first, other) = ([10, 0, 0, 1], [10, 0, 0, 2]);
    let start = now();
    let script = [
        (0, first, "one beacon opens nothing"),
        (1, first, "two beacons open nothing"),
        (2, other, "another host restarts the run"),
        (3, first, "the run starts again at one"),
        (4, first, "two again"),
    ];
    for (second, host, why) in script {
        run_until(start + secs_u(second)).await;
        beacons.send(beacon(host)).await.unwrap();
        settle_all().await;
        assert!(manager.link_statuses().is_empty(), "{why}");
    }
    run_until(start + secs_u(4) + Duration::from_millis(200)).await;
    beacons.send(beacon(first)).await.unwrap();
    settle_all().await;
    assert!(
        manager.link_statuses().is_empty(),
        "a beacon 200 ms after the last counts once"
    );

    run_until(start + secs_u(5)).await;
    beacons.send(beacon(first)).await.unwrap();
    settle_all().await;
    let statuses = manager.link_statuses();
    assert_eq!(
        statuses.len(),
        1,
        "the third agreeing beacon opens the link"
    );
    assert_eq!(statuses[0].origin, LinkOrigin::Discovered);
    assert_eq!(statuses[0].endpoint, endpoint("10.0.0.1", 14550));
}

/// Every socket stays on loopback, so a test run never asks the OS firewall for an inbound rule.
/// The manager refuses a loopback beacon, which `beacons_from_unusable_addresses_open_nothing`
/// pins with synthetic sources; here the real beacon port must still report the source and send
/// nothing back.
#[tokio::test]
async fn a25_beacon_port_never_sends() {
    let loopback = IpAddr::from([127, 0, 0, 1]);
    let beacon_bind = std::net::UdpSocket::bind((loopback, 0))
        .unwrap()
        .local_addr()
        .unwrap();
    let (heard_tx, mut heard) = mpsc::channel(16);
    let _listener = listen_beacons(beacon_bind, heard_tx).await.unwrap();
    let (beacons, beacon_rx) = mpsc::channel(16);
    let manager = LinkManager::spawn(ManagerConfig {
        stream_rates: ops_link::StreamRates::DEFAULT,
        discovery: Some(DiscoveryInput {
            beacons: beacon_rx,
            link_port: port(14550),
        }),
        signing: Default::default(),
        signing_floors: Default::default(),
        signing_timestamps: std::sync::Arc::new(ops_link::MemorySigningTimestamps::default()),
    });

    let vehicle_beacon = UdpSocket::bind((loopback, 0)).await.unwrap();
    for _ in 0..5 {
        vehicle_beacon
            .send_to(&autopilot_heartbeat(11), beacon_bind)
            .await
            .unwrap();
        let beacon = tokio::time::timeout(Duration::from_secs(3), heard.recv())
            .await
            .expect("the beacon port reports the beacon")
            .unwrap();
        assert_eq!(
            beacon,
            Beacon {
                sysid: sysid(11),
                host: loopback,
                signed: None,
            }
        );
        beacons.send(beacon).await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
    }

    let mut buffer = [0u8; 512];
    let echoed =
        tokio::time::timeout(Duration::from_secs(2), vehicle_beacon.recv(&mut buffer)).await;
    assert!(echoed.is_err(), "nothing came back to the beacon's source");
    assert!(
        manager.link_statuses().is_empty(),
        "a loopback beacon opens no link"
    );
}

/// Spec A-25 as decided: a vehicle whose keys require signed beacons is discovered only by
/// beacons signed with its key, each newer than the last one accepted.
#[tokio::test(start_paused = true)]
async fn a25_signed_vehicle_unsigned_beacon_dropped() {
    let net = FakeNet::default();
    let (beacons, beacon_rx) = mpsc::channel(16);
    let manager = net.manager_with(Some(DiscoveryInput {
        beacons: beacon_rx,
        link_port: port(14550),
    }));
    let VehicleSigning::Keys(keys) = vehicle_keys(KEY, Some([8; 32]), true) else {
        unreachable!()
    };
    let keys = VehicleSigning::Keys(VehicleKeys {
        require_signed_beacon: true,
        ..keys
    });
    sign_vehicles(&manager, &[(11, keys)]).await;
    let host = IpAddr::from([10, 0, 0, 1]);
    let beacon_with = |bytes: Vec<u8>| {
        let parsed = Beacon::parse(&bytes, host);
        assert_eq!(parsed.len(), 1);
        parsed[0]
    };
    let signed_beacon = |key: [u8; 32], timestamp: u64| {
        beacon_with(signed(11, 1, &heartbeat_message(), key, timestamp))
    };
    let start = now();
    let mut second = 0;
    let mut deliver = async |beacon: Beacon| {
        run_until(start + secs_u(second)).await;
        second += 1;
        beacons.send(beacon).await.unwrap();
        tokio::time::sleep(ops_link::SIGNING_OBSERVATIONS_EVERY).await;
        settle_all().await;
    };
    let rejected = |manager: &LinkManager| {
        let seen = observed(manager, 11);
        (
            seen.beacon_rejected.map(|(why, _)| why),
            seen.counts.beacon_rejected,
        )
    };

    for _ in 0..4 {
        deliver(beacon_with(autopilot_heartbeat(11))).await;
    }
    assert!(
        manager.link_statuses().is_empty(),
        "unsigned beacons open nothing for a signed vehicle"
    );
    assert_eq!(rejected(&manager), (Some(BeaconRejection::Unsigned), 4));

    for timestamp in [1_000, 1_001] {
        deliver(signed_beacon(KEY, timestamp)).await;
    }
    for _ in 0..3 {
        deliver(signed_beacon(KEY, 1_001)).await;
    }
    assert!(
        manager.link_statuses().is_empty(),
        "a replayed beacon does not complete the run of three"
    );
    assert_eq!(rejected(&manager), (Some(BeaconRejection::Replay), 7));

    deliver(signed_beacon([9; 32], 2_000)).await;
    assert_eq!(rejected(&manager), (Some(BeaconRejection::BadSignature), 8));
    assert!(manager.link_statuses().is_empty());

    deliver(signed_beacon([8; 32], 1_002)).await;
    let statuses = manager.link_statuses();
    assert_eq!(statuses.len(), 1, "three good signed beacons open the link");
    assert_eq!(statuses[0].origin, LinkOrigin::Discovered);
    assert_eq!(statuses[0].endpoint, endpoint("10.0.0.1", 14550));
    assert_eq!(rejected(&manager).1, 8, "the good beacons were not counted");

    // The discovered link verifies the vehicle like any other link.
    let link = net.link(&statuses[0].endpoint);
    link.deliver(autopilot_heartbeat(11));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), None, "unsigned, enforced");
    link.deliver(signed(11, 1, &heartbeat_message(), KEY, 3_000));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid(11)), Some(statuses[0].id));
}
