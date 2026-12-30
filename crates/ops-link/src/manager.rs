//! The link manager: one actor that owns every link task and the `sysid -> Route` table, and
//! through them every frame the GCS sends to a vehicle.
//!
//! The manager also holds the signing table (spec FLT-23): the keys of every signed vehicle, which
//! every link verifies and signs with, current links and links added later alike.
//!
//! A send passes, in order, the route (A-21), the identity gate (A-15), the signing hold (A-16)
//! and single flight (A-17), then waits for the reply that matches it exactly (A-18). An A-26
//! emergency command goes to every link that hears the sysid while the identity gate refuses any
//! of them, and only an ACK from a link the gate allows answers it cleanly.
//!
//! The actor never waits on anyone. Callers get answers on oneshot channels, readers watch
//! snapshots, frame subscribers read a broadcast that drops what a slow reader misses, and link
//! tasks take messages through `try_send`. The signing timestamp store is read and written by its
//! own task on the blocking pool, in the order the reads and writes were asked for. The actor's
//! only awaits are its own inputs and timers.

use std::collections::{BTreeMap, BTreeSet};

use std::net::IpAddr;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    BoardId, EarlierCopies, Host, IdentityState, LinkAdmin, LinkAdminError, LinkControl,
    LinkEndpoint, LinkId, LinkOrigin, LinkPhase, LinkRole, LinkSigningStatus, LinkSpec, LinkState,
    LinkStatus, LinkUnavailable, MavlinkFrame, ParamError, ParamName, ParamReading, QueuedBy,
    RadioStatus, SendError, SigningFloors, SigningObservations, SigningSave, SigningTable,
    SigningTimestampStore, Stamp, Sysid, TargetComponent, VersionedKey,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavMessage, PARAM_SET_DATA, RADIO_STATUS_DATA,
};
use simi_mavlink::{FirmwareVersion, MavCommand, ParamConvention, ParamType, Profile, Target};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::sleep_until;

use crate::ack::{
    Ack, CommandKey, CommandWaits, Copies, Flight, FlightKey, HeartbeatState, InFlight, Sent,
};
use crate::beacon::{
    Beacon, Discoveries, Discovery, MAX_DISCOVERED_LINKS, MAX_SYSIDS_PER_DISCOVERED_LINK,
};
use crate::codec::autopilot_heartbeat;
use crate::identity::{Evidence, Gate, Identities, board_of};
use crate::link_task::{
    AUTOPILOT_COMPONENT, HEARTBEAT_TIMEOUT, LINK_TASK_COMPONENT_ID, LinkConfig, LinkEvent,
    LinkHandle, QueueError, autopilot_version_request, clock, now, spawn_link,
};
use crate::params::{PARAM_TIMEOUT, ParamOp, ParamWaits, request_list, request_read};
use crate::routes::{Rank, Route, RouteTable};
use crate::signing::{SIGNING_SAVE_EVERY, SharedSigning, SigningPhase, merge_observation};
use crate::stream::StreamRates;
use crate::transport::{Connect, EndpointConnector};

const EVENT_QUEUE: usize = 4_096;
const REQUEST_QUEUE: usize = 256;
const FRAME_BROADCAST: usize = 4_096;
/// Clock anchors and resets a slow reader may lag by. One anchor per vehicle and link every 5 s.
const ANCHOR_BROADCAST: usize = 256;
const STORE_QUEUE: usize = 256;
/// How often [`LinkManager::signing_observations`] changes, at most.
pub const SIGNING_OBSERVATIONS_EVERY: Duration = Duration::from_millis(250);
const CONFLICT: LinkUnavailable = LinkUnavailable::IdentityConflict;

/// How the manager starts.
pub struct ManagerConfig {
    pub stream_rates: StreamRates,
    /// Beacons from [`crate::listen_beacons`], when discovery runs.
    pub discovery: Option<DiscoveryInput>,
    /// The signing table links start with, so no link ever runs before enforcement applies.
    pub signing: SigningTable,
    /// The replay floors loaded from `signing_timestamps` before the manager starts.
    pub signing_floors: SigningFloors,
    /// Where the replay floors are kept across restarts.
    pub signing_timestamps: Arc<dyn SigningTimestampStore>,
}

#[derive(Debug)]
pub struct DiscoveryInput {
    pub beacons: mpsc::Receiver<Beacon>,
    /// The port a discovered vehicle takes link traffic on.
    pub link_port: NonZeroU16,
}

/// How one vehicle is reached and whether it can be trusted to be one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VehicleLink {
    pub link: LinkState,
    pub identity: IdentityState,
    /// The flight controller boards heard as this sysid; two during a conflict.
    pub boards: Vec<BoardId>,
    /// Only sim links ever heard it: a vehicle a Studio simulates. False from the moment any
    /// other link hears the sysid, for good.
    pub sim: bool,
    /// During an identity conflict, each link only one of the two boards was heard on, and that
    /// board. Empty outside a conflict.
    pub sole_boards: BTreeMap<LinkId, BoardId>,
}

pub type VehicleLinks = Arc<BTreeMap<Sysid, VehicleLink>>;

/// The single in-flight mission exchange with one vehicle, pinned to the link it started on.
/// Another mission exchange for the same vehicle is refused while this one lives; commands and
/// parameters are not.
#[derive(Debug)]
pub struct MissionTransaction {
    sysid: Sysid,
    link: LinkId,
    /// The route's autopilot component when the exchange began.
    pub(crate) component: u8,
    /// The profile and firmware version the pinned link last reported for the vehicle. Another
    /// link may hear another board as the same sysid.
    pub(crate) profile: Profile,
    pub(crate) version: Option<FirmwareVersion>,
    pub(crate) ended: watch::Receiver<Option<SendError>>,
    requests: mpsc::Sender<Request>,
    _flight: Flight,
}

impl MissionTransaction {
    pub fn sysid(&self) -> Sysid {
        self.sysid
    }

    pub fn link(&self) -> LinkId {
        self.link
    }

    /// Why the manager ended the exchange: its link may no longer carry it (A-15). `None` while
    /// it may go on.
    pub fn ended(&self) -> Option<SendError> {
        *self.ended.borrow()
    }

    /// Queues `message` on the pinned link, unless the exchange ended or the link is gone.
    pub(crate) async fn send(&self, message: MavMessage) -> Result<(), SendError> {
        let (reply, answer) = oneshot::channel();
        let request = Request::MissionSend {
            sysid: self.sysid,
            link: self.link,
            message: Box::new(message),
            reply,
        };
        if self.requests.send(request).await.is_err() {
            return Err(STOPPED);
        }
        answer.await.unwrap_or(Err(STOPPED))
    }
}

/// The manager's side of one open [`MissionTransaction`].
struct OpenMission {
    sysid: Sysid,
    link: LinkId,
    end: watch::Sender<Option<SendError>>,
}

/// The handle every other area uses. Dropping the last clone stops the manager and every link.
#[derive(Debug, Clone)]
pub struct LinkManager {
    requests: mpsc::Sender<Request>,
    statuses: watch::Receiver<Vec<LinkStatus>>,
    vehicles: watch::Receiver<VehicleLinks>,
    frames: broadcast::Sender<MavlinkFrame>,
    anchors: broadcast::Sender<ops_api::AnchorFeed>,
    observations: watch::Receiver<SigningObservations>,
    store: mpsc::Sender<StoreOp>,
    shared: SharedSigning,
}

#[derive(Debug)]
enum StoreOp {
    Save {
        floors: SigningFloors,
        how: SigningSave,
    },
    /// Answers once every operation asked before it is done.
    Flush { reply: Reply<()> },
}

/// Runs store writes on the blocking pool, one at a time and in order. Ends when the manager and
/// every handle are gone.
async fn run_store(store: Arc<dyn SigningTimestampStore>, mut ops: mpsc::Receiver<StoreOp>) {
    while let Some(op) = ops.recv().await {
        let store = store.clone();
        let _ = tokio::task::spawn_blocking(move || match op {
            StoreOp::Save { floors, how } => store.save(&floors, how),
            StoreOp::Flush { reply } => {
                let _ = reply.send(());
            }
        })
        .await;
    }
}

type Reply<T> = oneshot::Sender<T>;

#[derive(Debug)]
enum Request {
    ForgetVehicle {
        sysid: Sysid,
        reply: Reply<bool>,
    },
    AddLink {
        spec: LinkSpec,
        reply: Reply<Result<LinkId, LinkAdminError>>,
    },
    RetireKey {
        sysid: Sysid,
        version: u32,
        reply: Reply<Result<(), LinkAdminError>>,
    },
    AcknowledgeIdentity {
        sysid: Sysid,
        board: BoardId,
        reply: Reply<Result<(), LinkAdminError>>,
    },
    RemoveLink {
        link: LinkId,
        reply: Reply<Result<(), LinkAdminError>>,
    },
    SetStreamRates {
        rates: StreamRates,
        reply: Reply<()>,
    },
    SetSigning {
        table: SigningTable,
        reply: Reply<()>,
    },
    SetupSigning {
        sysid: Sysid,
        key: VersionedKey,
        via: LinkId,
        reply: Reply<Result<(), SendError>>,
    },
    SigningRoute {
        sysid: Sysid,
        reply: Reply<Option<(LinkId, LinkEndpoint)>>,
    },
    Command {
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
        reply: Reply<Result<(), SendError>>,
    },
    StopResends {
        sysid: Sysid,
        keep: Option<MavCommand>,
        reply: Reply<()>,
    },
    ReadParam {
        sysid: Sysid,
        name: ParamName,
        reply: Reply<Result<ParamReading, ParamError>>,
    },
    WriteParam {
        sysid: Sysid,
        name: ParamName,
        value: f64,
        ty: ParamType,
        reply: Reply<Result<ParamReading, ParamError>>,
    },
    FetchParams {
        sysid: Sysid,
        reply: Reply<Result<Vec<ParamReading>, ParamError>>,
    },
    BeginMission {
        sysid: Sysid,
        reply: Reply<Result<MissionTransaction, SendError>>,
    },
    MissionSend {
        sysid: Sysid,
        link: LinkId,
        message: Box<MavMessage>,
        reply: Reply<Result<(), SendError>>,
    },
}

impl LinkManager {
    pub fn spawn(config: ManagerConfig) -> Self {
        Self::spawn_with(config, |endpoint: &LinkEndpoint| {
            EndpointConnector::new(endpoint.clone())
        })
    }

    /// Like [`Self::spawn`] with transports from `connect`, so tests run on fake links.
    pub fn spawn_with<C, F>(config: ManagerConfig, connect: F) -> Self
    where
        C: Connect,
        F: Fn(&LinkEndpoint) -> C + Send + 'static,
    {
        let (requests, requests_rx) = mpsc::channel(REQUEST_QUEUE);
        let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
        let (statuses_tx, statuses) = watch::channel(Vec::new());
        let (vehicles_tx, vehicles) = watch::channel(VehicleLinks::default());
        let (frames, _) = broadcast::channel(FRAME_BROADCAST);
        let (anchors, _) = broadcast::channel(ANCHOR_BROADCAST);
        let (observations_tx, observations) = watch::channel(SigningObservations::new());
        let (store, store_ops) = mpsc::channel(STORE_QUEUE);
        tokio::spawn(run_store(config.signing_timestamps, store_ops));
        let shared = SharedSigning::new(&config.signing, &config.signing_floors);
        let observed_table = !config.signing.is_empty();
        let (beacons, link_port) = match config.discovery {
            Some(input) => (Some(input.beacons), Some(input.link_port)),
            None => (None, None),
        };
        let actor = Actor {
            connect,
            stream_rates: config.stream_rates,
            store: store.clone(),
            save_due: clock() + SIGNING_SAVE_EVERY,
            events_tx,
            links: BTreeMap::new(),
            next_link: 1,
            routes: RouteTable::default(),
            identities: Identities::default(),
            profiles: BTreeMap::new(),
            flights: InFlight::default(),
            commands: CommandWaits::default(),
            params: ParamWaits::default(),
            missions: Vec::new(),
            requests: requests.downgrade(),
            discoveries: Discoveries::default(),
            link_port,
            muted: Arc::default(),
            signing: Arc::new(config.signing),
            shared: shared.clone(),
            observed: SigningObservations::new(),
            observed_changed: observed_table,
            observations_due: observed_table.then(|| clock() + SIGNING_OBSERVATIONS_EVERY),
            observations: observations_tx,
            heard_real: BTreeSet::new(),
            gates: BTreeMap::new(),
            anchors: anchors.clone(),
            frames: frames.clone(),
            statuses: statuses_tx,
            vehicles: vehicles_tx,
        };
        tokio::spawn(actor.run(requests_rx, events_rx, beacons));
        Self {
            requests,
            statuses,
            vehicles,
            frames,
            anchors,
            observations,
            store,
            shared,
        }
    }

    /// Every frame any link received, after the manager acted on it. A reader that falls behind
    /// by more than the buffer loses the oldest frames, never the manager's time.
    pub fn subscribe_frames(&self) -> broadcast::Receiver<MavlinkFrame> {
        self.frames.subscribe()
    }

    /// TIMESYNC anchors of each sysid from links its identity gate allows, and a reset on every
    /// gate change.
    pub fn clock_anchors(&self) -> broadcast::Receiver<ops_api::AnchorFeed> {
        self.anchors.subscribe()
    }

    pub fn vehicle_links(&self) -> watch::Receiver<VehicleLinks> {
        self.vehicles.clone()
    }

    /// Every link asks its vehicles again at once, at its group's new rate. Links added later
    /// start at these rates.
    pub async fn set_stream_rates(&self, rates: StreamRates) -> Result<(), LinkAdminError> {
        self.ask(|reply| Request::SetStreamRates { rates, reply })
            .await
            .ok_or(LinkAdminError::ManagerStopped)
    }

    /// Replaces the signing table on every link, and links added later start with it. A sysid in
    /// the table is verified with its own keys on every link and gets its frames signed; a sysid
    /// outside it is unsigned. A vehicle that stays in the table keeps what each link knows of
    /// it, so a key change does not hold its commands again (spec A-16).
    pub async fn set_signing(&self, table: SigningTable) -> Result<(), LinkAdminError> {
        self.ask(|reply| Request::SetSigning { table, reply })
            .await
            .ok_or(LinkAdminError::ManagerStopped)
    }

    /// Forgets the sim vehicle `sysid`, which no link hears any more: its route, identity record
    /// and profile, so it leaves the vehicle list. False, changing nothing, while a link still
    /// hears it or when a link other than a sim link ever did: that vehicle is real.
    pub async fn forget_vehicle(&self, sysid: Sysid) -> Result<bool, LinkAdminError> {
        self.ask(|reply| Request::ForgetVehicle { sysid, reply })
            .await
            .ok_or(LinkAdminError::ManagerStopped)
    }

    /// What the links saw of each vehicle in the signing table, all links together. Changes at
    /// most every [`SIGNING_OBSERVATIONS_EVERY`].
    pub fn signing_observations(&self) -> watch::Receiver<SigningObservations> {
        self.observations.clone()
    }

    /// The link the vehicle's route runs on now and its endpoint: where a SETUP_SIGNING would go.
    pub async fn signing_route(&self, sysid: Sysid) -> Option<(LinkId, LinkEndpoint)> {
        self.ask(|reply| Request::SigningRoute { sysid, reply })
            .await
            .flatten()
    }

    /// Sends SETUP_SIGNING with `key` to the vehicle's autopilot over its route, which must run
    /// on `via` (from [`Self::signing_route`]), starting from our signing clock toward the
    /// vehicle, signed with its current key when it is in the signing table. The key crosses
    /// that link in the clear. The vehicle keeps the key and signs with it from then on. MAVLink
    /// has no answer to SETUP_SIGNING, so this resolves once the frame is queued on the link; the
    /// vehicle's next frames, seen in [`Self::signing_observations`], are the evidence.
    pub async fn setup_signing(
        &self,
        sysid: Sysid,
        key: VersionedKey,
        via: LinkId,
    ) -> Result<(), SendError> {
        self.ask(|reply| Request::SetupSigning {
            sysid,
            key,
            via,
            reply,
        })
        .await
        .unwrap_or(Err(STOPPED))
    }

    /// Each signed vehicle's signing trouble an operator must see.
    pub fn signing_troubles(&self) -> Vec<(Sysid, crate::signing::SigningTrouble)> {
        self.shared.troubles()
    }

    /// Writes every vehicle's signing floors to the store durably and waits until they are
    /// written. Call it before closing the store at shutdown.
    pub async fn save_signing_timestamps(&self) -> Result<(), LinkAdminError> {
        if let Some(floors) = self.shared.floors_to_save(SigningSave::Durable) {
            let save = StoreOp::Save {
                floors,
                how: SigningSave::Durable,
            };
            self.store
                .send(save)
                .await
                .map_err(|_| LinkAdminError::ManagerStopped)?;
        }
        let (reply, done) = oneshot::channel();
        self.store
            .send(StoreOp::Flush { reply })
            .await
            .map_err(|_| LinkAdminError::ManagerStopped)?;
        done.await.map_err(|_| LinkAdminError::ManagerStopped)
    }

    /// Claims the vehicle's mission slot (spec A-17) on its current route.
    pub async fn begin_mission(&self, sysid: Sysid) -> Result<MissionTransaction, SendError> {
        self.ask(|reply| Request::BeginMission { sysid, reply })
            .await
            .unwrap_or(Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute)))
    }

    async fn ask<T>(&self, request: impl FnOnce(Reply<T>) -> Request) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        self.requests.send(request(reply)).await.ok()?;
        answer.await.ok()
    }
}

const STOPPED: SendError = SendError::LinkUnavailable(LinkUnavailable::NoRoute);
const PARAM_STOPPED: ParamError = ParamError::LinkUnavailable(LinkUnavailable::NoRoute);

impl LinkAdmin for LinkManager {
    fn retire_signing_key(
        &self,
        sysid: Sysid,
        version: u32,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        Box::pin(async move {
            self.ask(|reply| Request::RetireKey {
                sysid,
                version,
                reply,
            })
            .await
            .unwrap_or(Err(LinkAdminError::ManagerStopped))
        })
    }

    fn acknowledge_identity(
        &self,
        sysid: Sysid,
        board: BoardId,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        Box::pin(async move {
            self.ask(|reply| Request::AcknowledgeIdentity {
                sysid,
                board,
                reply,
            })
            .await
            .unwrap_or(Err(LinkAdminError::ManagerStopped))
        })
    }
}

impl LinkControl for LinkManager {
    fn add_link(&self, spec: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        Box::pin(async move {
            self.ask(|reply| Request::AddLink { spec, reply })
                .await
                .unwrap_or(Err(LinkAdminError::ManagerStopped))
        })
    }

    fn remove_link(&self, link: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        Box::pin(async move {
            self.ask(|reply| Request::RemoveLink { link, reply })
                .await
                .unwrap_or(Err(LinkAdminError::ManagerStopped))
        })
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        self.statuses.borrow().clone()
    }

    #[expect(
        clippy::async_yields_async,
        reason = "resolves once queued; the answer is awaited apart"
    )]
    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            let request = Request::Command {
                sysid,
                component,
                command,
                by,
                earlier,
                reply,
            };
            if self.requests.send(request).await.is_err() {
                return Box::pin(std::future::ready(Err(STOPPED))) as CommandAnswer;
            }
            Box::pin(async move { answer.await.unwrap_or(Err(STOPPED)) })
        })
    }

    fn stop_resends(&self, sysid: Sysid, keep: Option<MavCommand>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self
                .ask(|reply| Request::StopResends { sysid, keep, reply })
                .await;
        })
    }

    fn read_param(
        &self,
        sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        Box::pin(async move {
            self.ask(|reply| Request::ReadParam { sysid, name, reply })
                .await
                .unwrap_or(Err(PARAM_STOPPED))
        })
    }

    fn write_param(
        &self,
        sysid: Sysid,
        name: ParamName,
        value: f64,
        ty: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        Box::pin(async move {
            self.ask(|reply| Request::WriteParam {
                sysid,
                name,
                value,
                ty,
                reply,
            })
            .await
            .unwrap_or(Err(PARAM_STOPPED))
        })
    }

    fn fetch_params(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        Box::pin(async move {
            self.ask(|reply| Request::FetchParams { sysid, reply })
                .await
                .unwrap_or(Err(PARAM_STOPPED))
        })
    }
}

struct LinkEntry {
    handle: LinkHandle,
    spec: LinkSpec,
    created: Stamp,
    phase: LinkPhase,
    /// Where the link stands with each signed vehicle it heard, as its task last reported. Only
    /// the task changes an entry: it alone knows whether it kept a vehicle through a table change.
    signing: BTreeMap<Sysid, SigningPhase>,
    /// When each vehicle's autopilot HEARTBEAT was last heard on this link.
    last_heard: BTreeMap<Sysid, Instant>,
    radio: Option<RadioStatus>,
    /// What each vehicle last reported on this link: its HEARTBEAT profile and its
    /// AUTOPILOT_VERSION firmware version.
    profiles: BTreeMap<Sysid, Profile>,
    versions: BTreeMap<Sysid, FirmwareVersion>,
    /// The mute list last handed to the link task.
    muted: Arc<BTreeSet<Sysid>>,
}

impl LinkEntry {
    fn rank(&self) -> Rank {
        match self.spec.origin {
            LinkOrigin::Discovered => Rank::Discovered,
            _ => Rank::Configured(self.spec.role),
        }
    }

    /// How long the link has not heard the vehicle, counted from its creation when it never did.
    fn silence(&self, sysid: Sysid, now: Instant) -> Duration {
        let since = self
            .last_heard
            .get(&sysid)
            .copied()
            .unwrap_or(self.created.mono);
        now.saturating_duration_since(since)
    }
}

struct Actor<F> {
    connect: F,
    stream_rates: StreamRates,
    store: mpsc::Sender<StoreOp>,
    save_due: Instant,
    events_tx: mpsc::Sender<LinkEvent>,
    links: BTreeMap<LinkId, LinkEntry>,
    next_link: u32,
    routes: RouteTable,
    identities: Identities,
    profiles: BTreeMap<Sysid, Profile>,
    flights: InFlight,
    commands: CommandWaits,
    params: ParamWaits,
    missions: Vec<OpenMission>,
    /// For mission transactions to send through; weak, so the manager still stops when the last
    /// handle drops.
    requests: mpsc::WeakSender<Request>,
    discoveries: Discoveries,
    link_port: Option<NonZeroU16>,
    muted: Arc<BTreeSet<Sysid>>,
    /// The keys of every signed vehicle, as every link has them.
    signing: Arc<SigningTable>,
    /// Keys, replay floors and our clocks, shared with every link.
    shared: SharedSigning,
    /// What links that are gone saw of each signed vehicle, and the beacons refused here.
    observed: SigningObservations,
    observed_changed: bool,
    /// When the links' observations are next merged; `None` while no vehicle is signed.
    observations_due: Option<Instant>,
    observations: watch::Sender<SigningObservations>,
    /// The sysids a link other than a sim link has heard. A sim link never speaks for one of
    /// them again, and its vehicle is never forgotten for a sim's.
    heard_real: BTreeSet<Sysid>,
    /// The identity gate of each routed sysid as last published. A change resets its anchors.
    gates: BTreeMap<Sysid, Gate>,
    anchors: broadcast::Sender<ops_api::AnchorFeed>,
    frames: broadcast::Sender<MavlinkFrame>,
    statuses: watch::Sender<Vec<LinkStatus>>,
    vehicles: watch::Sender<VehicleLinks>,
}

enum Wake {
    Timer,
    Request(Option<Request>),
    Event(LinkEvent),
    Beacon(Beacon),
}

/// A command that went out: its key, what it was, the links it left on, and those whose ACK may
/// answer it cleanly.
struct SentCommand {
    key: CommandKey,
    sent: Sent,
    copies: Copies,
    clean: Vec<LinkId>,
}

/// Queues one copy of a command that waits for its first ACK and logs it. True when it queued.
fn resend_copy(
    links: &BTreeMap<LinkId, LinkEntry>,
    sysid: Sysid,
    link: LinkId,
    message: MavMessage,
    past_mute: bool,
) -> bool {
    let (command, confirmation) = match &message {
        MavMessage::COMMAND_LONG(long) => (Some(long.command), Some(long.confirmation)),
        MavMessage::COMMAND_INT(int) => (Some(int.command), None),
        _ => (None, None),
    };
    let queued = queue_on(links, link, message, past_mute).is_ok();
    tracing::info!(
        sysid = sysid.get(),
        link = link.get(),
        ?command,
        ?confirmation,
        queued,
        "command copy resent while its first ACK is awaited"
    );
    queued
}

/// Queues `message` on `link`, past an identity conflict mute when `past_mute`.
fn queue_on(
    links: &BTreeMap<LinkId, LinkEntry>,
    link: LinkId,
    message: MavMessage,
    past_mute: bool,
) -> Result<(), SendError> {
    let entry = links
        .get(&link)
        .ok_or(SendError::LinkUnavailable(LinkUnavailable::NoRoute))?;
    let queued = if past_mute {
        entry
            .handle
            .send_past_mute(message, simi_mavlink::GCS_COMPONENT_ID)
    } else {
        entry.handle.send(message)
    };
    queued.map_err(queue_error)
}

fn queue_error(error: QueueError) -> SendError {
    SendError::LinkUnavailable(match error {
        QueueError::Full => LinkUnavailable::Congested,
        QueueError::Closed => LinkUnavailable::NoRoute,
    })
}

fn to_param_error(error: SendError) -> ParamError {
    match error {
        SendError::LinkUnavailable(unavailable) => ParamError::LinkUnavailable(unavailable),
        SendError::RequestInFlight { .. } => ParamError::RequestInFlight,
        SendError::NoAck
        | SendError::VehicleRejected(_)
        | SendError::Superseded
        | SendError::AckAmbiguous => ParamError::NoResponse,
    }
}

impl<C, F> Actor<F>
where
    C: Connect,
    F: Fn(&LinkEndpoint) -> C + Send + 'static,
{
    async fn run(
        mut self,
        mut requests: mpsc::Receiver<Request>,
        mut events: mpsc::Receiver<LinkEvent>,
        mut beacons: Option<mpsc::Receiver<Beacon>>,
    ) {
        loop {
            let deadline = [
                self.commands.next_deadline(),
                self.params.next_deadline(),
                self.discoveries.next_sweep(),
                self.identities.next_probe(),
                self.observations_due,
                Some(self.save_due),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(self.save_due);
            let wake = tokio::select! {
                biased;
                () = sleep_until(deadline.into()) => Wake::Timer,
                request = requests.recv() => Wake::Request(request),
                Some(event) = events.recv() => Wake::Event(event),
                Some(beacon) = async { beacons.as_mut()?.recv().await }, if beacons.is_some() => Wake::Beacon(beacon),
            };
            match wake {
                Wake::Timer => self.on_timers(clock()),
                Wake::Request(Some(request)) => self.on_request(request),
                Wake::Request(None) => {
                    self.save_floors(SigningSave::Durable);
                    return;
                }
                Wake::Event(event) => self.on_event(event),
                Wake::Beacon(beacon) => self.on_beacon(beacon),
            }
        }
    }

    fn on_timers(&mut self, now: Instant) {
        self.commands.expire(now);
        let links = &self.links;
        self.commands
            .resend(now, |sysid, link, message, past_mute| {
                resend_copy(links, sysid, link, message, past_mute)
            });
        // Every identity change publishes, and publishing fails the exchanges the gate refuses,
        // so a resend only ever goes on a link the gate allows.
        for (_, link, messages) in self.params.tick(now, AUTOPILOT_COMPONENT) {
            for message in messages {
                let _ = self.send(link, message);
            }
        }
        if self.identities.next_probe().is_some_and(|due| due <= now) {
            self.probe_identities(now);
        }
        if self.discoveries.next_sweep().is_some_and(|due| due <= now) {
            let at = crate::link_task::now();
            for link in self.discoveries.sweep(now) {
                if self.routes.heard_on(link).is_empty() {
                    tracing::info!(link = link.get(), "discovered link stopped beaconing");
                    self.remove_link(link, at);
                }
            }
        }
        if self.save_due <= now {
            self.save_due = now + SIGNING_SAVE_EVERY;
            self.save_floors(SigningSave::Periodic);
        }
        if self.observations_due.is_some_and(|due| due <= now) {
            self.observations_due = Some(now + SIGNING_OBSERVATIONS_EVERY);
            self.publish_observations();
        }
    }

    /// Publishes what every link saw of each signed vehicle, when any of it changed.
    fn publish_observations(&mut self) {
        let mut changed = std::mem::take(&mut self.observed_changed);
        for entry in self.links.values_mut() {
            changed |= entry.handle.observations_changed();
        }
        if !changed {
            return;
        }
        let mut merged: SigningObservations = self
            .signing
            .keys()
            .map(|sysid| {
                (
                    *sysid,
                    self.observed.get(sysid).copied().unwrap_or_default(),
                )
            })
            .collect();
        for entry in self.links.values() {
            for (sysid, seen) in entry.handle.signing_observations() {
                if let Some(total) = merged.get_mut(&sysid) {
                    merge_observation(total, &seen);
                }
            }
        }
        self.observations.send_if_modified(|current| {
            let changed = *current != merged;
            if changed {
                *current = merged;
            }
            changed
        });
    }

    /// Hands the floors to the writer: a periodic save when they advanced since the last time,
    /// a durable one always.
    fn save_floors(&mut self, how: SigningSave) {
        let Some(floors) = self.shared.floors_to_save(how) else {
            return;
        };
        if self.store.try_send(StoreOp::Save { floors, how }).is_err() {
            tracing::warn!("signing floor save dropped");
            self.shared.save_failed();
        }
    }

    fn set_signing(&mut self, table: SigningTable, at: Stamp) {
        self.shared.set_table(&table, at.mono);
        let table = Arc::new(table);
        self.signing = table.clone();
        // A route heard only unsigned from a vehicle whose unsigned frames are now dropped
        // carries nothing from here on; its link opens it again on a verified HEARTBEAT.
        let refused: Vec<(Sysid, LinkId)> = table
            .iter()
            .filter(|(_, entry)| entry.enforced())
            .flat_map(|(sysid, _)| {
                self.routes
                    .candidates(*sysid)
                    .into_iter()
                    .filter(|route| !route.signed)
                    .map(|route| (*sysid, route.link))
            })
            .collect();
        for (sysid, link) in refused {
            self.vehicle_gone(link, sysid, at);
        }
        for entry in self.links.values() {
            entry.handle.signing_changed();
        }
        // A key change: what was accepted under the old keys must stay a replay.
        self.save_floors(SigningSave::Durable);
        self.observed.retain(|sysid, _| table.contains_key(sysid));
        self.observed_changed = true;
        self.observations_due = (!table.is_empty()).then(|| clock() + SIGNING_OBSERVATIONS_EVERY);
        self.publish_observations();
        self.publish();
    }

    /// Spec FLT-23: every link stops accepting the vehicle's retired key through `version`.
    fn retire_key(&mut self, sysid: Sysid, version: u32) {
        self.shared.retire(sysid, version);
    }

    fn setup_signing(
        &mut self,
        sysid: Sysid,
        key: VersionedKey,
        via: LinkId,
        now: Instant,
    ) -> Result<(), SendError> {
        let route = self.ready_route(sysid, now)?;
        if route.link != via {
            tracing::warn!(
                sysid = sysid.get(),
                link = route.link.get(),
                expected = via.get(),
                "signing key not sent: the route moved to another link"
            );
            return Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute));
        }
        let entry = self.links.get(&route.link).ok_or(STOPPED)?;
        entry
            .handle
            .setup_signing(sysid, route.autopilot_component, key.key)
            .map_err(queue_error)?;
        tracing::info!(
            sysid = sysid.get(),
            link = route.link.get(),
            version = key.version,
            "signing key sent to the vehicle"
        );
        Ok(())
    }

    /// Asks every sysid still in conflict for AUTOPILOT_VERSION on each configured link that
    /// hears it, past the mute, after forgetting boards that stopped answering.
    fn probe_identities(&mut self, now: Instant) {
        let before = self.identities.conflicted();
        let conflicted = self.identities.probe(now);
        for sysid in &conflicted {
            for route in self.routes.candidates(*sysid) {
                let Some(entry) = self.links.get(&route.link) else {
                    continue;
                };
                let request = autopilot_version_request(sysid.get());
                let _ = entry.handle.send_past_mute(request, LINK_TASK_COMPONENT_ID);
            }
        }
        if conflicted != before {
            tracing::info!(?conflicted, "identity conflicts cleared by silence");
            self.publish();
        }
    }

    fn on_request(&mut self, request: Request) {
        let at = now();
        let now = at.mono;
        match request {
            Request::AddLink { spec, reply } => {
                let _ = reply.send(self.add_link(spec, at));
            }
            Request::RetireKey {
                sysid,
                version,
                reply,
            } => {
                self.retire_key(sysid, version);
                let _ = reply.send(Ok(()));
            }
            Request::AcknowledgeIdentity {
                sysid,
                board,
                reply,
            } => {
                let result = if self.identities.acknowledge(sysid, board, now) {
                    tracing::warn!(sysid = sysid.get(), ?board, "identity acknowledged");
                    self.publish();
                    Ok(())
                } else {
                    Err(LinkAdminError::UnknownBoard)
                };
                let _ = reply.send(result);
            }
            Request::ForgetVehicle { sysid, reply } => {
                let forgotten = !self.heard_real.contains(&sysid) && self.routes.forget(sysid);
                if forgotten {
                    self.identities.forget(sysid);
                    self.profiles.remove(&sysid);
                    self.commands.forget_vehicle(sysid);
                    self.publish();
                }
                let _ = reply.send(forgotten);
            }
            Request::RemoveLink { link, reply } => match self.remove_link(link, at) {
                Some(handle) => {
                    // Closing waits for the task to drop its socket; the actor does not wait.
                    tokio::spawn(async move {
                        handle.close().await;
                        let _ = reply.send(Ok(()));
                    });
                }
                None => {
                    let _ = reply.send(Err(LinkAdminError::UnknownLink(link)));
                }
            },
            Request::SetStreamRates { rates, reply } => {
                self.stream_rates = rates;
                for entry in self.links.values() {
                    entry
                        .handle
                        .set_stream_rate(rates.for_endpoint(&entry.spec.endpoint));
                }
                let _ = reply.send(());
            }
            Request::SetSigning { table, reply } => {
                self.set_signing(table, at);
                let _ = reply.send(());
            }
            Request::SetupSigning {
                sysid,
                key,
                via,
                reply,
            } => {
                let _ = reply.send(self.setup_signing(sysid, key, via, now));
            }
            Request::SigningRoute { sysid, reply } => {
                let route = self.ready_route(sysid, now).ok().and_then(|route| {
                    let entry = self.links.get(&route.link)?;
                    Some((route.link, entry.spec.endpoint.clone()))
                });
                let _ = reply.send(route);
            }
            Request::Command {
                sysid,
                component,
                command,
                by,
                earlier,
                reply,
            } => {
                let result = self.command(sysid, component, command, now);
                // Spec A-19: an operator flight request overrides earlier copies, sent or refused.
                if earlier == EarlierCopies::Stop {
                    self.commands.stop_resends(sysid, Some(Sent::of(&command)));
                }
                match result {
                    Ok(sent) => {
                        if component == TargetComponent::Autopilot {
                            self.commands.contradict(sent.key, sent.sent);
                        }
                        self.commands.insert(
                            sent.key,
                            sent.sent,
                            sent.copies,
                            sent.clean,
                            by,
                            now,
                            reply,
                        );
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Request::StopResends { sysid, keep, reply } => {
                self.commands
                    .stop_resends(sysid, keep.as_ref().map(Sent::of));
                let _ = reply.send(());
            }
            Request::ReadParam { sysid, name, reply } => match self.read_param(sysid, &name, now) {
                Ok((flight, link, convention)) => self.params.insert_single(
                    flight,
                    link,
                    sysid,
                    name,
                    ParamOp::Read,
                    convention,
                    now + PARAM_TIMEOUT,
                    reply,
                ),
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Request::WriteParam {
                sysid,
                name,
                value,
                ty,
                reply,
            } => match self.write_param(sysid, &name, value, ty, now) {
                Ok((flight, link, convention, wire)) => self.params.insert_single(
                    flight,
                    link,
                    sysid,
                    name,
                    ParamOp::Write { wire },
                    convention,
                    now + PARAM_TIMEOUT,
                    reply,
                ),
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Request::FetchParams { sysid, reply } => match self.fetch_params(sysid, now) {
                Ok((flight, link, convention)) => {
                    self.params
                        .insert_list(flight, link, sysid, convention, now, reply);
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Request::BeginMission { sysid, reply } => {
                let result = self.ready_route(sysid, now).and_then(|route| {
                    let requests = self.requests.upgrade().ok_or(STOPPED)?;
                    let flight = self.flights.claim(FlightKey::Mission(sysid))?;
                    let (end, ended) = watch::channel(None);
                    self.missions.retain(|open| !open.end.is_closed());
                    self.missions.push(OpenMission {
                        sysid,
                        link: route.link,
                        end,
                    });
                    let pinned = self.links.get(&route.link);
                    Ok(MissionTransaction {
                        sysid,
                        link: route.link,
                        component: route.autopilot_component,
                        profile: pinned
                            .and_then(|entry| entry.profiles.get(&sysid).copied())
                            .unwrap_or(Profile::Unresolved),
                        version: pinned.and_then(|entry| entry.versions.get(&sysid).copied()),
                        ended,
                        requests,
                        _flight: flight,
                    })
                });
                let _ = reply.send(result);
            }
            Request::MissionSend {
                sysid,
                link,
                message,
                reply,
            } => {
                let open = self
                    .missions
                    .iter()
                    .find(|open| open.sysid == sysid && open.link == link);
                let result = match open.map(|open| *open.end.borrow()) {
                    None => Err(STOPPED),
                    Some(Some(ended)) => Err(ended),
                    Some(None) => self.send(link, *message),
                };
                let _ = reply.send(result);
            }
        }
    }

    fn add_link(&mut self, spec: LinkSpec, at: Stamp) -> Result<LinkId, LinkAdminError> {
        if let Some((existing, _)) = self
            .links
            .iter()
            .find(|(_, entry)| entry.spec.endpoint == spec.endpoint)
        {
            return Err(LinkAdminError::EndpointInUse {
                existing: *existing,
            });
        }
        let id = LinkId::new(self.next_link);
        self.next_link += 1;
        let config = LinkConfig {
            stream_rate: self.stream_rates.for_endpoint(&spec.endpoint),
            signing: self.shared.clone(),
            accept_from: match spec.origin {
                LinkOrigin::Sim { peer, .. } => peer,
                _ => None,
            },
        };
        let handle = spawn_link(
            id,
            (self.connect)(&spec.endpoint),
            config,
            self.events_tx.clone(),
        );
        handle.set_muted(self.muted.clone());
        let muted = self.muted.clone();
        self.links.insert(
            id,
            LinkEntry {
                handle,
                spec,
                created: at,
                phase: LinkPhase::Opening { since: at },
                signing: BTreeMap::new(),
                last_heard: BTreeMap::new(),
                radio: None,
                profiles: BTreeMap::new(),
                versions: BTreeMap::new(),
                muted,
            },
        );
        self.publish();
        Ok(id)
    }

    fn remove_link(&mut self, link: LinkId, at: Stamp) -> Option<LinkHandle> {
        let entry = self.links.remove(&link)?;
        for (sysid, seen) in entry.handle.signing_observations() {
            if self.signing.contains_key(&sysid) {
                merge_observation(self.observed.entry(sysid).or_default(), &seen);
                self.observed_changed = true;
            }
        }
        self.discoveries.link_removed(link);
        self.commands.link_removed(link);
        self.link_gone(link, at);
        self.publish();
        Some(entry.handle)
    }

    /// The link no longer carries the vehicle.
    fn vehicle_gone(&mut self, link: LinkId, sysid: Sysid, since: Stamp) {
        let Some(entry) = self.links.get_mut(&link) else {
            return;
        };
        entry.profiles.remove(&sysid);
        entry.versions.remove(&sysid);
        self.end_missions(|open| open.sysid == sysid && open.link == link);
        self.routes.lost(sysid, link, since);
        self.identities.link_lost(sysid, link);
        self.forget_unheard();
        self.publish();
    }

    /// Every vehicle the link heard loses it, and the identity evidence it carried.
    fn link_gone(&mut self, link: LinkId, at: Stamp) {
        self.end_missions(|open| open.link == link);
        for sysid in self.routes.link_gone(link, at) {
            self.identities.link_lost(sysid, link);
        }
        self.forget_unheard();
    }

    /// The route a send to `sysid` may use now, or why there is none.
    fn ready_route(&self, sysid: Sysid, now: Instant) -> Result<Route, SendError> {
        let unavailable = |reason| Err(SendError::LinkUnavailable(reason));
        if self.routes.route(sysid).is_none() {
            return unavailable(LinkUnavailable::NoRoute);
        }
        let gate = self.identities.gate(sysid);
        if gate == Gate::Conflict {
            return unavailable(LinkUnavailable::IdentityConflict);
        }
        let Some(route) = self.routes.route_within(sysid, |link| gate.allows(link)) else {
            return unavailable(LinkUnavailable::IdentityRestricted);
        };
        if self.held(route.link, sysid, now) {
            return unavailable(LinkUnavailable::SigningPending);
        }
        Ok(route)
    }

    /// Spec A-16: the vehicle is signed and the link does not know its FC clock yet.
    fn held(&self, link: LinkId, sysid: Sysid, now: Instant) -> bool {
        if !self.signing.contains_key(&sysid) {
            return false;
        }
        let unheard = SigningPhase::Listening { opened: None };
        self.links.get(&link).is_some_and(|entry| {
            let phase = entry.signing.get(&sysid).copied().unwrap_or(unheard);
            phase.holds_commands(now)
        })
    }

    fn send(&self, link: LinkId, message: MavMessage) -> Result<(), SendError> {
        self.queue(link, message, false)
    }

    fn queue(&self, link: LinkId, message: MavMessage, past_mute: bool) -> Result<(), SendError> {
        queue_on(&self.links, link, message, past_mute)
    }

    /// Sends a command on its route. An emergency command goes on every link that hears the sysid
    /// instead while the identity gate refuses one of them (spec A-15 as decided, A-26), and only
    /// an ACK from a link the gate allows answers it cleanly.
    fn command(
        &mut self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        now: Instant,
    ) -> Result<SentCommand, SendError> {
        let sent = Sent::of(&command);
        let gate = self.identities.gate(sysid);
        let candidates = self.routes.candidates(sysid);
        let fan_out = sent.emergency() && candidates.iter().any(|route| !gate.allows(route.link));
        let routes = if fan_out {
            let routes: Vec<Route> = candidates
                .into_iter()
                .filter(|route| !self.held(route.link, sysid, now))
                .collect();
            if routes.is_empty() {
                return Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute));
            }
            routes
        } else {
            vec![self.ready_route(sysid, now)?]
        };
        let past_mute = gate == Gate::Conflict;
        let component = |route: &Route| match component {
            TargetComponent::Autopilot => route.autopilot_component,
            TargetComponent::Id(id) => id.get(),
        };
        let key = CommandKey::new(sysid, command.command(), component(&routes[0]));
        self.commands.admit(key, sent)?;
        let mut messages = Vec::new();
        let mut refused = SendError::LinkUnavailable(LinkUnavailable::NoRoute);
        for route in &routes {
            let target = Target {
                system: sysid.get(),
                component: component(route),
            };
            let message = command.to_message(target);
            match self.queue(route.link, message.clone(), past_mute) {
                Ok(()) => messages.push((route.link, message)),
                Err(error) => refused = error,
            }
        }
        if messages.is_empty() {
            return Err(refused);
        }
        let clean = messages
            .iter()
            .map(|(link, _)| *link)
            .filter(|link| gate.allows(*link))
            .collect();
        Ok(SentCommand {
            key,
            sent,
            copies: Copies {
                messages,
                past_mute,
            },
            clean,
        })
    }

    fn param_target(
        &self,
        sysid: Sysid,
        now: Instant,
    ) -> Result<(Route, ParamConvention), ParamError> {
        let route = self.ready_route(sysid, now).map_err(to_param_error)?;
        match self.profiles.get(&sysid) {
            Some(Profile::Resolved { firmware }) => Ok((route, ParamConvention::of(*firmware))),
            Some(Profile::Unsupported { mav_type }) => Err(ParamError::VehicleUnsupported {
                mav_type: *mav_type,
            }),
            _ => Err(ParamError::ProfileUnresolved),
        }
    }

    fn read_param(
        &mut self,
        sysid: Sysid,
        name: &ParamName,
        now: Instant,
    ) -> Result<(Flight, LinkId, ParamConvention), ParamError> {
        let (route, convention) = self.param_target(sysid, now)?;
        let key = FlightKey::Param {
            sysid,
            name: name.clone(),
        };
        let flight = self.flights.claim(key).map_err(to_param_error)?;
        let request = request_read(sysid, route.autopilot_component, name);
        self.send(route.link, request).map_err(to_param_error)?;
        Ok((flight, route.link, convention))
    }

    fn write_param(
        &mut self,
        sysid: Sysid,
        name: &ParamName,
        value: f64,
        ty: ParamType,
        now: Instant,
    ) -> Result<(Flight, LinkId, ParamConvention, f32), ParamError> {
        let (route, convention) = self.param_target(sysid, now)?;
        let wire = convention.encode(value, ty).map_err(ParamError::Encode)?;
        let key = FlightKey::Param {
            sysid,
            name: name.clone(),
        };
        let flight = self.flights.claim(key).map_err(to_param_error)?;
        let request = MavMessage::PARAM_SET(PARAM_SET_DATA {
            param_value: wire,
            target_system: sysid.get(),
            target_component: route.autopilot_component,
            param_id: name.as_str().into(),
            param_type: ty.to_mav(),
        });
        self.send(route.link, request).map_err(to_param_error)?;
        Ok((flight, route.link, convention, wire))
    }

    fn fetch_params(
        &mut self,
        sysid: Sysid,
        now: Instant,
    ) -> Result<(Flight, LinkId, ParamConvention), ParamError> {
        let (route, convention) = self.param_target(sysid, now)?;
        let flight = self
            .flights
            .claim(FlightKey::ParamList(sysid))
            .map_err(to_param_error)?;
        let request = request_list(sysid, route.autopilot_component);
        self.send(route.link, request).map_err(to_param_error)?;
        Ok((flight, route.link, convention))
    }

    fn on_event(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Frame(frame) => {
                if self.links.contains_key(&frame.link) && self.on_frame(&frame) {
                    let _ = self.frames.send(frame);
                }
            }
            LinkEvent::Phase { link, phase } => {
                let Some(entry) = self.links.get_mut(&link) else {
                    return;
                };
                entry.phase = phase;
                if let LinkPhase::Dead { since } = phase {
                    self.link_gone(link, since);
                }
                self.publish();
            }
            LinkEvent::VehicleHeard {
                link,
                sysid,
                autopilot_component,
                signed,
                at,
            } => {
                let Some(entry) = self.links.get(&link) else {
                    return;
                };
                if !self.admits(link, sysid) {
                    return;
                }
                let route = Route {
                    link,
                    autopilot_component,
                    rank: entry.rank(),
                    signed,
                    last_heartbeat: at,
                };
                self.heard(sysid, route);
            }
            LinkEvent::VehicleExpired {
                link,
                sysid,
                last_heartbeat,
            } => {
                let since = Stamp {
                    wall: last_heartbeat.wall + HEARTBEAT_TIMEOUT,
                    mono: last_heartbeat.mono + HEARTBEAT_TIMEOUT,
                };
                self.vehicle_gone(link, sysid, since);
            }
            LinkEvent::VehicleRefused { link, sysid, at } => self.vehicle_gone(link, sysid, at),
            LinkEvent::Signing { link, sysid, phase } => {
                if let Some(entry) = self.links.get_mut(&link) {
                    entry.signing.insert(sysid, phase);
                }
            }
            LinkEvent::TimeSync {
                link,
                sysid,
                fc_boot_ns,
                utc_ns,
                sigma_ns,
                received,
            } => {
                // Spec A-15: only a link the identity gate allows speaks for the sysid's clock.
                let trusted = self.admits(link, sysid)
                    && self.routes.candidate(sysid, link).is_some()
                    && self.identities.gate(sysid).allows(link);
                if trusted {
                    let _ = self
                        .anchors
                        .send(ops_api::AnchorFeed::Anchor(ops_api::ClockAnchor {
                            sysid,
                            link,
                            fc_boot_ns,
                            utc_ns,
                            sigma_ns,
                            received,
                        }));
                }
            }
        }
    }

    /// Whether the link may speak for `sysid`. A discovered link speaks only for the sysids that
    /// beaconed for it and that no configured link ever heard. A sim link speaks only for its own
    /// sysid, and only until another link hears it.
    fn admits(&self, link: LinkId, sysid: Sysid) -> bool {
        self.links
            .get(&link)
            .is_some_and(|entry| match entry.spec.origin {
                LinkOrigin::Discovered => {
                    self.discoveries.bound(link, sysid) && !self.routes.known_elsewhere(sysid)
                }
                LinkOrigin::Sim { sysid: own, .. } => {
                    own == sysid && !self.heard_real.contains(&sysid)
                }
                LinkOrigin::Fixed | LinkOrigin::Manual | LinkOrigin::Registry => true,
            })
    }

    fn heard(&mut self, sysid: Sysid, route: Route) {
        if route.rank != Rank::Discovered {
            self.release_discovered(sysid, route.last_heartbeat);
        }
        if !self.is_sim(route.link) {
            self.heard_real.insert(sysid);
            self.release_sim(sysid, route.last_heartbeat);
        }
        self.routes.heard(sysid, route);
        if self.routes.signed(sysid) {
            self.identities.signed_route(sysid);
        }
        self.publish();
    }

    fn is_sim(&self, link: LinkId) -> bool {
        self.links
            .get(&link)
            .is_some_and(|entry| matches!(entry.spec.origin, LinkOrigin::Sim { .. }))
    }

    /// Another link hears `sysid`: a sim link that did gives the vehicle up, so commands for it
    /// never go to the simulator.
    fn release_sim(&mut self, sysid: Sysid, at: Stamp) {
        let sims: Vec<LinkId> = self
            .routes
            .candidates(sysid)
            .iter()
            .map(|route| route.link)
            .filter(|link| self.is_sim(*link))
            .collect();
        for link in sims {
            tracing::error!(
                sysid = sysid.get(),
                link = link.get(),
                "a sim link's sysid is heard on another link; the sim link gives it up"
            );
            self.end_missions(|open| open.sysid == sysid && open.link == link);
            self.routes.lost(sysid, link, at);
            self.identities.link_lost(sysid, link);
        }
    }

    /// Acts on a frame. False when the frame must not reach anyone: a discovered link sent it
    /// for a sysid that did not beacon for it.
    fn on_frame(&mut self, frame: &MavlinkFrame) -> bool {
        if let MavMessage::RADIO_STATUS(radio) = &frame.message {
            self.on_radio_status(frame.link, radio, frame.received);
        }
        let Some(sysid) = u8::try_from(frame.header.system_id)
            .ok()
            .and_then(Sysid::new)
        else {
            return true;
        };
        if !self.admits(frame.link, sysid) {
            return false;
        }
        let component = frame.header.component_id;
        let route = self.routes.route(sysid);
        let from_autopilot = matches!(component, 0 | 1)
            || route.is_some_and(|route| route.autopilot_component == component);
        match &frame.message {
            MavMessage::HEARTBEAT(heartbeat) => {
                if autopilot_heartbeat(&frame.header, &frame.message).is_none() {
                    return true;
                }
                let profile = Profile::from_heartbeat(heartbeat);
                self.commands.on_heartbeat(
                    sysid,
                    frame.link,
                    HeartbeatState::of(heartbeat),
                    frame.received.mono,
                    self.identities.gate(sysid).allows(frame.link),
                );
                if let Some(entry) = self.links.get_mut(&frame.link) {
                    entry.last_heard.insert(sysid, frame.received.mono);
                    entry.profiles.insert(sysid, profile);
                }
                self.profiles.insert(sysid, profile);
                if let Some(candidate) = self.routes.candidate(sysid, frame.link) {
                    let route = Route {
                        signed: frame.signed,
                        last_heartbeat: frame.received,
                        ..candidate
                    };
                    self.heard(sysid, route);
                }
            }
            MavMessage::COMMAND_ACK(data) => {
                let ack = Ack {
                    link: frame.link,
                    sysid,
                    source_component: component,
                    data,
                    seq: frame.header.sequence,
                    autopilot_component: route.map(|route| route.autopilot_component),
                };
                self.commands.on_ack(&ack, frame.received.mono);
            }
            MavMessage::PARAM_VALUE(value) if from_autopilot => {
                self.params.on_value(frame.link, sysid, value);
            }
            MavMessage::AUTOPILOT_VERSION(version) if from_autopilot => {
                if let (Some(entry), Some(firmware)) = (
                    self.links.get_mut(&frame.link),
                    FirmwareVersion::from_autopilot_version(version),
                ) {
                    entry.versions.insert(sysid, firmware);
                }
                let evidence_link = self.routes.candidate(sysid, frame.link).is_some()
                    && self
                        .links
                        .get(&frame.link)
                        .is_some_and(|entry| entry.spec.origin != LinkOrigin::Discovered);
                let Some(board) = board_of(version).filter(|_| evidence_link) else {
                    return true;
                };
                let evidence = Evidence {
                    link: frame.link,
                    board,
                    signed: frame.signed,
                    at: frame.received.mono,
                };
                if self
                    .identities
                    .observe(sysid, evidence, self.routes.signed(sysid))
                {
                    tracing::error!(sysid = sysid.get(), "two devices answer as one sysid");
                    let now = frame.received.mono;
                    self.commands
                        .fail_vehicle(sysid, SendError::LinkUnavailable(CONFLICT), now);
                }
                self.publish();
            }
            _ => {}
        }
        true
    }

    fn on_beacon(&mut self, beacon: Beacon) {
        let Some(link_port) = self.link_port else {
            return;
        };
        let at = now();
        if let Some(Err(rejection)) = self.shared.check_beacon(&beacon) {
            let seen = self.observed.entry(beacon.sysid).or_default();
            seen.beacon_rejected = Some((rejection, at));
            seen.counts.beacon_rejected += 1;
            self.observed_changed = true;
            return;
        }
        if self.routes.known_elsewhere(beacon.sysid) {
            return;
        }
        let links = &self.links;
        let silence = |link: LinkId| {
            links
                .get(&link)
                .map_or(Duration::MAX, |entry| entry.silence(beacon.sysid, at.mono))
        };
        let host = match self.discoveries.observe(beacon, at.mono, silence) {
            Discovery::Keep => return,
            Discovery::Add { host } => host,
            Discovery::Replace { old, host } => {
                tracing::info!(sysid = beacon.sysid.get(), %host, "discovered vehicle moved");
                if self.discoveries.unbind(beacon.sysid) {
                    self.remove_link(old, at);
                }
                host
            }
        };
        self.add_discovered(beacon.sysid, host, link_port, at);
    }

    /// Opens a discovered link for `sysid`, or binds it to the discovered link already open to
    /// the address. A link someone configured to the same address is left alone.
    fn add_discovered(&mut self, sysid: Sysid, host: IpAddr, port: NonZeroU16, at: Stamp) {
        let Some(host_name) = Host::new(&host.to_string()) else {
            return;
        };
        let endpoint = LinkEndpoint::UdpClient {
            host: host_name,
            port,
        };
        let existing = self
            .links
            .iter()
            .find(|(_, entry)| entry.spec.endpoint == endpoint)
            .map(|(id, entry)| (*id, entry.spec.origin));
        let link = match existing {
            Some((link, LinkOrigin::Discovered)) => {
                if self.discoveries.sysids_on(link) >= MAX_SYSIDS_PER_DISCOVERED_LINK {
                    tracing::warn!(sysid = sysid.get(), %host, "too many sysids on one address");
                    return;
                }
                link
            }
            Some(_) => return,
            None => {
                let discovered = self
                    .links
                    .values()
                    .filter(|entry| entry.spec.origin == LinkOrigin::Discovered)
                    .count();
                if discovered >= MAX_DISCOVERED_LINKS {
                    tracing::warn!(sysid = sysid.get(), %host, "too many discovered links");
                    return;
                }
                let spec = LinkSpec {
                    endpoint,
                    role: LinkRole::Recovery,
                    origin: LinkOrigin::Discovered,
                };
                let Ok(link) = self.add_link(spec, at) else {
                    return;
                };
                link
            }
        };
        self.discoveries.bind(sysid, link, host, at.mono);
    }

    /// A configured link heard `sysid`: the discovered link bound to it lets it go, and closes
    /// when it serves nobody else and hears nothing.
    fn release_discovered(&mut self, sysid: Sysid, at: Stamp) {
        let Some(link) = self.discoveries.link_of(sysid) else {
            return;
        };
        tracing::info!(
            sysid = sysid.get(),
            link = link.get(),
            "configured link took a discovered vehicle"
        );
        let empty = self.discoveries.unbind(sysid);
        self.routes.lost(sysid, link, at);
        if empty && self.routes.heard_on(link).is_empty() {
            self.remove_link(link, at);
        }
    }

    /// Open and conflicted identity records end when the vehicle is silent on every link, and the
    /// mute with them. A kept board stays (A-15).
    fn forget_unheard(&mut self) {
        let routes = &self.routes;
        self.identities.retain(|sysid| !routes.unheard(sysid));
    }

    /// Ends the mission exchanges whose link stopped hearing their vehicle. Whatever answers there
    /// next may be another board.
    fn end_missions(&mut self, lost: impl Fn(&OpenMission) -> bool) {
        self.missions.retain(|open| {
            if lost(open) {
                open.end.send_replace(Some(STOPPED));
            }
            !lost(open) && !open.end.is_closed()
        });
    }

    /// Ends the parameter and mission exchanges pinned to a link the identity gate no longer
    /// allows for their vehicle, and makes an ACK from such a link ambiguous for a command still
    /// waiting (A-15).
    fn close_refused_exchanges(&mut self, gates: &BTreeMap<Sysid, Gate>) {
        let refusal = |gate: &Gate| match gate {
            Gate::Open => None,
            Gate::Conflict => Some(LinkUnavailable::IdentityConflict),
            Gate::Kept(_) => Some(LinkUnavailable::IdentityRestricted),
        };
        for (sysid, gate) in gates {
            if let Some(reason) = refusal(gate) {
                let refused = |link| !gate.allows(link);
                self.params
                    .fail(*sysid, refused, &ParamError::LinkUnavailable(reason));
                self.commands.distrust(*sysid, refused);
            }
        }
        self.missions.retain(|open| {
            let gate = gates.get(&open.sysid).unwrap_or(&Gate::Open);
            match refusal(gate).filter(|_| !gate.allows(open.link)) {
                Some(reason) => {
                    open.end
                        .send_replace(Some(SendError::LinkUnavailable(reason)));
                    false
                }
                None => !open.end.is_closed(),
            }
        });
    }

    /// A telemetry radio reports with its own system id, so the status belongs to the link. A
    /// discovered link speaks only for the vehicles that beaconed for it, not for a radio.
    fn on_radio_status(&mut self, link: LinkId, radio: &RADIO_STATUS_DATA, at: Stamp) {
        let Some(entry) = self
            .links
            .get_mut(&link)
            .filter(|entry| entry.spec.origin != LinkOrigin::Discovered)
        else {
            return;
        };
        let known = |value: u8| (value != u8::MAX).then_some(value);
        entry.radio = Some(RadioStatus {
            rssi: known(radio.rssi),
            remote_rssi: known(radio.remrssi),
            noise: known(radio.noise),
            remote_noise: known(radio.remnoise),
            at,
        });
        self.publish();
    }

    /// Applies the identity gates to open exchanges, then publishes the mute list, link statuses
    /// and vehicle links when they changed.
    fn publish(&mut self) {
        let gates: BTreeMap<Sysid, Gate> = self
            .routes
            .vehicles()
            .map(|sysid| (sysid, self.identities.gate(sysid)))
            .collect();
        self.close_refused_exchanges(&gates);
        let changed: BTreeSet<Sysid> = self
            .gates
            .keys()
            .chain(gates.keys())
            .filter(|sysid| self.gates.get(sysid) != gates.get(sysid))
            .copied()
            .collect();
        for sysid in changed {
            let _ = self.anchors.send(ops_api::AnchorFeed::Reset(sysid));
        }
        self.gates.clone_from(&gates);
        self.muted = Arc::new(self.identities.conflicted());
        for entry in self.links.values_mut() {
            let wanted = match entry.spec.origin {
                // A displaced sim link asks the simulator for nothing more.
                LinkOrigin::Sim { sysid, .. } if self.heard_real.contains(&sysid) => {
                    let mut muted = (*self.muted).clone();
                    muted.insert(sysid);
                    Arc::new(muted)
                }
                _ => self.muted.clone(),
            };
            if wanted != entry.muted {
                entry.handle.set_muted(wanted.clone());
                entry.muted = wanted;
            }
        }
        let statuses: Vec<LinkStatus> = self
            .links
            .iter()
            .map(|(id, entry)| {
                let vehicles = self.routes.heard_on(*id);
                let restricted = vehicles
                    .iter()
                    .copied()
                    .filter(|sysid| gates.get(sysid).is_some_and(|gate| !gate.allows(*id)))
                    .collect();
                let (verified, unverified): (Vec<Sysid>, Vec<Sysid>) = vehicles
                    .iter()
                    .copied()
                    .filter(|sysid| self.signing.contains_key(sysid))
                    .partition(|sysid| {
                        let heard = self.routes.candidate(*sysid, *id);
                        heard.is_some_and(|route| route.signed)
                    });
                let signing =
                    (!verified.is_empty() || !unverified.is_empty()).then_some(LinkSigningStatus {
                        verified,
                        unverified,
                    });
                LinkStatus {
                    id: *id,
                    endpoint: entry.spec.endpoint.clone(),
                    role: entry.spec.role,
                    origin: entry.spec.origin,
                    phase: entry.phase,
                    vehicles,
                    restricted,
                    signing,
                    radio: entry.radio,
                }
            })
            .collect();
        self.statuses.send_if_modified(|current| {
            let changed = *current != statuses;
            if changed {
                *current = statuses;
            }
            changed
        });
        let vehicles: BTreeMap<Sysid, VehicleLink> = self
            .routes
            .vehicles()
            .map(|sysid| {
                let gate = &gates[&sysid];
                let link = VehicleLink {
                    link: self.routes.state(sysid, |link| gate.allows(link)),
                    identity: self.identities.state(sysid),
                    boards: self.identities.boards(sysid),
                    sim: !self.heard_real.contains(&sysid),
                    sole_boards: self.identities.sole_boards(sysid),
                };
                (sysid, link)
            })
            .collect();
        self.vehicles.send_if_modified(|current| {
            let changed = **current != vehicles;
            if changed {
                *current = Arc::new(vehicles);
            }
            changed
        });
    }
}
