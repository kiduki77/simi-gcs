//! The fleet: one router task that hands each frame to its vehicle's actor, and the handle every
//! other area reads vehicles through.
//!
//! A frame feeds a vehicle only when it arrived on a link the identity rules trust for that
//! vehicle (spec A-15). Before routing a frame the router takes any identity change the link
//! manager published, and the manager publishes a change before it forwards the frames that
//! follow it, so no frame is judged by an allow-list older than the frame.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{
    FleetSnapshot, IdentityState, LinkId, LinkState, MavlinkFrame, Stamp, Sysid, VehicleSnapshot,
    VehicleStates,
};
use tokio::sync::{broadcast, mpsc, watch};

use crate::actor::{self, Input, Outputs, VehicleEvent, VehicleEvents};
use crate::decode::{DecodedTelemetry, SourceTag, Tagged};
use crate::fence::Fences;

const VEHICLE_QUEUE: usize = 1_024;
const COMPANION_QUEUE: usize = 1_024;
const EVENT_BUFFER: usize = 1_024;

/// How the link manager sees one vehicle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkView {
    pub link: LinkState,
    pub identity: IdentityState,
}

pub type LinkViews = BTreeMap<Sysid, LinkView>;

/// Spec A-15. While the identity is open every link counts. In a conflict none does, because
/// either board may be speaking. When one board is kept, only the links whose last
/// AUTOPILOT_VERSION named it count; another link may carry a different board with this sysid.
pub fn telemetry_counts(identity: &IdentityState, link: LinkId) -> bool {
    match identity {
        IdentityState::Ok => true,
        IdentityState::Conflict { .. } => false,
        IdentityState::Restricted { routable, .. } => routable.contains(&link),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompanionQueueFull;

/// The handle to every vehicle actor. Clones share the fleet; dropping the last one stops it.
#[derive(Debug, Clone)]
pub struct Fleet {
    companion: mpsc::Sender<(Sysid, Tagged)>,
    snapshots: watch::Receiver<FleetSnapshot>,
    events: broadcast::Sender<VehicleEvent>,
}

impl Fleet {
    /// Starts the fleet on the current tokio runtime. `links` is the link manager's per-vehicle
    /// watch and `view` reads it; a vehicle joins the fleet once the manager lists it. Frames for
    /// a sysid the manager does not list feed nothing. `fences` is the fence registry's watch
    /// (`FenceRegistry::subscribe`).
    pub fn spawn<L>(
        frames: broadcast::Receiver<MavlinkFrame>,
        links: watch::Receiver<L>,
        view: fn(&L) -> LinkViews,
        fences: watch::Receiver<Fences>,
    ) -> Self
    where
        L: Send + Sync + 'static,
    {
        let (companion, companion_rx) = mpsc::channel(COMPANION_QUEUE);
        let (snapshots_tx, snapshots) = watch::channel(FleetSnapshot::default());
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (views, _) = watch::channel(Arc::new(LinkViews::new()));
        let router = Router {
            actors: BTreeMap::new(),
            views,
            fleet: Arc::new(snapshots_tx),
            events: events.clone(),
            fences,
        };
        tokio::spawn(router.run(frames, links, view, companion_rx));
        Self {
            companion,
            snapshots,
            events,
        }
    }

    /// Telemetry from the vehicle's companion computer, observed at `at`.
    pub fn companion(
        &self,
        sysid: Sysid,
        at: Stamp,
        telemetry: Vec<DecodedTelemetry>,
    ) -> Result<(), CompanionQueueFull> {
        let tagged = Tagged {
            source: SourceTag::Companion,
            at,
            telemetry,
        };
        self.companion
            .try_send((sysid, tagged))
            .map_err(|_| CompanionQueueFull)
    }

    pub fn events(&self) -> VehicleEvents {
        VehicleEvents(self.events.subscribe())
    }
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.snapshots.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.snapshots.clone()
    }
}

struct Router {
    actors: BTreeMap<Sysid, mpsc::Sender<Input>>,
    views: watch::Sender<Arc<LinkViews>>,
    fleet: Arc<watch::Sender<FleetSnapshot>>,
    events: broadcast::Sender<VehicleEvent>,
    fences: watch::Receiver<Fences>,
}

impl Router {
    async fn run<L>(
        mut self,
        mut frames: broadcast::Receiver<MavlinkFrame>,
        mut links: watch::Receiver<L>,
        view: fn(&L) -> LinkViews,
        mut companion: mpsc::Receiver<(Sysid, Tagged)>,
    ) where
        L: Send + Sync + 'static,
    {
        self.refresh(view(&links.borrow_and_update()));
        let mut links_open = true;
        let mut frames_open = true;
        loop {
            tokio::select! {
                biased;
                changed = links.changed(), if links_open => match changed {
                    Ok(()) => self.refresh(view(&links.borrow_and_update())),
                    Err(_) => links_open = false,
                },
                received = frames.recv(), if frames_open => match received {
                    Ok(frame) => {
                        if links_open && links.has_changed().unwrap_or(false) {
                            self.refresh(view(&links.borrow_and_update()));
                        }
                        self.route(frame);
                    }
                    Err(broadcast::error::RecvError::Lagged(lost)) => {
                        tracing::warn!(lost, "vehicle fleet fell behind the link manager; frames lost");
                    }
                    Err(broadcast::error::RecvError::Closed) => frames_open = false,
                },
                sample = companion.recv() => match sample {
                    None => return,
                    Some((sysid, tagged)) => self.deliver(sysid, Input::Companion(tagged)),
                },
            }
        }
    }

    fn refresh(&mut self, views: LinkViews) {
        let sysids: Vec<Sysid> = views.keys().copied().collect();
        self.views.send_replace(Arc::new(views));
        for sysid in sysids {
            self.actor(sysid);
        }
    }

    fn route(&mut self, frame: MavlinkFrame) {
        let Some(sysid) = u8::try_from(frame.header.system_id)
            .ok()
            .and_then(Sysid::new)
        else {
            return;
        };
        let counts = self
            .views
            .borrow()
            .get(&sysid)
            .is_some_and(|view| telemetry_counts(&view.identity, frame.link));
        if counts {
            self.deliver(sysid, Input::Frame(Box::new(frame)));
        }
    }

    fn deliver(&mut self, sysid: Sysid, input: Input) {
        if self.actor(sysid).try_send(input).is_err() {
            tracing::warn!(
                sysid = sysid.get(),
                "vehicle actor queue full; telemetry dropped"
            );
        }
    }

    fn actor(&mut self, sysid: Sysid) -> &mpsc::Sender<Input> {
        self.actors.entry(sysid).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(VEHICLE_QUEUE);
            let outputs = Outputs {
                fleet: self.fleet.clone(),
                events: self.events.clone(),
            };
            tokio::spawn(actor::run(
                sysid,
                rx,
                self.views.subscribe(),
                self.fences.clone(),
                outputs,
            ));
            tx
        })
    }
}
