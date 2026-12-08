//! Starts the realtime core: the link manager over the saved links.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{
    ArmedGuard, FleetSnapshot, Fresh, Profile, Stamp, Sysid, SystemClock, VehicleOrigin,
    VehicleSnapshot, VehicleStates,
};
use ops_link::{LinkBook, LinkManager, LinkStore, ManagerConfig, VehicleLinks};
use simi_store::Store;
use tokio::sync::watch;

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
        let states = Arc::new(LinkOnlyStates::follow(&manager));
        let guard = ArmedGuard::new(states, Arc::new(SystemClock));
        let book = LinkBook::open(manager.clone(), links, guard).await?;
        Ok(Ops {
            manager,
            book: Arc::new(book),
            udp_ports,
        })
    }
}

/// The vehicles as the link manager alone knows them: routes and identity, with armed state and
/// mode never observed. Appendix B treats each as armed state unknown until the vehicle actor
/// (G2-11) publishes telemetry and replaces this.
struct LinkOnlyStates {
    fleet: watch::Receiver<FleetSnapshot>,
}

impl LinkOnlyStates {
    fn follow(manager: &LinkManager) -> Self {
        let mut links = manager.vehicle_links();
        let (tx, fleet) = watch::channel(fleet_of(&links.borrow_and_update()));
        tokio::spawn(async move {
            while links.changed().await.is_ok() {
                let next = fleet_of(&links.borrow_and_update());
                if tx.send(next).is_err() {
                    return;
                }
            }
        });
        Self { fleet }
    }
}

fn fleet_of(links: &VehicleLinks) -> FleetSnapshot {
    let now = Stamp::now();
    let vehicles: BTreeMap<Sysid, Arc<VehicleSnapshot>> = links
        .iter()
        .map(|(sysid, link)| {
            let vehicle = VehicleSnapshot {
                sysid: *sysid,
                origin: VehicleOrigin::Real,
                profile: Profile::Unresolved,
                link: link.link,
                identity: link.identity.clone(),
                armed: Fresh::unknown(),
                mode: Fresh::unknown(),
                updated: now,
            };
            (*sysid, Arc::new(vehicle))
        })
        .collect();
    Arc::new(vehicles)
}

impl VehicleStates for LinkOnlyStates {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.clone()
    }
}
