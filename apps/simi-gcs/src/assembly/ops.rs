//! Starts the realtime core: the link manager over the saved links, the vehicle fleet that turns
//! their frames into vehicle state, the recorder that keeps the fleet's events, and the alerts and
//! readiness judged from the fleet.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::{Arc, OnceLock};

use ops_api::{
    AglLimit, AltitudeLimit, ArmedGuard, LimitUnreadable, LinkControl, LinkId, SafetyVerify,
    SigningFloors, SigningObservations, SigningTable, Sysid, SystemClock, UnverifiedCause,
    VehicleOrigin, VehicleStates, VerifyReuse, VersionedKey,
};
use ops_link::{
    DiscoveryInput, LinkBook, LinkManager, LinkStore, ManagerConfig, VehicleLinks, VehicleNamer,
};
use ops_mission::safety::VehicleTurns;
use ops_records::{EventKind, GcsEvent, RecordOrigin, Recorder};
use ops_vehicle::fence::OnboardFences;
use ops_vehicle::readiness::Sources;
use ops_vehicle::{
    AlertKind, AlertPort, Alerts, Commander, Condition, Delivery, FenceRegistry, Fleet, LinkView,
    LinkViews, LogYield, ReadinessJudge, Thresholds, VehicleEvent, VehicleEventKind,
};
use simi_http::BoxFuture;
use simi_store::Store;
use tokio::sync::{mpsc, watch};

use super::platform::settings::{SectionSettings, Settings, SettingsSection};
use super::safety::safety_links;
use crate::config::{DISCOVERED_LINK_PORT, GcsConfig, PortRange};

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
    /// Every standing vehicle alert.
    pub alerts: Alerts,
    /// Each vehicle's pre-flight checks.
    pub readiness: ReadinessJudge,
    /// UDP ports a listening link may bind: the ones the installer opens in the firewall.
    pub udp_ports: PortRange,
    /// Signing's standing alerts join the list once `fleet-config` opens its signing.
    pub signings: Arc<OnceLock<fleet_config::VehicleSignings>>,
    /// Each vehicle's one turn for safety previews, pushes, start checks and readiness reads.
    pub turns: VehicleTurns,
    /// The mission start check the commander asks, bound once the safety routes are assembled.
    pub verify: Arc<OnceLock<Arc<dyn SafetyVerify>>>,
    /// The link safety work reads on while it holds the vehicle's turn.
    pub safety_link: Arc<dyn LinkControl>,
    /// The A-23 arm hook the commander asks, bound once the fleet agent exists.
    pub log_yield: Arc<OnceLock<Arc<dyn LogYield>>>,
}

/// What signing the links start under, read before any link opens so none runs unenforced.
#[derive(Debug, Default)]
pub struct SigningStart {
    pub table: SigningTable,
    /// Read with [`LinkStore::load_signing_floors`].
    pub floors: SigningFloors,
}

/// Spec A-25: beacon discovery runs only when `config` turns it on, listening on `ip` and
/// `config.beacon_port`. The GCS passes the unspecified address, so beacons from any adapter
/// count; the beacon socket never sends.
pub async fn vehicle_discovery(
    config: &GcsConfig,
    ip: IpAddr,
) -> io::Result<Option<DiscoveryInput>> {
    if !config.vehicle_discovery {
        return Ok(None);
    }
    let (beacons, received) = mpsc::channel(64);
    ops_link::listen_beacons(SocketAddr::new(ip, config.beacon_port), beacons).await?;
    Ok(Some(DiscoveryInput {
        beacons: received,
        link_port: NonZeroU16::new(DISCOVERED_LINK_PORT).expect("the link port is not 0"),
    }))
}

impl Ops {
    /// `store` must have `ops_link::MIGRATIONS`, `ops_records::MIGRATIONS` and
    /// `ops_vehicle::fence::MIGRATIONS` applied. Every saved link starts. `names` names vehicles in
    /// link and onboard fence confirmations. `discovery` comes from [`vehicle_discovery`].
    pub async fn start(
        store: Store,
        udp_ports: PortRange,
        names: VehicleNamer,
        signing: SigningStart,
        discovery: Option<DiscoveryInput>,
    ) -> Result<Ops, ops_link::BookError> {
        let recorder = Recorder::spawn(store.clone());
        let fences = FenceRegistry::open(store.clone());
        let links = LinkStore::new(store.clone());
        let manager = LinkManager::spawn(ManagerConfig {
            stream_rates: links.stream_rates().await?,
            discovery,
            signing: signing.table,
            signing_floors: signing.floors,
            signing_timestamps: Arc::new(links.clone()),
        });
        let fleet = Fleet::spawn(
            manager.subscribe_frames(),
            manager.vehicle_links(),
            link_views,
            fences.subscribe(),
        );
        tokio::spawn(forward_events(fleet.clone(), recorder.clone()));
        let turns = VehicleTurns::new();
        let verify = Arc::new(OnceLock::new());
        // The companion log download hook arrives with the fleet agent.
        let log_yield = Arc::new(OnceLock::new());
        let commander = Commander::new(
            fleet.clone(),
            Arc::new(manager.clone()),
            fences.subscribe(),
            Some(Arc::new(LateLogYield(Arc::clone(&log_yield)))),
            Arc::new(LateVerify(Arc::clone(&verify))),
            Arc::new(SettingsAltitudeLimit::new(Settings::new(store.clone()))),
            Arc::new(manager.clone()),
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
        let signings = Arc::new(OnceLock::new());
        let signing_alerts = SigningAlerts {
            manager: manager.clone(),
            signings: Arc::clone(&signings),
        };
        let alerts = Alerts::spawn(
            vehicles.as_ref(),
            vec![Arc::new(signing_alerts)],
            Arc::new(SystemClock),
        );
        let safety = safety_links(Arc::new(manager.clone()), turns.clone());
        let readiness = ReadinessJudge::spawn(Sources {
            states: Arc::clone(&vehicles),
            link: safety.readiness,
            onboard: onboard.clone(),
            fences: fences.subscribe(),
            ports: Vec::new(),
            clock: Arc::new(SystemClock),
            thresholds: Thresholds::default(),
        });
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
            alerts,
            readiness,
            udp_ports,
            signings,
            turns,
            verify,
            safety_link: safety.safety,
            log_yield,
        })
    }
}

/// The mission entry check, bound once `ops-mission`'s safety verification is assembled. Before
/// that, which is only the moment the server starts, every check is a passing refusal.
struct LateVerify(Arc<OnceLock<Arc<dyn SafetyVerify>>>);

impl SafetyVerify for LateVerify {
    fn verify(
        &self,
        sysid: Sysid,
        reuse: VerifyReuse,
    ) -> BoxFuture<'_, Result<(), UnverifiedCause>> {
        match self.0.get() {
            Some(verify) => verify.verify(sysid, reuse),
            None => Box::pin(async { Err(UnverifiedCause::Unreadable { name: None }) }),
        }
    }
}

fn link_views(links: &VehicleLinks) -> LinkViews {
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

/// Records the fleet's events, each marked with the origin its vehicle showed when it happened.
async fn forward_events(fleet: Fleet, recorder: Recorder) {
    let mut events = fleet.events();
    let snapshots = fleet.subscribe();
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
            origin: match snapshots
                .borrow()
                .get(&sysid)
                .map(|vehicle| &vehicle.origin)
            {
                Some(VehicleOrigin::Sim { .. }) => RecordOrigin::Sim,
                Some(VehicleOrigin::Real) | None => RecordOrigin::Real,
            },
            kind,
        });
    }
}

/// The A-23 arm hook, bound once the fleet agent exists. The commander is built before it.
pub struct LateLogYield(pub Arc<OnceLock<Arc<dyn LogYield>>>);

impl LogYield for LateLogYield {
    fn pause_log_download(&self, sysid: Sysid) -> BoxFuture<'_, bool> {
        match self.0.get() {
            Some(bound) => bound.pause_log_download(sysid),
            None => Box::pin(async { false }),
        }
    }
}

/// Signing conditions an admin must see: a vehicle's own from `fleet-config` first, then our
/// signing clock's. One per vehicle, as alerts are kept by vehicle and kind.
struct SigningAlerts {
    manager: LinkManager,
    signings: Arc<OnceLock<fleet_config::VehicleSignings>>,
}

impl AlertPort for SigningAlerts {
    fn conditions(&self) -> Vec<Condition> {
        let standing = self
            .signings
            .get()
            .map(fleet_config::VehicleSignings::standing_alerts)
            .unwrap_or_default();
        let troubles = self.manager.signing_troubles();
        let troubles = troubles
            .iter()
            .map(|(sysid, trouble)| (*sysid, trouble.as_str()));
        let mut conditions: Vec<Condition> = Vec::new();
        for (sysid, code) in standing.into_iter().chain(troubles) {
            if conditions.iter().all(|held| held.sysid != sysid) {
                conditions.push(Condition {
                    sysid,
                    kind: AlertKind::Signing,
                    detail_code: code,
                    params: Vec::new(),
                });
            }
        }
        conditions
    }
}

/// MAVLink signing per vehicle as `fleet-config` drives it, over the link manager.
pub struct ManagerSigning(pub LinkManager);

impl fleet_config::SigningLinks for ManagerSigning {
    fn set_signing(
        &self,
        table: SigningTable,
    ) -> BoxFuture<'_, Result<(), fleet_config::LinkRefused>> {
        Box::pin(async move {
            self.0.set_signing(table).await.map_err(|error| {
                tracing::error!(?error, "link manager refused the signing table");
                fleet_config::LinkRefused
            })
        })
    }

    fn observations(&self) -> watch::Receiver<SigningObservations> {
        self.0.signing_observations()
    }

    fn route(&self, sysid: Sysid) -> BoxFuture<'_, Option<fleet_config::SigningRoute>> {
        Box::pin(async move {
            let (link, endpoint) = self.0.signing_route(sysid).await?;
            Some(fleet_config::SigningRoute { link, endpoint })
        })
    }

    fn setup_signing(
        &self,
        sysid: Sysid,
        key: VersionedKey,
        via: LinkId,
    ) -> BoxFuture<'_, Result<(), fleet_config::LinkRefused>> {
        Box::pin(async move {
            self.0
                .setup_signing(sysid, key, via)
                .await
                .map_err(|error| {
                    tracing::warn!(?error, sysid = sysid.get(), "SETUP_SIGNING not sent");
                    fleet_config::LinkRefused
                })
        })
    }

    fn retire(
        &self,
        sysid: Sysid,
        version: u32,
    ) -> BoxFuture<'_, Result<(), fleet_config::LinkRefused>> {
        use ops_api::LinkAdmin;
        Box::pin(async move {
            self.0
                .retire_signing_key(sysid, version)
                .await
                .map_err(|error| {
                    tracing::error!(?error, sysid = sysid.get(), "signing key not retired");
                    fleet_config::LinkRefused
                })
        })
    }
}

/// The altitude limit commands are judged against: the map settings' `default_max_agl_m`, read
/// on every call (spec C-9).
pub(crate) struct SettingsAltitudeLimit {
    settings: Settings,
}

impl SettingsAltitudeLimit {
    pub(crate) fn new(settings: Settings) -> Self {
        Self { settings }
    }
}

impl AltitudeLimit for SettingsAltitudeLimit {
    /// Unreadable settings are no limit, never a made-up one.
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>> {
        Box::pin(async {
            match self.settings.read(SettingsSection::Map).await {
                Ok(view) => match view.settings {
                    SectionSettings::Map(map) => {
                        AglLimit::new(map.altitude.default_max_agl_m).ok_or(LimitUnreadable)
                    }
                    _ => unreachable!("the map section reads as map settings"),
                },
                Err(error) => {
                    tracing::warn!(?error, "map settings unreadable; no altitude limit known");
                    Err(LimitUnreadable)
                }
            }
        })
    }
}

#[cfg(test)]
mod altitude_tests;

#[cfg(test)]
mod discovery_tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use ops_link::Beacon;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{
        HEARTBEAT_DATA, MavAutopilot, MavMessage, MavType,
    };
    use simi_mavlink::mavlink::{self, MavHeader};

    use super::*;

    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn autopilot_heartbeat(sysid: u8) -> Vec<u8> {
        let header = MavHeader {
            system_id: u32::from(sysid),
            component_id: 1,
            sequence: 0,
        };
        let message = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
            autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            mavtype: MavType::MAV_TYPE_QUADROTOR,
            ..HEARTBEAT_DATA::DEFAULT
        });
        let mut bytes = Vec::new();
        mavlink::write_v2_msg(&mut bytes, header, &message).unwrap();
        bytes
    }

    #[tokio::test]
    async fn a25_discovery_off_by_default() {
        let config: GcsConfig = serde_json::from_str("{}").unwrap();
        assert!(!config.vehicle_discovery);
        assert_eq!(config, GcsConfig::default());
        let discovery = vehicle_discovery(&config, IpAddr::from(Ipv4Addr::LOCALHOST))
            .await
            .unwrap();
        assert!(discovery.is_none(), "no beacon port opens by default");
    }

    /// Loopback only, so a test run never asks the OS firewall for an inbound rule.
    #[tokio::test]
    async fn a25_discovery_on_reports_beacons_for_the_discovered_link_port() {
        let config = GcsConfig {
            vehicle_discovery: true,
            beacon_port: free_udp_port(),
            ..GcsConfig::default()
        };
        let loopback = IpAddr::from(Ipv4Addr::LOCALHOST);
        let mut discovery = vehicle_discovery(&config, loopback)
            .await
            .unwrap()
            .expect("the config turns discovery on");
        assert_eq!(discovery.link_port.get(), DISCOVERED_LINK_PORT);
        let vehicle = tokio::net::UdpSocket::bind((loopback, 0)).await.unwrap();
        vehicle
            .send_to(&autopilot_heartbeat(11), (loopback, config.beacon_port))
            .await
            .unwrap();
        let beacon = tokio::time::timeout(Duration::from_secs(3), discovery.beacons.recv())
            .await
            .expect("the beacon port reports the beacon")
            .unwrap();
        assert_eq!(
            beacon,
            Beacon {
                sysid: Sysid::new(11).unwrap(),
                host: loopback,
                signed: None,
            }
        );
    }
}
