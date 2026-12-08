//! The link manager: one actor that owns every link task and the `sysid -> Route` table, and
//! through them every frame the GCS sends to a vehicle.
//!
//! A send passes, in order, the identity check (A-15), the route (A-21), the signing hold (A-16)
//! and single flight (A-17), then waits for the reply that matches it exactly (A-18).
//!
//! The actor never waits on anyone. Callers get answers on oneshot channels, readers watch
//! snapshots, frame subscribers read a broadcast that drops what a slow reader misses, and link
//! tasks take messages through `try_send`. Its only awaits are its own inputs and timers.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ops_api::link::BoxFuture;
use ops_api::{
    Host, IdentityState, LinkAdminError, LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkPhase,
    LinkRole, LinkSigning, LinkSpec, LinkState, LinkStatus, LinkUnavailable, MavlinkFrame,
    ParamError, ParamName, ParamReading, SendError, SigningTimestampStore, Stamp, Sysid,
    TargetComponent,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavMessage, PARAM_SET_DATA};
use simi_mavlink::{CommandLong, ParamConvention, ParamType, Profile, Target};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::sleep_until;

use crate::ack::{ACK_TIMEOUT, Ack, CommandKey, CommandWaits, Flight, FlightKey, InFlight};
use crate::beacon::{Beacon, Discoveries, Discovery, MAX_DISCOVERED_LINKS};
use crate::codec::autopilot_heartbeat;
use crate::identity::{Board, Evidence, Identities};
use crate::link_task::{
    AUTOPILOT_COMPONENT, HEARTBEAT_TIMEOUT, LinkConfig, LinkEvent, LinkHandle, QueueError,
    StreamRate, clock, now, spawn_link,
};
use crate::params::{PARAM_TIMEOUT, ParamOp, ParamWaits, request_list, request_read};
use crate::routes::{Rank, Route, RouteTable};
use crate::signing::SigningPhase;
use crate::transport::{Connect, EndpointConnector};

const EVENT_QUEUE: usize = 4_096;
const REQUEST_QUEUE: usize = 256;
const FRAME_BROADCAST: usize = 4_096;
/// How often each signed link's newest signing timestamp goes to the store. The MAVLink signing
/// spec asks for at least once a minute.
const SIGNING_SAVE_EVERY: Duration = Duration::from_secs(30);
const CONFLICT: LinkUnavailable = LinkUnavailable::IdentityConflict;

/// How the manager starts.
pub struct ManagerConfig {
    pub stream_rate: StreamRate,
    /// Beacons from [`crate::listen_beacons`], when discovery runs.
    pub discovery: Option<DiscoveryInput>,
    /// Where signed links keep their replay floor across restarts.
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
}

pub type VehicleLinks = Arc<BTreeMap<Sysid, VehicleLink>>;

/// The single in-flight mission exchange with one vehicle, pinned to the link it started on.
/// Another mission exchange for the same vehicle is refused while this one lives; commands and
/// parameters are not.
#[derive(Debug)]
pub struct MissionTransaction {
    sysid: Sysid,
    link: LinkId,
    _flight: Flight,
}

impl MissionTransaction {
    pub fn sysid(&self) -> Sysid {
        self.sysid
    }

    pub fn link(&self) -> LinkId {
        self.link
    }
}

/// The handle every other area uses. Dropping the last clone stops the manager and every link.
#[derive(Debug, Clone)]
pub struct LinkManager {
    requests: mpsc::Sender<Request>,
    statuses: watch::Receiver<Vec<LinkStatus>>,
    vehicles: watch::Receiver<VehicleLinks>,
    frames: broadcast::Sender<MavlinkFrame>,
}

type Reply<T> = oneshot::Sender<T>;

#[derive(Debug)]
enum Request {
    AddLink {
        spec: LinkSpec,
        reply: Reply<Result<LinkId, LinkAdminError>>,
    },
    RemoveLink {
        link: LinkId,
        reply: Reply<Result<(), LinkAdminError>>,
    },
    SetSigning {
        link: LinkId,
        signing: Option<LinkSigning>,
        reply: Reply<Result<(), LinkAdminError>>,
    },
    Command {
        sysid: Sysid,
        component: TargetComponent,
        command: CommandLong,
        reply: Reply<Result<(), SendError>>,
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
        let (beacons, link_port) = match config.discovery {
            Some(input) => (Some(input.beacons), Some(input.link_port)),
            None => (None, None),
        };
        let actor = Actor {
            connect,
            stream_rate: config.stream_rate,
            signing_timestamps: config.signing_timestamps,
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
            discoveries: Discoveries::default(),
            link_port,
            muted: Arc::default(),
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
        }
    }

    /// Every frame any link received, after the manager acted on it. A reader that falls behind
    /// by more than the buffer loses the oldest frames, never the manager's time.
    pub fn subscribe_frames(&self) -> broadcast::Receiver<MavlinkFrame> {
        self.frames.subscribe()
    }

    pub fn vehicle_links(&self) -> watch::Receiver<VehicleLinks> {
        self.vehicles.clone()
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

    fn set_link_signing(
        &self,
        link: LinkId,
        signing: Option<LinkSigning>,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        Box::pin(async move {
            self.ask(|reply| Request::SetSigning {
                link,
                signing,
                reply,
            })
            .await
            .unwrap_or(Err(LinkAdminError::ManagerStopped))
        })
    }

    fn send_command_long(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: CommandLong,
    ) -> BoxFuture<'_, Result<(), SendError>> {
        Box::pin(async move {
            self.ask(|reply| Request::Command {
                sysid,
                component,
                command,
                reply,
            })
            .await
            .unwrap_or(Err(STOPPED))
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
    /// `None` on an unsigned link.
    signing: Option<SigningPhase>,
    /// The signing timestamp last given to the store.
    saved_timestamp: u64,
    /// When each vehicle's autopilot HEARTBEAT was last heard on this link.
    last_heard: BTreeMap<Sysid, Instant>,
}

impl LinkEntry {
    fn rank(&self) -> Rank {
        match self.spec.origin {
            LinkOrigin::Discovered => Rank::Discovered,
            _ => Rank::Configured(self.spec.role),
        }
    }

    fn save_signing_timestamp(&mut self, store: &dyn SigningTimestampStore) {
        let newest = self.handle.signing_timestamp();
        if self.spec.signing.is_some() && newest > self.saved_timestamp {
            store.save(&self.spec.endpoint, newest);
            self.saved_timestamp = newest;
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
    stream_rate: StreamRate,
    signing_timestamps: Arc<dyn SigningTimestampStore>,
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
    discoveries: Discoveries,
    link_port: Option<NonZeroU16>,
    muted: Arc<BTreeSet<Sysid>>,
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

fn to_param_error(error: SendError) -> ParamError {
    match error {
        SendError::LinkUnavailable(unavailable) => ParamError::LinkUnavailable(unavailable),
        SendError::RequestInFlight => ParamError::RequestInFlight,
        SendError::NoAck | SendError::VehicleRejected(_) => ParamError::NoResponse,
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
                    self.save_signing_timestamps();
                    return;
                }
                Wake::Event(event) => self.on_event(event),
                Wake::Beacon(beacon) => self.on_beacon(beacon),
            }
        }
    }

    fn on_timers(&mut self, now: Instant) {
        self.commands.expire(now);
        for (sysid, messages) in self.params.tick(now, AUTOPILOT_COMPONENT) {
            let Ok(route) = self.ready_route(sysid, now) else {
                continue;
            };
            for message in messages {
                let _ = self.send(route.link, message);
            }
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
            self.save_signing_timestamps();
        }
    }

    fn save_signing_timestamps(&mut self) {
        for entry in self.links.values_mut() {
            entry.save_signing_timestamp(&*self.signing_timestamps);
        }
    }

    fn on_request(&mut self, request: Request) {
        let at = now();
        let now = at.mono;
        match request {
            Request::AddLink { spec, reply } => {
                let _ = reply.send(self.add_link(spec, at));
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
            Request::SetSigning {
                link,
                signing,
                reply,
            } => {
                let _ = reply.send(self.set_signing(link, signing));
            }
            Request::Command {
                sysid,
                component,
                command,
                reply,
            } => match self.command(sysid, component, command, now) {
                Ok((key, flight, link)) => {
                    self.commands
                        .insert(key, flight, link, now + ACK_TIMEOUT, reply);
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Request::ReadParam { sysid, name, reply } => match self.read_param(sysid, &name, now) {
                Ok((flight, convention)) => self.params.insert_single(
                    flight,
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
                Ok((flight, convention, wire)) => self.params.insert_single(
                    flight,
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
                Ok((flight, convention)) => {
                    self.params
                        .insert_list(flight, sysid, convention, now, reply);
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            Request::BeginMission { sysid, reply } => {
                let result = self.ready_route(sysid, now).and_then(|route| {
                    let flight = self.flights.claim(FlightKey::Mission(sysid))?;
                    Ok(MissionTransaction {
                        sysid,
                        link: route.link,
                        _flight: flight,
                    })
                });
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
        let replay_floor = self.signing_timestamps.load(&spec.endpoint).unwrap_or(0);
        let config = LinkConfig {
            stream_rate: self.stream_rate,
            signing: spec.signing.clone(),
            replay_floor,
        };
        let handle = spawn_link(
            id,
            (self.connect)(&spec.endpoint),
            config,
            self.events_tx.clone(),
        );
        handle.set_muted(self.muted.clone());
        let signing = spec
            .signing
            .as_ref()
            .map(|_| SigningPhase::Listening { opened: None });
        self.links.insert(
            id,
            LinkEntry {
                handle,
                spec,
                created: at,
                phase: LinkPhase::Opening { since: at },
                signing,
                saved_timestamp: replay_floor,
                last_heard: BTreeMap::new(),
            },
        );
        self.publish();
        Ok(id)
    }

    fn remove_link(&mut self, link: LinkId, at: Stamp) -> Option<LinkHandle> {
        let mut entry = self.links.remove(&link)?;
        entry.save_signing_timestamp(&*self.signing_timestamps);
        self.discoveries.link_removed(link);
        self.link_gone(link, at);
        self.publish();
        Some(entry.handle)
    }

    /// Every vehicle the link heard loses it, and the identity evidence it carried.
    fn link_gone(&mut self, link: LinkId, at: Stamp) {
        for sysid in self.routes.link_gone(link, at) {
            self.identities.link_lost(sysid, link);
        }
        self.forget_unheard();
    }

    fn set_signing(
        &mut self,
        link: LinkId,
        signing: Option<LinkSigning>,
    ) -> Result<(), LinkAdminError> {
        let entry = self
            .links
            .get_mut(&link)
            .ok_or(LinkAdminError::UnknownLink(link))?;
        entry.handle.set_signing(signing.clone());
        entry.signing = match (&signing, entry.signing) {
            (None, _) => None,
            (Some(_), Some(phase)) => Some(phase),
            (Some(_), None) => Some(SigningPhase::Listening { opened: None }),
        };
        entry.spec.signing = signing;
        Ok(())
    }

    /// The route a send to `sysid` may use now, or why there is none.
    fn ready_route(&self, sysid: Sysid, now: Instant) -> Result<Route, SendError> {
        let unavailable = |reason| Err(SendError::LinkUnavailable(reason));
        if self.identities.in_conflict(sysid) {
            return unavailable(LinkUnavailable::IdentityConflict);
        }
        let Some(route) = self.routes.route(sysid) else {
            return unavailable(LinkUnavailable::NoRoute);
        };
        let held = self
            .links
            .get(&route.link)
            .and_then(|entry| entry.signing)
            .is_some_and(|phase| phase.holds_commands(now));
        if held {
            return unavailable(LinkUnavailable::SigningPending);
        }
        Ok(route)
    }

    fn send(&self, link: LinkId, message: MavMessage) -> Result<(), SendError> {
        let entry = self
            .links
            .get(&link)
            .ok_or(SendError::LinkUnavailable(LinkUnavailable::NoRoute))?;
        entry.handle.send(message).map_err(|error| {
            SendError::LinkUnavailable(match error {
                QueueError::Full => LinkUnavailable::Congested,
                QueueError::Closed => LinkUnavailable::NoRoute,
            })
        })
    }

    fn command(
        &mut self,
        sysid: Sysid,
        component: TargetComponent,
        command: CommandLong,
        now: Instant,
    ) -> Result<(CommandKey, Flight, LinkId), SendError> {
        let route = self.ready_route(sysid, now)?;
        let component = match component {
            TargetComponent::Autopilot => route.autopilot_component,
            TargetComponent::Id(id) => id.get(),
        };
        let key = CommandKey::new(sysid, command.command(), component);
        let flight = self.flights.claim(FlightKey::Command(key))?;
        let target = Target {
            system: sysid.get(),
            component,
        };
        self.send(route.link, command.to_message(target))?;
        Ok((key, flight, route.link))
    }

    fn param_target(
        &self,
        sysid: Sysid,
        now: Instant,
    ) -> Result<(Route, ParamConvention), ParamError> {
        let route = self.ready_route(sysid, now).map_err(to_param_error)?;
        match self.profiles.get(&sysid) {
            Some(Profile::Resolved { firmware, .. }) => Ok((route, ParamConvention::of(*firmware))),
            _ => Err(ParamError::ProfileUnresolved),
        }
    }

    fn read_param(
        &mut self,
        sysid: Sysid,
        name: &ParamName,
        now: Instant,
    ) -> Result<(Flight, ParamConvention), ParamError> {
        let (route, convention) = self.param_target(sysid, now)?;
        let key = FlightKey::Param {
            sysid,
            name: name.clone(),
        };
        let flight = self.flights.claim(key).map_err(to_param_error)?;
        let request = request_read(sysid, route.autopilot_component, name);
        self.send(route.link, request).map_err(to_param_error)?;
        Ok((flight, convention))
    }

    fn write_param(
        &mut self,
        sysid: Sysid,
        name: &ParamName,
        value: f64,
        ty: ParamType,
        now: Instant,
    ) -> Result<(Flight, ParamConvention, f32), ParamError> {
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
        Ok((flight, convention, wire))
    }

    fn fetch_params(
        &mut self,
        sysid: Sysid,
        now: Instant,
    ) -> Result<(Flight, ParamConvention), ParamError> {
        let (route, convention) = self.param_target(sysid, now)?;
        let flight = self
            .flights
            .claim(FlightKey::ParamList(sysid))
            .map_err(to_param_error)?;
        let request = request_list(sysid, route.autopilot_component);
        self.send(route.link, request).map_err(to_param_error)?;
        Ok((flight, convention))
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
                if !self.links.contains_key(&link) {
                    return;
                }
                let since = Stamp {
                    wall: last_heartbeat.wall + HEARTBEAT_TIMEOUT,
                    mono: last_heartbeat.mono + HEARTBEAT_TIMEOUT,
                };
                self.routes.lost(sysid, link, since);
                self.identities.link_lost(sysid, link);
                self.forget_unheard();
                self.publish();
            }
            LinkEvent::Signing { link, phase } => {
                if let Some(entry) = self.links.get_mut(&link) {
                    entry.signing = Some(phase);
                }
            }
            LinkEvent::KeysPromoted { link, signing } => {
                let Some(entry) = self.links.get_mut(&link) else {
                    return;
                };
                // A promotion of keys the operator has replaced since is stale.
                let rolled_out = entry
                    .spec
                    .signing
                    .as_ref()
                    .is_some_and(|keys| keys.pending.as_ref() == Some(&signing.current));
                if rolled_out {
                    tracing::info!(link = link.get(), "signing key promoted");
                    entry.spec.signing = Some(signing);
                }
            }
        }
    }

    /// Whether the link may speak for `sysid`. A discovered link speaks only for the sysids that
    /// beaconed for it.
    fn admits(&self, link: LinkId, sysid: Sysid) -> bool {
        self.links.get(&link).is_some_and(|entry| {
            entry.spec.origin != LinkOrigin::Discovered || self.discoveries.bound(link, sysid)
        })
    }

    fn heard(&mut self, sysid: Sysid, route: Route) {
        self.routes.heard(sysid, route);
        if self.routes.signed(sysid) {
            self.identities.signed_route(sysid);
        }
        self.publish();
    }

    /// Acts on a frame. False when the frame must not reach anyone: a discovered link sent it
    /// for a sysid that did not beacon for it.
    fn on_frame(&mut self, frame: &MavlinkFrame) -> bool {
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
                if let Some(entry) = self.links.get_mut(&frame.link) {
                    entry.last_heard.insert(sysid, frame.received.mono);
                }
                self.profiles
                    .insert(sysid, Profile::from_heartbeat(heartbeat));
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
                    autopilot_component: route.map(|route| route.autopilot_component),
                };
                self.commands.on_ack(&ack, frame.received.mono);
            }
            MavMessage::PARAM_VALUE(value) if from_autopilot => {
                self.params.on_value(sysid, value);
            }
            MavMessage::AUTOPILOT_VERSION(version) if from_autopilot => {
                let candidate = self.routes.candidate(sysid, frame.link).is_some();
                let Some(board) = Board::of(version).filter(|_| candidate) else {
                    return true;
                };
                let evidence = Evidence {
                    link: frame.link,
                    board,
                    signed: frame.signed,
                };
                if self
                    .identities
                    .observe(sysid, evidence, self.routes.signed(sysid))
                {
                    tracing::error!(sysid = sysid.get(), "two devices answer as one sysid");
                    let now = frame.received.mono;
                    self.commands
                        .fail_vehicle(sysid, SendError::LinkUnavailable(CONFLICT), now);
                    self.params
                        .fail_vehicle(sysid, &ParamError::LinkUnavailable(CONFLICT));
                    self.publish();
                }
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
            Some((link, LinkOrigin::Discovered)) => link,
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
                    signing: None,
                };
                let Ok(link) = self.add_link(spec, at) else {
                    return;
                };
                link
            }
        };
        self.discoveries.bind(sysid, link, host, at.mono);
    }

    /// Identity records end when the vehicle is silent on every link, and the mute with them.
    fn forget_unheard(&mut self) {
        let routes = &self.routes;
        self.identities.retain(|sysid| !routes.unheard(sysid));
    }

    /// Publishes the mute list, link statuses and vehicle links when they changed.
    fn publish(&mut self) {
        let muted = Arc::new(self.identities.conflicted());
        if muted != self.muted {
            self.muted = muted;
            for entry in self.links.values() {
                entry.handle.set_muted(self.muted.clone());
            }
        }
        let statuses: Vec<LinkStatus> = self
            .links
            .iter()
            .map(|(id, entry)| LinkStatus {
                id: *id,
                endpoint: entry.spec.endpoint.clone(),
                role: entry.spec.role,
                origin: entry.spec.origin,
                phase: entry.phase,
                vehicles: self.routes.heard_on(*id),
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
                let link = VehicleLink {
                    link: self.routes.state(sysid),
                    identity: self.identities.state(sysid),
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
