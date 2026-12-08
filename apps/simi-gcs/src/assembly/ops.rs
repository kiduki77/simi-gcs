//! Starts the realtime core: the link manager over the saved links, the vehicle fleet that turns
//! their frames into vehicle state, and the recorder that keeps the fleet's events.

use std::sync::Arc;

use ops_api::{ArmedGuard, Sysid, SystemClock, VehicleStates};
use ops_link::{LinkBook, LinkManager, LinkStore, ManagerConfig, VehicleLinks, VehicleNamer};
use ops_records::{EventKind, GcsEvent, RecordOrigin, Recorder};
use ops_vehicle::fence::OnboardFences;
use ops_vehicle::{
    Commander, Delivery, FenceRegistry, Fleet, LinkView, LinkViews, VehicleEvent, VehicleEventKind,
};
use simi_store::Store;

use crate::config::PortRange;

/// Whether the registry has `sysid` as a sim vehicle, for the records.
pub type OriginOf = Arc<dyn Fn(Sysid) -> RecordOrigin + Send + Sync>;

/// Recorded events mark the vehicles the registry has as sim vehicles.
pub fn origins(registry: &fleet_registry::Registry) -> OriginOf {
    let registry = registry.clone();
    Arc::new(move |sysid| match registry.vehicles().get(&sysid) {
        Some(vehicle) if matches!(vehicle.origin, fleet_registry::RegistryOrigin::Sim { .. }) => {
            RecordOrigin::Sim
        }
        _ => RecordOrigin::Real,
    })
}

#[derive(Clone)]
pub struct Ops {
    pub manager: LinkManager,
    /// The fleet, the one source of vehicle state: the vehicle routes, the stream and the guard
    /// read it.
    pub vehicles: Arc<dyn VehicleStates>,
    /// The same fleet, for marking and forgetting sim vehicles.
    pub fleet: Fleet,
    /// Issues operator commands to the fleet's vehicles through the link manager.
    pub commander: Commander,
    /// Flush it before the store closes.
    pub recorder: Recorder,
    pub book: Arc<LinkBook>,
    /// Appendix B, over the fleet.
    pub guard: ArmedGuard,
    /// The geofence registry the fleet judges moves and breaches by.
    pub fences: FenceRegistry,
    /// Uploads, verifies and clears each vehicle's onboard fence.
    pub onboard: OnboardFences,
    /// UDP ports a listening link may bind: the ones the installer opens in the firewall.
    pub udp_ports: PortRange,
}

impl Ops {
    /// `store` must have `ops_link::MIGRATIONS`, `ops_records::MIGRATIONS` and
    /// `ops_vehicle::fence::MIGRATIONS` applied. Every saved link starts. `names` names vehicles in
    /// link and onboard fence confirmations; `origins` marks the recorded events of sim vehicles.
    pub async fn start(
        store: Store,
        udp_ports: PortRange,
        names: VehicleNamer,
        origins: OriginOf,
    ) -> Result<Ops, ops_link::BookError> {
        let recorder = Recorder::spawn(store.clone());
        let fences = FenceRegistry::open(store.clone());
        let links = LinkStore::new(store.clone());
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
            fences.subscribe(),
        );
        tokio::spawn(forward_events(fleet.clone(), recorder.clone(), origins));
        // The companion log download hook arrives with the fleet agent.
        let commander = Commander::new(
            fleet.clone(),
            Arc::new(manager.clone()),
            fences.subscribe(),
            None,
        );
        let vehicles: Arc<dyn VehicleStates> = Arc::new(fleet.clone());
        let guard = ArmedGuard::new(Arc::clone(&vehicles), Arc::new(SystemClock));
        let onboard = OnboardFences::new(
            Arc::new(manager.clone()),
            Arc::new(manager.clone()),
            Arc::clone(&vehicles),
            guard.clone(),
            Arc::new(SystemClock),
            fences.subscribe(),
            store,
            Arc::clone(&names),
        );
        let book = LinkBook::open(manager.clone(), links, guard.clone(), names).await?;
        Ok(Ops {
            manager,
            vehicles,
            fleet,
            commander,
            recorder,
            book: Arc::new(book),
            guard,
            fences,
            onboard,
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

async fn forward_events(fleet: Fleet, recorder: Recorder, origins: OriginOf) {
    let mut events = fleet.events();
    drop(fleet);
    while let Some(delivery) = events.recv().await {
        let VehicleEvent { sysid, at, kind } = match delivery {
            Delivery::Event(event) => event,
            Delivery::Missed(count) => {
                recorder.missed(count);
                continue;
            }
        };
        let kind = match kind {
            VehicleEventKind::ArmedChanged(armed) => EventKind::ArmedChanged(armed),
            VehicleEventKind::ModeChanged(mode) => EventKind::ModeChanged(mode),
            VehicleEventKind::SourceSwitched { to, reason } => {
                EventKind::SourceSwitched { to, reason }
            }
            VehicleEventKind::StatusChanged { from, to } => EventKind::StatusChanged { from, to },
            VehicleEventKind::GeofenceBreached(breach) => EventKind::GeofenceBreached(breach),
            VehicleEventKind::GeofenceCleared { fence, reason } => EventKind::GeofenceCleared {
                fence: fence.as_str().to_owned(),
                reason,
            },
            // Not a recorded event: the stream shows it and the snapshot keeps it.
            VehicleEventKind::GimbalPointing(_) => continue,
        };
        recorder.record(GcsEvent {
            at,
            sysid: Some(sysid),
            origin: origins(sysid),
            kind,
        });
    }
}
