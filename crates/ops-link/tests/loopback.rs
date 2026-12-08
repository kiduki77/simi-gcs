//! Link tasks over real loopback sockets, on the real clock.

mod support;

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::time::Duration;

use ops_api::{Host, LinkEndpoint, LinkPhase};
use ops_link::{EndpointConnector, LinkEvent, spawn_link};
use simi_mavlink::GCS_SYSTEM_ID;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavAutopilot, MavType};
use support::{LINK, attitude, autopilot_heartbeat, config, decode, frame, heartbeat_from};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

fn localhost() -> Host {
    Host::new("127.0.0.1").unwrap()
}

fn port(addr: SocketAddr) -> NonZeroU16 {
    NonZeroU16::new(addr.port()).unwrap()
}

/// A loopback port nothing listens on right now.
async fn free_udp_port() -> SocketAddr {
    let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    probe.local_addr().unwrap()
}

/// Waits for the vehicle's autopilot HEARTBEAT to come up as a live link, a heard vehicle and a
/// frame.
async fn expect_vehicle_up(rx: &mut mpsc::Receiver<LinkEvent>, sysid: u8) {
    let (mut alive, mut heard, mut frame) = (false, false, false);
    timeout(WAIT, async {
        while !(alive && heard && frame) {
            match rx.recv().await.expect("link task running") {
                LinkEvent::Phase {
                    phase: LinkPhase::Alive { .. },
                    ..
                } => alive = true,
                LinkEvent::VehicleHeard { sysid: s, .. } if s.get() == sysid => heard = true,
                LinkEvent::Frame(f) if f.header.system_id == u32::from(sysid) => {
                    assert_eq!(f.link, LINK);
                    frame = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("vehicle came up on the link");
}

fn is_gcs_heartbeat(bytes: &[u8]) -> bool {
    decode(bytes).iter().any(|(header, message)| {
        header.system_id == u32::from(GCS_SYSTEM_ID) && matches!(message, MavMessage::HEARTBEAT(_))
    })
}

#[tokio::test]
async fn tcp_client_link_exchanges_frames() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = LinkEndpoint::TcpClient {
        host: localhost(),
        port: port(listener.local_addr().unwrap()),
    };
    let (events, mut rx) = mpsc::channel(256);
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);

    let (mut vehicle, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    vehicle.write_all(&autopilot_heartbeat(1)).await.unwrap();
    expect_vehicle_up(&mut rx, 1).await;

    let mut received = Vec::new();
    timeout(WAIT, async {
        let mut buffer = [0; 1024];
        while !is_gcs_heartbeat(&received) {
            let len = vehicle.read(&mut buffer).await.unwrap();
            assert_ne!(len, 0, "link closed the connection");
            received.extend_from_slice(&buffer[..len]);
        }
    })
    .await
    .expect("GCS heartbeat reached the vehicle");
    link.close().await;
}

#[tokio::test]
async fn udp_listen_link_answers_every_peer() {
    let bind = free_udp_port().await;
    let (events, mut rx) = mpsc::channel(256);
    let endpoint = LinkEndpoint::UdpListen { bind };
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let second = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    first.send_to(&autopilot_heartbeat(11), bind).await.unwrap();
    expect_vehicle_up(&mut rx, 11).await;
    second
        .send_to(&autopilot_heartbeat(12), bind)
        .await
        .unwrap();
    expect_vehicle_up(&mut rx, 12).await;

    for vehicle in [&first, &second] {
        hears_gcs_heartbeat(vehicle).await;
    }
    link.close().await;
}

/// Reads datagrams for `window` and returns every target system they addressed.
async fn targets_heard(vehicle: &UdpSocket, window: Duration) -> Vec<u8> {
    let mut targets = Vec::new();
    let mut buffer = [0; 2048];
    let _ = timeout(window, async {
        loop {
            let len = vehicle.recv(&mut buffer).await.unwrap();
            for (_, message) in decode(&buffer[..len]) {
                if let Some(target) = simi_mavlink::mavlink::Message::target_system_id(&message) {
                    targets.push(target);
                }
            }
        }
    })
    .await;
    targets
}

#[tokio::test]
async fn udp_listen_link_sends_a_vehicle_frame_only_to_its_source() {
    let bind = free_udp_port().await;
    let (events, mut rx) = mpsc::channel(256);
    let endpoint = LinkEndpoint::UdpListen { bind };
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let second = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    first.send_to(&autopilot_heartbeat(11), bind).await.unwrap();
    expect_vehicle_up(&mut rx, 11).await;
    second
        .send_to(&autopilot_heartbeat(12), bind)
        .await
        .unwrap();
    expect_vehicle_up(&mut rx, 12).await;

    // Each vehicle was just asked for its streams.
    let window = Duration::from_millis(500);
    let (to_first, to_second) = tokio::join!(
        targets_heard(&first, window),
        targets_heard(&second, window)
    );
    assert!(
        to_first.contains(&11) && !to_first.contains(&12),
        "{to_first:?}"
    );
    assert!(
        to_second.contains(&12) && !to_second.contains(&11),
        "{to_second:?}"
    );
    link.close().await;
}

#[tokio::test]
async fn udp_client_link_survives_an_unreachable_peer() {
    // The link starts sending before anything listens, so its receives see ICMP port unreachable
    // errors. It must still pick the vehicle up when it appears.
    let remote = free_udp_port().await;
    let endpoint = LinkEndpoint::UdpClient {
        host: localhost(),
        port: port(remote),
    };
    let (events, mut rx) = mpsc::channel(256);
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(2_500)).await;

    let vehicle = UdpSocket::bind(remote).await.unwrap();
    let gcs = timeout(WAIT, async {
        let mut buffer = [0; 2048];
        loop {
            let (len, from) = vehicle.recv_from(&mut buffer).await.unwrap();
            if is_gcs_heartbeat(&buffer[..len]) {
                break from;
            }
        }
    })
    .await
    .expect("GCS heartbeat reached the vehicle");
    vehicle.send_to(&autopilot_heartbeat(4), gcs).await.unwrap();
    expect_vehicle_up(&mut rx, 4).await;
    link.close().await;
}

async fn hears_gcs_heartbeat(vehicle: &UdpSocket) {
    timeout(WAIT, async {
        let mut buffer = [0; 2048];
        loop {
            let len = vehicle.recv(&mut buffer).await.unwrap();
            if is_gcs_heartbeat(&buffer[..len]) {
                break;
            }
        }
    })
    .await
    .expect("GCS heartbeat reached the vehicle");
}

#[tokio::test]
async fn udp_listen_link_answers_only_autopilots() {
    let bind = free_udp_port().await;
    let (events, mut rx) = mpsc::channel(256);
    let endpoint = LinkEndpoint::UdpListen { bind };
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let stranger = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let another_gcs = frame(
        9,
        1,
        &heartbeat_from(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_GCS,
        ),
    );
    for bytes in [vec![0x42], attitude(9), another_gcs] {
        stranger.send_to(&bytes, bind).await.unwrap();
    }
    let vehicle = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    vehicle
        .send_to(&autopilot_heartbeat(11), bind)
        .await
        .unwrap();
    expect_vehicle_up(&mut rx, 11).await;
    hears_gcs_heartbeat(&vehicle).await;

    let mut buffer = [0; 2048];
    let heard = timeout(Duration::from_millis(2_500), stranger.recv(&mut buffer)).await;
    assert!(heard.is_err(), "the stranger heard nothing: {heard:?}");
    link.close().await;
}

/// Sends the link more than a one-slot event channel holds.
async fn fill_events(bind: SocketAddr) {
    let vehicle = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    for _ in 0..20 {
        vehicle
            .send_to(&autopilot_heartbeat(11), bind)
            .await
            .unwrap();
        vehicle.send_to(&attitude(11), bind).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn close_with_a_full_event_channel_frees_the_port() {
    let bind = free_udp_port().await;
    let (events, rx) = mpsc::channel(1);
    let endpoint = LinkEndpoint::UdpListen { bind };
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(200)).await;
    fill_events(bind).await;

    timeout(WAIT, link.close())
        .await
        .expect("close returned with the event channel full");
    UdpSocket::bind(bind).await.expect("the port is free again");
    drop(rx);
}

#[tokio::test]
async fn dropped_handle_with_a_full_event_channel_frees_the_port() {
    let bind = free_udp_port().await;
    let (events, rx) = mpsc::channel(1);
    let endpoint = LinkEndpoint::UdpListen { bind };
    let link = spawn_link(LINK, EndpointConnector::new(endpoint), config(), events);
    tokio::time::sleep(Duration::from_millis(200)).await;
    fill_events(bind).await;

    drop(link);
    timeout(WAIT, async {
        while UdpSocket::bind(bind).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the port is free again");
    drop(rx);
}
