//! Starts the realtime core: the link manager over the saved links, and the vehicle fleet that
//! turns their frames into vehicle state.

use std::sync::Arc;

use ops_api::{ArmedGuard, SystemClock};
use ops_link::{LinkBook, LinkManager, LinkStore, ManagerConfig, VehicleLinks};
use ops_vehicle::{Fleet, LinkView, LinkViews};
use simi_store::Store;

use crate::config::PortRange;

#[derive(Clone)]
pub struct Ops {
    pub manager: LinkManager,
    pub book: Arc<LinkBook>,
    /// UDP ports a listening link may bind: the ones the installer opens in the firewall.
    pub udp_ports: PortRange,
}

impl Ops {
    /// `store` must have `ops_link::MIGRATIONS` applied. Every saved link starts.
    pub async fn start(store: Store, udp_ports: PortRange) -> Result<Ops, ops_link::BookError> {
        let links = LinkStore::new(store);
        let manager = LinkManager::spawn(ManagerConfig {
            stream_rates: links.stream_rates().await?,
            // Off by default (spec A-25); a setting turns it on later.
            discovery: None,
            signing_timestamps: Arc::new(links.clone()),
        });
        let fleet = Fleet::spawn(
            manager.subscribe_frames(),
            manager.vehicle_links(),
            link_views,
        );
        // The guard holds the only fleet handle, which keeps the fleet running.
        let guard = ArmedGuard::new(Arc::new(fleet), Arc::new(SystemClock));
        let book = LinkBook::open(manager.clone(), links, guard).await?;
        Ok(Ops {
            manager,
            book: Arc::new(book),
            udp_ports,
        })
    }
}

fn link_views(links: &VehicleLinks) -> LinkViews {
    links
        .iter()
        .map(|(sysid, vehicle)| {
            let view = LinkView {
                link: vehicle.link,
                identity: vehicle.identity.clone(),
            };
            (*sysid, view)
        })
        .collect()
}
