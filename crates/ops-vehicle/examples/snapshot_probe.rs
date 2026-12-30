//! Runs the link manager and the vehicle fleet against one TCP endpoint and prints every
//! vehicle's snapshot once a second, for the SITL scenario that compares it with the observer.
//!
//!     cargo run -p ops-vehicle --example snapshot_probe -- 127.0.0.1 5760 30

use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use ops_api::{
    Freshness, Host, LinkControl, LinkEndpoint, LinkOrigin, LinkRole, LinkSpec, VehicleStates,
};
use ops_link::{LinkManager, ManagerConfig, MemorySigningTimestamps, StreamRates, VehicleLinks};
use ops_vehicle::{Fleet, LinkView, LinkViews};

fn views(links: &VehicleLinks) -> LinkViews {
    links
        .iter()
        .map(|(sysid, vehicle)| {
            let view = LinkView {
                link: vehicle.link,
                identity: vehicle.identity.clone(),
                sim: vehicle.sim,
                sole_boards: vehicle.sole_boards.clone(),
            };
            (*sysid, view)
        })
        .collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let host = Host::new(&args.next().unwrap_or_else(|| "127.0.0.1".into())).expect("host");
    let port: NonZeroU16 = args
        .next()
        .as_deref()
        .unwrap_or("5760")
        .parse()
        .expect("port");
    let seconds: u64 = args
        .next()
        .as_deref()
        .unwrap_or("30")
        .parse()
        .expect("seconds");

    let manager = LinkManager::spawn(ManagerConfig {
        stream_rates: StreamRates::DEFAULT,
        discovery: None,
        signing: Default::default(),
        signing_floors: Default::default(),
        signing_timestamps: Arc::new(MemorySigningTimestamps::default()),
    });
    // No registry: the probe shows telemetry only, and every fenced move reads geofence_unknown.
    let (_fences, no_fences) = tokio::sync::watch::channel(ops_vehicle::Fences::NotLoaded);
    let fleet = Fleet::spawn(
        manager.subscribe_frames(),
        manager.vehicle_links(),
        views,
        no_fences,
    );
    manager
        .add_link(LinkSpec {
            endpoint: LinkEndpoint::TcpClient { host, port },
            role: LinkRole::Primary,
            origin: LinkOrigin::Manual,
        })
        .await
        .expect("link added");

    let end = Instant::now() + Duration::from_secs(seconds);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    while Instant::now() < end {
        tick.tick().await;
        let snapshots = fleet.subscribe().borrow().clone();
        for vehicle in snapshots.values() {
            let now = tokio::time::Instant::now().into_std();
            let (Some(position), Some(altitude)) =
                (vehicle.position.value(), vehicle.altitude.value())
            else {
                println!(
                    "snapshot sys={} status={:?} no-position",
                    vehicle.sysid.get(),
                    vehicle.status
                );
                continue;
            };
            let at = vehicle.position.at().expect("observed");
            let fresh = matches!(vehicle.position.as_of(now), Freshness::Fresh { .. });
            let at_ms = at
                .wall
                .duration_since(UNIX_EPOCH)
                .expect("after 1970")
                .as_millis();
            println!(
                "snapshot sys={} status={:?} armed={:?} lat={:.7} lon={:.7} rel_alt={:.3} at_unix_ms={at_ms} fresh={fresh} identity={:?}",
                vehicle.sysid.get(),
                vehicle.status,
                vehicle.armed.value().map(|(armed, _)| *armed),
                position.lat_deg,
                position.lon_deg,
                altitude.above_home_m,
                vehicle.identity,
            );
        }
    }
}
