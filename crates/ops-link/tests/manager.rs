//! The link manager's parameter exchanges and link administration, on fake links and tokio's
//! paused clock.

mod support;

use ops_api::{
    LinkAdminError, LinkControl, LinkRole, LinkState, LinkUnavailable, ParamError, ParamName,
    SendError, TargetComponent,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavMessage, MavParamType, MavResult};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, Firmware, GlobalPoint, ParamType, ParamValue,
};
use support::fleet::*;
use support::*;

async fn one_vehicle() -> (FakeNet, ops_link::LinkManager, FakeLink) {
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
    (net, manager, fake)
}

fn name(value: &str) -> ParamName {
    ParamName::new(value).unwrap()
}

#[tokio::test(start_paused = true)]
async fn write_echoing_another_value_is_rejected() {
    let (_net, manager, fake) = one_vehicle().await;
    let write = {
        let manager = manager.clone();
        tokio::spawn(async move {
            manager
                .write_param(sysid(11), name("RTL_ALT"), 1500.0, ParamType::Real32)
                .await
        })
    };
    settle_all().await;
    let sent = fake.sent();
    let set = sent.iter().find_map(|(_, _, message)| match message {
        MavMessage::PARAM_SET(set) => Some(set),
        _ => None,
    });
    let set = set.expect("PARAM_SET went out");
    assert_eq!(set.param_value, 1500.0);
    assert_eq!(set.param_type, MavParamType::MAV_PARAM_TYPE_REAL32);
    fake.deliver(param_value(11, "RTL_ALT", 1000.0, 7, 900));
    settle_all().await;
    assert_eq!(
        write.await.unwrap(),
        Err(ParamError::Rejected {
            echoed: ParamValue::Real(1000.0)
        })
    );
}

#[tokio::test(start_paused = true)]
async fn fetch_asks_again_for_missing_indexes() {
    let (_net, manager, fake) = one_vehicle().await;
    let fetch = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.fetch_params(sysid(11)).await })
    };
    settle_all().await;
    fake.deliver(param_value(11, "A", 1.0, 0, 3));
    fake.deliver(param_value(11, "C", 3.0, 2, 3));
    let asked_at = now();
    run_until(asked_at + std::time::Duration::from_secs(2)).await;
    let asked: Vec<i16> = fake
        .sent()
        .into_iter()
        .filter_map(|(_, _, message)| match message {
            MavMessage::PARAM_REQUEST_READ(read) => Some(read.param_index),
            _ => None,
        })
        .collect();
    assert_eq!(asked, [1], "only the missing index is asked for");
    fake.deliver(param_value(11, "B", 2.0, 1, 3));
    settle_all().await;
    let names: Vec<String> = fetch
        .await
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|reading| reading.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["A", "B", "C"]);
}

#[tokio::test(start_paused = true)]
async fn read_without_answer_fails_after_timeout() {
    let (_net, manager, _fake) = one_vehicle().await;
    let read = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.read_param(sysid(11), name("RTL_ALT")).await })
    };
    settle_all().await;
    run_until(now() + ops_link::PARAM_TIMEOUT).await;
    assert_eq!(read.await.unwrap(), Err(ParamError::NoResponse));
}

#[tokio::test(start_paused = true)]
async fn removed_link_takes_its_routes_and_frees_its_endpoint() {
    let (_net, manager, _fake) = one_vehicle().await;
    let statuses = manager.link_statuses();
    assert_eq!(statuses.len(), 1);
    let link = statuses[0].id;
    assert_eq!(statuses[0].vehicles, [sysid(11)]);
    let endpoint = statuses[0].endpoint.clone();
    let again = spec(endpoint.clone(), LinkRole::Secondary, None);
    assert_eq!(
        manager.add_link(again.clone()).await,
        Err(LinkAdminError::EndpointInUse { existing: link })
    );

    manager.remove_link(link).await.unwrap();
    settle_all().await;
    assert!(matches!(
        vehicle(&manager, sysid(11)).map(|vehicle| vehicle.link),
        Some(LinkState::Lost { .. })
    ));
    let refused = manager
        .send_command(
            sysid(11),
            TargetComponent::Autopilot,
            CommandLong::rtl().into(),
        )
        .await;
    assert_eq!(
        refused,
        Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute))
    );
    assert_eq!(
        manager.remove_link(link).await,
        Err(LinkAdminError::UnknownLink(link))
    );
    assert!(manager.add_link(again).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn frames_reach_subscribers_after_the_manager() {
    let (_net, manager, fake) = one_vehicle().await;
    let mut frames = manager.subscribe_frames();
    fake.deliver(attitude(11));
    settle_all().await;
    let frame = frames.try_recv().expect("a frame");
    assert_eq!(frame.header.system_id, 11);
    assert!(!frame.signed);
}

#[tokio::test(start_paused = true)]
async fn link_status_carries_the_radio_rssi() {
    use simi_mavlink::mavlink::dialects::ardupilotmega::RADIO_STATUS_DATA;

    let (_net, manager, fake) = one_vehicle().await;
    assert_eq!(manager.link_statuses()[0].radio, None);
    let radio = RADIO_STATUS_DATA {
        rxerrors: 0,
        fixed: 0,
        rssi: 180,
        remrssi: 255,
        txbuf: 100,
        noise: 40,
        remnoise: 38,
    };
    fake.deliver(from(51, 68, &MavMessage::RADIO_STATUS(radio)));
    settle_all().await;
    let status = manager.link_statuses()[0]
        .radio
        .expect("RADIO_STATUS shows");
    assert_eq!(status.rssi, Some(180));
    assert_eq!(status.remote_rssi, None, "255 means unknown");
    assert_eq!((status.noise, status.remote_noise), (Some(40), Some(38)));
}

#[tokio::test(start_paused = true)]
async fn a_command_int_goes_out_whole_and_its_ack_answers_it() {
    let (_net, manager, fake) = one_vehicle().await;
    let at = GlobalPoint::from_degrees(34.6112345, 127.2054321).unwrap();
    let alt = CommandAltitude::above_home(Firmware::ArduPilot, 25.0, None).unwrap();
    let send = {
        let manager = manager.clone();
        tokio::spawn(async move {
            manager
                .send_command(
                    sysid(11),
                    TargetComponent::Autopilot,
                    CommandInt::reposition(at, alt).into(),
                )
                .await
        })
    };
    settle_all().await;
    let sent: Vec<_> = fake
        .sent()
        .into_iter()
        .filter_map(|(_, _, message)| match message {
            MavMessage::COMMAND_INT(int) => Some(int),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].x, sent[0].y, sent[0].z, sent[0].target_system),
        (346_112_345, 1_272_054_321, 25.0, 11)
    );
    fake.deliver(command_ack(
        11,
        1,
        MavCmd::MAV_CMD_DO_REPOSITION,
        MavResult::MAV_RESULT_ACCEPTED,
        (255, 0),
    ));
    settle_all().await;
    assert_eq!(send.await.unwrap(), Ok(()));
}
