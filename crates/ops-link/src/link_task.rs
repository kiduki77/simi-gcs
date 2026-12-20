//! One tokio task per link. It owns the transport, sends the GCS HEARTBEAT and stream requests,
//! and decides link and route death from silence alone (spec A-20). Send errors are never
//! evidence: a UDP send succeeds into nothing, and a radio can lose the uplink while the downlink
//! still works.
//!
//! Signing is per vehicle (see [`crate::signing`]): every frame to a signed vehicle is signed with
//! that vehicle's key, and liveness is decided after the signature check, so an unsigned HEARTBEAT
//! from a vehicle that enforces signing keeps nothing alive.
//!
//! The task never waits on its manager. Phase, route and signing events queue inside the task
//! until the event channel has room; frames that find the channel full are dropped and counted. A
//! stalled manager therefore cannot stop the GCS HEARTBEAT, delay a death, or cause a false one.
//!
//! On every [`TIMESYNC_EVERY_BEATS`]th autopilot HEARTBEAT of a vehicle, from the first, it asks
//! that autopilot for its boot time with a targeted TIMESYNC, and reports each quick answer to a
//! request it still holds (design G6-18).
//!
//! All timing reads tokio's clock, so a test with paused time drives every deadline exactly.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{pending, ready};
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ops_api::link::BoxFuture;
use ops_api::{LinkId, LinkPhase, MavlinkFrame, SigningKey, SigningObservations, Stamp, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    AUTOPILOT_VERSION_DATA, CAMERA_TRIGGER_DATA, COMMAND_LONG_DATA, HEARTBEAT_DATA,
    HOME_POSITION_DATA, MavAutopilot, MavCmd, MavMessage, MavModeFlag, MavState, MavType,
    SETUP_SIGNING_DATA, SYSTEM_TIME_DATA,
};
use simi_mavlink::mavlink::{MavHeader, Message, MessageData};
use simi_mavlink::{GCS_COMPONENT_ID, GCS_SYSTEM_ID};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};

use crate::codec::{FrameParser, autopilot_heartbeat, encode};
use crate::route_expiry::VehicleRoutes;
use crate::signing::{Checked, SharedSigning, Signing, SigningPhase};
use crate::stream::StreamRate;
use crate::timesync::Pending;
use crate::transport::{Connect, Destination, Inbound, Transport};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
pub const STREAM_REQUEST_INTERVAL: Duration = Duration::from_secs(30);
/// Silence after the last autopilot HEARTBEAT that kills a link, and on a shared link one
/// vehicle's route.
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
/// Silence after the transport first opens, before any HEARTBEAT, that kills a link. Longer
/// because a vehicle that is still booting looks the same as a dead one.
pub const FIRST_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);

/// The component the link task's own requests come from. A COMMAND_ACK addressed back to it
/// answers the link task, never an operator command sent from [`GCS_COMPONENT_ID`].
pub const LINK_TASK_COMPONENT_ID: u8 = 25;

/// The commands the link task sends on its own. A COMMAND_ACK for one of these that does not say
/// who asked cannot be told apart from the link task's, so it never confirms an operator command.
pub const LINK_TASK_COMMANDS: [MavCmd; 2] = [
    MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL,
    MavCmd::MAV_CMD_REQUEST_MESSAGE,
];

/// The component every autopilot is addressed at. An autopilot that sends from component 0 is
/// answered here too.
pub(crate) const AUTOPILOT_COMPONENT: u8 = 1;

const REOPEN_DELAY: Duration = Duration::from_secs(1);
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// A write stuck this long means the peer stopped reading. The partial frame corrupts the stream,
/// so the transport is reopened. The link phase does not change.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);
const CONTROL_QUEUE: usize = 256;
/// Reads already waiting that a deadline check takes in first, so a HEARTBEAT that arrived while
/// the task was not scheduled still counts.
const DRAIN_MAX: usize = 256;
/// How often the task hands over what it saw of signed vehicles' frames, at most.
const OBSERVATIONS_EVERY: Duration = Duration::from_millis(250);

/// How a link starts.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub stream_rate: StreamRate,
    /// The signed vehicles every link shares: keys, replay floors and our clock toward each.
    pub signing: SharedSigning,
    /// Takes datagrams from this address alone when set; others are dropped unread.
    pub accept_from: Option<IpAddr>,
}

/// What a link task reports to its manager, in the order it happened.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every event is a frame; boxing would allocate once per frame"
)]
pub enum LinkEvent {
    /// A decoded frame that was not dropped by its vehicle's signature check, after the phase and
    /// route events it caused. Dropped, never delayed, when the event channel is full;
    /// [`LinkHandle::dropped_frames`] counts them.
    Frame(MavlinkFrame),
    /// Sent whenever the phase value changes, so `Alive` repeats with each autopilot HEARTBEAT.
    /// While the manager lags, queued `Alive` events collapse into the newest one.
    Phase { link: LinkId, phase: LinkPhase },
    /// A vehicle's autopilot was heard on this link for the first time since it last expired, or
    /// signed for the first time since then. `signed` tells whether that HEARTBEAT passed the
    /// signature check.
    VehicleHeard {
        link: LinkId,
        sysid: Sysid,
        autopilot_component: u8,
        signed: bool,
        at: Stamp,
    },
    /// The vehicle sent no autopilot HEARTBEAT on this link for [`HEARTBEAT_TIMEOUT`], whatever
    /// the other vehicles on the link did. Every vehicle on a dying link expires before the link
    /// reports `Dead`.
    VehicleExpired {
        link: LinkId,
        sysid: Sysid,
        last_heartbeat: Stamp,
    },
    /// The signing table now drops the vehicle's unsigned frames and the link heard it only
    /// unsigned, so its route here carries nothing until a verified HEARTBEAT (spec A-16).
    VehicleRefused {
        link: LinkId,
        sysid: Sysid,
        at: Stamp,
    },
    /// The link's standing with a signed vehicle's flight controller changed. Sent for the signed
    /// vehicles whose autopilot the link has heard, before the `VehicleHeard` of the first time.
    Signing {
        link: LinkId,
        sysid: Sysid,
        phase: SigningPhase,
    },
    /// The vehicle's autopilot answered one of this link's TIMESYNC requests within the round
    /// trip bound: its boot time `tc1`, the GCS wall time it maps to, and half the round trip.
    TimeSync {
        link: LinkId,
        sysid: Sysid,
        fc_boot_ns: u64,
        utc_ns: i64,
        sigma_ns: u64,
        received: Stamp,
    },
}

/// A message for the link task to send, and from which of our components.
#[derive(Debug)]
pub(crate) struct Outbound {
    payload: Payload,
    from: u8,
    /// Sent even to a vehicle muted for an identity conflict.
    past_mute: bool,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every payload is a message; boxing would allocate once per frame"
)]
enum Payload {
    Message(MavMessage),
    /// SETUP_SIGNING. The task fills in its signing timestamp when it sends, and the key stays
    /// out of any message that could be printed.
    SetupSigning {
        sysid: Sysid,
        component: u8,
        key: SigningKey,
    },
}

/// The manager's side of a running link task. Dropping it stops the task and closes its socket
/// or port.
#[derive(Debug)]
pub struct LinkHandle {
    id: LinkId,
    outbound: mpsc::Sender<Outbound>,
    stream_rate: watch::Sender<StreamRate>,
    signing: watch::Sender<()>,
    muted: watch::Sender<Arc<BTreeSet<Sysid>>>,
    dropped_frames: Arc<AtomicU64>,
    observations: watch::Receiver<SigningObservations>,
    task: JoinHandle<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// The task has not caught up with earlier messages.
    Full,
    /// The task has stopped because its event receiver was dropped.
    Closed,
}

impl LinkHandle {
    pub fn id(&self) -> LinkId {
        self.id
    }

    /// Queues a message to send with the GCS header. There is no delivery report: while the
    /// transport is down the message is dropped, and a vehicle's answer is the only evidence.
    pub fn send(&self, message: MavMessage) -> Result<(), QueueError> {
        self.queue(Outbound {
            payload: Payload::Message(message),
            from: GCS_COMPONENT_ID,
            past_mute: false,
        })
    }

    /// Queues a SETUP_SIGNING that gives the vehicle's `component` this key, starting from the
    /// link's current signing timestamp. MAVLink has no answer to it.
    pub fn setup_signing(
        &self,
        sysid: Sysid,
        component: u8,
        key: SigningKey,
    ) -> Result<(), QueueError> {
        self.queue(Outbound {
            payload: Payload::SetupSigning {
                sysid,
                component,
                key,
            },
            from: GCS_COMPONENT_ID,
            past_mute: false,
        })
    }

    /// Like [`Self::send`], from component `from`, and sent even to a muted vehicle.
    pub(crate) fn send_past_mute(&self, message: MavMessage, from: u8) -> Result<(), QueueError> {
        self.queue(Outbound {
            payload: Payload::Message(message),
            from,
            past_mute: true,
        })
    }

    fn queue(&self, outbound: Outbound) -> Result<(), QueueError> {
        self.outbound
            .try_send(outbound)
            .map_err(|error| match error {
                TrySendError::Full(_) => QueueError::Full,
                TrySendError::Closed(_) => QueueError::Closed,
            })
    }

    /// Every vehicle heard on the link is asked again at once, at the new rate.
    pub fn set_stream_rate(&self, rate: StreamRate) {
        self.stream_rate.send_replace(rate);
    }

    /// Tells the link the shared signing table changed. What the link knows of a vehicle that
    /// stays in it stays, so a key change does not hold commands again; a route it heard unsigned
    /// from a vehicle that now drops unsigned frames is dropped.
    pub fn signing_changed(&self) {
        self.signing.send_replace(());
    }

    /// From now on nothing addressed to these vehicles leaves this link (spec A-15): neither the
    /// link task's own requests nor queued messages.
    pub fn set_muted(&self, muted: Arc<BTreeSet<Sysid>>) {
        self.muted.send_replace(muted);
    }

    /// Frames this link dropped because the event channel was full.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// What the link saw of each signed vehicle's frames, at most [`OBSERVATIONS_EVERY`] old.
    pub fn signing_observations(&self) -> SigningObservations {
        self.observations.borrow().clone()
    }

    /// True once after [`Self::signing_observations`] changed.
    pub(crate) fn observations_changed(&mut self) -> bool {
        let changed = self.observations.has_changed().unwrap_or(false);
        self.observations.mark_unchanged();
        changed
    }

    /// Stops the task and waits until its socket or port is closed, so the endpoint can be
    /// opened again at once. A serial open still running on the blocking pool releases the port
    /// when it finishes.
    pub async fn close(mut self) {
        self.task.abort();
        // Cancelled, or a panic that already reached the panic hook.
        let _ = (&mut self.task).await;
    }
}

impl Drop for LinkHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a link task on the current tokio runtime. Several links may share one `events` sender.
pub fn spawn_link<C: Connect>(
    id: LinkId,
    connector: C,
    config: LinkConfig,
    events: mpsc::Sender<LinkEvent>,
) -> LinkHandle {
    let (outbound, outbound_rx) = mpsc::channel(CONTROL_QUEUE);
    let (rate_tx, rate_rx) = watch::channel(config.stream_rate);
    let (signing_tx, signing_rx) = watch::channel(());
    let (observations_tx, observations_rx) = watch::channel(SigningObservations::new());
    let (muted_tx, muted_rx) = watch::channel(Arc::default());
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let start = now();
    let task = LinkTask {
        id,
        accept_from: config.accept_from.map(|ip| ip.to_canonical()),
        connector,
        events,
        backlog: VecDeque::new(),
        dropped_frames: dropped_frames.clone(),
        stream_rate: rate_rx,
        muted: muted_rx,
        signing: Signing::new(config.signing),
        reported_signing: BTreeMap::new(),
        observations: observations_tx,
        observations_due: None,
        phase: LinkPhase::Opening { since: start },
        first_open: None,
        routes: VehicleRoutes::default(),
        slot: Slot::Down {
            retry_at: start.mono,
        },
        parser: FrameParser::new(),
        sequence: 0,
        heartbeat_due: start.mono,
        streams_due: start.mono + STREAM_REQUEST_INTERVAL,
        timesync: Pending::default(),
    };
    let task = tokio::spawn(task.run(outbound_rx, signing_rx));
    LinkHandle {
        id,
        outbound,
        stream_rate: rate_tx,
        signing: signing_tx,
        muted: muted_tx,
        dropped_frames,
        observations: observations_rx,
        task,
    }
}

/// The event receiver is gone; the task stops.
struct ManagerGone;

enum Slot<T> {
    Down { retry_at: Instant },
    Opening(BoxFuture<'static, io::Result<T>>),
    Up { transport: T, opened_at: Instant },
}

enum TransportWake<T> {
    Opened(io::Result<T>),
    Received(io::Result<Inbound>),
}

impl<T: Transport> Slot<T> {
    async fn next(&mut self) -> TransportWake<T> {
        match self {
            Slot::Down { .. } => pending().await,
            Slot::Opening(opening) => TransportWake::Opened(opening.await),
            Slot::Up { transport, .. } => TransportWake::Received(transport.recv().await),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "lives for one loop turn on the stack"
)]
enum Wake<T> {
    Timer,
    Outbound(Option<Outbound>),
    Signing,
    StreamRate,
    Room(Result<mpsc::OwnedPermit<LinkEvent>, mpsc::error::SendError<()>>),
    Transport(TransportWake<T>),
}

struct LinkTask<C: Connect> {
    id: LinkId,
    accept_from: Option<IpAddr>,
    connector: C,
    events: mpsc::Sender<LinkEvent>,
    /// Phase, route and signing events waiting for room in `events`, oldest first. Frames never
    /// queue.
    backlog: VecDeque<LinkEvent>,
    dropped_frames: Arc<AtomicU64>,
    stream_rate: watch::Receiver<StreamRate>,
    muted: watch::Receiver<Arc<BTreeSet<Sysid>>>,
    signing: Signing,
    /// The phase last reported for each signed vehicle heard here.
    reported_signing: BTreeMap<Sysid, SigningPhase>,
    observations: watch::Sender<SigningObservations>,
    /// When what the task saw of signed vehicles goes to `observations`, while something waits.
    observations_due: Option<Instant>,
    phase: LinkPhase,
    /// When the transport first opened. The first-HEARTBEAT deadline counts from here.
    first_open: Option<Instant>,
    routes: VehicleRoutes,
    slot: Slot<C::Transport>,
    parser: FrameParser,
    sequence: u8,
    heartbeat_due: Instant,
    streams_due: Instant,
    timesync: Pending,
}

pub(crate) fn clock() -> Instant {
    tokio::time::Instant::now().into_std()
}

pub(crate) fn now() -> Stamp {
    Stamp {
        wall: SystemTime::now(),
        mono: clock(),
    }
}

/// The stamp of an earlier monotonic instant, with wall time moved back by the same amount.
fn stamp_at(at: Stamp, mono: Instant) -> Stamp {
    let ago = at.mono.saturating_duration_since(mono);
    Stamp {
        wall: at.wall.checked_sub(ago).unwrap_or(at.wall),
        mono,
    }
}

/// Who a message is for, from its target system field.
fn destination(message: &MavMessage) -> Destination {
    message
        .target_system_id()
        .and_then(Sysid::new)
        .map_or(Destination::Everyone, Destination::Vehicle)
}

impl<C: Connect> LinkTask<C> {
    async fn run(
        mut self,
        mut outbound: mpsc::Receiver<Outbound>,
        mut signing_rx: watch::Receiver<()>,
    ) {
        let phase = self.phase;
        self.report(LinkEvent::Phase {
            link: self.id,
            phase,
        });
        self.report_signing();
        loop {
            if self.flush().is_err() {
                return;
            }
            if self.observations_due.is_none() && self.signing.observed() {
                self.observations_due = Some(clock() + OBSERVATIONS_EVERY);
            }
            let wake_at = tokio::time::Instant::from_std(self.next_wake());
            let backlogged = !self.backlog.is_empty();
            // Timers first: steady inbound traffic must not delay the GCS HEARTBEAT or a death.
            let wake = tokio::select! {
                biased;
                () = sleep_until(wake_at) => Wake::Timer,
                message = outbound.recv() => Wake::Outbound(message),
                Ok(()) = signing_rx.changed() => Wake::Signing,
                Ok(()) = self.stream_rate.changed() => Wake::StreamRate,
                permit = self.events.clone().reserve_owned(), if backlogged => Wake::Room(permit),
                woke = self.slot.next() => Wake::Transport(woke),
            };
            let at = now();
            let handled = match wake {
                Wake::Timer => self.on_timers(at).await,
                Wake::Outbound(Some(outbound)) => {
                    let message = match outbound.payload {
                        Payload::Message(message) => message,
                        Payload::SetupSigning {
                            sysid,
                            component,
                            key,
                        } => MavMessage::SETUP_SIGNING(SETUP_SIGNING_DATA {
                            initial_timestamp: self.signing.shared().next_timestamp(
                                sysid,
                                SystemTime::now(),
                                at.mono,
                            ),
                            target_system: sysid.get(),
                            target_component: component,
                            secret_key: key.0,
                        }),
                    };
                    self.transmit(&message, outbound.from, outbound.past_mute)
                        .await;
                    Ok(())
                }
                Wake::Outbound(None) => return,
                Wake::Signing => {
                    signing_rx.borrow_and_update();
                    let up = matches!(self.slot, Slot::Up { .. });
                    self.signing.table_changed(at, up);
                    let signing = &self.signing;
                    self.reported_signing
                        .retain(|sysid, _| signing.phase(*sysid).is_some());
                    self.drop_unverified_routes(at);
                    self.report_signing();
                    Ok(())
                }
                Wake::StreamRate => {
                    self.streams_due = at.mono;
                    Ok(())
                }
                Wake::Room(Ok(permit)) => {
                    permit.send(self.backlog.pop_front().expect("backlog was not empty"));
                    Ok(())
                }
                Wake::Room(Err(_)) => return,
                Wake::Transport(TransportWake::Opened(Ok(transport))) => {
                    tracing::debug!(link = self.id.get(), "link transport open");
                    self.parser = FrameParser::new();
                    self.slot = Slot::Up {
                        transport,
                        opened_at: at.mono,
                    };
                    self.first_open.get_or_insert(at.mono);
                    self.heartbeat_due = at.mono;
                    self.signing.transport_opened(at);
                    self.report_signing();
                    Ok(())
                }
                Wake::Transport(TransportWake::Opened(Err(error))) => {
                    tracing::debug!(link = self.id.get(), %error, "link transport did not open");
                    self.close_transport(at.mono + REOPEN_DELAY);
                    Ok(())
                }
                Wake::Transport(TransportWake::Received(received)) => {
                    self.on_received(received, at).await
                }
            };
            if handled.is_err() {
                return;
            }
        }
    }

    fn death_deadline(&self) -> Option<Instant> {
        match self.phase {
            LinkPhase::Opening { .. } => self
                .first_open
                .map(|opened| opened + FIRST_HEARTBEAT_TIMEOUT),
            LinkPhase::Alive { last_heartbeat } => Some(last_heartbeat.mono + HEARTBEAT_TIMEOUT),
            LinkPhase::Dead { .. } => None,
        }
    }

    /// A dead link whose fresh transport stays silent gets another fresh one, for peers that
    /// accept a connection and never forward anything (a half-open router session).
    fn dead_reopen_at(&self) -> Option<Instant> {
        match (&self.phase, &self.slot) {
            (LinkPhase::Dead { .. }, Slot::Up { opened_at, .. }) => {
                Some(*opened_at + FIRST_HEARTBEAT_TIMEOUT)
            }
            _ => None,
        }
    }

    fn next_wake(&self) -> Instant {
        let retry_at = match self.slot {
            Slot::Down { retry_at } => Some(retry_at),
            _ => None,
        };
        [
            Some(self.heartbeat_due),
            Some(self.streams_due),
            self.routes.next_expiry(),
            self.death_deadline(),
            self.dead_reopen_at(),
            self.observations_due,
            retry_at,
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("heartbeat_due is always set")
    }

    async fn on_timers(&mut self, at: Stamp) -> Result<(), ManagerGone> {
        let silence_due = [self.routes.next_expiry(), self.death_deadline()]
            .into_iter()
            .flatten()
            .any(|deadline| deadline <= at.mono);
        if silence_due {
            self.drain_ready(at).await?;
        }
        let link = self.id;
        for (sysid, seen) in self.routes.expire(at.mono) {
            self.timesync.forget(sysid);
            self.report(LinkEvent::VehicleExpired {
                link,
                sysid,
                last_heartbeat: seen.last_heartbeat,
            });
        }
        if let Some(deadline) = self.death_deadline().filter(|due| *due <= at.mono) {
            self.set_phase(LinkPhase::Dead {
                since: stamp_at(at, deadline),
            });
            self.close_transport(at.mono);
        }
        if self.dead_reopen_at().is_some_and(|due| due <= at.mono) {
            self.close_transport(at.mono);
        }
        if let Slot::Down { retry_at } = self.slot
            && retry_at <= at.mono
        {
            let opening = self.connector.connect();
            self.slot = Slot::Opening(Box::pin(async move {
                timeout(OPEN_TIMEOUT, opening)
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
            }));
        }
        if self.heartbeat_due <= at.mono {
            self.heartbeat_due = at.mono + HEARTBEAT_INTERVAL;
            self.transmit(&gcs_heartbeat(), GCS_COMPONENT_ID, false)
                .await;
        }
        if self.observations_due.is_some_and(|due| due <= at.mono) {
            self.observations_due = None;
            if let Some(seen) = self.signing.take_observations() {
                self.observations.send_replace(seen);
            }
        }
        if self.streams_due <= at.mono {
            self.streams_due = at.mono + STREAM_REQUEST_INTERVAL;
            let heard: Vec<_> = self.routes.iter().map(|(sysid, _)| sysid).collect();
            for sysid in heard {
                self.request_streams(sysid).await;
            }
        }
        Ok(())
    }

    /// Takes in what the transport already holds, without waiting.
    async fn drain_ready(&mut self, at: Stamp) -> Result<(), ManagerGone> {
        for _ in 0..DRAIN_MAX {
            let Slot::Up { transport, .. } = &mut self.slot else {
                return Ok(());
            };
            let waiting = tokio::select! {
                biased;
                received = transport.recv() => Some(received),
                () = ready(()) => None,
            };
            let Some(received) = waiting else {
                return Ok(());
            };
            self.on_received(received, at).await?;
        }
        Ok(())
    }

    async fn on_received(
        &mut self,
        received: io::Result<Inbound>,
        at: Stamp,
    ) -> Result<(), ManagerGone> {
        match received {
            Ok(inbound) => self.on_inbound(inbound, at).await,
            Err(error) => {
                tracing::debug!(link = self.id.get(), %error, "link transport failed");
                self.close_transport(at.mono + REOPEN_DELAY);
                Ok(())
            }
        }
    }

    async fn on_inbound(&mut self, inbound: Inbound, at: Stamp) -> Result<(), ManagerGone> {
        let (parsed, from) = match inbound {
            Inbound::Stream(bytes) => (self.parser.push(&bytes), None),
            Inbound::Datagram { from, .. }
                if self
                    .accept_from
                    .is_some_and(|accepted| from.ip().to_canonical() != accepted) =>
            {
                tracing::trace!(link = self.id.get(), %from, "datagram from a stranger dropped");
                return Ok(());
            }
            Inbound::Datagram { bytes, from } => (FrameParser::new().push(&bytes), Some(from)),
        };
        for frame in parsed {
            let signed = match self.signing.check(&frame.raw, at) {
                Checked::Pass { signed } => signed,
                Checked::Drop(rejection) => {
                    tracing::trace!(link = self.id.get(), ?rejection, "frame dropped");
                    continue;
                }
            };
            let heartbeat = autopilot_heartbeat(&frame.header, &frame.message);
            let first = heartbeat.is_some_and(|sysid| self.routes.heartbeat(sysid, at, signed));
            self.report_signing();
            if let Some(sysid) = heartbeat {
                if let (Some(from), Slot::Up { transport, .. }) = (from, &mut self.slot) {
                    transport.admit_peer(from, sysid);
                }
                self.set_phase(LinkPhase::Alive { last_heartbeat: at });
                if first {
                    self.report(LinkEvent::VehicleHeard {
                        link: self.id,
                        sysid,
                        autopilot_component: AUTOPILOT_COMPONENT,
                        signed,
                        at,
                    });
                    self.request_streams(sysid).await;
                }
                if self.timesync.heartbeat(sysid, first) {
                    self.request_time(sysid).await;
                }
            }
            if let MavMessage::TIMESYNC(sync) = &frame.message
                && let Some(sysid) = u8::try_from(frame.header.system_id)
                    .ok()
                    .and_then(Sysid::new)
            {
                let from_autopilot = matches!(frame.header.component_id, 0 | AUTOPILOT_COMPONENT);
                if let Some(answer) = self.timesync.reply(sysid, from_autopilot, sync, at.mono) {
                    self.report(LinkEvent::TimeSync {
                        link: self.id,
                        sysid,
                        fc_boot_ns: answer.fc_boot_ns,
                        utc_ns: answer.utc_ns,
                        sigma_ns: answer.sigma_ns,
                        received: at,
                    });
                }
            }
            self.frame(MavlinkFrame {
                link: self.id,
                header: frame.header,
                message: frame.message,
                signed,
                received: at,
            })?;
        }
        Ok(())
    }

    /// Spec A-16 at a table change: a route heard from unsigned frames of a vehicle that now
    /// drops them carries nothing. The next verified HEARTBEAT opens it again, signed.
    fn drop_unverified_routes(&mut self, at: Stamp) {
        let link = self.id;
        for sysid in self.signing.enforced_unverified() {
            if self.routes.forget_unsigned(sysid) {
                self.report(LinkEvent::VehicleRefused { link, sysid, at });
            }
        }
    }

    fn set_phase(&mut self, phase: LinkPhase) {
        if self.phase == phase {
            return;
        }
        self.phase = phase;
        self.report(LinkEvent::Phase {
            link: self.id,
            phase,
        });
    }

    /// Reports the signing phase of each signed vehicle heard here when it differs from the last
    /// one reported.
    fn report_signing(&mut self) {
        let mut changed = Vec::new();
        for (sysid, _) in self.routes.iter() {
            if let Some(phase) = self.signing.phase(sysid)
                && self.reported_signing.get(&sysid) != Some(&phase)
            {
                self.reported_signing.insert(sysid, phase);
                changed.push((sysid, phase));
            }
        }
        for (sysid, phase) in changed {
            self.report(LinkEvent::Signing {
                link: self.id,
                sysid,
                phase,
            });
        }
    }

    /// Queues an event the manager must not miss.
    fn report(&mut self, event: LinkEvent) {
        let alive = |event: &LinkEvent| {
            matches!(
                event,
                LinkEvent::Phase {
                    phase: LinkPhase::Alive { .. },
                    ..
                }
            )
        };
        match self.backlog.back_mut() {
            Some(last) if alive(last) && alive(&event) => *last = event,
            _ => self.backlog.push_back(event),
        }
    }

    /// Sends a frame now if the channel has room and nothing waits ahead of it, else drops it.
    fn frame(&mut self, frame: MavlinkFrame) -> Result<(), ManagerGone> {
        self.flush()?;
        let sent = if self.backlog.is_empty() {
            match self.events.try_send(LinkEvent::Frame(frame)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => false,
                Err(TrySendError::Closed(_)) => return Err(ManagerGone),
            }
        } else {
            false
        };
        if !sent {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Moves queued events into the channel while it has room.
    fn flush(&mut self) -> Result<(), ManagerGone> {
        while let Some(event) = self.backlog.pop_front() {
            match self.events.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    self.backlog.push_front(event);
                    return Ok(());
                }
                Err(TrySendError::Closed(_)) => return Err(ManagerGone),
            }
        }
        Ok(())
    }

    fn close_transport(&mut self, retry_at: Instant) {
        self.slot = Slot::Down { retry_at };
    }

    async fn request_streams(&mut self, sysid: Sysid) {
        let rate = *self.stream_rate.borrow();
        for message in stream_requests(sysid.get(), AUTOPILOT_COMPONENT, rate) {
            self.transmit(&message, LINK_TASK_COMPONENT_ID, false).await;
        }
    }

    /// Asks the vehicle's autopilot for its boot time, past no mute (spec A-15).
    async fn request_time(&mut self, sysid: Sysid) {
        let (request, ts1) = Pending::request(sysid, AUTOPILOT_COMPONENT, SystemTime::now());
        if self.transmit(&request, LINK_TASK_COMPONENT_ID, false).await {
            self.timesync.sent(sysid, ts1, clock());
        }
    }

    /// Sends `message` once per key its receivers sign with, unsigned for unsigned vehicles.
    /// True when at least one copy went to the transport.
    async fn transmit(&mut self, message: &MavMessage, component: u8, past_mute: bool) -> bool {
        let to = destination(message);
        if let Destination::Vehicle(sysid) = to
            && !past_mute
            && self.muted.borrow().contains(&sysid)
        {
            tracing::debug!(link = self.id.get(), sysid = sysid.get(), "muted, not sent");
            return false;
        }
        let heard = self.routes.iter().map(|(sysid, _)| sysid);
        let keys = self.signing.keys_for(to, heard, clock());
        let mut sent = false;
        for key in keys {
            let Slot::Up { transport, .. } = &mut self.slot else {
                return sent;
            };
            let header = MavHeader {
                system_id: u32::from(GCS_SYSTEM_ID),
                component_id: component,
                sequence: self.sequence,
            };
            self.sequence = self.sequence.wrapping_add(1);
            let signing = key
                .as_ref()
                .map(|(sysid, key)| (self.signing.shared(), *sysid, key));
            let bytes = encode(header, message, signing, SystemTime::now(), clock());
            match timeout(SEND_TIMEOUT, transport.send(&bytes, to)).await {
                Ok(Ok(())) => sent = true,
                Ok(Err(error)) => {
                    tracing::debug!(link = self.id.get(), %error, "send failed");
                }
                Err(_) => {
                    tracing::debug!(link = self.id.get(), "send stuck, reopening transport");
                    self.close_transport(clock() + REOPEN_DELAY);
                }
            }
        }
        sent
    }
}

fn gcs_heartbeat() -> MavMessage {
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode: 0,
        mavtype: MavType::MAV_TYPE_GCS,
        autopilot: MavAutopilot::MAV_AUTOPILOT_INVALID,
        base_mode: MavModeFlag::empty(),
        system_status: MavState::MAV_STATE_ACTIVE,
        mavlink_version: 3,
    })
}

/// Everything a vehicle needs asked for before it streams telemetry. ArduPilot sends only
/// HEARTBEAT until asked and forgets on an autopilot reboot, so the request repeats. HOME_POSITION
/// and SYSTEM_TIME are not in MAV_DATA_STREAM_ALL, and PX4 does not send CAMERA_TRIGGER on the GCS
/// instance unless asked. AUTOPILOT_VERSION is asked again to catch a firmware change behind a
/// link that stayed up, and it carries the board id the identity check reads.
#[expect(deprecated, reason = "ArduPilot streams only on REQUEST_DATA_STREAM")]
fn stream_requests(system: u8, component: u8, rate: StreamRate) -> [MavMessage; 5] {
    use simi_mavlink::mavlink::dialects::ardupilotmega::{MavDataStream, REQUEST_DATA_STREAM_DATA};

    let interval = |message_id: u32, interval_us: f32| {
        command_long(
            system,
            component,
            MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL,
            [message_id as f32, interval_us],
        )
    };
    [
        MavMessage::REQUEST_DATA_STREAM(REQUEST_DATA_STREAM_DATA {
            req_message_rate: u16::from(rate.hz()),
            target_system: system,
            target_component: component,
            req_stream_id: MavDataStream::MAV_DATA_STREAM_ALL,
            start_stop: 1,
        }),
        interval(HOME_POSITION_DATA::ID, 1_000_000.0),
        interval(SYSTEM_TIME_DATA::ID, 1_000_000.0),
        interval(CAMERA_TRIGGER_DATA::ID, 100_000.0),
        version_request(system, component),
    ]
}

/// The request the link task sends for AUTOPILOT_VERSION, for the manager to send the same way.
pub(crate) fn autopilot_version_request(system: u8) -> MavMessage {
    version_request(system, AUTOPILOT_COMPONENT)
}

/// REQUEST_MESSAGE, not REQUEST_AUTOPILOT_CAPABILITIES: PX4 1.18 answers the capability request
/// UNSUPPORTED and sends nothing (measured on the pinned SITL image).
fn version_request(system: u8, component: u8) -> MavMessage {
    command_long(
        system,
        component,
        MavCmd::MAV_CMD_REQUEST_MESSAGE,
        [AUTOPILOT_VERSION_DATA::ID as f32, 0.0],
    )
}

fn command_long(
    system: u8,
    component: u8,
    command: MavCmd,
    [param1, param2]: [f32; 2],
) -> MavMessage {
    MavMessage::COMMAND_LONG(COMMAND_LONG_DATA {
        param1,
        param2,
        param3: 0.0,
        param4: 0.0,
        param5: 0.0,
        param6: 0.0,
        param7: 0.0,
        command,
        target_system: system,
        target_component: component,
        confirmation: 0,
    })
}
