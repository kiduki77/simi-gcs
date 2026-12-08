//! `/api/sim/v1` on the studio-link listener: a paired Studio attaches sim vehicles (spec FLT-07)
//! that every screen marks as such (OPS-28). Only a `sim_attach` service token reaches these
//! routes, from the certificate it was pinned to.
//!
//! Attaching takes the [`AttachStep`]s in order: a sysid no live link, registered vehicle or paired
//! device has, a link on UDP 47100+4n that speaks for that sysid alone, the sim companion enrolled
//! at 47101+4n, the camera mount, the video start, the relay path, and the vehicle shown. A failed
//! step undoes itself and every step before it. The steps run in a task of their own, so a Studio
//! that hangs up mid-attach still gets a whole attachment or none.
//!
//! The registry row is written as a sim vehicle at enrollment and the fleet marks the vehicle
//! as soon as its link opens, so a sim vehicle never shows unmarked, even mid-attach. Attachments
//! live in memory: a GCS that starts forgets every sim row, and Studio attaches again.
//!
//! Mounts (G5-08), the video pipeline (G6-13) and relay paths (G6-14) come later. Until then the
//! media steps go through [`SimMedia`] ports that do nothing.

mod steps;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use design_api::VehicleDesignRef;
use fleet_registry::{DevicePairing, Registry, VehicleName};
use ops_api::{LinkControl, LinkEndpoint, LinkId, Sysid, VehicleOrigin, VehicleStates};
use ops_link::LinkManager;
use ops_vehicle::Fleet;
use sim_api::{AttachRequest, AttachStep, Attachment, AttachmentId, SlotPorts};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, EventKind, HttpError,
    Params, RouteSpec, Routes, Scope,
};

use crate::config::PortRange;
use steps::{GcsSteps, Progress};

const ATTACH: EventKind = EventKind::setting("sim.attachment.attach");
const DETACH: EventKind = EventKind::setting("sim.attachment.detach");
/// What a Studio instance id and a run id may hold.
const MAX_ID_CHARS: usize = 64;

/// Registers the sim camera as a mount of the vehicle (G5-08).
pub trait SimCameraPort: Send + Sync {
    fn register<'a>(
        &'a self,
        sysid: Sysid,
        design: &'a VehicleDesignRef,
    ) -> BoxFuture<'a, Result<(), ApiError>>;
    fn unregister(&self, sysid: Sysid) -> BoxFuture<'_, ()>;
}

/// Starts pulling the sim camera's RTSP stream (G6-13).
pub trait SimVideoPort: Send + Sync {
    fn start(&self, sysid: Sysid, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>>;
    fn stop(&self, sysid: Sysid) -> BoxFuture<'_, ()>;
}

/// Puts the sim camera's stream on a relay path for the screens (G6-14).
pub trait RelayPathPort: Send + Sync {
    fn register(&self, sysid: Sysid, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>>;
    fn unregister(&self, sysid: Sysid) -> BoxFuture<'_, ()>;
}

#[derive(Clone)]
pub struct SimMedia {
    pub camera: Arc<dyn SimCameraPort>,
    pub video: Arc<dyn SimVideoPort>,
    pub relay: Arc<dyn RelayPathPort>,
}

impl SimMedia {
    /// The ports before mounts, video and relay paths exist: each step succeeds doing nothing.
    pub fn unbuilt() -> SimMedia {
        let unbuilt = Arc::new(Unbuilt);
        SimMedia {
            camera: unbuilt.clone(),
            video: unbuilt.clone(),
            relay: unbuilt,
        }
    }
}

struct Unbuilt;

fn nothing<T: Send + 'static>(value: T) -> BoxFuture<'static, T> {
    Box::pin(std::future::ready(value))
}

impl SimCameraPort for Unbuilt {
    fn register<'a>(
        &'a self,
        _: Sysid,
        _: &'a VehicleDesignRef,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        nothing(Ok(()))
    }
    fn unregister(&self, _: Sysid) -> BoxFuture<'_, ()> {
        nothing(())
    }
}

impl SimVideoPort for Unbuilt {
    fn start(&self, _: Sysid, _: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>> {
        nothing(Ok(()))
    }
    fn stop(&self, _: Sysid) -> BoxFuture<'_, ()> {
        nothing(())
    }
}

impl RelayPathPort for Unbuilt {
    fn register(&self, _: Sysid, _: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>> {
        nothing(Ok(()))
    }
    fn unregister(&self, _: Sysid) -> BoxFuture<'_, ()> {
        nothing(())
    }
}

/// What the sim host attaches through.
pub struct SimHostParts {
    pub registry: Registry,
    pub manager: LinkManager,
    pub fleet: Fleet,
    pub vehicles: Arc<dyn VehicleStates>,
    /// Pairs the sim companion like a drone's.
    pub pairing: Arc<dyn DevicePairing>,
    pub media: SimMedia,
    /// UDP ports this GCS binds for other uses. A slot whose MAVLink port falls in one is refused.
    pub reserved_udp: Vec<PortRange>,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct SimHost {
    inner: Arc<Inner>,
}

pub(super) struct Inner {
    registry: Registry,
    manager: LinkManager,
    fleet: Fleet,
    vehicles: Arc<dyn VehicleStates>,
    pairing: Arc<dyn DevicePairing>,
    media: SimMedia,
    reserved_udp: Vec<PortRange>,
    attachments: SyncMutex<BTreeMap<AttachmentId, Attached>>,
    /// One attach or detach at a time, so two never pick the same sysid or slot.
    changes: tokio::sync::Mutex<()>,
}

struct Attached {
    attachment: Attachment,
    request: AttachRequest,
    progress: Progress,
}

impl SimHost {
    pub fn new(parts: SimHostParts) -> SimHost {
        let SimHostParts {
            registry,
            manager,
            fleet,
            vehicles,
            pairing,
            media,
            reserved_udp,
        } = parts;
        SimHost {
            inner: Arc::new(Inner {
                registry,
                manager,
                fleet,
                vehicles,
                pairing,
                media,
                reserved_udp,
                attachments: SyncMutex::new(BTreeMap::new()),
                changes: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// The routes, nested at [`sim_api::SIM_API`] on the studio-link listener.
    pub fn routes(&self) -> Routes {
        let write = |kind| RouteSpec {
            auth: Auth::ServiceToken(Scope::SimAttach),
            audit: Audit::Audited(kind),
            assistant: AssistantClass::Forbidden,
        };
        Routes::new()
            .route(simi_http::handler!(attach), write(ATTACH))
            .route(simi_http::handler!(detach), write(DETACH))
            .route(
                simi_http::handler!(get_attachment),
                RouteSpec {
                    auth: Auth::ServiceToken(Scope::SimAttach),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }

    /// Attaches, or answers the attachment the same request made. `true` when it is new.
    async fn attach(
        &self,
        request: AttachRequest,
        actor: Actor,
    ) -> Result<(Attachment, bool), ApiError> {
        let studio = studio_name(&actor);
        check(&request)?;
        let inner = &self.inner;
        let _change = inner.changes.lock().await;
        if let Some(found) = inner.same_key(&request) {
            return found.map(|attachment| (attachment, false));
        }
        let mut steps = GcsSteps {
            host: inner,
            request: &request,
            studio: &studio,
            actor,
            progress: Progress::default(),
        };
        steps::attach(&mut steps)
            .await
            .map_err(|(step, error)| SimHostError::StepFailed { step, error })?;
        let progress = steps.progress;
        let attachment = Attachment {
            id: new_id(),
            studio,
            studio_instance_id: request.studio_instance_id.clone(),
            run_id: request.run_id.clone(),
            slot: request.slot,
            ports: SlotPorts::of(request.slot).expect("checked"),
            sysid: progress.sysid.expect("assigned").get(),
            vehicle_name: request.vehicle_name.clone(),
            sim_pc_addr: request.sim_pc_addr,
            device_id: request.companion.device_id.clone(),
            design_ref: request.design_ref.clone(),
            design_linked: progress.shown.unwrap_or(false),
            attached_at: now_ms(),
        };
        tracing::info!(id = %attachment.id, sysid = attachment.sysid, slot = attachment.slot, "sim vehicle attached");
        inner.lock().insert(
            attachment.id.clone(),
            Attached {
                attachment: attachment.clone(),
                request,
                progress,
            },
        );
        Ok((attachment, true))
    }

    /// Undoes every step of the attachment. Nothing to do is success.
    async fn detach(&self, id: AttachmentId, actor: Actor) {
        let inner = &self.inner;
        let _change = inner.changes.lock().await;
        let Some(attached) = inner.lock().remove(&id) else {
            return;
        };
        let studio = studio_name(&actor);
        let mut steps = GcsSteps {
            host: inner,
            request: &attached.request,
            studio: &studio,
            actor,
            progress: attached.progress,
        };
        steps::unwind(&mut steps, &AttachStep::ALL).await;
        tracing::info!(%id, sysid = attached.attachment.sysid, "sim vehicle detached");
    }

    fn attachment(&self, id: &AttachmentId) -> Option<Attachment> {
        self.inner
            .lock()
            .get(id)
            .map(|attached| attached.attachment.clone())
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<AttachmentId, Attached>> {
        self.attachments.lock().expect("attachments lock")
    }

    /// The attachment a request with the same key made: `Ok` when it asked for the same,
    /// `Err` when it differs. Refuses a slot another attachment holds.
    fn same_key(&self, request: &AttachRequest) -> Option<Result<Attachment, ApiError>> {
        let attachments = self.lock();
        let key = |r: &AttachRequest| (r.studio_instance_id.clone(), r.run_id.clone(), r.slot);
        if let Some(found) = attachments
            .values()
            .find(|a| key(&a.request) == key(request))
        {
            return Some(if same_ask(&found.request, request) {
                Ok(found.attachment.clone())
            } else {
                Err(SimHostError::AttachmentConflict.into())
            });
        }
        attachments
            .values()
            .any(|a| a.request.slot == request.slot)
            .then(|| Err(SimHostError::SlotInUse { slot: request.slot }.into()))
    }

    /// The highest sysid nothing here knows: no link hears or heard it, no vehicle is registered
    /// as it, no device was ever paired as it, and no attachment holds it. Real vehicles mostly
    /// fly as low numbers, so sims take the high ones.
    fn free_sysid(&self) -> Result<Sysid, SimHostError> {
        let mut taken: BTreeSet<Sysid> = self
            .manager
            .vehicle_links()
            .borrow()
            .keys()
            .copied()
            .collect();
        for status in self.manager.link_statuses() {
            taken.extend(status.vehicles);
        }
        taken.extend(self.vehicles.subscribe().borrow().keys().copied());
        taken.extend(self.registry.vehicles().keys().copied());
        taken.extend(self.registry.devices().values().map(|device| device.sysid));
        taken.extend(
            self.lock()
                .values()
                .map(|attached| attached.progress.sysid.expect("assigned")),
        );
        (1..=250)
            .rev()
            .filter_map(Sysid::new)
            .find(|sysid| !taken.contains(sysid))
            .ok_or(SimHostError::SysidExhausted)
    }

    /// Where the slot's link listens: loopback for a sim PC on this PC, else every interface. The
    /// port must be free of this GCS's other uses, its links, and other programs.
    fn link_bind(&self, sim_pc: IpAddr, port: u16) -> Result<SocketAddr, SimHostError> {
        let host = match (sim_pc.to_canonical().is_loopback(), sim_pc) {
            (true, IpAddr::V6(_)) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            (true, IpAddr::V4(_)) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            (false, IpAddr::V6(_)) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            (false, IpAddr::V4(_)) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        };
        let bind = SocketAddr::new(host, port);
        let reserved = self.reserved_udp.iter().any(|range| range.contains(port));
        let linked = self.manager.link_statuses().iter().any(|status| {
            matches!(status.endpoint, LinkEndpoint::UdpListen { bind } if bind.port() == port)
        });
        if reserved || linked || std::net::UdpSocket::bind(bind).is_err() {
            return Err(SimHostError::PortInUse { port });
        }
        Ok(bind)
    }

    /// Closes the slot's link and forgets its vehicle, unless a real link hears the sysid now.
    async fn close_link(&self, link: LinkId, sysid: Sysid) {
        if let Err(error) = self.manager.remove_link(link).await {
            tracing::warn!(?error, "sim link already gone");
        }
        match self.manager.forget_vehicle(sysid).await {
            Ok(true) => self.fleet.forget(sysid).await,
            Ok(false) => self.fleet.set_origin(sysid, VehicleOrigin::Real).await,
            Err(error) => tracing::warn!(?error, "sim vehicle not forgotten"),
        }
    }
}

/// The same attach asked again, a fresh pairing code aside.
fn same_ask(a: &AttachRequest, b: &AttachRequest) -> bool {
    a.vehicle_name == b.vehicle_name
        && a.sim_pc_addr == b.sim_pc_addr
        && a.design_ref == b.design_ref
        && a.companion.device_id == b.companion.device_id
}

/// What can be refused before any step.
fn check(request: &AttachRequest) -> Result<(), SimHostError> {
    let id = |text: &str| {
        (1..=MAX_ID_CHARS).contains(&text.len())
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    };
    if !id(&request.studio_instance_id) {
        return Err(SimHostError::InvalidField("studio_instance_id"));
    }
    if !id(&request.run_id) {
        return Err(SimHostError::InvalidField("run_id"));
    }
    if SlotPorts::of(request.slot).is_none() {
        return Err(SimHostError::InvalidField("slot"));
    }
    let addr = request.sim_pc_addr.to_canonical();
    if addr.is_unspecified() || addr.is_multicast() || addr == IpAddr::V4(Ipv4Addr::BROADCAST) {
        return Err(SimHostError::InvalidField("sim_pc_addr"));
    }
    if VehicleName::parse(&request.vehicle_name).is_err() {
        return Err(SimHostError::InvalidField("vehicle_name"));
    }
    Ok(())
}

fn studio_name(actor: &Actor) -> String {
    match actor {
        Actor::Service { name, .. } => name.clone(),
        Actor::User { username, .. } => username.clone(),
    }
}

fn new_id() -> AttachmentId {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    AttachmentId::new(hex::encode(bytes))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Refusals of the sim routes. A failed step answers with that step's own refusal, named.
#[derive(Debug)]
enum SimHostError {
    /// The field is out of bounds: ids of 1 to 64 safe characters, slots 0 to 15, a unicast sim
    /// PC address, a registrable vehicle name.
    InvalidField(&'static str),
    /// The same Studio, run and slot attached something else.
    AttachmentConflict,
    /// Another attachment holds the slot.
    SlotInUse {
        slot: u8,
    },
    /// Every sysid is known here.
    SysidExhausted,
    /// The slot's MAVLink port is taken on this PC.
    PortInUse {
        port: u16,
    },
    /// The link manager refused the link.
    LinkUnavailable,
    AttachmentNotFound,
    StepFailed {
        step: AttachStep,
        error: ApiError,
    },
}

impl DomainError for SimHostError {
    fn code(&self) -> &'static str {
        match self {
            SimHostError::InvalidField(_) => "invalid_attach_request",
            SimHostError::AttachmentConflict => "attachment_conflict",
            SimHostError::SlotInUse { .. } => "slot_in_use",
            SimHostError::SysidExhausted => "sysid_exhausted",
            SimHostError::PortInUse { .. } => "port_in_use",
            SimHostError::LinkUnavailable => "link_unavailable",
            SimHostError::AttachmentNotFound => sim_api::ATTACHMENT_NOT_FOUND,
            SimHostError::StepFailed { error, .. } => error.code(),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            SimHostError::InvalidField(_) => StatusCode::UNPROCESSABLE_ENTITY,
            SimHostError::AttachmentConflict
            | SimHostError::SlotInUse { .. }
            | SimHostError::SysidExhausted
            | SimHostError::PortInUse { .. } => StatusCode::CONFLICT,
            SimHostError::LinkUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            SimHostError::AttachmentNotFound => StatusCode::NOT_FOUND,
            SimHostError::StepFailed { error, .. } => error.status(),
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            SimHostError::InvalidField(field) => {
                params.insert("field".to_owned(), (*field).into());
            }
            SimHostError::SlotInUse { slot } => {
                params.insert("slot".to_owned(), (*slot).into());
            }
            SimHostError::PortInUse { port } => {
                params.insert("port".to_owned(), (*port).into());
            }
            SimHostError::StepFailed { step, error } => {
                params.clone_from(error.params());
                params.insert("step".to_owned(), step.as_str().into());
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for SimHostError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// The steps run in a task of their own: a Studio that hangs up does not stop them halfway.
async fn finished<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work).await.map_err(|error| {
        tracing::error!(%error, "sim attach task failed");
        HttpError::Status(StatusCode::INTERNAL_SERVER_ERROR).into()
    })
}

/// Attaches a sim vehicle. 201 with a new attachment; 200 with the one the same request made.
#[utoipa::path(post, path = "/attachments", request_body = AttachRequest,
    responses((status = 201, body = Attachment), (status = 200, body = Attachment)))]
async fn attach(
    State(host): State<SimHost>,
    actor: Actor,
    Json(request): Json<AttachRequest>,
) -> Result<(StatusCode, Json<Attachment>), ApiError> {
    let (attachment, created) =
        finished(async move { host.attach(request, actor).await }).await??;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(attachment)))
}

/// Detaches: closes the link, forgets the vehicle and its companion, and stops its media. 204
/// also when nothing is attached by that id.
#[utoipa::path(delete, path = "/attachments/{id}", params(("id" = String, Path)),
    responses((status = 204)))]
async fn detach(
    State(host): State<SimHost>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = AttachmentId::new(id);
    finished(async move { host.detach(id, actor).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, path = "/attachments/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Attachment)))]
async fn get_attachment(
    State(host): State<SimHost>,
    Path(id): Path<String>,
) -> Result<Json<Attachment>, SimHostError> {
    host.attachment(&AttachmentId::new(id))
        .map(Json)
        .ok_or(SimHostError::AttachmentNotFound)
}
