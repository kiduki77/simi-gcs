//! The fleet: one router task that hands each frame to its vehicle's actor, and the handle every
//! other area reads vehicles through.
//!
//! A frame feeds a vehicle only when it arrived on a link the identity rules trust for that
//! vehicle (spec A-15). Before routing a frame the router takes any identity change the link
//! manager published, and the manager publishes a change before it forwards the frames that
//! follow it, so no frame is judged by an allow-list older than the frame. Every listed vehicle's
//! autopilot HEARTBEAT also goes to the per-link record telemetry confirmation reads
//! ([`crate::heard`]), counted or not.

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_api::{
    BoardId, FleetSnapshot, IdentityState, LinkId, LinkState, MavlinkFrame, Stamp, Sysid,
    TargetIntel, VehicleSnapshot, VehicleStates,
};
use tokio::sync::{broadcast, mpsc, watch};

use crate::actor::{self, Input, Outputs, VehicleEvent, VehicleEvents};
use crate::decode::{DecodedTelemetry, SourceTag, Tagged};
use crate::fence::Fences;
use crate::heard::{Beat, Heard, HeardVehicle};
use crate::mission_progress::{HeldMission, HeldMissions};

const VEHICLE_QUEUE: usize = 1_024;
const INPUT_QUEUE: usize = 1_024;
const EVENT_BUFFER: usize = 1_024;

/// How the link manager sees one vehicle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkView {
    pub link: LinkState,
    pub identity: IdentityState,
    /// Only sim links ever heard it. The vehicle shows as a sim vehicle exactly while this holds.
    pub sim: bool,
    /// During an identity conflict, each link only one of the two boards was heard on, and that
    /// board. Empty outside a conflict.
    pub sole_boards: BTreeMap<LinkId, BoardId>,
}

pub type LinkViews = BTreeMap<Sysid, LinkView>;

/// The Studio run a sim vehicle is shown with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRun {
    pub studio: String,
    pub run_id: String,
}

pub type SimRuns = BTreeMap<Sysid, SimRun>;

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

#[derive(Debug)]
enum RouterInput {
    Vehicle(Sysid, Input),
    Forget(Sysid),
}

/// The handle to every vehicle actor. Clones share the fleet; dropping the last one stops it.
#[derive(Debug, Clone)]
pub struct Fleet {
    inputs: mpsc::Sender<RouterInput>,
    snapshots: watch::Receiver<FleetSnapshot>,
    events: broadcast::Sender<VehicleEvent>,
    runs: Arc<watch::Sender<SimRuns>>,
    book: Arc<watch::Sender<HeldMissions>>,
    heard: watch::Receiver<Heard>,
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
        let (inputs, inputs_rx) = mpsc::channel(INPUT_QUEUE);
        let (snapshots_tx, snapshots) = watch::channel(FleetSnapshot::default());
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (views, _) = watch::channel(Arc::new(LinkViews::new()));
        let runs = Arc::new(watch::Sender::new(SimRuns::new()));
        let book = Arc::new(watch::Sender::new(HeldMissions::new()));
        let (heard_tx, heard) = watch::channel(Heard::default());
        let router = Router {
            actors: BTreeMap::new(),
            views,
            runs: runs.subscribe(),
            book: book.subscribe(),
            fleet: Arc::new(snapshots_tx),
            events: events.clone(),
            fences,
            heard: heard_tx,
        };
        tokio::spawn(router.run(frames, links, view, inputs_rx));
        Self {
            inputs,
            snapshots,
            events,
            runs,
            book,
            heard,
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
        self.inputs
            .try_send(RouterInput::Vehicle(sysid, Input::Companion(tagged)))
            .map_err(|_| CompanionQueueFull)
    }

    /// The companion computer's latest target-intel capability report, `None` once it reports
    /// none (spec A-13).
    pub async fn target_intel(&self, sysid: Sysid, intel: Option<TargetIntel>) {
        self.input(sysid, Input::TargetIntel(intel)).await;
    }

    /// Names the Studio run a sim vehicle at `sysid` is shown with, or none. The vehicle shows as
    /// sim only while its links say so ([`LinkView::sim`]); naming a run never makes a vehicle
    /// another link hears a sim one. Name it before the sim link opens.
    pub fn name_sim_run(&self, sysid: Sysid, run: Option<SimRun>) {
        self.runs.send_if_modified(|runs| match run {
            Some(run) => runs.insert(sysid, run.clone()).as_ref() != Some(&run),
            None => runs.remove(&sysid).is_some(),
        });
    }

    /// Sets what the upload records say `sysid` holds now.
    pub fn hold_mission(&self, sysid: Sysid, held: HeldMission) {
        self.book
            .send_if_modified(|book| book.insert(sysid, held) != Some(held));
    }

    /// The book [`Fleet::hold_mission`] writes.
    pub fn held_missions(&self) -> watch::Receiver<HeldMissions> {
        self.book.subscribe()
    }

    /// Drops the vehicle from the fleet. Only for a vehicle the link manager no longer lists, such
    /// as a detached sim vehicle; a listed one joins again at once.
    pub async fn forget(&self, sysid: Sysid) {
        let _ = self.inputs.send(RouterInput::Forget(sysid)).await;
    }

    /// Waits for room rather than dropping: these inputs are not repeated by the next telemetry.
    pub(crate) async fn input(&self, sysid: Sysid, input: Input) {
        // A closed queue means the fleet stopped; nobody reads the state any more.
        let _ = self.inputs.send(RouterInput::Vehicle(sysid, input)).await;
    }

    /// For inputs that must keep the order they were made in: the caller holds its own lock, so
    /// this never waits. A full queue drops the input with a warning.
    pub(crate) fn try_input(&self, sysid: Sysid, input: Input) {
        if self
            .inputs
            .try_send(RouterInput::Vehicle(sysid, input))
            .is_err()
        {
            tracing::warn!(
                sysid = sysid.get(),
                "fleet input queue full; sequencer state dropped"
            );
        }
    }

    pub fn events(&self) -> VehicleEvents {
        VehicleEvents(self.events.subscribe())
    }

    /// Each listed vehicle's autopilot HEARTBEATs per link, with the identity they were judged by.
    pub(crate) fn heard(&self) -> watch::Receiver<Heard> {
        self.heard.clone()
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
    runs: watch::Receiver<SimRuns>,
    book: watch::Receiver<HeldMissions>,
    fleet: Arc<watch::Sender<FleetSnapshot>>,
    events: broadcast::Sender<VehicleEvent>,
    fences: watch::Receiver<Fences>,
    heard: watch::Sender<Heard>,
}

impl Router {
    async fn run<L>(
        mut self,
        mut frames: broadcast::Receiver<MavlinkFrame>,
        mut links: watch::Receiver<L>,
        view: fn(&L) -> LinkViews,
        mut inputs: mpsc::Receiver<RouterInput>,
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
                input = inputs.recv() => match input {
                    None => return,
                    Some(RouterInput::Vehicle(sysid, input)) => self.deliver(sysid, input),
                    Some(RouterInput::Forget(sysid)) => self.forget(sysid),
                },
            }
        }
    }

    fn forget(&mut self, sysid: Sysid) {
        // The actor drops its snapshot once its queue closes.
        self.actors.remove(&sysid);
        self.heard.send_if_modified(|heard| {
            heard.contains_key(&sysid) && Arc::make_mut(heard).remove(&sysid).is_some()
        });
    }

    fn refresh(&mut self, views: LinkViews) {
        let sysids: Vec<Sysid> = views.keys().copied().collect();
        self.heard.send_if_modified(|heard| {
            let before = heard.len();
            let heard = Arc::make_mut(heard);
            heard.retain(|sysid, _| views.contains_key(sysid));
            let mut changed = heard.len() != before;
            for (sysid, view) in &views {
                let vehicle = heard.entry(*sysid).or_insert_with(|| {
                    changed = true;
                    Arc::new(HeardVehicle::listed(view))
                });
                if vehicle.identity != view.identity || vehicle.sole_boards != view.sole_boards {
                    let vehicle = Arc::make_mut(vehicle);
                    vehicle.identity = view.identity.clone();
                    vehicle.sole_boards = view.sole_boards.clone();
                    changed = true;
                }
            }
            changed
        });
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
        let views = self.views.borrow();
        let Some(view) = views.get(&sysid) else {
            return;
        };
        let counts = telemetry_counts(&view.identity, frame.link);
        if let Some(beat) = Beat::of(&frame) {
            self.heard.send_modify(|heard| {
                let vehicle = Arc::make_mut(heard)
                    .entry(sysid)
                    .or_insert_with(|| Arc::new(HeardVehicle::listed(view)));
                Arc::make_mut(vehicle).heard(frame.link, beat);
            });
        }
        drop(views);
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
                self.runs.clone(),
                self.book.clone(),
                self.fences.clone(),
                outputs,
            ));
            tx
        })
    }
}

#[cfg(test)]
impl Fleet {
    /// This fleet's snapshots behind an input queue nobody reads, already full: a router that
    /// stalled.
    pub(crate) fn stalled(&self) -> (Fleet, StalledInputs) {
        let (inputs, queued) = mpsc::channel(INPUT_QUEUE);
        let filler = Sysid::new(250).expect("250 is a sysid");
        while inputs.try_send(RouterInput::Forget(filler)).is_ok() {}
        let fleet = Fleet {
            inputs,
            snapshots: self.snapshots.clone(),
            events: self.events.clone(),
            runs: Arc::clone(&self.runs),
            book: Arc::clone(&self.book),
            heard: self.heard.clone(),
        };
        (fleet, StalledInputs(queued))
    }
}

/// The queue of a stalled fleet.
#[cfg(test)]
pub(crate) struct StalledInputs(mpsc::Receiver<RouterInput>);

#[cfg(test)]
impl StalledInputs {
    /// Every vehicle input that reached the queue, the filler left out.
    pub(crate) fn vehicle_inputs(&mut self) -> Vec<(Sysid, Input)> {
        let mut found = Vec::new();
        while let Ok(input) = self.0.try_recv() {
            if let RouterInput::Vehicle(sysid, input) = input {
                found.push((sysid, input));
            }
        }
        found
    }
}
