//! One collect stream per vehicle, shared by every screen that watches its channels (spec OPS-05).
//!
//! A screen joins the hub for a sysid and sends a [`ChannelSubscription`]. The first screen for a
//! vehicle starts that vehicle's pump, which opens the agent's signed `GET /api/v1/collect/stream` and
//! asks it for the union of what every screen wants. Each screen then gets its own channels, thinned
//! to its own `max_hz` the way the agent thins (`LatestOnly`). A screen that reads slowly loses its
//! oldest messages and is told how many; it never holds up the others or the pump.
//!
//! The pump reconnects with backoff while anyone watches. When the last screen leaves it keeps the
//! stream for [`HubTimings::linger`], so a reload does not reconnect, and then closes it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use hyper::body::Bytes;
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::BoxFuture;
use simi_identity::GcsIdentity;
use simi_wire::collect::{
    ChannelDescriptor, ChannelPattern, ChannelRequest, GapReason, LatestOnly, MAX_SUBSCRIPTIONS,
    MaxHz, STREAM_PATH, Sample, StreamMessage, Subscribe, SubscribeError, throttled,
};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use utoipa::ToSchema;

use crate::PairedAgents;
use crate::client::{AgentClient, AgentError};
use crate::identity_alert::ResponseAuthentication;

/// Entries one screen may subscribe. Several screens together stay far below the agent's 256.
pub const MAX_CHANNELS: usize = 32;
/// The highest `max_hz` a screen may ask. The radio link is the GCS's to share, not one screen's.
pub const MAX_HZ: f64 = 20.0;
/// A longer subscription message ends the screen's socket.
pub const MAX_SUBSCRIBE_BYTES: usize = 16 * 1024;
/// Messages waiting for one screen. Past this the oldest samples go first.
pub const OUTBOX_CAPACITY: usize = 256;

/// The agent must say hello this soon after the upgrade.
const HELLO_WITHIN: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(5);
/// A stream that carried nothing, not even a pong, for this long is dead.
const STALL_AFTER: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubTimings {
    /// How long a vehicle's stream stays open after its last screen left.
    pub linger: Duration,
    /// The first wait before reconnecting. It doubles up to `backoff_max` and resets once the agent
    /// says hello.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Default for HubTimings {
    fn default() -> Self {
        Self {
            linger: Duration::from_secs(5),
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(10),
        }
    }
}

/// What a screen sends, as one text message. The latest replaces the one before; an empty list asks
/// for nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelSubscription {
    /// At most [`MAX_CHANNELS`] entries, one per channel pattern.
    pub channels: Vec<ChannelRate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelRate {
    /// A channel name, `prefix.*`, or `*`. Where several entries match a channel the most specific
    /// one sets its rate.
    pub channel: String,
    /// At most this many samples a second, in `(0, 20]`: the newest of each interval. `events` and
    /// `clock` are never thinned.
    pub max_hz: f64,
}

/// Why a subscription was refused. The one before it stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubscribeRefusal {
    /// Not a JSON `ChannelSubscription`, or longer than 16 KiB.
    Malformed,
    TooManyChannels,
    RateOutOfRange,
    /// Not a channel name, `prefix.*`, or `*`.
    UnknownChannel,
    RepeatedChannel,
}

impl ChannelSubscription {
    pub fn parse(text: &str) -> Result<(Self, Subscribe), SubscribeRefusal> {
        if text.len() > MAX_SUBSCRIBE_BYTES {
            return Err(SubscribeRefusal::Malformed);
        }
        let request: Self = serde_json::from_str(text).map_err(|_| SubscribeRefusal::Malformed)?;
        let subscribe = request.validate()?;
        Ok((request, subscribe))
    }

    /// The subscription as the hub keeps it, within the screen limits.
    pub fn validate(&self) -> Result<Subscribe, SubscribeRefusal> {
        if self.channels.len() > MAX_CHANNELS {
            return Err(SubscribeRefusal::TooManyChannels);
        }
        let requests = self
            .channels
            .iter()
            .map(|entry| {
                if !(entry.max_hz > 0.0 && entry.max_hz <= MAX_HZ) {
                    return Err(SubscribeRefusal::RateOutOfRange);
                }
                let channel = ChannelPattern::try_from(entry.channel.clone())
                    .map_err(|_| SubscribeRefusal::UnknownChannel)?;
                let max_hz =
                    MaxHz::try_from(entry.max_hz).map_err(|_| SubscribeRefusal::RateOutOfRange)?;
                Ok(ChannelRequest {
                    channel,
                    max_hz: Some(max_hz),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Subscribe::new(requests).map_err(|error| match error {
            SubscribeError::RepeatedPattern(_) => SubscribeRefusal::RepeatedChannel,
            _ => SubscribeRefusal::TooManyChannels,
        })
    }
}

/// The screen limits, sent in `hello` so a screen does not copy them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct ChannelLimits {
    pub max_channels: usize,
    pub max_hz: f64,
}

const LIMITS: ChannelLimits = ChannelLimits {
    max_channels: MAX_CHANNELS,
    max_hz: MAX_HZ,
};

/// Every message the channel stream sends, one JSON text frame each.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelStreamMessage {
    /// First, once.
    Hello {
        sysid: u8,
        limits: ChannelLimits,
    },
    /// The GCS's stream from the vehicle's companion agent. Sent after `hello` and on each change.
    Upstream {
        upstream: UpstreamState,
    },
    /// The subscription now in force.
    Subscribed {
        channels: Vec<ChannelRate>,
    },
    SubscribeRefused {
        reason: SubscribeRefusal,
    },
    /// A channel the agent offers, whether subscribed or not. It comes before that channel's
    /// samples.
    Descriptor {
        #[schema(value_type = Object)]
        descriptor: ChannelDescriptor,
    },
    /// One channel's sample lines as the drone wrote them, `seq` increasing.
    Samples {
        channel: String,
        #[schema(value_type = Vec<Object>)]
        samples: Vec<Sample>,
    },
    /// Samples the agent or the drone lost. Gaps are not filled.
    Gap {
        channel: String,
        reason: ChannelGap,
        from_seq: Option<u64>,
        to_seq: Option<u64>,
    },
    /// This screen read too slowly and lost its oldest messages: `total` since it connected.
    Dropped {
        total: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChannelGap {
    /// The agent dropped samples the GCS read too slowly.
    AgentDrop,
    /// Samples never reached the agent.
    CollectDrop,
    /// The channel's numbering restarted; what was missed cannot be told.
    Reconnect,
}

impl From<GapReason> for ChannelGap {
    fn from(reason: GapReason) -> Self {
        match reason {
            GapReason::AgentDrop => Self::AgentDrop,
            GapReason::CollectDrop => Self::CollectDrop,
            GapReason::Reconnect => Self::Reconnect,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpstreamState {
    Connecting,
    Connected,
    /// The last attempt failed; the next starts in `retry_in_ms`.
    Retrying {
        error: UpstreamError,
        retry_in_ms: u64,
    },
}

/// Why the stream from the agent is not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamError {
    DeviceNotPaired,
    Unreachable,
    /// The agent did not prove the paired key. Nothing was sent.
    IdentityMismatch,
    /// The agent broke the stream contract or refused the upgrade.
    Protocol,
    /// The agent says it flies as another sysid.
    WrongVehicle,
    /// The agent ended the stream.
    Closed,
    /// Nothing arrived, not even a pong, for 15 s.
    Stalled,
}

impl From<AgentError> for UpstreamError {
    fn from(error: AgentError) -> Self {
        match error {
            AgentError::Unreachable(_) => Self::Unreachable,
            AgentError::TlsPinMismatch(_) => Self::IdentityMismatch,
            AgentError::Tls(_)
            | AgentError::Protocol(_)
            | AgentError::Unsignable(_)
            | AgentError::ResponseTooLarge { .. }
            | AgentError::ResponseSignatureInvalid(_) => Self::Protocol,
        }
    }
}

/// One frame from the agent.
pub enum UpstreamFrame {
    /// A text or binary message, one [`StreamMessage`].
    Message(Bytes),
    /// A ping, pong, or close: proof the stream lives, nothing to read.
    Heard,
}

/// What the hub sends the agent.
pub enum UpstreamSend {
    /// A subscribe message as JSON text.
    Subscribe(String),
    Ping,
}

pub struct UpstreamSocket {
    pub frames: Pin<Box<dyn Stream<Item = Result<UpstreamFrame, UpstreamError>> + Send>>,
    pub sink: Pin<Box<dyn Sink<UpstreamSend, Error = UpstreamError> + Send>>,
}

/// Opens a vehicle's collect stream.
pub trait CollectUpstream: Send + Sync + 'static {
    fn connect(&self, sysid: Sysid) -> BoxFuture<'_, Result<UpstreamSocket, UpstreamError>>;
}

/// The paired agent's stream over the signed, pinned client.
pub(crate) struct AgentUpstream {
    pub(crate) gcs: Arc<GcsIdentity>,
    pub(crate) agents: Arc<dyn PairedAgents>,
    pub(crate) alerts: Arc<ResponseAuthentication>,
}

impl CollectUpstream for AgentUpstream {
    fn connect(&self, sysid: Sysid) -> BoxFuture<'_, Result<UpstreamSocket, UpstreamError>> {
        Box::pin(async move {
            let paired = self
                .agents
                .paired_device(sysid)
                .await
                .ok_or(UpstreamError::DeviceNotPaired)?;
            let client = AgentClient::new(Arc::clone(&self.gcs), paired.agent)
                .reporting_to(Arc::clone(&self.alerts));
            let (sink, stream) = client.websocket(STREAM_PATH).await?.split();
            let frames = stream.map(|frame| match frame {
                Ok(Message::Text(text)) => Ok(UpstreamFrame::Message(Bytes::from(text))),
                Ok(Message::Binary(bytes)) => Ok(UpstreamFrame::Message(bytes)),
                Ok(_) => Ok(UpstreamFrame::Heard),
                Err(_) => Err(UpstreamError::Unreachable),
            });
            let sink = sink
                .with(|send| {
                    std::future::ready(Ok(match send {
                        UpstreamSend::Subscribe(text) => Message::text(text),
                        UpstreamSend::Ping => Message::Ping(Bytes::new()),
                    }))
                })
                .sink_map_err(|_: tokio_tungstenite::tungstenite::Error| {
                    UpstreamError::Unreachable
                });
            Ok(UpstreamSocket {
                frames: Box::pin(frames),
                sink: Box::pin(sink),
            })
        })
    }
}

/// Cheap to clone.
#[derive(Clone)]
pub struct CollectHub(Arc<Shared>);

struct Shared {
    upstream: Arc<dyn CollectUpstream>,
    timings: HubTimings,
    /// `LatestOnly` counts time from here.
    epoch: Instant,
    vehicles: Mutex<HashMap<Sysid, Vehicle>>,
    next_id: AtomicU64,
}

/// A vehicle someone watches, or watched within the linger. Its pump removes it.
struct Vehicle {
    subscribers: HashMap<u64, Arc<Subscriber>>,
    descriptors: BTreeMap<String, ChannelDescriptor>,
    upstream: UpstreamState,
    /// When the last screen left. `None` while anyone watches.
    unwatched_since: Option<Instant>,
    /// Wakes the pump: a screen came, left, or changed its subscription.
    changed: Arc<Notify>,
}

impl CollectHub {
    pub fn new(upstream: Arc<dyn CollectUpstream>, timings: HubTimings) -> Self {
        Self(Arc::new(Shared {
            upstream,
            timings,
            epoch: Instant::now(),
            vehicles: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }))
    }

    /// Watches `sysid`'s channels. Nothing is subscribed until [`ChannelSubscriber::subscribe`].
    /// Leaving is dropping every clone of the subscriber.
    pub fn join(&self, sysid: Sysid) -> ChannelSubscriber {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let subscriber = Arc::new(Subscriber::default());
        let mut vehicles = self.0.vehicles();
        let vehicle = match vehicles.entry(sysid) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let changed = Arc::new(Notify::new());
                tokio::spawn(pump(Arc::clone(&self.0), sysid, Arc::clone(&changed)));
                entry.insert(Vehicle {
                    subscribers: HashMap::new(),
                    descriptors: BTreeMap::new(),
                    upstream: UpstreamState::Connecting,
                    unwatched_since: None,
                    changed,
                })
            }
        };
        {
            let mut outbox = subscriber.outbox();
            outbox.push(ChannelStreamMessage::Hello {
                sysid: sysid.get(),
                limits: LIMITS,
            });
            outbox.push(ChannelStreamMessage::Upstream {
                upstream: vehicle.upstream,
            });
            for descriptor in vehicle.descriptors.values() {
                outbox.push(ChannelStreamMessage::Descriptor {
                    descriptor: descriptor.clone(),
                });
            }
        }
        vehicle.subscribers.insert(id, Arc::clone(&subscriber));
        vehicle.unwatched_since = None;
        vehicle.changed.notify_one();
        ChannelSubscriber(Arc::new(Membership {
            hub: Arc::clone(&self.0),
            sysid,
            id,
            subscriber,
            changed: Arc::clone(&vehicle.changed),
        }))
    }
}

impl Shared {
    fn vehicles(&self) -> MutexGuard<'_, HashMap<Sysid, Vehicle>> {
        self.vehicles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    fn set_upstream(&self, sysid: Sysid, state: UpstreamState) {
        let mut vehicles = self.vehicles();
        let Some(vehicle) = vehicles.get_mut(&sysid) else {
            return;
        };
        if vehicle.upstream == state {
            return;
        }
        vehicle.upstream = state;
        vehicle.broadcast(&ChannelStreamMessage::Upstream { upstream: state });
    }

    fn describe(&self, sysid: Sysid, descriptors: Vec<ChannelDescriptor>, replace: bool) {
        let mut vehicles = self.vehicles();
        let Some(vehicle) = vehicles.get_mut(&sysid) else {
            return;
        };
        if replace {
            vehicle.descriptors.clear();
        }
        for descriptor in descriptors {
            let name = descriptor.name.as_str().to_owned();
            if vehicle.descriptors.get(&name) == Some(&descriptor) {
                continue;
            }
            vehicle.broadcast(&ChannelStreamMessage::Descriptor {
                descriptor: descriptor.clone(),
            });
            vehicle.descriptors.insert(name, descriptor);
        }
    }

    /// One message from the agent, handed to each screen that wants it.
    fn dispatch(&self, sysid: Sysid, raw: &[u8]) {
        let message = match StreamMessage::parse(raw) {
            Ok(message) => message,
            Err(error) => {
                tracing::debug!(sysid = sysid.get(), %error, "collect stream message dropped");
                return;
            }
        };
        match message {
            StreamMessage::Hello { descriptors, .. } => self.describe(sysid, descriptors, true),
            StreamMessage::Descriptor(descriptor) => self.describe(sysid, vec![descriptor], false),
            StreamMessage::Samples { channel, samples } => {
                let now = self.now();
                let vehicles = self.vehicles();
                let Some(vehicle) = vehicles.get(&sysid) else {
                    return;
                };
                for subscriber in vehicle.subscribers.values() {
                    subscriber
                        .outbox()
                        .offer_samples(channel.as_str(), &samples, now);
                    subscriber.ready.notify_one();
                }
            }
            StreamMessage::Gap {
                channel,
                reason,
                from_seq,
                to_seq,
            } => {
                let gap = ChannelStreamMessage::Gap {
                    channel: channel.as_str().to_owned(),
                    reason: reason.into(),
                    from_seq: from_seq.map(Into::into),
                    to_seq: to_seq.map(Into::into),
                };
                let vehicles = self.vehicles();
                let Some(vehicle) = vehicles.get(&sysid) else {
                    return;
                };
                for subscriber in vehicle.subscribers.values() {
                    let mut outbox = subscriber.outbox();
                    if outbox.wants(channel.as_str()) {
                        outbox.push(gap.clone());
                        drop(outbox);
                        subscriber.ready.notify_one();
                    }
                }
            }
        }
    }

    /// What to ask the agent for: every screen's channels at the highest rate any screen asked.
    fn wanted(&self, sysid: Sysid) -> Subscribe {
        let vehicles = self.vehicles();
        let subscriptions: Vec<Subscribe> = vehicles
            .get(&sysid)
            .map(|vehicle| {
                vehicle
                    .subscribers
                    .values()
                    .filter_map(|subscriber| subscriber.outbox().subscription.clone())
                    .collect()
            })
            .unwrap_or_default();
        union(&subscriptions)
    }
}

impl Vehicle {
    fn broadcast(&self, message: &ChannelStreamMessage) {
        for subscriber in self.subscribers.values() {
            subscriber.outbox().push(message.clone());
            subscriber.ready.notify_one();
        }
    }
}

/// The agent applies, for each channel, the rate of the most specific pattern that matches it. So
/// each pattern asks the highest rate of every entry that could match a channel it matches. Past
/// the agent's 256 patterns one `*` asks for everything at the highest rate.
fn union(subscriptions: &[Subscribe]) -> Subscribe {
    let entries: Vec<&ChannelRequest> =
        subscriptions.iter().flat_map(Subscribe::channels).collect();
    // `None` asks for every sample, so one entry without a rate makes the pattern unthinned.
    let widest = |covers: &dyn Fn(&ChannelPattern) -> bool| -> Option<MaxHz> {
        let rates: Vec<MaxHz> = entries
            .iter()
            .filter(|entry| covers(&entry.channel))
            .map(|entry| entry.max_hz)
            .collect::<Option<_>>()?;
        rates.into_iter().max_by(|a, b| a.get().total_cmp(&b.get()))
    };
    let mut patterns: Vec<&ChannelPattern> = entries.iter().map(|entry| &entry.channel).collect();
    patterns.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    patterns.dedup();
    let requests = if patterns.len() > MAX_SUBSCRIPTIONS {
        vec![ChannelRequest {
            channel: ChannelPattern::try_from("*".to_owned()).expect("* is a pattern"),
            max_hz: widest(&|_| true),
        }]
    } else {
        patterns
            .into_iter()
            .map(|pattern| ChannelRequest {
                channel: pattern.clone(),
                max_hz: widest(&|other| overlaps(pattern.as_str(), other.as_str())),
            })
            .collect()
    };
    Subscribe::new(requests).expect("at most 256 patterns, each once")
}

/// Whether some channel name matches both patterns.
fn overlaps(a: &str, b: &str) -> bool {
    if a == "*" || b == "*" {
        return true;
    }
    match (a.strip_suffix('*'), b.strip_suffix('*')) {
        (Some(a), Some(b)) => a.starts_with(b) || b.starts_with(a),
        (Some(prefix), None) => b.starts_with(prefix),
        (None, Some(prefix)) => a.starts_with(prefix),
        (None, None) => a == b,
    }
}

#[derive(Default)]
struct Subscriber {
    outbox: Mutex<Outbox>,
    /// Something was queued, or the subscription changed.
    ready: Notify,
}

impl Subscriber {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One screen's messages, bounded.
#[derive(Default)]
struct Outbox {
    subscription: Option<Subscribe>,
    queue: VecDeque<ChannelStreamMessage>,
    /// The newest sample of each thinned channel, held until its interval ends.
    throttles: HashMap<String, LatestOnly<Sample>>,
    dropped: u64,
    dropped_unsent: bool,
}

impl Outbox {
    fn push(&mut self, message: ChannelStreamMessage) {
        if self.queue.len() >= OUTBOX_CAPACITY {
            let oldest_samples = self
                .queue
                .iter()
                .position(|queued| matches!(queued, ChannelStreamMessage::Samples { .. }))
                .unwrap_or(0);
            self.queue.remove(oldest_samples);
            self.dropped += 1;
            self.dropped_unsent = true;
        }
        self.queue.push_back(message);
    }

    fn wants(&self, channel: &str) -> bool {
        self.subscription
            .as_ref()
            .is_some_and(|subscription| subscription.rate_for(channel).is_some())
    }

    fn offer_samples(&mut self, channel: &str, samples: &[Sample], now: Duration) {
        let Some(rate) = self
            .subscription
            .as_ref()
            .and_then(|subscription| subscription.rate_for(channel))
        else {
            return;
        };
        let Some(newest) = samples.last() else {
            return;
        };
        let interval = match rate {
            Some(rate) if throttled(channel, Some(rate)) => rate.interval(),
            _ => {
                self.push(ChannelStreamMessage::Samples {
                    channel: channel.to_owned(),
                    samples: samples.to_vec(),
                });
                return;
            }
        };
        let throttle = self
            .throttles
            .entry(channel.to_owned())
            .or_insert_with(|| LatestOnly::new(interval));
        if let Some(sample) = throttle.offer(newest.clone(), now) {
            self.push(ChannelStreamMessage::Samples {
                channel: channel.to_owned(),
                samples: vec![sample],
            });
        }
    }

    fn release_due(&mut self, now: Duration) {
        let due: Vec<(String, Sample)> = self
            .throttles
            .iter_mut()
            .filter_map(|(channel, throttle)| Some((channel.clone(), throttle.release(now)?)))
            .collect();
        for (channel, sample) in due {
            self.push(ChannelStreamMessage::Samples {
                channel,
                samples: vec![sample],
            });
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        self.throttles
            .values()
            .filter_map(LatestOnly::deadline)
            .min()
    }

    fn take(&mut self) -> Option<ChannelStreamMessage> {
        if self.dropped_unsent {
            self.dropped_unsent = false;
            return Some(ChannelStreamMessage::Dropped {
                total: self.dropped,
            });
        }
        self.queue.pop_front()
    }
}

/// One screen watching one vehicle. Cheap to clone; the screen leaves when the last clone drops.
#[derive(Clone)]
pub struct ChannelSubscriber(Arc<Membership>);

struct Membership {
    hub: Arc<Shared>,
    sysid: Sysid,
    id: u64,
    subscriber: Arc<Subscriber>,
    changed: Arc<Notify>,
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut vehicles = self.hub.vehicles();
        if let Some(vehicle) = vehicles.get_mut(&self.sysid) {
            vehicle.subscribers.remove(&self.id);
            if vehicle.subscribers.is_empty() {
                vehicle.unwatched_since = Some(Instant::now());
            }
            vehicle.changed.notify_one();
        }
    }
}

impl ChannelSubscriber {
    /// Applies a subscription a screen sent as text. A refusal is queued as `subscribe_refused`.
    pub fn subscribe_text(&self, text: &str) {
        match ChannelSubscription::parse(text) {
            Ok((request, subscribe)) => self.apply(request, subscribe),
            Err(reason) => self.refuse(reason),
        }
    }

    pub fn subscribe(&self, request: ChannelSubscription) {
        match request.validate() {
            Ok(subscribe) => self.apply(request, subscribe),
            Err(reason) => self.refuse(reason),
        }
    }

    fn apply(&self, request: ChannelSubscription, subscribe: Subscribe) {
        let subscriber = &self.0.subscriber;
        {
            let mut outbox = subscriber.outbox();
            outbox.throttles.clear();
            outbox.queue.retain(|queued| match queued {
                ChannelStreamMessage::Samples { channel, .. }
                | ChannelStreamMessage::Gap { channel, .. } => {
                    subscribe.rate_for(channel).is_some()
                }
                _ => true,
            });
            outbox.subscription = Some(subscribe);
            outbox.push(ChannelStreamMessage::Subscribed {
                channels: request.channels,
            });
        }
        subscriber.ready.notify_one();
        self.0.changed.notify_one();
    }

    fn refuse(&self, reason: SubscribeRefusal) {
        let subscriber = &self.0.subscriber;
        subscriber
            .outbox()
            .push(ChannelStreamMessage::SubscribeRefused { reason });
        subscriber.ready.notify_one();
    }

    /// The next message for this screen, waiting until there is one.
    pub async fn next(&self) -> ChannelStreamMessage {
        let subscriber = &self.0.subscriber;
        loop {
            let deadline = {
                let mut outbox = subscriber.outbox();
                outbox.release_due(self.0.hub.now());
                if let Some(message) = outbox.take() {
                    return message;
                }
                outbox.next_deadline()
            };
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        () = subscriber.ready.notified() => {}
                        () = sleep_until(self.0.hub.epoch + deadline) => {}
                    }
                }
                None => subscriber.ready.notified().await,
            }
        }
    }
}

enum Watched {
    Yes,
    /// Nobody watches; the stream closes at this instant unless someone comes.
    LingerUntil(Instant),
    /// The linger ran out and the vehicle was removed. The pump ends.
    Gone,
}

impl Shared {
    /// Whether anyone watches `sysid`. A vehicle unwatched for the whole linger is removed here,
    /// under the lock a joining screen takes, so the screen either finds this pump or starts another.
    fn watched(&self, sysid: Sysid) -> Watched {
        let mut vehicles = self.vehicles();
        let Some(vehicle) = vehicles.get(&sysid) else {
            return Watched::Gone;
        };
        let Some(since) = vehicle.unwatched_since else {
            return Watched::Yes;
        };
        let until = since + self.timings.linger;
        if Instant::now() >= until {
            vehicles.remove(&sysid);
            Watched::Gone
        } else {
            Watched::LingerUntil(until)
        }
    }
}

enum Ended {
    /// Nobody watched for the whole linger.
    Unwatched,
    Failed {
        error: UpstreamError,
        /// The agent said hello first, so the backoff starts over.
        greeted: bool,
    },
}

/// Keeps one vehicle's stream open while anyone watches it.
async fn pump(hub: Arc<Shared>, sysid: Sysid, changed: Arc<Notify>) {
    let mut backoff = hub.timings.backoff_min;
    loop {
        loop {
            match hub.watched(sysid) {
                Watched::Gone => return,
                Watched::Yes => break,
                Watched::LingerUntil(until) => {
                    tokio::select! {
                        () = changed.notified() => {}
                        () = sleep_until(until) => {}
                    }
                }
            }
        }
        hub.set_upstream(sysid, UpstreamState::Connecting);
        let ended = match hub.upstream.connect(sysid).await {
            Ok(socket) => session(&hub, sysid, &changed, socket).await,
            Err(error) => Ended::Failed {
                error,
                greeted: false,
            },
        };
        let error = match ended {
            Ended::Unwatched => return,
            Ended::Failed { error, greeted } => {
                if greeted {
                    backoff = hub.timings.backoff_min;
                }
                error
            }
        };
        tracing::debug!(
            sysid = sysid.get(),
            ?error,
            ?backoff,
            "collect stream retrying"
        );
        hub.set_upstream(
            sysid,
            UpstreamState::Retrying {
                error,
                retry_in_ms: u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
            },
        );
        let retry_at = Instant::now() + backoff;
        loop {
            let linger_until = match hub.watched(sysid) {
                Watched::Gone => return,
                Watched::Yes => None,
                Watched::LingerUntil(until) => Some(until),
            };
            tokio::select! {
                () = sleep_until(retry_at) => break,
                () = changed.notified() => {}
                () = sleep_until(linger_until.unwrap_or(retry_at)), if linger_until.is_some() => {}
            }
        }
        backoff = (backoff * 2).min(hub.timings.backoff_max);
    }
}

async fn session(hub: &Shared, sysid: Sysid, changed: &Notify, socket: UpstreamSocket) -> Ended {
    let failed = |error, greeted| Ended::Failed { error, greeted };
    let UpstreamSocket {
        mut frames,
        mut sink,
    } = socket;
    let hello = tokio::time::timeout(HELLO_WITHIN, async {
        loop {
            match frames.next().await {
                Some(Ok(UpstreamFrame::Message(bytes))) => return Ok(bytes),
                Some(Ok(UpstreamFrame::Heard)) => {}
                Some(Err(error)) => return Err(error),
                None => return Err(UpstreamError::Closed),
            }
        }
    })
    .await;
    let hello = match hello {
        Err(_) => return failed(UpstreamError::Stalled, false),
        Ok(Err(error)) => return failed(error, false),
        Ok(Ok(hello)) => hello,
    };
    match StreamMessage::parse(&hello) {
        Ok(StreamMessage::Hello {
            sysid: declared,
            descriptors,
            ..
        }) => {
            if declared.is_some_and(|declared| declared.get() != sysid.get()) {
                return failed(UpstreamError::WrongVehicle, false);
            }
            hub.describe(sysid, descriptors, true);
        }
        _ => return failed(UpstreamError::Protocol, false),
    }
    let mut asked = hub.wanted(sysid);
    if let Err(error) = sink.send(UpstreamSend::Subscribe(asked.to_json())).await {
        return failed(error, true);
    }
    hub.set_upstream(sysid, UpstreamState::Connected);
    let mut heard = Instant::now();
    let mut ping = tokio::time::interval_at(Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        let linger_until = match hub.watched(sysid) {
            Watched::Gone => return Ended::Unwatched,
            Watched::Yes => None,
            Watched::LingerUntil(until) => Some(until),
        };
        tokio::select! {
            frame = frames.next() => match frame {
                Some(Ok(frame)) => {
                    heard = Instant::now();
                    if let UpstreamFrame::Message(bytes) = frame {
                        hub.dispatch(sysid, &bytes);
                    }
                }
                Some(Err(error)) => return failed(error, true),
                None => return failed(UpstreamError::Closed, true),
            },
            () = changed.notified() => {
                let wanted = hub.wanted(sysid);
                if wanted != asked {
                    if let Err(error) = sink.send(UpstreamSend::Subscribe(wanted.to_json())).await {
                        return failed(error, true);
                    }
                    asked = wanted;
                }
            }
            () = sleep_until(linger_until.unwrap_or(heard)), if linger_until.is_some() => {}
            _ = ping.tick() => {
                if heard.elapsed() >= STALL_AFTER {
                    return failed(UpstreamError::Stalled, true);
                }
                if let Err(error) = sink.send(UpstreamSend::Ping).await {
                    return failed(error, true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscribe(entries: &[(&str, f64)]) -> Subscribe {
        ChannelSubscription {
            channels: entries
                .iter()
                .map(|(channel, max_hz)| ChannelRate {
                    channel: (*channel).to_owned(),
                    max_hz: *max_hz,
                })
                .collect(),
        }
        .validate()
        .unwrap()
    }

    fn rates(subscribe: &Subscribe) -> Vec<(String, f64)> {
        subscribe
            .channels()
            .iter()
            .map(|entry| {
                (
                    entry.channel.as_str().to_owned(),
                    entry.max_hz.unwrap().get(),
                )
            })
            .collect()
    }

    #[test]
    fn upstream_asks_each_pattern_the_highest_rate_that_could_match_it() {
        let asked = union(&[
            subscribe(&[("battery.*", 2.0), ("vehicle.position", 1.0)]),
            subscribe(&[("battery.0", 1.0), ("vehicle.*", 10.0)]),
        ]);
        assert_eq!(
            rates(&asked),
            [
                ("battery.*".to_owned(), 2.0),
                ("battery.0".to_owned(), 2.0),
                ("vehicle.*".to_owned(), 10.0),
                ("vehicle.position".to_owned(), 10.0),
            ]
        );
    }

    #[test]
    fn upstream_past_256_patterns_asks_everything_at_the_highest_rate() {
        let many: Vec<Subscribe> = (0..9)
            .map(|screen| {
                let names: Vec<String> = (0..32).map(|n| format!("c{screen}.n{n}")).collect();
                let entries: Vec<(&str, f64)> = names
                    .iter()
                    .map(|name| (name.as_str(), if screen == 3 { 15.0 } else { 1.0 }))
                    .collect();
                subscribe(&entries)
            })
            .collect();
        assert_eq!(rates(&union(&many)), [("*".to_owned(), 15.0)]);
    }
}
