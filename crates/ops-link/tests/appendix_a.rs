//! Spec appendix A rules owned by `ops-link`. Time is tokio's paused clock, so every deadline is
//! exact.

mod support;

use std::time::Duration;

use ops_api::LinkPhase;
use ops_link::LinkEvent;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavAutopilot, MavMessage, MavType};
use support::*;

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
