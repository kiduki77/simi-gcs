//! What a link task sends and reports, on tokio's paused clock with a fake transport.

mod support;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ops_api::LinkPhase;
use ops_link::{LinkEvent, spawn_link};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    COMMAND_LONG_DATA, MavAutopilot, MavCmd, MavMessage, MavType,
};
use simi_mavlink::{GCS_COMPONENT_ID, GCS_SYSTEM_ID};
use support::*;
use tokio::sync::mpsc;

#[tokio::test(start_paused = true)]
async fn gcs_heartbeat_every_second_from_gcs_identity() {
    let fake = FakeLink::default();
    let start = now();
    let (_link, _rx) = spawn(&fake);
    run_until(start + secs(5.5)).await;

    let heartbeats: Vec<_> = fake
        .sent()
        .into_iter()
        .filter_map(|(at, header, message)| match message {
            MavMessage::HEARTBEAT(hb) => Some((at - start, header, hb)),
            _ => None,
        })
        .collect();
    let times: Vec<_> = heartbeats.iter().map(|(at, ..)| *at).collect();
    assert_eq!(times, (0..=5).map(Duration::from_secs).collect::<Vec<_>>());
    for (_, header, hb) in &heartbeats {
        assert_eq!(
            (header.system_id, header.component_id),
            (u32::from(GCS_SYSTEM_ID), GCS_COMPONENT_ID)
        );
        assert_eq!(hb.mavtype, MavType::MAV_TYPE_GCS);
        assert_eq!(hb.autopilot, MavAutopilot::MAV_AUTOPILOT_INVALID);
    }
    let sequences: Vec<_> = heartbeats.iter().map(|(_, h, _)| h.sequence).collect();
    assert_eq!(sequences, [0, 1, 2, 3, 4, 5]);
}

fn interval_requests(message: &MavMessage) -> Option<(MavCmd, u32)> {
    match message {
        MavMessage::COMMAND_LONG(COMMAND_LONG_DATA {
            command,
            param1,
            target_system: 5,
            target_component: 1,
            ..
        }) => Some((*command, *param1 as u32)),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn streams_requested_on_first_heartbeat_on_rate_change_and_every_30s() {
    let fake = FakeLink::default();
    let start = now();
    let (link, mut rx) = spawn(&fake);
    let control = &link;

    script(&fake, &mut rx, Duration::from_secs(61), |offset| {
        if offset == Duration::from_secs(31) {
            control.set_stream_rate(rate(4));
        }
        match whole_second(offset) {
            Some(_) => vec![autopilot_heartbeat(5)],
            None => Vec::new(),
        }
    })
    .await;

    let sent = fake.sent();
    let requests: Vec<_> = sent
        .iter()
        .filter(|(_, _, m)| is_stream_request_to(m, 5))
        .map(|(at, _, m)| (*at - start, requested_rate(m)))
        .collect();
    assert_eq!(
        requests,
        [
            (Duration::ZERO, Some(10)),
            (Duration::from_secs(30), Some(10)),
            (Duration::from_secs(31), Some(4)),
            (Duration::from_secs(61), Some(4)),
        ]
    );

    let first_round: Vec<_> = sent
        .iter()
        .filter(|(at, _, _)| *at == start)
        .filter_map(|(_, _, m)| interval_requests(m))
        .collect();
    assert_eq!(
        first_round,
        [
            (MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL, 242),
            (MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL, 2),
            (MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL, 112),
            (capabilities_request(), 1),
        ],
        "HOME_POSITION, SYSTEM_TIME, CAMERA_TRIGGER, then AUTOPILOT_VERSION"
    );
}

#[expect(
    deprecated,
    reason = "both firmwares answer REQUEST_AUTOPILOT_CAPABILITIES"
)]
fn capabilities_request() -> MavCmd {
    MavCmd::MAV_CMD_REQUEST_AUTOPILOT_CAPABILITIES
}

#[tokio::test(start_paused = true)]
async fn frames_go_up_after_the_events_they_cause() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);
    let timeline = script(&fake, &mut rx, Duration::ZERO, |_| {
        vec![autopilot_heartbeat(3), attitude(3)]
    })
    .await;

    let kinds: Vec<_> = timeline
        .iter()
        .map(|(_, event)| match event {
            LinkEvent::Phase { .. } => "phase",
            LinkEvent::VehicleHeard { .. } => "heard",
            LinkEvent::VehicleExpired { .. } => "expired",
            LinkEvent::Signing { .. } | LinkEvent::Keys { .. } => "signing",
            LinkEvent::Frame(frame) => match frame.message {
                MavMessage::HEARTBEAT(_) => "heartbeat",
                _ => "frame",
            },
        })
        .collect();
    assert_eq!(kinds, ["phase", "phase", "heard", "heartbeat", "frame"]);
    let LinkEvent::Frame(frame) = &timeline[3].1 else {
        unreachable!()
    };
    assert_eq!(frame.link, LINK);
    assert_eq!(frame.header.system_id, 3);
}

#[tokio::test(start_paused = true)]
async fn queued_message_goes_out_with_gcs_header() {
    let fake = FakeLink::default();
    let start = now();
    let (link, _rx) = spawn(&fake);
    run_until(start + secs(0.1)).await;

    let command = MavMessage::COMMAND_LONG(COMMAND_LONG_DATA {
        command: MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        target_system: 3,
        target_component: 1,
        ..COMMAND_LONG_DATA::DEFAULT
    });
    link.send(command.clone()).unwrap();
    settle().await;

    let sent = fake.sent();
    let (_, header, message) = sent.last().unwrap();
    assert_eq!(message, &command);
    assert_eq!(header.system_id, u32::from(GCS_SYSTEM_ID));
}

#[tokio::test(start_paused = true)]
async fn dead_link_gets_a_fresh_transport_every_15s_of_silence() {
    let fake = FakeLink::default();
    let start = now();
    let (_link, _rx) = spawn(&fake);
    run_until(start + secs(14.9)).await;
    assert_eq!(fake.connects(), 1);
    run_until(start + secs(15.0)).await;
    assert_eq!(fake.connects(), 2, "reopened when declared dead");
    run_until(start + secs(30.0)).await;
    assert_eq!(fake.connects(), 3, "reopened after 15 s more silence");
}

#[tokio::test(start_paused = true)]
async fn close_stops_the_task() {
    let fake = FakeLink::default();
    let (link, mut rx) = spawn(&fake);
    settle().await;
    link.close().await;
    assert!(!fake.in_use(), "transport and connector released");
    within(async { while rx.recv().await.is_some() {} }).await;
}

#[tokio::test(start_paused = true)]
async fn close_returns_at_once_while_a_send_is_stuck() {
    let fake = FakeLink::default();
    fake.hang_sends();
    let (link, _rx) = spawn(&fake);
    settle().await;
    assert_eq!(fake.sent().len(), 1, "the first GCS HEARTBEAT is stuck");

    tokio::time::timeout(Duration::from_millis(100), link.close())
        .await
        .expect("close did not wait out the stuck send");
    assert!(!fake.in_use(), "transport and connector released");
}

#[tokio::test(start_paused = true)]
async fn dropped_handle_stops_the_task() {
    let fake = FakeLink::default();
    fake.hang_sends();
    let (link, _rx) = spawn(&fake);
    settle().await;
    drop(link);
    settle().await;
    assert!(!fake.in_use(), "transport and connector released");
}

fn gcs_heartbeat_times(fake: &FakeLink, start: Instant) -> Vec<Duration> {
    fake.sent()
        .into_iter()
        .filter(|(_, _, m)| matches!(m, MavMessage::HEARTBEAT(_)))
        .map(|(at, ..)| at - start)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn stalled_manager_never_stalls_the_link() {
    let fake = FakeLink::default();
    let start = now();
    let (events, mut rx) = mpsc::channel(4);
    let link = spawn_link(LINK, fake.clone(), config(), events);

    // The autopilot beats 0..=9 s with telemetry every 100 ms. Nobody reads an event until 60 s.
    for tenth in 0..=600 {
        run_until(start + Duration::from_millis(tenth * 100)).await;
        if tenth % 10 == 0 && tenth <= 90 {
            fake.deliver(autopilot_heartbeat(1));
        }
        fake.deliver(attitude(1));
    }

    assert_eq!(
        gcs_heartbeat_times(&fake, start),
        (0..=60).map(Duration::from_secs).collect::<Vec<_>>(),
        "the GCS HEARTBEAT kept 1 Hz"
    );
    assert!(
        link.dropped_frames() > 0,
        "frames that found no room were counted"
    );

    let events = within(drain_all(&mut rx)).await;
    let deaths: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            LinkEvent::Phase {
                phase: LinkPhase::Dead { since },
                ..
            } => Some(since.mono - start),
            _ => None,
        })
        .collect();
    assert_eq!(
        deaths,
        [Duration::from_secs(14)],
        "one death, stamped 5 s after the last HEARTBEAT"
    );
    let expired: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            LinkEvent::VehicleExpired { last_heartbeat, .. } => Some(last_heartbeat.mono - start),
            _ => None,
        })
        .collect();
    assert_eq!(expired, [Duration::from_secs(9)]);
    assert!(matches!(
        events.last(),
        Some(LinkEvent::Phase {
            phase: LinkPhase::Dead { .. },
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn inbound_flood_cannot_delay_the_gcs_heartbeat() {
    // A chunk falls due at every whole second, the same instant as each GCS HEARTBEAT.
    let fake = FakeLink::flooding(Duration::from_millis(10), autopilot_heartbeat(1));
    let start = now();
    let (_link, mut rx) = spawn(&fake);
    for second in 1..=20 {
        run_until(start + Duration::from_secs(second)).await;
        drain(&mut rx);
    }

    assert_eq!(
        gcs_heartbeat_times(&fake, start),
        (0..=20).map(Duration::from_secs).collect::<Vec<_>>()
    );
    let log = fake.io_log();
    for (index, (at, io)) in log.iter().enumerate() {
        if matches!(io, Io::Sent(bytes) if decode(bytes).iter().any(|(_, m)| matches!(m, MavMessage::HEARTBEAT(_))))
        {
            let read_first = log[..index]
                .iter()
                .any(|(read_at, io)| read_at == at && matches!(io, Io::Received));
            assert!(
                !read_first,
                "HEARTBEAT at {:?} waited for input due at the same time",
                *at - start
            );
        }
    }
}

fn deaths(events: &[LinkEvent]) -> Vec<Instant> {
    events
        .iter()
        .filter_map(|event| match event {
            LinkEvent::Phase {
                phase: LinkPhase::Dead { since },
                ..
            } => Some(since.mono),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn input_waiting_at_a_deadline_counts_before_death() {
    // The autopilot HEARTBEAT arrives every 5 s, each one on the instant the last one expires.
    let fake = FakeLink::flooding(Duration::from_secs(5), autopilot_heartbeat(1));
    let start = now();
    let (_link, mut rx) = spawn(&fake);
    let mut events = Vec::new();
    for second in 1..=31 {
        run_until(start + Duration::from_secs(second)).await;
        events.extend(drain(&mut rx));
    }

    assert_eq!(deaths(&events), []);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, LinkEvent::VehicleExpired { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn death_is_stamped_at_its_deadline_when_noticed_late() {
    let fake = FakeLink::default();
    let start = now();
    let (_link, mut rx) = spawn(&fake);
    run_until(start + secs(0.5)).await;
    fake.deliver(autopilot_heartbeat(1));
    // The GCS HEARTBEAT at 5 s sticks until 6 s, past the 5.5 s deadline.
    run_until(start + secs(4.9)).await;
    fake.hang_sends();
    run_until(start + secs(7.0)).await;

    assert_eq!(deaths(&drain(&mut rx)), [start + secs(5.5)]);
}

#[tokio::test(start_paused = true)]
async fn stuck_send_reopens_one_delay_after_giving_up() {
    let fake = FakeLink::default();
    fake.hang_sends();
    let start = now();
    let (_link, _rx) = spawn(&fake);
    // The first GCS HEARTBEAT sticks at 0 s, the task gives up at 1 s and reopens 1 s later.
    run_until(start + secs(1.9)).await;
    assert_eq!(fake.connects(), 1);
    run_until(start + secs(2.0)).await;
    assert_eq!(fake.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn each_datagram_parses_on_its_own() {
    let fake = FakeLink::default();
    let (_link, mut rx) = spawn(&fake);
    settle().await;
    let stranger = SocketAddr::from(([127, 0, 0, 1], 9001));
    let vehicle = SocketAddr::from(([127, 0, 0, 1], 9002));
    // A MAVLink 2 header that announces a 255-byte payload would swallow the next frame in a
    // stream.
    let cut_off = vec![0xFD, 0xFF, 0, 0, 0, 9, 1, 0, 0, 0];
    fake.deliver_datagram(cut_off, stranger);
    fake.deliver_datagram(autopilot_heartbeat(12), vehicle);
    settle().await;

    assert!(
        drain(&mut rx)
            .iter()
            .any(|e| matches!(e, LinkEvent::VehicleHeard { sysid, .. } if sysid.get() == 12)),
        "the vehicle's first HEARTBEAT counted"
    );
}
