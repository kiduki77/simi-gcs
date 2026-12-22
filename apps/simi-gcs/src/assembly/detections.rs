//! The onboard AI detection stream (spec OPS-23): `/api/ops/v1/vehicles/{sysid}/detections/stream`.
//!
//! Like the collect hub, the first screen for a vehicle opens the agent's signed
//! `GET /api/v1/ai/detections/stream` and every screen of that vehicle shares it. A detection is
//! drawn only on its own frame, so each screen keeps only the newest message: a slow screen skips
//! what it missed. A message naming another sysid is dropped, since its boxes belong to another
//! video. Nothing is stored.
//!
//! The stream also carries the video card's AI chip, judged by the fleet AI status: ops knows
//! nothing of fleet, so the assembly joins them here (DEP-17). When the last screen leaves the
//! agent stream stays for the hub's linger, then closes.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::ws::Message;
use axum::extract::{Path, State};
use axum::response::Response;
use fleet_agent::collect_hub::{HubTimings, UpstreamError, UpstreamState};
use fleet_agent::detection::{DetectionMessage, MAX_DETECTION_MESSAGE_BYTES, STREAM_PATH};
use fleet_agent::{FleetAgent, PairedAgent};
use fleet_deploy::ai_vehicles::{AiChip, AiVehicles};
use fleet_registry::Registry;
use futures_util::stream::{self, BoxStream};
use futures_util::{SinkExt as _, StreamExt as _};
use hyper::body::Bytes;
use ops_api::Sysid;
use serde::Serialize;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, Params, Role, RouteSpec, Routes,
    Socket, WsUpgrade,
};
use tokio::sync::Notify;
use tokio::time::Instant;
use utoipa::ToSchema;

/// How often a watched vehicle's AI chip is judged again.
const CHIP_EVERY: Duration = Duration::from_secs(1);
/// A ping to the agent this often finds a dead connection.
const PING_EVERY: Duration = Duration::from_secs(10);
/// Status messages one screen may hold before the oldest go. Detections are never queued.
const STATES_CAPACITY: usize = 16;

/// Every message the detection stream sends, one JSON text frame each.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DetectionStreamMessage {
    /// First, once.
    Hello { sysid: u8 },
    /// The GCS's stream from the vehicle's agent. Sent after `hello` and on each change.
    Upstream { upstream: UpstreamState },
    /// The video card's AI chip, sent after `hello` and on each change. `null` when the vehicle's
    /// AI cannot be judged.
    Ai { ai: Option<AiChip> },
    /// The newest detections of one frame, as the vehicle sent them. Empty `boxes` is a heartbeat.
    Detections {
        #[schema(value_type = DetectionMessageSchema)]
        message: DetectionMessage,
    },
}

/// The vehicle's detection message (`simi-wire` `DetectionMessage`, `vectors-ai.json`).
#[allow(
    dead_code,
    reason = "the OpenAPI shape of DetectionMessage, never built"
)]
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[schema(as = DetectionMessage)]
pub struct DetectionMessageSchema {
    /// Always `detections`.
    #[serde(rename = "type")]
    pub kind: String,
    pub schema_version: u32,
    pub sysid: u8,
    pub workload: String,
    pub release_digest: String,
    pub profile_revision: u64,
    pub frame: DetectionFrameSchema,
    pub inference: InferenceSchema,
    pub boxes: Vec<DetectionBoxSchema>,
}

/// The frame the boxes belong to. The overlay joins on `(stream_id, stream_epoch, rtp_timestamp)`.
#[allow(dead_code, reason = "OpenAPI shape only")]
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[schema(as = DetectionFrame)]
pub struct DetectionFrameSchema {
    pub stream_id: String,
    pub stream_epoch: u64,
    pub rtp_timestamp: u32,
    pub frame_seq: u64,
    pub ssrc: u32,
    pub width: u32,
    pub height: u32,
    pub capture: CaptureStampSchema,
}

#[allow(dead_code, reason = "OpenAPI shape only")]
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[schema(as = CaptureStamp)]
pub struct CaptureStampSchema {
    pub t_ns: u64,
    pub domain: String,
    pub method: String,
    pub sigma_ns: Option<u64>,
}

#[allow(dead_code, reason = "OpenAPI shape only")]
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[schema(as = DetectionInference)]
pub struct InferenceSchema {
    pub latency_ms: f64,
}

/// A box in normalized image coordinates, top-left origin.
#[allow(dead_code, reason = "OpenAPI shape only")]
#[derive(ToSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[schema(as = DetectionBox)]
pub struct DetectionBoxSchema {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub class_id: u64,
    pub label: String,
    pub score: f64,
    pub track_id: Option<u64>,
}

/// One vehicle's detection stream from its agent: each item one message's bytes. It ends when the
/// agent ends it.
pub type DetectionFeed = BoxStream<'static, Result<Bytes, UpstreamError>>;

pub trait DetectionUpstream: Send + Sync + 'static {
    fn connect(&self, sysid: Sysid) -> BoxFuture<'_, Result<DetectionFeed, UpstreamError>>;
}

/// The vehicle's video card AI chip.
pub trait AiChips: Send + Sync + 'static {
    fn chip(&self, sysid: Sysid) -> BoxFuture<'_, Option<AiChip>>;
}

impl AiChips for AiVehicles {
    fn chip(&self, sysid: Sysid) -> BoxFuture<'_, Option<AiChip>> {
        Box::pin(AiVehicles::chip(self, sysid))
    }
}

/// The paired agent's stream over the signed, pinned client.
pub struct AgentDetections {
    pub registry: Registry,
    pub agent: FleetAgent,
}

impl DetectionUpstream for AgentDetections {
    fn connect(&self, sysid: Sysid) -> BoxFuture<'_, Result<DetectionFeed, UpstreamError>> {
        Box::pin(async move {
            let device = self
                .registry
                .paired_device(sysid)
                .ok_or(UpstreamError::DeviceNotPaired)?;
            let paired = PairedAgent::parse(&device.address, &device.public_key)
                .ok_or(UpstreamError::DeviceNotPaired)?;
            let (mut sink, frames) = self
                .agent
                .client(paired)
                .websocket(STREAM_PATH)
                .await
                .map_err(UpstreamError::from)?
                .split();
            let (pinged_tx, mut pinged) = tokio::sync::mpsc::channel::<()>(1);
            // Pings ride beside the frames; a ping the socket cannot send ends the feed.
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(PING_EVERY).await;
                    let sent = sink
                        .send(tokio_tungstenite::tungstenite::Message::Ping(Bytes::new()))
                        .await;
                    if sent.is_err() || pinged_tx.send(()).await.is_err() {
                        return;
                    }
                }
            });
            let frames = frames.filter_map(|frame| {
                std::future::ready(match frame {
                    Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                        Some(Ok(Bytes::from(text)))
                    }
                    Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes)) => Some(Ok(bytes)),
                    Ok(tokio_tungstenite::tungstenite::Message::Close(_)) => {
                        Some(Err(UpstreamError::Closed))
                    }
                    Ok(_) => None,
                    Err(_) => Some(Err(UpstreamError::Unreachable)),
                })
            });
            let ping_lost = stream::once(async move {
                while pinged.recv().await.is_some() {}
                Err(UpstreamError::Unreachable)
            });
            Ok(stream::select(frames, ping_lost).boxed())
        })
    }
}

/// Cheap to clone.
#[derive(Clone)]
pub struct Detections(Arc<Shared>);

struct Shared {
    upstream: Arc<dyn DetectionUpstream>,
    chips: Arc<dyn AiChips>,
    timings: HubTimings,
    vehicles: Mutex<HashMap<Sysid, Vehicle>>,
    next_id: AtomicU64,
}

/// A vehicle someone watches, or watched within the linger. Its pump removes it.
struct Vehicle {
    watchers: HashMap<u64, Arc<Watcher>>,
    upstream: UpstreamState,
    chip: Option<AiChip>,
    /// When the last screen left. `None` while anyone watches.
    unwatched_since: Option<Instant>,
    /// Wakes the pump when a screen comes or leaves.
    changed: Arc<Notify>,
    /// The pump that serves this entry. A pump whose entry was removed and made again stops.
    pump: u64,
}

#[derive(Default)]
struct Watcher {
    outbox: Mutex<Outbox>,
    ready: Notify,
}

#[derive(Default)]
struct Outbox {
    states: VecDeque<DetectionStreamMessage>,
    latest: Option<DetectionMessage>,
}

impl Watcher {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self, message: DetectionStreamMessage) {
        let mut outbox = self.outbox();
        if outbox.states.len() == STATES_CAPACITY {
            outbox.states.pop_front();
        }
        outbox.states.push_back(message);
        drop(outbox);
        self.ready.notify_one();
    }

    fn detections(&self, message: DetectionMessage) {
        self.outbox().latest = Some(message);
        self.ready.notify_one();
    }
}

impl Detections {
    pub fn new(
        upstream: Arc<dyn DetectionUpstream>,
        chips: Arc<dyn AiChips>,
        timings: HubTimings,
    ) -> Self {
        Self(Arc::new(Shared {
            upstream,
            chips,
            timings,
            vehicles: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
        }))
    }

    /// Watches `sysid`'s detections. Leaving is dropping the watcher.
    pub fn join(&self, sysid: Sysid) -> DetectionWatcher {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let watcher = Arc::new(Watcher::default());
        let mut vehicles = self.0.vehicles();
        let vehicle = match vehicles.entry(sysid) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let changed = Arc::new(Notify::new());
                let pump = Pump {
                    shared: Arc::clone(&self.0),
                    sysid,
                    id: self.0.next_id.fetch_add(1, Ordering::Relaxed),
                    changed: Arc::clone(&changed),
                    chip_at: Instant::now(),
                };
                let entry = entry.insert(Vehicle {
                    watchers: HashMap::new(),
                    upstream: UpstreamState::Connecting,
                    chip: None,
                    unwatched_since: None,
                    changed,
                    pump: pump.id,
                });
                tokio::spawn(pump.run());
                entry
            }
        };
        watcher.state(DetectionStreamMessage::Hello { sysid: sysid.get() });
        watcher.state(DetectionStreamMessage::Upstream {
            upstream: vehicle.upstream,
        });
        watcher.state(DetectionStreamMessage::Ai {
            ai: vehicle.chip.clone(),
        });
        vehicle.watchers.insert(id, Arc::clone(&watcher));
        vehicle.unwatched_since = None;
        vehicle.changed.notify_one();
        DetectionWatcher {
            hub: Arc::clone(&self.0),
            sysid,
            id,
            watcher,
        }
    }

    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(detection_stream),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::NotAudited("read only"),
                    // Boxes for the video overlay, not something to reason over.
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }
}

pub struct DetectionWatcher {
    hub: Arc<Shared>,
    sysid: Sysid,
    id: u64,
    watcher: Arc<Watcher>,
}

impl DetectionWatcher {
    /// The next message: status messages in order, then the newest detections.
    pub async fn next(&self) -> DetectionStreamMessage {
        loop {
            {
                let mut outbox = self.watcher.outbox();
                if let Some(message) = outbox.states.pop_front() {
                    return message;
                }
                if let Some(message) = outbox.latest.take() {
                    return DetectionStreamMessage::Detections { message };
                }
            }
            self.watcher.ready.notified().await;
        }
    }
}

impl Drop for DetectionWatcher {
    fn drop(&mut self) {
        let mut vehicles = self.hub.vehicles();
        if let Some(vehicle) = vehicles.get_mut(&self.sysid) {
            vehicle.watchers.remove(&self.id);
            if vehicle.watchers.is_empty() {
                vehicle.unwatched_since = Some(Instant::now());
            }
            vehicle.changed.notify_one();
        }
    }
}

impl Shared {
    fn vehicles(&self) -> MutexGuard<'_, HashMap<Sysid, Vehicle>> {
        self.vehicles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watchers(&self, sysid: Sysid) -> Vec<Arc<Watcher>> {
        self.vehicles()
            .get(&sysid)
            .map(|vehicle| vehicle.watchers.values().cloned().collect())
            .unwrap_or_default()
    }

    fn set_upstream(&self, sysid: Sysid, upstream: UpstreamState) {
        let watchers = {
            let mut vehicles = self.vehicles();
            let Some(vehicle) = vehicles.get_mut(&sysid) else {
                return;
            };
            if vehicle.upstream == upstream {
                return;
            }
            vehicle.upstream = upstream;
            vehicle.watchers.values().cloned().collect::<Vec<_>>()
        };
        for watcher in watchers {
            watcher.state(DetectionStreamMessage::Upstream { upstream });
        }
    }

    async fn refresh_chip(&self, sysid: Sysid) {
        let chip = self.chips.chip(sysid).await;
        let watchers = {
            let mut vehicles = self.vehicles();
            let Some(vehicle) = vehicles.get_mut(&sysid) else {
                return;
            };
            if vehicle.chip == chip {
                return;
            }
            vehicle.chip.clone_from(&chip);
            vehicle.watchers.values().cloned().collect::<Vec<_>>()
        };
        for watcher in watchers {
            watcher.state(DetectionStreamMessage::Ai { ai: chip.clone() });
        }
    }

    fn publish(&self, sysid: Sysid, raw: &[u8]) {
        if raw.len() > MAX_DETECTION_MESSAGE_BYTES {
            return;
        }
        let Ok(message) = DetectionMessage::parse(raw) else {
            tracing::debug!(sysid = sysid.get(), "a detection message did not read");
            return;
        };
        if message.sysid.get() != sysid.get() {
            tracing::debug!(
                sysid = sysid.get(),
                "a detection message for another vehicle"
            );
            return;
        }
        for watcher in self.watchers(sysid) {
            watcher.detections(message.clone());
        }
    }

    /// Whether this pump's vehicle is still watched. Removes the vehicle once its last screen
    /// left `linger` ago.
    fn watch(&self, sysid: Sysid, pump: u64) -> Watch {
        let mut vehicles = self.vehicles();
        let Some(vehicle) = vehicles.get(&sysid).filter(|vehicle| vehicle.pump == pump) else {
            return Watch::Left;
        };
        let Some(since) = vehicle.unwatched_since else {
            return Watch::Watched;
        };
        let at = since + self.timings.linger;
        if Instant::now() < at {
            return Watch::LeavesAt(at);
        }
        vehicles.remove(&sysid);
        Watch::Left
    }
}

enum Watch {
    Watched,
    LeavesAt(Instant),
    Left,
}

/// One vehicle's pump: its agent stream, reopened with backoff, and its chip, judged every
/// second while anyone watches.
struct Pump {
    shared: Arc<Shared>,
    sysid: Sysid,
    id: u64,
    changed: Arc<Notify>,
    chip_at: Instant,
}

impl Pump {
    /// The next moment to look again, or `None` once the vehicle is left.
    async fn tick(&mut self) -> Option<Instant> {
        let leave = match self.shared.watch(self.sysid, self.id) {
            Watch::Left => return None,
            Watch::Watched => None,
            Watch::LeavesAt(at) => Some(at),
        };
        if Instant::now() >= self.chip_at {
            self.shared.refresh_chip(self.sysid).await;
            self.chip_at = Instant::now() + CHIP_EVERY;
        }
        Some(leave.map_or(self.chip_at, |leave| leave.min(self.chip_at)))
    }

    /// Waits until `until`. `false` once the vehicle is left.
    async fn wait(&mut self, until: Instant) -> bool {
        loop {
            let Some(next) = self.tick().await else {
                return false;
            };
            if Instant::now() >= until {
                return true;
            }
            tokio::select! {
                () = self.changed.notified() => {}
                () = tokio::time::sleep_until(next.min(until)) => {}
            }
        }
    }

    /// Reads the feed until it ends. `None` once the vehicle is left.
    async fn read(&mut self, mut feed: DetectionFeed) -> Option<UpstreamError> {
        loop {
            let next = self.tick().await?;
            tokio::select! {
                frame = feed.next() => match frame {
                    Some(Ok(raw)) => self.shared.publish(self.sysid, &raw),
                    Some(Err(error)) => return Some(error),
                    None => return Some(UpstreamError::Closed),
                },
                () = self.changed.notified() => {}
                () = tokio::time::sleep_until(next) => {}
            }
        }
    }

    async fn run(mut self) {
        let timings = self.shared.timings;
        let mut backoff = timings.backoff_min;
        loop {
            if !self.wait(Instant::now()).await {
                return;
            }
            let error = match self.shared.upstream.connect(self.sysid).await {
                Ok(feed) => {
                    self.shared
                        .set_upstream(self.sysid, UpstreamState::Connected);
                    backoff = timings.backoff_min;
                    match self.read(feed).await {
                        Some(error) => error,
                        None => return,
                    }
                }
                Err(error) => error,
            };
            self.shared.set_upstream(
                self.sysid,
                UpstreamState::Retrying {
                    error,
                    retry_in_ms: u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
                },
            );
            if !self.wait(Instant::now() + backoff).await {
                return;
            }
            backoff = (backoff * 2).min(timings.backoff_max);
        }
    }
}

/// Why the detection stream was refused before it opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSysid;

impl DomainError for InvalidSysid {
    fn code(&self) -> &'static str {
        "invalid_sysid"
    }

    fn status(&self) -> axum::http::StatusCode {
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    }

    fn params(&self) -> Params {
        Params::new()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// Watches the vehicle's onboard AI detections and its video card AI chip (spec OPS-23,
/// DEP-17). The server sends `DetectionStreamMessage` text frames; the client sends nothing.
/// Every client of one vehicle shares one stream from its agent. Closes with 4401 when the
/// session ends.
#[utoipa::path(get, path = "/vehicles/{sysid}/detections/stream",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 101, description = "WebSocket of DetectionStreamMessage text frames",
        body = DetectionStreamMessage)))]
async fn detection_stream(
    State(detections): State<Detections>,
    Path(sysid): Path<u8>,
    ws: WsUpgrade,
) -> Result<Response, ApiError> {
    let sysid = Sysid::new(sysid).ok_or(InvalidSysid)?;
    Ok(ws.on_upgrade(move |socket: Socket| async move {
        let watcher = detections.join(sysid);
        let frames = stream::unfold(watcher, |watcher| async move {
            let message = watcher.next().await;
            let text = serde_json::to_string(&message).expect("a detection frame serializes");
            Some((Message::Text(text.into()), watcher))
        });
        socket.run(Box::pin(frames)).await;
    }))
}

#[cfg(test)]
#[path = "detections_tests.rs"]
mod tests;
