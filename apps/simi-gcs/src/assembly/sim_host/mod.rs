//! `/api/sim/v1` on the studio-link listener: a paired Studio attaches sim vehicles (spec FLT-07)
//! that every screen marks as such (OPS-28). Only a `sim_attach` service token reaches these
//! routes, from the certificate it was pinned to.
//!
//! Attaching takes the [`AttachStep`]s in order: a sysid no live link, registered vehicle or paired
//! device has, a link on UDP 47100+4n that speaks for that sysid alone, the sim companion enrolled
//! at 47101+4n, the camera mount, the video start, the relay path, and the vehicle shown. A failed
//! step undoes itself and every step before it. The steps run in a task of their own, so a Studio
//! that hangs up mid-attach still gets a whole attachment or none. An attach holds only its own
//! slot and sysid while it runs, so a slow companion never holds up another slot.
//!
//! The fleet shows a vehicle as sim exactly while only sim links have heard its sysid, so a sim
//! vehicle never shows unmarked and a real one never shows as sim. When any other link hears an
//! attached sysid, a real vehicle flies as it: the attachment is displaced, and every sim step is
//! undone without touching the real vehicle. An attach whose sysid is heard that way mid-way fails
//! and rolls back. Attachments live in memory: a GCS that starts forgets every sim row and sim
//! device, and Studio attaches again.
//!
//! The relay path step puts the sim camera on MediaMTX's `vehicle-<sysid>` path (G6-14). Mounts
//! (G5-08) and the video pipeline (G6-13) come later; until then those steps go through
//! [`SimMedia`] ports that do nothing.

mod steps;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex as SyncMutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use design_api::VehicleDesignRef;
use fleet_registry::{ClaimedDevice, Device, DevicePairing, Registry, RegistryError, VehicleName};
use ops_api::{LinkControl, LinkEndpoint, LinkId, Sysid, VehicleStates};
use ops_link::{LinkManager, VehicleLinks};
use ops_vehicle::Fleet;
use sim_api::{AttachRequest, AttachStep, Attachment, AttachmentId, AttachmentState, SlotPorts};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, EventKind, HttpError,
    Params, RouteSpec, Routes, Scope,
};

use super::studio_link::StudioPeer;
use crate::config::PortRange;
use steps::{GcsSteps, Progress};

const ATTACH: EventKind = EventKind::setting("sim.attachment.attach");
const DETACH: EventKind = EventKind::setting("sim.attachment.detach");
/// What a Studio instance id and a run id may hold.
const MAX_ID_CHARS: usize = 64;
/// How long the sim companion may take to answer a pairing claim.
const PAIR_TIMEOUT: Duration = Duration::from_secs(20);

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
    /// Every attachment, also while it attaches or undoes: an entry holds its slot and sysid.
    attachments: SyncMutex<BTreeMap<AttachmentId, Entry>>,
}

struct Entry {
    asked: Asked,
    sysid: Option<Sysid>,
    phase: Phase,
}

/// The attach as it came: the request, and the Studio's name and token.
#[derive(Clone)]
struct Asked {
    request: AttachRequest,
    studio: String,
    actor: Actor,
}

enum Phase {
    /// The attach steps run.
    Attaching,
    /// Attached or displaced; `progress` is what is left to undo.
    Ready {
        attachment: Attachment,
        progress: Progress,
    },
    /// A detach or a displacement undoes the steps. `then_remove` once a detach asked.
    Undoing {
        attachment: Attachment,
        then_remove: bool,
    },
}

impl SimHost {
    /// Starts watching for real links that take an attached sysid, on the current tokio runtime.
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
        let links = manager.vehicle_links();
        let host = SimHost {
            inner: Arc::new(Inner {
                registry,
                manager,
                fleet,
                vehicles,
                pairing: Arc::new(TimedPairing(pairing)),
                media,
                reserved_udp,
                attachments: SyncMutex::new(BTreeMap::new()),
            }),
        };
        tokio::spawn(watch_displaced(Arc::downgrade(&host.inner), links));
        host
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
    /// `studio_ip` is where the Studio called from.
    async fn attach(
        &self,
        request: AttachRequest,
        actor: Actor,
        studio_ip: IpAddr,
    ) -> Result<(Attachment, bool), ApiError> {
        let studio = studio_name(&actor);
        check(&request, studio_ip)?;
        let inner = &self.inner;
        let id = match inner.reserve(&request, &studio, &actor)? {
            Reserved::New(id) => id,
            Reserved::Same(attachment) => return Ok((*attachment, false)),
        };
        let mut steps = GcsSteps {
            host: inner,
            id: &id,
            request: &request,
            studio: &studio,
            actor,
            progress: Progress::default(),
        };
        if let Err((step, error)) = steps::attach(&mut steps).await {
            if steps.progress.residue() {
                tracing::error!(%id, ?steps.progress, "a failed sim attach left parts behind");
            }
            inner.lock().remove(&id);
            return Err(SimHostError::StepFailed { step, error }.into());
        }
        let progress = steps.progress;
        let attachment = Attachment {
            id: id.clone(),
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
            state: AttachmentState::Attached,
        };
        tracing::info!(id = %attachment.id, sysid = attachment.sysid, slot = attachment.slot, "sim vehicle attached");
        if let Some(entry) = inner.lock().get_mut(&id) {
            entry.phase = Phase::Ready {
                attachment: attachment.clone(),
                progress,
            };
        }
        // A real link may have heard the sysid after the last step looked.
        inner.displace_taken().await;
        Ok((attachment, true))
    }

    /// Undoes every step of the attachment. Nothing to do is success. What could not be undone
    /// stays with the attachment for the next detach.
    async fn detach(&self, id: AttachmentId) -> Result<(), SimHostError> {
        let inner = &self.inner;
        let (progress, asked) = {
            let mut attachments = inner.lock();
            let Some(entry) = attachments.get_mut(&id) else {
                return Ok(());
            };
            match &mut entry.phase {
                Phase::Attaching => return Ok(()),
                Phase::Undoing { then_remove, .. } => {
                    *then_remove = true;
                    return Ok(());
                }
                Phase::Ready {
                    attachment,
                    progress,
                } => {
                    let progress = std::mem::take(progress);
                    entry.phase = Phase::Undoing {
                        attachment: attachment.clone(),
                        then_remove: true,
                    };
                    (progress, entry.asked.clone())
                }
            }
        };
        let left = inner.undo(&id, &asked, progress).await;
        tracing::info!(%id, "sim vehicle detached");
        if inner.finish_undo(&id, left) {
            Ok(())
        } else {
            Err(SimHostError::DetachIncomplete)
        }
    }

    fn attachment(&self, id: &AttachmentId) -> Option<Attachment> {
        self.inner
            .lock()
            .get(id)
            .and_then(|entry| match &entry.phase {
                Phase::Attaching => None,
                Phase::Ready { attachment, .. } | Phase::Undoing { attachment, .. } => {
                    Some(attachment.clone())
                }
            })
    }
}

enum Reserved {
    New(AttachmentId),
    Same(Box<Attachment>),
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<AttachmentId, Entry>> {
        self.attachments.lock().expect("attachments lock")
    }

    /// Takes the request's slot for a new attachment, or answers the attachment a request with
    /// the same key made. Refuses a slot another attachment holds, and the same key asking for
    /// something else or still attaching.
    fn reserve(
        &self,
        request: &AttachRequest,
        studio: &str,
        actor: &Actor,
    ) -> Result<Reserved, SimHostError> {
        let mut attachments = self.lock();
        let key = |r: &AttachRequest| (r.studio_instance_id.clone(), r.run_id.clone(), r.slot);
        if let Some(found) = attachments
            .values()
            .find(|e| key(&e.asked.request) == key(request))
        {
            if !same_ask(&found.asked.request, request) {
                return Err(SimHostError::AttachmentConflict);
            }
            return match &found.phase {
                Phase::Ready { attachment, .. } => Ok(Reserved::Same(Box::new(attachment.clone()))),
                Phase::Attaching | Phase::Undoing { .. } => Err(SimHostError::AttachmentBusy),
            };
        }
        if attachments
            .values()
            .any(|e| e.asked.request.slot == request.slot)
        {
            return Err(SimHostError::SlotInUse { slot: request.slot });
        }
        let id = new_id();
        attachments.insert(
            id.clone(),
            Entry {
                asked: Asked {
                    request: request.clone(),
                    studio: studio.to_owned(),
                    actor: actor.clone(),
                },
                sysid: None,
                phase: Phase::Attaching,
            },
        );
        Ok(Reserved::New(id))
    }

    /// Gives attachment `id` the highest free sysid, held from now on.
    fn assign_sysid(&self, id: &AttachmentId) -> Result<Sysid, SimHostError> {
        let mut attachments = self.lock();
        let sysid = self.free_sysid(&attachments)?;
        if let Some(entry) = attachments.get_mut(id) {
            entry.sysid = Some(sysid);
        }
        Ok(sysid)
    }

    /// Whether a link other than a sim link heard `sysid`: a real vehicle flies as it.
    fn taken(&self, sysid: Sysid) -> bool {
        self.manager
            .vehicle_links()
            .borrow()
            .get(&sysid)
            .is_some_and(|vehicle| !vehicle.sim)
    }

    /// Displaces every attached sysid a real link heard: undoes its steps, marks it displaced,
    /// and leaves the real vehicle as it is.
    async fn displace_taken(&self) {
        let taken: Vec<(AttachmentId, Progress, Asked)> = {
            let mut attachments = self.lock();
            attachments
                .iter_mut()
                .filter_map(|(id, entry)| {
                    let Phase::Ready {
                        attachment,
                        progress,
                    } = &mut entry.phase
                    else {
                        return None;
                    };
                    let sysid = entry.sysid?;
                    if attachment.state != AttachmentState::Attached || !self.taken(sysid) {
                        return None;
                    }
                    attachment.state = AttachmentState::Displaced;
                    let progress = std::mem::take(progress);
                    tracing::error!(
                        %id,
                        sysid = sysid.get(),
                        "a real link took a sim sysid; the attachment is displaced"
                    );
                    entry.phase = Phase::Undoing {
                        attachment: attachment.clone(),
                        then_remove: false,
                    };
                    Some((id.clone(), progress, entry.asked.clone()))
                })
                .collect()
        };
        for (id, progress, asked) in taken {
            let left = self.undo(&id, &asked, progress).await;
            self.finish_undo(&id, left);
        }
    }

    /// Undoes `progress`, every step last first. Returns what could not be undone.
    async fn undo(&self, id: &AttachmentId, asked: &Asked, progress: Progress) -> Progress {
        let mut steps = GcsSteps {
            host: self,
            id,
            request: &asked.request,
            studio: &asked.studio,
            actor: asked.actor.clone(),
            progress,
        };
        steps::unwind(&mut steps, &AttachStep::ALL).await;
        steps.progress
    }

    /// Ends an undo: the entry goes when a detach asked and nothing is left, else it keeps what
    /// is left. True when nothing is left.
    fn finish_undo(&self, id: &AttachmentId, left: Progress) -> bool {
        let mut attachments = self.lock();
        let Some(entry) = attachments.get_mut(id) else {
            return !left.residue();
        };
        let Phase::Undoing {
            attachment,
            then_remove,
        } = &entry.phase
        else {
            return !left.residue();
        };
        let whole = !left.residue();
        if whole && *then_remove {
            attachments.remove(id);
        } else {
            entry.phase = Phase::Ready {
                attachment: attachment.clone(),
                progress: left,
            };
        }
        whole
    }

    /// The highest sysid nothing here knows: no link hears or heard it, no vehicle is registered
    /// as it, no device was ever paired as it, and no attachment holds it. Real vehicles mostly
    /// fly as low numbers, so sims take the high ones.
    fn free_sysid(
        &self,
        attachments: &BTreeMap<AttachmentId, Entry>,
    ) -> Result<Sysid, SimHostError> {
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
        taken.extend(attachments.values().filter_map(|entry| entry.sysid));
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

    /// Closes the slot's link and forgets its vehicle, unless a real link ever heard the sysid:
    /// that vehicle stays as it is.
    async fn close_link(&self, link: LinkId, sysid: Sysid) {
        if let Err(error) = self.manager.remove_link(link).await {
            tracing::warn!(?error, "sim link already gone");
        }
        match self.manager.forget_vehicle(sysid).await {
            Ok(true) => self.fleet.forget(sysid).await,
            Ok(false) => {}
            Err(error) => tracing::warn!(?error, "sim vehicle not forgotten"),
        }
        self.fleet.name_sim_run(sysid, None);
    }
}

/// The same attach asked again, a fresh pairing code aside.
fn same_ask(a: &AttachRequest, b: &AttachRequest) -> bool {
    a.vehicle_name == b.vehicle_name
        && a.sim_pc_addr == b.sim_pc_addr
        && a.design_ref == b.design_ref
        && a.companion.device_id == b.companion.device_id
}

/// What can be refused before any step. The sim PC is the Studio's own address or this PC, so a
/// token never aims a pairing claim at another host.
fn check(request: &AttachRequest, studio_ip: IpAddr) -> Result<(), SimHostError> {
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
    if !addr.is_loopback() && addr != studio_ip.to_canonical() {
        return Err(SimHostError::SimPcNotStudio);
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
pub(crate) enum SimHostError {
    /// The field is out of bounds: ids of 1 to 64 safe characters, slots 0 to 15, a unicast sim
    /// PC address, a registrable vehicle name.
    InvalidField(&'static str),
    /// The same Studio, run and slot attached something else.
    AttachmentConflict,
    /// The same attach is still running or being undone. Ask again shortly.
    AttachmentBusy,
    /// The sim PC is neither the Studio's own address nor this PC.
    SimPcNotStudio,
    /// A real link heard the sysid during the attach.
    SysidTaken {
        sysid: u8,
    },
    /// A part of the attachment could not be undone. Detach again.
    DetachIncomplete,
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
            SimHostError::AttachmentBusy => "attachment_busy",
            SimHostError::SimPcNotStudio => "sim_pc_not_studio",
            SimHostError::SysidTaken { .. } => "sysid_taken",
            SimHostError::DetachIncomplete => "detach_incomplete",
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
            SimHostError::InvalidField(_) | SimHostError::SimPcNotStudio => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            SimHostError::AttachmentConflict
            | SimHostError::AttachmentBusy
            | SimHostError::SysidTaken { .. }
            | SimHostError::SlotInUse { .. }
            | SimHostError::SysidExhausted
            | SimHostError::PortInUse { .. } => StatusCode::CONFLICT,
            SimHostError::LinkUnavailable | SimHostError::DetachIncomplete => {
                StatusCode::SERVICE_UNAVAILABLE
            }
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
            SimHostError::SysidTaken { sysid } => {
                params.insert("sysid".to_owned(), (*sysid).into());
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
        &["errors_sim_sysid_conflict"]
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
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    actor: Actor,
    Json(request): Json<AttachRequest>,
) -> Result<(StatusCode, Json<Attachment>), ApiError> {
    let studio_ip = peer.addr.ip();
    let (attachment, created) =
        finished(async move { host.attach(request, actor, studio_ip).await }).await??;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(attachment)))
}

/// Detaches: closes the link, forgets the vehicle and its companion, and stops its media. 204
/// also when nothing is attached by that id. 503 `detach_incomplete` when a part could not be
/// undone; detaching again retries it.
#[utoipa::path(delete, path = "/attachments/{id}", params(("id" = String, Path)),
    responses((status = 204)))]
async fn detach(
    State(host): State<SimHost>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = AttachmentId::new(id);
    finished(async move { host.detach(id).await }).await??;
    Ok(StatusCode::NO_CONTENT)
}

/// Displaces attachments whose sysid a real link takes, as the link manager reports it.
async fn watch_displaced(host: Weak<Inner>, mut links: tokio::sync::watch::Receiver<VehicleLinks>) {
    while links.changed().await.is_ok() {
        let Some(host) = host.upgrade() else {
            return;
        };
        host.displace_taken().await;
    }
}

/// The sim companion's pairing port with every wait for the companion bounded.
struct TimedPairing(Arc<dyn DevicePairing>);

impl DevicePairing for TimedPairing {
    fn code_digest(&self, code: &str) -> Option<[u8; 32]> {
        self.0.code_digest(code)
    }

    fn pair<'a>(
        &'a self,
        address: SocketAddr,
        device_id: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>> {
        Box::pin(async move {
            tokio::time::timeout(PAIR_TIMEOUT, self.0.pair(address, device_id, code))
                .await
                .unwrap_or(Err(RegistryError::AgentUnreachable))
        })
    }

    fn paired_with_us<'a>(
        &'a self,
        address: SocketAddr,
        device: &'a Device,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            tokio::time::timeout(PAIR_TIMEOUT, self.0.paired_with_us(address, device))
                .await
                .unwrap_or(false)
        })
    }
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
