//! Opens one TCP client link through the link manager, waits for routes, and sends every routed
//! vehicle a harmless REQUEST_MESSAGE for AUTOPILOT_VERSION.
//!
//!     cargo run -p ops-link --example manager_probe -- 127.0.0.1 5762 15

use std::num::NonZeroU16;
use std::time::Duration;

use ops_api::{
    Host, LinkControl, LinkEndpoint, LinkOrigin, LinkRole, LinkSpec, LinkState, TargetComponent,
};
use ops_link::{LinkManager, ManagerConfig, StreamRates};
use simi_mavlink::CommandLong;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;

const AUTOPILOT_VERSION_ID: u32 = 148;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let host = Host::new(&args.next().unwrap_or_else(|| "127.0.0.1".into())).expect("host");
    let port: NonZeroU16 = args
        .next()
        .as_deref()
        .unwrap_or("5762")
        .parse()
        .expect("port");
    let seconds: u64 = args
        .next()
        .as_deref()
        .unwrap_or("15")
        .parse()
        .expect("seconds");

    let manager = LinkManager::spawn(ManagerConfig {
        stream_rates: StreamRates::DEFAULT,
        discovery: None,
        signing: Default::default(),
        signing_floors: Default::default(),
        signing_timestamps: std::sync::Arc::new(ops_link::MemorySigningTimestamps::default()),
    });
    let mut frames = manager.subscribe_frames();
    let printer = tokio::spawn(async move {
        while let Ok(frame) = frames.recv().await {
            if let MavMessage::AUTOPILOT_VERSION(version) = &frame.message {
                println!(
                    "AUTOPILOT_VERSION sys {} uid {:#x} uid2 {:02x?}",
                    frame.header.system_id, version.uid, version.uid2
                );
            }
        }
    });

    let link = manager
        .add_link(LinkSpec {
            endpoint: LinkEndpoint::TcpClient { host, port },
            role: LinkRole::Primary,
            origin: LinkOrigin::Manual,
        })
        .await
        .expect("link added");
    println!("link {link:?} added");
    tokio::time::sleep(Duration::from_secs(seconds)).await;

    let vehicles = manager.vehicle_links().borrow().clone();
    for (sysid, vehicle) in vehicles.iter() {
        match &vehicle.link {
            LinkState::Alive { route, .. } => println!(
                "route sys {} via {:?} priority {:?} signed {} identity {:?}",
                sysid.get(),
                route.link,
                route.priority,
                route.signed,
                vehicle.identity
            ),
            other => println!("sys {} {other:?}", sysid.get()),
        }
    }
    for sysid in vehicles.keys() {
        let result = manager
            .send_command(
                *sysid,
                TargetComponent::Autopilot,
                CommandLong::request_message(AUTOPILOT_VERSION_ID).into(),
            )
            .await;
        println!("REQUEST_MESSAGE sys {} -> {result:?}", sysid.get());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    printer.abort();
    for status in manager.link_statuses() {
        println!("status {status:?}");
    }
}
