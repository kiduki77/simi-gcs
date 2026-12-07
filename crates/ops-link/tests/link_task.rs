//! What a link task sends and reports, on tokio's paused clock with a fake transport.

mod support;

use std::time::Duration;

use ops_link::{GCS_COMPONENT_ID, GCS_SYSTEM_ID, LinkEvent};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    COMMAND_LONG_DATA, MavAutopilot, MavCmd, MavMessage, MavType,
};
use support::*;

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
async fn streams_requested_on_first_heartbeat_then_every_30s() {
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
            (Duration::from_secs(60), Some(4)),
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
    while rx.recv().await.is_some() {}
}
