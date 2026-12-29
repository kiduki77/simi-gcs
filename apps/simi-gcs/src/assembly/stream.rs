//! The app stream, `/api/gcs/v1/stream` (spec OPS-01). Every connection gets the same text
//! frames: one task reads the fleet every [`FRAME_EVERY`], serializes the frame once, and
//! publishes it. A connection always sends the newest frame, so a slow client skips frames
//! instead of falling behind, and a client that reconnects gets the newest frame at once.
//! `Socket::run` ends a client that takes no frame for two seconds.
//!
//! The fence registry goes out whole as `fence_changed`, every vehicle's readiness whole as
//! `readiness_changed`, and the enrollment candidates (spec FLT-01) and the fleet's readiness by
//! team (FLT-10) whole as `fleet`: each once after the first snapshot and again whenever it
//! changes. A client that missed a change still gets the newest one. Standing alerts ride in each
//! snapshot (spec OPS-01). Each vehicle's latest config push job (spec FLT-21) goes out as
//! `fleet` `config_job`, and the newest run over many vehicles (spec FLT-20) as `fleet` `run`,
//! once on connect and again whenever it moves. The newest V-World layer fetch job (spec MIS-36)
//! goes out as `ops` `spatial_fetch` the same way, the newest basemap download (spec MIS-31) as
//! `ops` `basemap_download`, the newest automatic survey run (spec MIS-12) as `ops` `survey_run`,
//! and the video stream list (spec OPS-21) as `ops` `video_streams`,
//! which MediaMTX's supervisor changes only when a stream did.
//! Each vehicle's parameter fetch (spec FLT-28) goes out as `ops` `param_fetch` whenever it
//! moves, and every vehicle's once on connect. Each sortie retrieval job (spec REC-18) goes out as
//! `records` `retrieval_state` when its state changes and `retrieval_progress` when only its bytes
//! moved, and every job this process moved once on connect as `retrieval_state`. Each sortie an
//! admin deletes (spec REC-22) goes out once as `records` `sortie_deleted` to every connection
//! open at the deletion; a connection that fell behind the deletion book is closed with
//! [`CLOSE_RESYNC`] so the client reloads its lists. A running archive check and the derived
//! cache fill (REC-24) go out as `records` `archive_check` and `cache_fill` when they move, at
//! most every [`FRAME_EVERY`], ending with their newest state.
//! Each new inbox notice (spec PLT-38) goes out once as `platform` `notice` to the connections
//! of users who may see it, decided by that user's preferences; a connection that fell behind the
//! notice book is closed with [`CLOSE_RESYNC`] too.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use accounts::Accounts;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use axum::response::Response;
use fleet_agent::discovery::{Candidate, Candidates, Discovery, PUBLISH_INTERVAL};
use fleet_config::{ConfigJob, ConfigJobs, Run};
use fleet_registry::readiness::FleetReadiness;
use fleet_registry::{Devices, HiddenCandidates, RegisteredVehicles, Registry, VehicleColor};
use fleet_setup::calibration::{CalibrationView, CalibrationViews};
use fleet_setup::params::{self, PROGRESS_EVERY, ParamFetchView, Params};
use futures_util::stream::{self, BoxStream, PollNext};
use futures_util::{Stream, StreamExt as _};
use ops_api::{FleetSnapshot, VehicleStates};
use ops_mission::basemap::BasemapDownload;
use ops_mission::rehearsal::{RehearsalBook, RehearsalView};
use ops_mission::survey::fleet_run::SurveyRun;
use ops_mission::vworld::SpatialFetch;
use ops_records::cache::CacheFill;
use ops_records::check::ArchiveCheckProgress;
use ops_records::delete::{DeletionBook, SortieDeleted};
use ops_records::field_analysis::{FieldAnalysisBook, FieldAnalysisProgress, FieldState};
use ops_records::in_flight::{InFlightAnalysisProgress, InFlightBook, InFlightState};
use ops_records::judgment::service::JudgmentReady;
use ops_records::retrieval::{RetrievalBook, RetrievalJob, RetrievalReason, RetrievalState};
use ops_vehicle::Fences;
use ops_vehicle::alerts::AlertList;
use ops_vehicle::alerts::http::AlertView;
use ops_vehicle::fence::http::FenceRegistryView;
use ops_vehicle::http::{Moment, Reader, Vehicle};
use ops_vehicle::readiness::ReadinessBook;
use ops_vehicle::readiness::http::ReadinessView;
use ops_video::VideoStreams;
use serde::Serialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes, Socket, WsUpgrade};
use tokio::sync::{broadcast, watch};
use tokio::time::MissedTickBehavior;
use utoipa::ToSchema;

use super::deploy_feed::{DeployMessage, VehicleAiBook, deploy_messages};
use super::platform::inbox::{NoticeBook, NoticeFrame, notice_messages};

/// 2 Hz, as the old stream.
pub const FRAME_EVERY: Duration = Duration::from_millis(500);
/// Close code for a connection that fell behind the deletion book: the client reconnects and
/// reloads its lists.
pub const CLOSE_RESYNC: u16 = 4409;

/// Every message the app stream sends, one JSON text frame each.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum GcsStreamMessage {
    Snapshot(OpsFrame),
    /// The whole fence registry, after it changed.
    FenceChanged(FenceRegistryView),
    /// Every vehicle's readiness, after one changed.
    ReadinessChanged(ReadinessList),
    Fleet(FleetMessage),
    Ops(OpsMessage),
    Records(RecordsMessage),
    Platform(PlatformMessage),
    /// Rollouts, jobs and each vehicle's AI state, once on connect and after each change.
    Deploy(DeployMessage),
}

/// Messages for one user: each goes only to that user's connections.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PlatformMessage {
    /// A new inbox notice, with whether this user toasts and sounds it.
    Notice(NoticeFrame),
}

/// Flight record jobs, sent when they move.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum RecordsMessage {
    /// A retrieval job whose state changed, whole. `verified` means the sortie is indexed now.
    RetrievalState(RetrievalJob),
    /// A running job's bytes so far.
    RetrievalProgress(RetrievalProgress),
    /// A sortie an admin deleted from the archive, once per connection.
    SortieDeleted(SortieDeleted),
    /// A running archive check, at most every `FRAME_EVERY`, and once with its final state.
    ArchiveCheck(ArchiveCheckProgress),
    /// The derived cache fill, on change, at most every `FRAME_EVERY`.
    CacheFill(CacheFill),
    /// A field analysis whose state changed, and every one this process moved on connect.
    FieldAnalysisProgress(FieldAnalysisProgress),
    /// A capture judgment finished, once per computation.
    SortieJudgmentReady(JudgmentReady),
    /// A vehicle's in-flight analysis whose state changed, and every one this process holds on
    /// connect.
    InFlightAnalysisProgress(InFlightAnalysisProgress),
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RetrievalProgress {
    pub id: i64,
    pub sysid: u8,
    pub received_bytes: u64,
    pub total_bytes: u64,
}

/// Operations jobs, sent when they move and once when a client connects.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum OpsMessage {
    /// The newest V-World layer fetch job, after it moved.
    SpatialFetch(SpatialFetch),
    /// Every vehicle video stream, after one changed.
    VideoStreams(VideoStreams),
    /// The newest basemap download, after it moved.
    BasemapDownload(BasemapDownload),
    /// The newest automatic survey run, after it moved.
    SurveyRun(SurveyRun),
    /// One vehicle's parameter fetch, after it moved.
    ParamFetch(ParamFetchView),
    /// One vehicle's newest calibration session, after it moved, at most 4 times a second.
    Calibration(CalibrationView),
    /// One rehearsal, after it moved.
    Rehearsal(RehearsalView),
}

/// Every vehicle's readiness, by sysid.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReadinessList {
    pub vehicles: Vec<ReadinessView>,
}

/// Fleet changes, sent when they happen and once when a client connects.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum FleetMessage {
    Candidates(CandidateList),
    /// Every registered vehicle's readiness by team, after it changed.
    Readiness(FleetReadiness),
    /// One vehicle's latest config push job, after it moved.
    ConfigJob(ConfigJob),
    /// The newest run over many vehicles, after it moved.
    Run(Run),
}

/// Devices whose signed beacons were heard, for an admin to enroll.
#[derive(Debug, Serialize, ToSchema)]
pub struct CandidateList {
    /// By device id. Hidden ones are left out.
    pub candidates: Vec<CandidateRow>,
    /// Hidden candidates that are still beaconing.
    pub hidden: usize,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CandidateRow {
    #[serde(flatten)]
    pub candidate: Candidate,
    /// The sysid this device is enrolled as here.
    pub enrolled_sysid: Option<u8>,
    /// Another paired device holds the sysid this one beacons (spec A-15).
    pub sysid_taken_by: Option<String>,
}

/// What the operations screens show, read at `server_time`.
#[derive(Debug, Serialize, ToSchema)]
pub struct OpsFrame {
    pub server_time: Moment,
    pub vehicles: Vec<FrameVehicle>,
    /// Every standing alert, critical first.
    pub alerts: Vec<AlertView>,
}

/// One vehicle's state and what the registry calls it.
#[derive(Debug, Serialize, ToSchema)]
pub struct FrameVehicle {
    #[serde(flatten)]
    pub state: Vehicle,
    /// `None` for a vehicle nobody registered. Screens then show its sysid.
    pub registry: Option<VehicleLabel>,
}

/// The registry's name and color for a vehicle.
#[derive(Debug, Serialize, ToSchema)]
pub struct VehicleLabel {
    pub name: String,
    pub color: VehicleColor,
    /// Shown on the operations map.
    pub visible: bool,
}

/// The newest serialized frame, the fence registry, every vehicle's readiness, the newest
/// candidate list, and the fleet's readiness by team.
#[derive(Clone)]
struct Frames {
    snapshot: watch::Receiver<Utf8Bytes>,
    fences: watch::Receiver<Fences>,
    readiness: watch::Receiver<ReadinessBook>,
    candidates: watch::Receiver<Utf8Bytes>,
    fleet_readiness: watch::Receiver<Arc<FleetReadiness>>,
    config_jobs: watch::Receiver<ConfigJobs>,
    runs: watch::Receiver<Option<Run>>,
    spatial: watch::Receiver<Option<SpatialFetch>>,
    video: watch::Receiver<VideoStreams>,
    basemap: watch::Receiver<Option<BasemapDownload>>,
    survey_runs: watch::Receiver<Option<SurveyRun>>,
    param_fetches: watch::Receiver<params::Book>,
    calibrations: watch::Receiver<CalibrationViews>,
    retrievals: watch::Receiver<RetrievalBook>,
    deletions: watch::Receiver<DeletionBook>,
    archive_check: watch::Receiver<Option<ArchiveCheckProgress>>,
    cache_fill: watch::Receiver<CacheFill>,
    judgment_ready: JudgmentReadyFeed,
    deploy: watch::Receiver<fleet_deploy::DeployBook>,
    vehicle_ai: watch::Receiver<VehicleAiBook>,
    rehearsals: watch::Receiver<RehearsalBook>,
    field_analyses: watch::Receiver<FieldAnalysisBook>,
    in_flight: watch::Receiver<InFlightBook>,
}

/// A new subscription to the finished judgments, one per connection.
pub type JudgmentReadyFeed = Arc<dyn Fn() -> broadcast::Receiver<JudgmentReady> + Send + Sync>;

/// What the stream reads from operations besides the fleet.
pub struct Feeds {
    pub fences: watch::Receiver<Fences>,
    pub alerts: watch::Receiver<AlertList>,
    pub readiness: watch::Receiver<ReadinessBook>,
    pub fleet_readiness: watch::Receiver<Arc<FleetReadiness>>,
    pub config_jobs: watch::Receiver<ConfigJobs>,
    pub runs: watch::Receiver<Option<Run>>,
    pub spatial: watch::Receiver<Option<SpatialFetch>>,
    pub video: watch::Receiver<VideoStreams>,
    pub basemap: watch::Receiver<Option<BasemapDownload>>,
    pub survey_runs: watch::Receiver<Option<SurveyRun>>,
    pub param_fetches: watch::Receiver<params::Book>,
    pub calibrations: watch::Receiver<CalibrationViews>,
    pub retrievals: watch::Receiver<RetrievalBook>,
    pub deletions: watch::Receiver<DeletionBook>,
    pub archive_check: watch::Receiver<Option<ArchiveCheckProgress>>,
    pub cache_fill: watch::Receiver<CacheFill>,
    pub judgment_ready: JudgmentReadyFeed,
    /// The deploy engine's rollouts and jobs.
    pub deploy: watch::Receiver<fleet_deploy::DeployBook>,
    /// Each vehicle's open deploy job and cached model slots.
    pub vehicle_ai: watch::Receiver<VehicleAiBook>,
    pub rehearsals: watch::Receiver<RehearsalBook>,
    pub field_analyses: watch::Receiver<FieldAnalysisBook>,
    pub in_flight: watch::Receiver<InFlightBook>,
    /// The inbox's published notices, filtered per connection by its user's role and
    /// preferences.
    pub notices: watch::Receiver<NoticeBook>,
    pub accounts: Accounts,
}

/// What every connection shares, and what each one filters for its own user.
#[derive(Clone)]
struct StreamState {
    frames: Frames,
    notices: watch::Receiver<NoticeBook>,
    accounts: Accounts,
}

/// The vehicle registry as the frame task reads it.
type Registered = watch::Receiver<RegisteredVehicles>;

/// The stream route, for `/api/gcs/v1`. Starts the frame task, which runs while the routes do.
pub fn routes(
    states: &dyn VehicleStates,
    registry: &Registry,
    discovery: &Arc<Discovery>,
    reader: Reader,
    feeds: Feeds,
) -> Routes {
    spawn_sweeps(Arc::downgrade(discovery));
    let frames = Frames {
        snapshot: spawn_frames(states, registry.subscribe(), feeds.alerts, reader),
        fences: feeds.fences,
        readiness: feeds.readiness,
        candidates: spawn_candidates(
            discovery.subscribe(),
            registry.subscribe_devices(),
            registry.subscribe_hidden_candidates(),
        ),
        fleet_readiness: feeds.fleet_readiness,
        config_jobs: feeds.config_jobs,
        runs: feeds.runs,
        spatial: feeds.spatial,
        video: feeds.video,
        basemap: feeds.basemap,
        survey_runs: feeds.survey_runs,
        param_fetches: feeds.param_fetches,
        calibrations: feeds.calibrations,
        retrievals: feeds.retrievals,
        deletions: feeds.deletions,
        archive_check: feeds.archive_check,
        cache_fill: feeds.cache_fill,
        judgment_ready: feeds.judgment_ready,
        deploy: feeds.deploy,
        vehicle_ai: feeds.vehicle_ai,
        rehearsals: feeds.rehearsals,
        field_analyses: feeds.field_analyses,
        in_flight: feeds.in_flight,
    };
    let state = StreamState {
        frames,
        notices: feeds.notices,
        accounts: feeds.accounts,
    };
    Routes::new()
        .route(
            simi_http::handler!(stream_route),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(state)
}

/// Opens the app stream. Each text frame is one `GcsStreamMessage`. Closes with 4401 when the
/// session ends.
#[utoipa::path(
    get,
    path = "/stream",
    responses((status = 101, description = "WebSocket of GcsStreamMessage text frames", body = GcsStreamMessage))
)]
async fn stream_route(State(state): State<StreamState>, ws: WsUpgrade) -> Response {
    let notices = match ws.actor() {
        Actor::User { id, role, .. } => {
            notice_messages(state.notices.clone(), state.accounts.clone(), *id, *role)
        }
        Actor::Service { .. } => stream::empty().boxed(),
    };
    ws.on_upgrade(move |socket: Socket| socket.run(connection(state.frames, notices)))
}

#[cfg(test)]
fn idle_fill() -> CacheFill {
    CacheFill {
        state: ops_records::cache::FillState::Idle,
        pending: 0,
        derived: 0,
        failed: 0,
        deferred_by: Vec::new(),
        cleared_at_ms: None,
    }
}

fn spawn_frames(
    states: &dyn VehicleStates,
    registered: Registered,
    alerts: watch::Receiver<AlertList>,
    reader: Reader,
) -> watch::Receiver<Utf8Bytes> {
    let fleet = states.subscribe();
    let first = frame_text(
        &fleet.borrow().clone(),
        &registered.borrow(),
        &alerts.borrow(),
        &reader,
    );
    let (tx, rx) = watch::channel(first);
    let mut ticks =
        tokio::time::interval_at(tokio::time::Instant::now() + FRAME_EVERY, FRAME_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tokio::spawn(async move {
        loop {
            ticks.tick().await;
            let snapshot = fleet.borrow().clone();
            let names = registered.borrow().clone();
            let standing = alerts.borrow().clone();
            if tx
                .send(frame_text(&snapshot, &names, &standing, &reader))
                .is_err()
            {
                return;
            }
        }
    });
    rx
}

/// Sweeps the candidates every [`PUBLISH_INTERVAL`], which expires quiet ones and publishes the
/// list at most that often, until the discovery is dropped.
fn spawn_sweeps(discovery: Weak<Discovery>) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(PUBLISH_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(discovery) = discovery.upgrade() else {
                return;
            };
            discovery.sweep(Instant::now());
        }
    });
}

/// Publishes the candidate list again whenever the candidates, the paired devices, or the hidden
/// marks change.
fn spawn_candidates(
    mut candidates: watch::Receiver<Candidates>,
    mut devices: watch::Receiver<Devices>,
    mut hidden: watch::Receiver<HiddenCandidates>,
) -> watch::Receiver<Utf8Bytes> {
    let text = |candidates: &watch::Receiver<Candidates>,
                devices: &watch::Receiver<Devices>,
                hidden: &watch::Receiver<HiddenCandidates>| {
        candidates_text(&candidates.borrow(), &devices.borrow(), &hidden.borrow())
    };
    let (tx, rx) = watch::channel(text(&candidates, &devices, &hidden));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = changed(&mut candidates) => {}
                () = changed(&mut devices) => {}
                () = changed(&mut hidden) => {}
            }
            if tx.send(text(&candidates, &devices, &hidden)).is_err() {
                return;
            }
        }
    });
    rx
}

/// The next change. An input whose sender is gone never changes again.
async fn changed<T>(input: &mut watch::Receiver<T>) {
    if input.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn candidates_text(
    candidates: &Candidates,
    devices: &Devices,
    hidden: &HiddenCandidates,
) -> Utf8Bytes {
    let paired = |device_id: &str| {
        devices
            .get(device_id)
            .filter(|device| device.released_at.is_none())
    };
    let (hidden_rows, shown): (Vec<_>, Vec<_>) = candidates
        .iter()
        .partition(|candidate| hidden.contains(&candidate.device_id));
    let rows = shown
        .into_iter()
        .map(|candidate| CandidateRow {
            enrolled_sysid: paired(&candidate.device_id).map(|device| device.sysid.get()),
            sysid_taken_by: devices
                .values()
                .find(|device| {
                    device.released_at.is_none()
                        && device.sysid.get() == candidate.sysid
                        && device.device_id != candidate.device_id
                })
                .map(|device| device.device_id.clone()),
            candidate: candidate.clone(),
        })
        .collect();
    let message = GcsStreamMessage::Fleet(FleetMessage::Candidates(CandidateList {
        candidates: rows,
        hidden: hidden_rows.len(),
    }));
    serde_json::to_string(&message)
        .expect("a candidate list serializes")
        .into()
}

fn frame_text(
    fleet: &FleetSnapshot,
    registered: &RegisteredVehicles,
    alerts: &AlertList,
    reader: &Reader,
) -> Utf8Bytes {
    let now = reader.now();
    let vehicles = fleet
        .values()
        .map(|snapshot| FrameVehicle {
            state: reader.vehicle(snapshot, now.mono),
            registry: registered.get(&snapshot.sysid).map(|vehicle| VehicleLabel {
                name: vehicle.name.as_str().to_owned(),
                color: vehicle.color,
                visible: vehicle.visible,
            }),
        })
        .collect();
    let message = GcsStreamMessage::Snapshot(OpsFrame {
        server_time: reader.moment(now),
        vehicles,
        alerts: reader.alerts(alerts),
    });
    serde_json::to_string(&message)
        .expect("a frame serializes")
        .into()
}

fn config_job_text(job: &ConfigJob) -> Utf8Bytes {
    serde_json::to_string(&GcsStreamMessage::Fleet(FleetMessage::ConfigJob(
        job.clone(),
    )))
    .expect("a config job serializes")
    .into()
}

/// Each job that differs from the one this connection last sent for its vehicle.
fn config_job_messages(jobs: watch::Receiver<ConfigJobs>) -> impl Stream<Item = Message> + Unpin {
    let sent: BTreeMap<u8, ConfigJob> = BTreeMap::new();
    let batches = stream::unfold((jobs, sent), |(mut jobs, mut sent)| async move {
        jobs.changed().await.ok()?;
        let mut batch = Vec::new();
        for job in jobs.borrow_and_update().values() {
            if sent.get(&job.sysid) != Some(job) {
                sent.insert(job.sysid, job.clone());
                batch.push(Message::Text(config_job_text(job)));
            }
        }
        Some((stream::iter(batch), (jobs, sent)))
    });
    Box::pin(batches.flatten())
}

/// Each vehicle's fetch that differs from the one this connection last sent for it.
fn param_fetch_messages(
    fetches: watch::Receiver<params::Book>,
) -> impl Stream<Item = Message> + Unpin {
    let sent: BTreeMap<u8, ParamFetchView> = BTreeMap::new();
    let batches = stream::unfold((fetches, sent), |(mut fetches, mut sent)| async move {
        fetches.changed().await.ok()?;
        let views = Params::fetch_views(&fetches.borrow_and_update());
        let mut batch = Vec::new();
        for view in views {
            if sent.get(&view.sysid) != Some(&view) {
                sent.insert(view.sysid, view.clone());
                let text =
                    serde_json::to_string(&GcsStreamMessage::Ops(OpsMessage::ParamFetch(view)))
                        .expect("a parameter fetch serializes");
                batch.push(Message::Text(text.into()));
            }
        }
        Some((stream::iter(batch), (fetches, sent)))
    });
    Box::pin(batches.flatten())
}

/// Each rehearsal that differs from the one this connection last sent for it, as `ops`
/// `rehearsal`, and every one this process moved on connect.
pub(crate) fn rehearsal_messages(
    mut book: watch::Receiver<RehearsalBook>,
) -> BoxStream<'static, Message> {
    book.mark_changed();
    let sent: BTreeMap<String, RehearsalView> = BTreeMap::new();
    let batches = stream::unfold((book, sent), |(mut book, mut sent)| async move {
        book.changed().await.ok()?;
        let mut batch = Vec::new();
        for view in book.borrow_and_update().views() {
            if sent.get(view.id.as_str()) != Some(view) {
                sent.insert(view.id.as_str().to_owned(), view.clone());
                let text = serde_json::to_string(&GcsStreamMessage::Ops(OpsMessage::Rehearsal(
                    view.clone(),
                )))
                .expect("a rehearsal serializes");
                batch.push(Message::Text(text.into()));
            }
        }
        Some((stream::iter(batch), (book, sent)))
    });
    Box::pin(batches.flatten())
}

/// Each vehicle's in-flight analysis whose state differs from the one this connection last sent
/// for it, as `records` `in_flight_analysis_progress`.
pub(crate) fn in_flight_messages(
    mut book: watch::Receiver<InFlightBook>,
) -> BoxStream<'static, Message> {
    book.mark_changed();
    let sent: BTreeMap<u8, InFlightState> = BTreeMap::new();
    let batches = stream::unfold((book, sent), |(mut book, mut sent)| async move {
        book.changed().await.ok()?;
        let mut batch = Vec::new();
        for (sysid, analysis) in book.borrow_and_update().iter() {
            if sent.insert(*sysid, analysis.state) == Some(analysis.state) {
                continue;
            }
            let message = GcsStreamMessage::Records(RecordsMessage::InFlightAnalysisProgress(
                InFlightAnalysisProgress::of(analysis),
            ));
            let text = serde_json::to_string(&message).expect("an in-flight analysis serializes");
            batch.push(Message::Text(text.into()));
        }
        Some((stream::iter(batch), (book, sent)))
    });
    Box::pin(batches.flatten())
}

/// Each field analysis whose state differs from the one this connection last sent for it, as
/// `records` `field_analysis_progress`, and every one this process moved on connect.
fn field_analysis_messages(
    mut book: watch::Receiver<FieldAnalysisBook>,
) -> BoxStream<'static, Message> {
    book.mark_changed();
    let sent: BTreeMap<i64, FieldState> = BTreeMap::new();
    let batches = stream::unfold((book, sent), |(mut book, mut sent)| async move {
        book.changed().await.ok()?;
        let mut batch = Vec::new();
        for (id, analysis) in book.borrow_and_update().iter() {
            if sent.insert(*id, analysis.state) == Some(analysis.state) {
                continue;
            }
            let message = GcsStreamMessage::Records(RecordsMessage::FieldAnalysisProgress(
                FieldAnalysisProgress::of(analysis),
            ));
            let text = serde_json::to_string(&message).expect("a field analysis serializes");
            batch.push(Message::Text(text.into()));
        }
        Some((stream::iter(batch), (book, sent)))
    });
    Box::pin(batches.flatten())
}

/// Each vehicle's session that differs from the one this connection last sent for it, at most
/// every [`PROGRESS_EVERY`]. A burst of progress collapses into its newest view.
fn calibration_messages(
    views: watch::Receiver<CalibrationViews>,
) -> impl Stream<Item = Message> + Unpin {
    let sent: BTreeMap<u8, CalibrationView> = BTreeMap::new();
    let batches = stream::unfold(
        (views, sent, false),
        |(mut views, mut sent, wait)| async move {
            if wait {
                tokio::time::sleep(PROGRESS_EVERY).await;
            }
            views.changed().await.ok()?;
            let mut batch = Vec::new();
            for view in views.borrow_and_update().values() {
                if sent.get(&view.sysid) != Some(view) {
                    sent.insert(view.sysid, view.clone());
                    let text = serde_json::to_string(&GcsStreamMessage::Ops(
                        OpsMessage::Calibration(view.clone()),
                    ))
                    .expect("a calibration view serializes");
                    batch.push(Message::Text(text.into()));
                }
            }
            Some((stream::iter(batch), (views, sent, true)))
        },
    );
    Box::pin(batches.flatten())
}

/// What a connection last sent of a retrieval job.
type SentRetrieval = (RetrievalState, Option<RetrievalReason>, u64, i64);

/// Each retrieval job whose state or bytes differ from what this connection last sent for it. Only
/// the jobs that moved are copied out of the book.
fn retrieval_messages(jobs: watch::Receiver<RetrievalBook>) -> impl Stream<Item = Message> + Unpin {
    let sent: BTreeMap<i64, SentRetrieval> = BTreeMap::new();
    let batches = stream::unfold((jobs, sent), |(mut jobs, mut sent)| async move {
        jobs.changed().await.ok()?;
        let mut messages = Vec::new();
        {
            let book = jobs.borrow_and_update();
            sent.retain(|id, _| book.contains_key(id));
            for (id, job) in book.iter() {
                let now = (job.state, job.reason, job.received_bytes, job.updated_at_ms);
                let message = match sent.get(id) {
                    Some(last) if *last == now => continue,
                    Some((state, reason, ..)) if *state == job.state && *reason == job.reason => {
                        RecordsMessage::RetrievalProgress(RetrievalProgress {
                            id: *id,
                            sysid: job.sysid,
                            received_bytes: job.received_bytes,
                            total_bytes: job.total_bytes,
                        })
                    }
                    _ => RecordsMessage::RetrievalState(job.clone()),
                };
                sent.insert(*id, now);
                messages.push(message);
            }
        }
        let batch: Vec<Message> = messages
            .into_iter()
            .map(|message| {
                let text = serde_json::to_string(&GcsStreamMessage::Records(message))
                    .expect("a retrieval message serializes");
                Message::Text(text.into())
            })
            .collect();
        Some((stream::iter(batch), (jobs, sent)))
    });
    Box::pin(batches.flatten())
}

/// The newest run on connect and after each move.
fn run_messages(runs: watch::Receiver<Option<Run>>) -> impl Stream<Item = Message> + Unpin {
    latest_messages(runs, |run| {
        GcsStreamMessage::Fleet(FleetMessage::Run(run.clone()))
    })
}

/// The newest spatial fetch job on connect and after each move.
fn spatial_messages(
    jobs: watch::Receiver<Option<SpatialFetch>>,
) -> impl Stream<Item = Message> + Unpin {
    latest_messages(jobs, |job| {
        GcsStreamMessage::Ops(OpsMessage::SpatialFetch(job.clone()))
    })
}

/// The video stream list on connect and after each change.
fn video_messages(
    mut streams: watch::Receiver<VideoStreams>,
) -> impl Stream<Item = Message> + Unpin {
    streams.mark_changed();
    Box::pin(stream::unfold(streams, |mut streams| async move {
        streams.changed().await.ok()?;
        let message = GcsStreamMessage::Ops(OpsMessage::VideoStreams(
            streams.borrow_and_update().clone(),
        ));
        let text = serde_json::to_string(&message).expect("a stream message serializes");
        Some((Message::Text(text.into()), streams))
    }))
}

/// The newest basemap download on connect and after each move.
fn basemap_messages(
    downloads: watch::Receiver<Option<BasemapDownload>>,
) -> impl Stream<Item = Message> + Unpin {
    latest_messages(downloads, |download| {
        GcsStreamMessage::Ops(OpsMessage::BasemapDownload(download.clone()))
    })
}

/// The newest automatic survey run on connect and after each move.
fn survey_run_messages(
    runs: watch::Receiver<Option<SurveyRun>>,
) -> impl Stream<Item = Message> + Unpin {
    latest_messages(runs, |run| {
        GcsStreamMessage::Ops(OpsMessage::SurveyRun(run.clone()))
    })
}

/// The value on connect and after each change, while there is one.
fn latest_messages<T: Send + Sync + 'static>(
    mut latest: watch::Receiver<Option<T>>,
    message: fn(&T) -> GcsStreamMessage,
) -> impl Stream<Item = Message> + Unpin {
    latest.mark_changed();
    Box::pin(stream::unfold(latest, move |mut latest| async move {
        loop {
            latest.changed().await.ok()?;
            let text = latest.borrow_and_update().as_ref().map(|value| {
                serde_json::to_string(&message(value)).expect("a stream message serializes")
            });
            if let Some(text) = text {
                return Some((Message::Text(text.into()), latest));
            }
        }
    }))
}

/// Each deletion from this connection's cursor on, once. The cursor starts at the book's next
/// sequence when the connection opens. A connection whose next deletion already left the book is
/// closed with [`CLOSE_RESYNC`].
fn deletion_messages(book: watch::Receiver<DeletionBook>) -> impl Stream<Item = Message> + Unpin {
    let cursor = book.borrow().next_seq;
    let batches = stream::unfold(Some((book, cursor)), |state| async move {
        let (mut book, mut cursor) = state?;
        book.changed().await.ok()?;
        let batch: Vec<Message> = {
            let book = book.borrow_and_update();
            let missed =
                book.next_seq > cursor && book.recent.front().is_none_or(|(seq, _)| *seq > cursor);
            if missed {
                let close = Message::Close(Some(CloseFrame {
                    code: CLOSE_RESYNC,
                    reason: Utf8Bytes::from_static("resync"),
                }));
                return Some((stream::iter(vec![close]), None));
            }
            let batch = book
                .recent
                .iter()
                .filter(|(seq, _)| *seq >= cursor)
                .map(|(_, deleted)| {
                    let message =
                        GcsStreamMessage::Records(RecordsMessage::SortieDeleted(deleted.clone()));
                    let text =
                        serde_json::to_string(&message).expect("a deletion message serializes");
                    Message::Text(text.into())
                })
                .collect();
            cursor = book.next_seq;
            batch
        };
        Some((stream::iter(batch), Some((book, cursor))))
    });
    Box::pin(batches.flatten())
}

/// The value after each change, at most every [`FRAME_EVERY`]: a change within that time goes out
/// at its end as the newest value then. Nothing on connect.
fn throttled_messages<T: Send + Sync + 'static>(
    latest: watch::Receiver<T>,
    message: fn(&T) -> Option<GcsStreamMessage>,
) -> impl Stream<Item = Message> + Unpin {
    Box::pin(stream::unfold(
        (latest, None::<tokio::time::Instant>),
        move |(mut latest, sent)| async move {
            loop {
                latest.changed().await.ok()?;
                if let Some(sent) = sent {
                    tokio::time::sleep_until(sent + FRAME_EVERY).await;
                }
                let text = message(&latest.borrow_and_update()).map(|value| {
                    serde_json::to_string(&value).expect("a stream message serializes")
                });
                if let Some(text) = text {
                    let now = tokio::time::Instant::now();
                    return Some((Message::Text(text.into()), (latest, Some(now))));
                }
            }
        },
    ))
}

fn archive_check_message(check: &Option<ArchiveCheckProgress>) -> Option<GcsStreamMessage> {
    check
        .clone()
        .map(|check| GcsStreamMessage::Records(RecordsMessage::ArchiveCheck(check)))
}

/// Each finished judgment from the connection's start on. A connection that falls behind skips
/// what it missed: the next request reads the stored answer.
fn judgment_messages(
    ready: broadcast::Receiver<JudgmentReady>,
) -> impl Stream<Item = Message> + Unpin {
    Box::pin(stream::unfold(ready, |mut ready| async move {
        loop {
            match ready.recv().await {
                Ok(judgment) => {
                    let message =
                        GcsStreamMessage::Records(RecordsMessage::SortieJudgmentReady(judgment));
                    let text =
                        serde_json::to_string(&message).expect("a judgment message serializes");
                    return Some((Message::Text(text.into()), ready));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }))
}

fn cache_fill_message(fill: &CacheFill) -> Option<GcsStreamMessage> {
    Some(GcsStreamMessage::Records(RecordsMessage::CacheFill(
        fill.clone(),
    )))
}

fn fence_text(fences: &Fences) -> Utf8Bytes {
    serde_json::to_string(&GcsStreamMessage::FenceChanged(FenceRegistryView::from(
        fences,
    )))
    .expect("a fence registry serializes")
    .into()
}

fn readiness_text(book: &ReadinessBook) -> Utf8Bytes {
    let list = ReadinessList {
        vehicles: book.values().map(ReadinessView::from).collect(),
    };
    serde_json::to_string(&GcsStreamMessage::ReadinessChanged(list))
        .expect("readiness serializes")
        .into()
}

fn fleet_readiness_text(fleet: &FleetReadiness) -> Utf8Bytes {
    serde_json::to_string(&GcsStreamMessage::Fleet(FleetMessage::Readiness(
        fleet.clone(),
    )))
    .expect("fleet readiness serializes")
    .into()
}

/// The newest frame now, then each newer one, with the fence registry, the readiness, the
/// candidate list and the fleet readiness now and after each change. Frames published while the client was busy are
/// skipped. A frame that is ready goes before the other messages. `notices` are this
/// connection's user's own.
fn connection(
    frames: Frames,
    notices: BoxStream<'static, Message>,
) -> impl Stream<Item = Message> + Unpin {
    let Frames {
        mut snapshot,
        mut fences,
        mut readiness,
        mut candidates,
        mut fleet_readiness,
        mut config_jobs,
        runs,
        spatial,
        video,
        basemap,
        survey_runs,
        mut param_fetches,
        mut calibrations,
        mut retrievals,
        deletions,
        archive_check,
        cache_fill,
        judgment_ready,
        deploy,
        vehicle_ai,
        rehearsals,
        field_analyses,
        in_flight,
    } = frames;
    snapshot.mark_changed();
    fences.mark_changed();
    readiness.mark_changed();
    candidates.mark_changed();
    fleet_readiness.mark_changed();
    config_jobs.mark_changed();
    param_fetches.mark_changed();
    calibrations.mark_changed();
    retrievals.mark_changed();
    let snapshots = stream::unfold(snapshot, |mut snapshot| async move {
        snapshot.changed().await.ok()?;
        let text = snapshot.borrow_and_update().clone();
        Some((Message::Text(text), snapshot))
    });
    let fences = stream::unfold(fences, |mut fences| async move {
        fences.changed().await.ok()?;
        let text = fence_text(&fences.borrow_and_update());
        Some((Message::Text(text), fences))
    });
    let readiness = stream::unfold(readiness, |mut readiness| async move {
        readiness.changed().await.ok()?;
        let text = readiness_text(&readiness.borrow_and_update());
        Some((Message::Text(text), readiness))
    });
    let candidates = stream::unfold(candidates, |mut candidates| async move {
        candidates.changed().await.ok()?;
        let text = candidates.borrow_and_update().clone();
        Some((Message::Text(text), candidates))
    });
    let fleet_readiness = stream::unfold(fleet_readiness, |mut fleet| async move {
        fleet.changed().await.ok()?;
        let text = fleet_readiness_text(&fleet.borrow_and_update());
        Some((Message::Text(text), fleet))
    });
    let merged = stream::select_with_strategy(
        snapshots,
        stream::select(
            fences,
            stream::select(
                readiness,
                stream::select(
                    candidates,
                    stream::select(
                        fleet_readiness,
                        stream::select(
                            config_job_messages(config_jobs),
                            stream::select(
                                run_messages(runs),
                                stream::select(
                                    spatial_messages(spatial),
                                    stream::select(
                                        basemap_messages(basemap),
                                        stream::select(
                                            param_fetch_messages(param_fetches),
                                            stream::select(
                                                calibration_messages(calibrations),
                                                stream::select(
                                                    retrieval_messages(retrievals),
                                                    stream::select(
                                                        survey_run_messages(survey_runs),
                                                        stream::select(
                                                            video_messages(video),
                                                            stream::select(
                                                                deletion_messages(deletions),
                                                                stream::select(
                                                                    throttled_messages(
                                                                        archive_check,
                                                                        archive_check_message,
                                                                    ),
                                                                    stream::select(
                                                                        throttled_messages(
                                                                            cache_fill,
                                                                            cache_fill_message,
                                                                        ),
                                                                        stream::select(
                                                                            judgment_messages(
                                                                                judgment_ready(),
                                                                            ),
                                                                            stream::select(
                                                                                rehearsal_messages(
                                                                                    rehearsals,
                                                                                ),
                                                                                stream::select(
                                                                                    deploy_messages(
                                                                                        deploy,
                                                                                        vehicle_ai,
                                                                                    ),
                                                                                    stream::select(
                                                                                        field_analysis_messages(field_analyses),
                                                                                        stream::select(
                                                                                            in_flight_messages(in_flight),
                                                                                            notices,
                                                                                        ),
                                                                                    ),
                                                                                ),
                                                                            ),
                                                                        ),
                                                                    ),
                                                                ),
                                                            ),
                                                        ),
                                                    ),
                                                ),
                                            ),
                                        ),
                                    ),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        ),
        |_: &mut ()| PollNext::Left,
    );
    // A close frame ends the connection: nothing goes after it.
    Box::pin(merged.scan(false, |closed, message| {
        let next = (!*closed).then(|| {
            *closed = matches!(message, Message::Close(_));
            message
        });
        std::future::ready(next)
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Instant;

    use accounts::Accounts;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode, header};
    use catalog::Catalog;
    use fleet_agent::FleetAgent;
    use futures_util::StreamExt;
    use ops_api::{
        Altitude, Armed, ArmedBasis, Battery, Clock, FixType, Fresh, GpsFix, Heading,
        IdentityState, LinkId, LinkState, Position, Priority, RouteSummary, Stamp, Sysid,
        VehicleOrigin, VehicleSnapshot, VehicleStatus, Velocity,
    };
    use serde_json::Value;
    use simi_store::Store;
    use tokio_tungstenite::tungstenite::Message as Frame;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tower::ServiceExt;

    use super::*;

    fn no_notices() -> BoxStream<'static, Message> {
        stream::empty().boxed()
    }
    use crate::assembly::agents::RegistryAgents;
    use crate::assembly::{AllowedHosts, Domains, assemble};
    use fleet_agent::discovery::Discovery;
    use ops_records::retrieval::RetrievalTrigger;

    /// The std clock as tokio's (paused) clock moves it.
    struct TokioClock;

    impl Clock for TokioClock {
        fn now(&self) -> Stamp {
            Stamp {
                wall: std::time::SystemTime::now(),
                mono: tokio::time::Instant::now().into_std(),
            }
        }
    }

    pub(crate) struct Fleet(watch::Sender<FleetSnapshot>);

    impl VehicleStates for Fleet {
        fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
            self.0.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    pub(crate) fn fleet_of(vehicles: impl IntoIterator<Item = VehicleSnapshot>) -> Fleet {
        let map: BTreeMap<Sysid, Arc<VehicleSnapshot>> = vehicles
            .into_iter()
            .map(|vehicle| (vehicle.sysid, Arc::new(vehicle)))
            .collect();
        Fleet(watch::Sender::new(Arc::new(map)))
    }

    pub(crate) fn observed_vehicle(id: u8, at: Stamp) -> VehicleSnapshot {
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(0),
            signed: false,
        };
        let mut vehicle = VehicleSnapshot::unobserved(
            Sysid::new(id).unwrap(),
            VehicleOrigin::Real,
            LinkState::Alive {
                route,
                last_heartbeat: at,
            },
            IdentityState::Ok,
            ops_api::Availabilities::from_fn(|_| ops_api::Availability::Allowed),
            at,
        );
        vehicle.armed = Fresh::observed((Armed::Armed, ArmedBasis::Telemetry), at);
        vehicle.position = Fresh::observed(
            Position {
                lat_deg: 37.0 + f64::from(id) * 1e-4,
                lon_deg: 127.0,
            },
            at,
        );
        vehicle.altitude = Fresh::observed(Altitude { above_home_m: 30.0 }, at);
        vehicle.heading = Fresh::observed(Heading { deg: 90.0 }, at);
        vehicle.velocity = Fresh::observed(
            Velocity {
                ground_mps: 5.0,
                climb_mps: 0.0,
            },
            at,
        );
        vehicle.battery = Fresh::observed(
            Battery {
                voltage_v: Some(22.2),
                remaining_pct: Some(80.0),
                current_a: Some(12.0),
            },
            at,
        );
        vehicle.gps = Fresh::observed(
            GpsFix {
                fix: FixType::RtkFixed,
                satellites: Some(18),
                hdop: ops_api::Hdop::from_eph(70),
            },
            at,
        );
        vehicle.status = VehicleStatus::Flying;
        vehicle
    }

    fn no_fences() -> watch::Receiver<Fences> {
        watch::channel(Fences::NotLoaded).1
    }

    fn no_alerts() -> watch::Receiver<AlertList> {
        watch::channel(AlertList::from([])).1
    }

    /// A connection to `snapshot` and `fences` whose readiness and candidate lists never change.
    fn only(snapshot: watch::Receiver<Utf8Bytes>, fences: watch::Receiver<Fences>) -> Frames {
        let (candidates_tx, candidates) = watch::channel(candidates_text(
            &Candidates::default(),
            &Devices::default(),
            &HiddenCandidates::default(),
        ));
        std::mem::forget(candidates_tx);
        let (readiness_tx, readiness) = watch::channel(ReadinessBook::default());
        std::mem::forget(readiness_tx);
        let (fleet_tx, fleet_readiness) = watch::channel(Arc::new(FleetReadiness::default()));
        std::mem::forget(fleet_tx);
        let (jobs_tx, config_jobs) = watch::channel(ConfigJobs::new());
        std::mem::forget(jobs_tx);
        let (runs_tx, runs) = watch::channel(None);
        std::mem::forget(runs_tx);
        let (spatial_tx, spatial) = watch::channel(None);
        std::mem::forget(spatial_tx);
        let (video_tx, video) = watch::channel(VideoStreams::off());
        std::mem::forget(video_tx);
        let (basemap_tx, basemap) = watch::channel(None);
        std::mem::forget(basemap_tx);
        let (survey_tx, survey_runs) = watch::channel(None);
        std::mem::forget(survey_tx);
        let (fetches_tx, param_fetches) = watch::channel(params::Book::default());
        std::mem::forget(fetches_tx);
        let (calibrations_tx, calibrations) = watch::channel(CalibrationViews::new());
        std::mem::forget(calibrations_tx);
        let (retrievals_tx, retrievals) = watch::channel(RetrievalBook::new());
        std::mem::forget(retrievals_tx);
        let (deletions_tx, deletions) = watch::channel(DeletionBook::default());
        std::mem::forget(deletions_tx);
        let (check_tx, archive_check) = watch::channel(None);
        std::mem::forget(check_tx);
        let (fill_tx, cache_fill) = watch::channel(idle_fill());
        std::mem::forget(fill_tx);
        let (ready_tx, _) = broadcast::channel(1);
        let judgment_ready: JudgmentReadyFeed = Arc::new(move || ready_tx.subscribe());
        let (deploy_tx, deploy) = watch::channel(fleet_deploy::DeployBook::default());
        std::mem::forget(deploy_tx);
        let (vehicle_ai_tx, vehicle_ai) = watch::channel(VehicleAiBook::default());
        std::mem::forget(vehicle_ai_tx);
        let (rehearsals_tx, rehearsals) = watch::channel(RehearsalBook::default());
        std::mem::forget(rehearsals_tx);
        let (field_tx, field_analyses) = watch::channel(FieldAnalysisBook::new());
        std::mem::forget(field_tx);
        let (in_flight_tx, in_flight) = watch::channel(InFlightBook::new());
        std::mem::forget(in_flight_tx);
        Frames {
            snapshot,
            fences,
            readiness,
            candidates,
            fleet_readiness,
            config_jobs,
            runs,
            spatial,
            video,
            basemap,
            survey_runs,
            param_fetches,
            calibrations,
            retrievals,
            deletions,
            archive_check,
            cache_fill,
            judgment_ready,
            deploy,
            vehicle_ai,
            rehearsals,
            field_analyses,
            in_flight,
        }
    }

    fn unregistered() -> Registered {
        watch::Sender::new(RegisteredVehicles::default()).subscribe()
    }

    /// The next message past any candidate list and video stream list.
    async fn next_any(connection: &mut (impl Stream<Item = Message> + Unpin)) -> Utf8Bytes {
        loop {
            match connection.next().await {
                Some(Message::Text(text)) if is_background(&parse(&text)) => {}
                Some(Message::Text(text)) => return text,
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    /// The next snapshot frame, past any fence message.
    async fn next_text(connection: &mut (impl Stream<Item = Message> + Unpin)) -> Utf8Bytes {
        loop {
            let text = next_any(connection).await;
            if parse(&text)["type"] == "snapshot" {
                return text;
            }
        }
    }

    /// The next message of type `kind`, past any other.
    async fn next_of(connection: &mut (impl Stream<Item = Message> + Unpin), kind: &str) -> Value {
        loop {
            let message = parse(&next_any(connection).await);
            if message["type"] == kind {
                return message;
            }
        }
    }

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn is_background(message: &Value) -> bool {
        message["type"] == "fleet"
            || (message["type"] == "ops" && message["data"]["type"] == "video_streams")
    }

    /// The next video stream list.
    async fn next_video(connection: &mut (impl Stream<Item = Message> + Unpin)) -> Value {
        loop {
            match connection.next().await {
                Some(Message::Text(text)) => {
                    let message = parse(&text);
                    if message["type"] == "ops" && message["data"]["type"] == "video_streams" {
                        return message["data"]["data"].clone();
                    }
                }
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }
    fn device(device_id: &str, sysid: u8, released: bool) -> fleet_registry::Device {
        fleet_registry::Device {
            device_id: device_id.to_owned(),
            public_key: String::new(),
            address: "192.0.2.1:8765".to_owned(),
            sysid: Sysid::new(sysid).unwrap(),
            encryption_key: String::new(),
            encryption_key_epoch: 1,
            paired_at: 0,
            released_at: released.then_some(1),
            key_change: None,
            sim: false,
        }
    }

    fn candidate(device_id: &str, sysid: u8) -> Candidate {
        Candidate {
            device_id: device_id.to_owned(),
            public_key: String::new(),
            sysid,
            host: "192.0.2.9".to_owned(),
        }
    }

    #[test]
    fn candidates_show_enrollment_and_sysid_conflicts_and_count_hidden_ones() {
        let candidates = Arc::new(vec![
            candidate("dx-A", 1),
            candidate("dx-B", 2),
            candidate("dx-C", 3),
            candidate("dx-D", 4),
        ]);
        let devices = Arc::new(BTreeMap::from([
            ("dx-A".to_owned(), device("dx-A", 1, false)),
            ("dx-X".to_owned(), device("dx-X", 2, false)),
            ("dx-Y".to_owned(), device("dx-Y", 3, true)),
        ]));
        let hidden = Arc::new(std::collections::BTreeSet::from(["dx-D".to_owned()]));
        let message = parse(&candidates_text(&candidates, &devices, &hidden));
        assert_eq!(message["type"], "fleet");
        assert_eq!(message["data"]["type"], "candidates");
        let list = &message["data"]["data"];
        assert_eq!(
            list["hidden"], 1,
            "a hidden candidate is counted, not listed"
        );
        let rows: Vec<(Value, Value, Value)> = list["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["device_id"].clone(),
                    row["enrolled_sysid"].clone(),
                    row["sysid_taken_by"].clone(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("dx-A".into(), 1.into(), Value::Null),
                ("dx-B".into(), Value::Null, "dx-X".into()),
                ("dx-C".into(), Value::Null, Value::Null),
            ],
            "a released device holds no sysid"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_shares_one_serialization() {
        let fleet = fleet_of([observed_vehicle(1, TokioClock.now())]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let mut first = connection(only(frames.clone(), no_fences()), no_notices());
        let mut second = connection(only(frames.clone(), no_fences()), no_notices());

        let a = next_text(&mut first).await;
        let b = next_text(&mut second).await;
        assert_eq!(
            a.as_str().as_ptr(),
            b.as_str().as_ptr(),
            "one buffer for both"
        );

        tokio::time::advance(FRAME_EVERY).await;
        let c = next_text(&mut first).await;
        let d = next_text(&mut second).await;
        assert_eq!(
            c.as_str().as_ptr(),
            d.as_str().as_ptr(),
            "one buffer per tick"
        );
        assert_ne!(
            a.as_str().as_ptr(),
            c.as_str().as_ptr(),
            "a new frame each tick"
        );
        let elapsed = parse(&c)["data"]["server_time"]["mono_ms"]
            .as_i64()
            .unwrap()
            - parse(&a)["data"]["server_time"]["mono_ms"]
                .as_i64()
                .unwrap();
        assert_eq!(elapsed, 500);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_or_new_connections_get_the_newest_frame_not_a_backlog() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let mut slow = connection(only(frames.clone(), no_fences()), no_notices());
        let first = parse(&next_text(&mut slow).await)["data"]["server_time"]["mono_ms"]
            .as_i64()
            .unwrap();

        for _ in 0..4 {
            tokio::time::advance(FRAME_EVERY).await;
        }
        let caught_up = parse(&next_text(&mut slow).await)["data"]["server_time"]["mono_ms"]
            .as_i64()
            .unwrap();
        assert_eq!(caught_up - first, 2_000, "the newest frame, skipping three");

        let mut reconnected = connection(only(frames.clone(), no_fences()), no_notices());
        let at_once = parse(&next_text(&mut reconnected).await)["data"]["server_time"]["mono_ms"]
            .as_i64()
            .unwrap();
        assert_eq!(at_once, caught_up, "the newest frame at once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_vehicle_that_goes_silent_turns_stale_in_later_frames() {
        let fleet = fleet_of([observed_vehicle(1, TokioClock.now())]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let mut connection = connection(only(frames.clone(), no_fences()), no_notices());
        let fresh = parse(&next_text(&mut connection).await);
        assert_eq!(fresh["data"]["vehicles"][0]["position"]["state"], "fresh");

        for _ in 0..6 {
            tokio::time::advance(FRAME_EVERY).await;
        }
        let stale = parse(&next_text(&mut connection).await);
        let position = &stale["data"]["vehicles"][0]["position"];
        assert_eq!(position["state"], "stale", "3 s without a new observation");
        assert_eq!(
            position["at"],
            fresh["data"]["vehicles"][0]["position"]["at"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_fence_registry_follows_the_first_snapshot_and_every_change() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let (fences, fences_rx) = watch::channel(Fences::NotLoaded);
        let mut connection = connection(only(frames.clone(), fences_rx), no_notices());

        assert_eq!(parse(&next_any(&mut connection).await)["type"], "snapshot");
        let first = next_of(&mut connection, "fence_changed").await;
        assert_eq!(first["data"], serde_json::json!({ "state": "not_loaded" }));

        fences.send_replace(Fences::Loaded(Arc::default()));
        let changed = next_of(&mut connection, "fence_changed").await;
        assert_eq!(
            changed["data"],
            serde_json::json!({ "state": "loaded", "fences": [] })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_spatial_fetch_job_goes_out_as_ops_on_connect_and_each_move() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let job = |boxes_done| SpatialFetch {
            job: 1,
            region_id: 7,
            started_at: 0,
            ended: None,
            layers: vec![ops_mission::vworld::LayerProgress {
                layer: "LT_C_AISCTRC",
                kind: ops_mission::vworld::layers::LayerKind::AirspaceBlocking,
                run: ops_mission::vworld::LayerRun::Fetching {
                    boxes_done,
                    boxes_total: 2,
                    features: 0,
                },
            }],
        };
        let (jobs, jobs_rx) = watch::channel(Some(job(0)));
        let mut connection = connection(
            Frames {
                spatial: jobs_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_of(&mut connection, "ops").await;
        assert_eq!(first["data"]["type"], "spatial_fetch");
        assert_eq!(first["data"]["data"]["region_id"], 7);
        assert_eq!(first["data"]["data"]["layers"][0]["state"], "fetching");

        jobs.send_replace(Some(job(1)));
        let moved = next_of(&mut connection, "ops").await;
        assert_eq!(moved["data"]["data"]["layers"][0]["boxes_done"], 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_video_stream_list_goes_out_as_ops_on_connect_and_each_change() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let (streams, streams_rx) = watch::channel(VideoStreams::off());
        let mut connection = connection(
            Frames {
                video: streams_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_video(&mut connection).await;
        assert_eq!(first["server"], "off");
        assert_eq!(first["streams"], serde_json::json!([]));

        streams.send_replace(VideoStreams {
            server: ops_video::ServerState::Ready,
            problem: None,
            streams: vec![ops_video::VideoStream {
                sysid: 3,
                whep_url: "http://127.0.0.1:8889/vehicle-3/whep".to_owned(),
                publishing: true,
                codec: Some("H264".to_owned()),
                width: Some(1280),
                height: Some(720),
                warnings: Vec::new(),
            }],
        });
        let changed = next_video(&mut connection).await;
        assert_eq!(changed["server"], "ready");
        assert_eq!(changed["streams"][0]["sysid"], 3);
        assert_eq!(
            changed["streams"][0]["whep_url"],
            "http://127.0.0.1:8889/vehicle-3/whep"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_basemap_download_goes_out_as_ops_on_connect_and_each_move() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let download = |fetched| BasemapDownload {
            id: 3,
            name: "현장".to_owned(),
            layers: vec![ops_mission::basemap::TileLayer::Satellite],
            started_at: 0,
            total: 100,
            already_kept: 0,
            fetched,
            missing: 0,
            failed: 0,
            ended: None,
        };
        let (downloads, downloads_rx) = watch::channel(Some(download(0)));
        let mut connection = connection(
            Frames {
                basemap: downloads_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_of(&mut connection, "ops").await;
        assert_eq!(first["data"]["type"], "basemap_download");
        assert_eq!(first["data"]["data"]["id"], 3);
        assert_eq!(first["data"]["data"]["layers"][0], "satellite");

        downloads.send_replace(Some(download(32)));
        let moved = next_of(&mut connection, "ops").await;
        assert_eq!(moved["data"]["data"]["fetched"], 32);
    }

    #[tokio::test(start_paused = true)]
    async fn the_survey_run_goes_out_as_ops_on_connect_and_each_move() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let run = |done| SurveyRun {
            id: "a1".to_owned(),
            status: ops_mission::survey::fleet_run::SurveyRunStatus::Running,
            stage: ops_mission::survey::fleet::SurveyRunStage::Search,
            done,
            total: 40,
            started_at: 0,
            finished_at: None,
            cancel_requested: false,
            rejection: None,
            plan: None,
        };
        let (runs, runs_rx) = watch::channel(Some(run(1)));
        let mut connection = connection(
            Frames {
                survey_runs: runs_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_of(&mut connection, "ops").await;
        assert_eq!(first["data"]["type"], "survey_run");
        assert_eq!(first["data"]["data"]["id"], "a1");
        assert_eq!(first["data"]["data"]["stage"], "search");

        runs.send_replace(Some(run(12)));
        let moved = next_of(&mut connection, "ops").await;
        assert_eq!(moved["data"]["data"]["done"], 12);
    }

    #[tokio::test(start_paused = true)]
    async fn a_calibration_goes_out_as_ops_on_connect_and_its_newest_view_after_a_burst() {
        use fleet_setup::calibration::{CalibrationKind, CalibrationState, RebootAdvice};
        use fleet_setup::params::ParamFirmware;

        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let view = |progress_pct| CalibrationView {
            id: 5,
            sysid: 2,
            kind: CalibrationKind::Gyro,
            firmware: ParamFirmware::Px4,
            state: CalibrationState::Running,
            interrupted_reason: None,
            note: None,
            started_at: 0,
            ended_at: None,
            deadline_at: 120_000,
            progress_pct,
            compasses: Vec::new(),
            rc_channels: Vec::new(),
            messages: Vec::new(),
            vehicle_said: None,
            reboot: RebootAdvice::None,
            rc_input_restored: None,
        };
        let sysid = Sysid::new(2).unwrap();
        let (views, views_rx) = watch::channel(CalibrationViews::from([(sysid, view(None))]));
        let mut connection = connection(
            Frames {
                calibrations: views_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_of(&mut connection, "ops").await;
        assert_eq!(first["data"]["type"], "calibration");
        assert_eq!(first["data"]["data"]["id"], 5);
        assert_eq!(first["data"]["data"]["state"], "running");

        for pct in [10, 20, 30] {
            views.send_modify(|views| {
                views.insert(sysid, view(Some(pct)));
            });
        }
        let moved = next_of(&mut connection, "ops").await;
        assert_eq!(
            moved["data"]["data"]["progress_pct"], 30,
            "one message with the newest view"
        );
    }

    #[tokio::test]
    async fn a_retrieval_goes_out_as_its_state_then_its_progress() {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        let job = |state, received_bytes| RetrievalJob {
            id: 4,
            trigger: RetrievalTrigger::Manual,
            sysid: 3,
            device_id: "dx-0123456789ABCDEF".to_owned(),
            sortie_id: "3-20261208T101500Z".to_owned(),
            generation: 1,
            state,
            reason: None,
            file_count: 1,
            total_bytes: 10,
            received_bytes,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let (book, book_rx) =
            watch::channel(RetrievalBook::from([(4, job(RetrievalState::Running, 0))]));
        let mut connection = connection(
            Frames {
                retrievals: book_rx,
                ..only(frames, no_fences())
            },
            no_notices(),
        );
        let first = next_of(&mut connection, "records").await;
        assert_eq!(first["data"]["type"], "retrieval_state");
        assert_eq!(first["data"]["data"]["state"], "running");

        book.send_replace(RetrievalBook::from([(4, job(RetrievalState::Running, 4))]));
        let moved = next_of(&mut connection, "records").await;
        assert_eq!(moved["data"]["type"], "retrieval_progress");
        assert_eq!(moved["data"]["data"]["received_bytes"], 4);
        assert_eq!(moved["data"]["data"]["total_bytes"], 10);

        book.send_replace(RetrievalBook::from([(
            4,
            job(RetrievalState::Verified, 10),
        )]));
        let done = next_of(&mut connection, "records").await;
        assert_eq!(done["data"]["type"], "retrieval_state");
        assert_eq!(done["data"]["data"]["state"], "verified");
    }

    fn records_frames() -> Frames {
        let fleet = fleet_of([]);
        let frames = spawn_frames(
            &fleet,
            unregistered(),
            no_alerts(),
            Reader::new(Arc::new(TokioClock)),
        );
        only(frames, no_fences())
    }

    fn deleted(n: u64) -> SortieDeleted {
        SortieDeleted {
            device_id: "dx-0123456789ABCDEF".to_owned(),
            sortie_id: format!("3-{n:05}"),
            generation: 1,
            sysid: Some(3),
        }
    }

    /// Every `records` message of `kind` in the next `within` of the paused clock, with when it
    /// came.
    async fn records_of(
        connection: &mut (impl Stream<Item = Message> + Unpin),
        kind: &str,
        within: Duration,
    ) -> Vec<(tokio::time::Instant, Value)> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + within;
        while let Ok(Some(message)) = tokio::time::timeout_at(deadline, connection.next()).await {
            if let Message::Text(text) = message {
                let message = parse(&text);
                if message["type"] == "records" && message["data"]["type"] == kind {
                    seen.push((tokio::time::Instant::now(), message["data"]["data"].clone()));
                }
            }
        }
        seen
    }

    fn assert_spaced(frames: &[(tokio::time::Instant, Value)], what: &str) {
        for pair in frames.windows(2) {
            assert!(
                pair[1].0 - pair[0].0 >= FRAME_EVERY,
                "{what}: frames {:?} apart",
                pair[1].0 - pair[0].0
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn archive_check_frames_are_throttled_and_end_with_the_result() {
        let (check, check_rx) = watch::channel(None);
        let mut connection = connection(
            Frames {
                archive_check: check_rx,
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut connection).await;
        let progress = |checked: u64, state| ArchiveCheckProgress {
            id: 1,
            depth: ops_records::check::CheckDepth::Full,
            state,
            deferred_by: Vec::new(),
            restored_marker: false,
            sorties_total: 20,
            sorties_checked: checked,
            bytes_total: 2000,
            bytes_hashed: checked * 100,
            found: ops_records::check::CheckCounts::default(),
        };
        let producer = tokio::spawn(async move {
            for checked in 0..20 {
                check.send_replace(Some(progress(
                    checked,
                    ops_records::check::CheckState::Running,
                )));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            check.send_replace(Some(progress(20, ops_records::check::CheckState::Done)));
            check
        });

        let frames = records_of(&mut connection, "archive_check", Duration::from_secs(4)).await;
        let _check = producer.await.unwrap();
        assert!(!frames.is_empty(), "the check goes out on the stream");
        assert!(
            frames.len() <= 6,
            "at most one frame per 500 ms: {}",
            frames.len()
        );
        assert_spaced(&frames, "archive_check");
        let last = &frames.last().unwrap().1;
        assert_eq!(
            last["state"], "done",
            "one frame with the final state: {last}"
        );
        assert_eq!(last["sorties_checked"], 20);
    }

    /// G6-20 F22 (frozen): one `records` `field_analysis_progress` frame per state change of an
    /// analysis, and none for a change that leaves its state.
    #[tokio::test(start_paused = true)]
    async fn field_analysis_progress_frames() {
        use ops_records::field_analysis::{
            AnalysedSortie, AnalysisNote, FieldAnalysis, FieldMode, FieldState, FieldTrigger,
            MachineKind,
        };
        let analysis = |state: FieldState, notes: Vec<AnalysisNote>| FieldAnalysis {
            id: 7,
            sorties: vec![AnalysedSortie {
                device_id: "dx-0123456789ABCDEF".to_owned(),
                sortie_id: "3-20261208T101500Z".to_owned(),
                generation: 1,
            }],
            trigger: FieldTrigger::Auto,
            mode: FieldMode::Full,
            machine: MachineKind::Gpu,
            state,
            reason: None,
            stages: Vec::new(),
            quality_map: None,
            budget_s: 600,
            notes,
            blockers: Vec::new(),
            request: None,
            created_at_ms: 1,
            finished_at_ms: None,
        };
        let (book, book_rx) = watch::channel(FieldAnalysisBook::new());
        let mut connection = connection(
            Frames {
                field_analyses: book_rx,
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut connection).await;
        let states = [
            FieldState::RetrievingPhotos,
            FieldState::Queued,
            FieldState::Geometry,
            FieldState::PreviewSfm,
            FieldState::Planned,
        ];
        for state in states {
            book.send_modify(|book| {
                book.insert(7, analysis(state, Vec::new()));
            });
            let frames = records_of(
                &mut connection,
                "field_analysis_progress",
                Duration::from_secs(5),
            )
            .await;
            assert_eq!(frames.len(), 1, "{state:?}: {frames:?}");
            let frame = &frames[0].1;
            assert_eq!(frame["id"], 7);
            assert_eq!(frame["state"], serde_json::to_value(state).unwrap());
            assert_eq!(frame["sorties"][0]["sortie_id"], "3-20261208T101500Z");
            let stage = match state {
                FieldState::Geometry => serde_json::json!("geometry"),
                FieldState::PreviewSfm => serde_json::json!("preview_sfm"),
                _ => Value::Null,
            };
            assert_eq!(frame["stage"], stage, "{state:?}");
            if state == FieldState::PreviewSfm {
                book.send_modify(|book| {
                    book.insert(7, analysis(state, vec![AnalysisNote::TerrainPartial]));
                });
                let none = records_of(
                    &mut connection,
                    "field_analysis_progress",
                    Duration::from_secs(5),
                )
                .await;
                assert!(none.is_empty(), "no frame without a state change: {none:?}");
            }
        }
        drop(book);
    }

    #[tokio::test(start_paused = true)]
    async fn cache_fill_frames_are_throttled() {
        let (fill, fill_rx) = watch::channel(idle_fill());
        let mut connection = connection(
            Frames {
                cache_fill: fill_rx,
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut connection).await;
        let final_fill = CacheFill {
            state: ops_records::cache::FillState::Idle,
            pending: 0,
            derived: 30,
            failed: 1,
            deferred_by: Vec::new(),
            cleared_at_ms: Some(5),
        };
        let last_fill = final_fill.clone();
        let producer = tokio::spawn(async move {
            for n in 0..30 {
                fill.send_replace(CacheFill {
                    state: ops_records::cache::FillState::Filling,
                    pending: 30 - n,
                    derived: n,
                    failed: 0,
                    deferred_by: Vec::new(),
                    cleared_at_ms: Some(5),
                });
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            fill.send_replace(last_fill);
            fill
        });

        let frames = records_of(&mut connection, "cache_fill", Duration::from_secs(5)).await;
        let _fill = producer.await.unwrap();
        assert!(
            frames.len() >= 2,
            "the fill goes out as it moves: {}",
            frames.len()
        );
        assert_spaced(&frames, "cache_fill");
        assert_eq!(
            frames.last().unwrap().1,
            serde_json::to_value(&final_fill).unwrap(),
            "the last frame is the final fill"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn deletion_frames_go_once_per_connection_from_its_connect_cursor() {
        let (book, book_rx) = watch::channel(DeletionBook::default());
        let mut before = connection(
            Frames {
                deletions: book_rx.clone(),
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut before).await;
        for n in 0..200 {
            book.send_modify(|book| {
                let seq = book.next_seq;
                book.recent.push_back((seq, deleted(n)));
                book.next_seq += 1;
            });
            if n % 50 == 49 {
                tokio::task::yield_now().await;
            }
        }
        let frames = records_of(&mut before, "sortie_deleted", Duration::from_secs(2)).await;
        let mut sorties: Vec<String> = frames
            .iter()
            .map(|(_, frame)| frame["sortie_id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(sorties.len(), 200, "one frame per deletion");
        sorties.sort();
        sorties.dedup();
        assert_eq!(sorties.len(), 200, "each sortie once");
        assert_eq!(frames[0].1["sysid"], 3);

        let mut after = connection(
            Frames {
                deletions: book_rx,
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut after).await;
        let late = records_of(&mut after, "sortie_deleted", Duration::from_secs(2)).await;
        assert!(
            late.is_empty(),
            "a later connection gets none of them: {}",
            late.len()
        );
        drop(book);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_behind_the_deletion_book_is_closed_to_resync() {
        let (book, book_rx) = watch::channel(DeletionBook::default());
        let mut connection = connection(
            Frames {
                deletions: book_rx,
                ..records_frames()
            },
            no_notices(),
        );
        next_text(&mut connection).await;
        book.send_replace(DeletionBook {
            next_seq: 1001,
            recent: (1..=1000).map(|seq| (seq, deleted(seq))).collect(),
        });

        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match connection.next().await {
                    Some(Message::Close(frame)) => return frame,
                    Some(_) => {}
                    None => panic!("the stream ended without a close frame"),
                }
            }
        })
        .await
        .expect("a connection that missed a deletion is closed");
        let frame = closed.expect("the close names why");
        assert_eq!(frame.code, CLOSE_RESYNC);
        assert_eq!(frame.reason.as_str(), "resync");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), connection.next())
                .await
                .is_ok_and(|next| next.is_none()),
            "and then ends"
        );
    }

    #[tokio::test]
    async fn bench_frame_10_vehicles() {
        let now = Stamp::now();
        let fleet = fleet_of((1..=10).map(|id| observed_vehicle(id, now)));
        let snapshot = fleet.subscribe().borrow().clone();
        let reader = Reader::new(Arc::new(ops_api::SystemClock));
        let rounds = 200;
        let started = Instant::now();
        let mut bytes = 0;
        for _ in 0..rounds {
            bytes += frame_text(
                &snapshot,
                &RegisteredVehicles::default(),
                &AlertList::from([]),
                &reader,
            )
            .len();
        }
        let per_frame = started.elapsed() / rounds;
        println!("frame of 10 vehicles: {per_frame:?}, {} bytes", bytes / 200);
        assert_eq!(
            parse(&frame_text(
                &snapshot,
                &RegisteredVehicles::default(),
                &AlertList::from([]),
                &reader
            ))["data"]["vehicles"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        assert!(
            per_frame < Duration::from_millis(5),
            "{per_frame:?} per frame"
        );
    }

    const PASSWORD: &str = "correct horse battery";
    const FROM: &str = "127.0.0.1:50000";

    pub(crate) struct Served {
        pub(crate) router: Router,
        addr: SocketAddr,
        /// The GCS root, an absolute path.
        pub(crate) dir: tempfile::TempDir,
        pub(crate) models: fleet_models::FleetModels,
        pub(crate) accounts: Accounts,
        pub(crate) registry: fleet_registry::Registry,
    }

    async fn serve(fleet: Arc<Fleet>) -> Served {
        serve_with(fleet, |store, secrets| {
            let mcp = super::super::assistant::mcp_target(&crate::config::GcsConfig::default());
            super::super::assistant::assistant(store, secrets, mcp)
        })
        .await
    }

    pub(crate) async fn serve_with(
        fleet: Arc<Fleet>,
        assistant: impl FnOnce(Store, simi_secrets::Secrets) -> ::assistant::Assistant,
    ) -> Served {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                accounts::MIGRATIONS,
                ::assistant::MIGRATIONS,
                catalog::MIGRATIONS,
                fleet_config::MIGRATIONS,
                fleet_deploy::MIGRATIONS,
                fleet_models::MIGRATIONS,
                fleet_registry::MIGRATIONS,
                ops_link::MIGRATIONS,
                ops_mission::MIGRATIONS,
                ops_records::MIGRATIONS,
                ops_vehicle::fence::MIGRATIONS,
                crate::assembly::platform::settings::MIGRATIONS,
                crate::assembly::platform::first_run::MIGRATIONS,
                crate::assembly::platform::retention::MIGRATIONS,
                crate::assembly::platform::backup::MIGRATIONS,
                crate::assembly::platform::inbox::MIGRATIONS,
            ])
            .await
            .unwrap();
        let registry = fleet_registry::Registry::open(store.clone()).await.unwrap();
        let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let profiles = fleet_config::Profiles::open(store.clone(), secrets.clone())
            .await
            .unwrap();
        let mut ops = crate::assembly::ops::Ops::start(
            store.clone(),
            crate::config::GcsConfig::default().mavlink_ports,
            Arc::new(|sysid: Sysid| sysid.get().to_string()),
            crate::assembly::ops::SigningStart::default(),
            None,
        )
        .await
        .unwrap();
        let vehicles: Arc<dyn VehicleStates> = fleet;
        ops.alerts = ops_vehicle::Alerts::spawn(
            vehicles.as_ref(),
            Vec::new(),
            Arc::new(ops_api::SystemClock),
        );
        ops.readiness = ops_vehicle::ReadinessJudge::spawn(ops_vehicle::readiness::Sources {
            states: Arc::clone(&vehicles),
            link: Arc::new(ops.manager.clone()),
            onboard: ops.onboard.clone(),
            fences: ops.fences.subscribe(),
            ports: Vec::new(),
            clock: Arc::new(ops_api::SystemClock),
            thresholds: ops_vehicle::Thresholds::default(),
        });
        ops.vehicles = vehicles;
        let install_token = dir.path().join("install-token");
        crate::install_token::ensure(&install_token).unwrap();
        let accounts = Accounts::new(
            store.clone(),
            accounts::Config {
                install_token: install_token.clone(),
                secure_cookie: false,
                resync_every: accounts::RESYNC_EVERY,
            },
        );
        let (identity, _) =
            simi_identity::GcsIdentity::load_or_create(&dir.path().join("gcs-identity.key"))
                .unwrap();
        let identity = Arc::new(identity);
        let assistant = assistant(store.clone(), secrets.clone());
        let host =
            super::super::platform::Host::new(store.clone(), dir.path(), Vec::new(), secrets);
        let first_run = super::super::platform::first_run::FirstRun::new(
            accounts.clone(),
            &host,
            &ops,
            dir.path(),
            super::super::platform::first_run::NetworkBinding::of(
                &crate::config::GcsConfig::default(),
            ),
            super::super::platform::first_run::RestartRequest::new().0,
        );
        let health = crate::assembly::platform::health::Health::new(
            store.clone(),
            &ops,
            tokio::sync::watch::channel(
                crate::assembly::platform::listener::ListenerState::Serving,
            )
            .1,
            Arc::new(accounts.clone()),
            None,
        );
        let agent = FleetAgent::open(
            &dir.path().join("gcs-identity.key"),
            Arc::new(RegistryAgents(registry.clone())),
        )
        .unwrap();
        let models = fleet_models::FleetModels::open(
            store.clone(),
            fleet_models::Config {
                artifacts: dir.path().join("model-artifacts"),
                max_upload_bytes: fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
            },
            crate::assembly::models::ports(
                crate::assembly::models::registry_facts(registry.clone(), agent.clone()),
                accounts.clone(),
                store.clone(),
            ),
        )
        .await
        .unwrap();
        let configs = fleet_config::VehicleConfigs::open(
            store.clone(),
            profiles.clone(),
            Arc::new(crate::assembly::agents::ConfigCompanions {
                registry: registry.clone(),
                agent: agent.clone(),
                gcs_id: identity.gcs_id().to_owned(),
            }),
            ops.guard.clone(),
            fleet_config::Timing::default(),
        )
        .await
        .unwrap();
        let signings = fleet_config::VehicleSignings::open(
            store.clone(),
            profiles.clone(),
            configs.clone(),
            Arc::new(crate::assembly::ops::ManagerSigning(ops.manager.clone())),
            fleet_config::SigningTiming::default(),
        )
        .await
        .unwrap();
        let runs = fleet_config::Runs::open(
            store.clone(),
            configs.clone(),
            profiles.clone(),
            signings.clone(),
            Arc::new(crate::assembly::agents::AgentProvisioners {
                registry: registry.clone(),
                agent: agent.clone(),
            }),
            fleet_config::ProvisioningTiming::default(),
        )
        .await
        .unwrap();
        let terrain = crate::assembly::terrain::terrain(
            dir.path(),
            crate::assembly::terrain::Glo30Https::new(
                crate::assembly::platform::settings::Settings::new(store.clone()),
                ops_mission::terrain::GLO30_BASE_URL,
            ),
        );
        let world_packages =
            crate::assembly::terrain::world_packages(store.clone(), dir.path(), &terrain)
                .await
                .unwrap();
        let transfer = fleet_deploy::Transfer::new(
            store.clone(),
            Arc::new(ops_api::SystemClock),
            fleet_deploy::TransferConfig {
                binds: Vec::new(),
                advertised: None,
            },
        );
        let ai_deploy = crate::assembly::ai_deploy::AiDeploy::new(
            registry.clone(),
            models.clone(),
            None,
            dir.path(),
        );
        let software_deploy = crate::assembly::software::SoftwareDeploy::new(
            registry.clone(),
            Some(crate::assembly::models::registry_facts(
                registry.clone(),
                agent.clone(),
            )),
            dir.path(),
        );
        let (work_profiles, deploy) = crate::assembly::work_profile::open(
            store.clone(),
            configs.clone(),
            models.clone(),
            ops.guard.clone(),
            transfer.clone(),
            crate::deploy_kinds(&ai_deploy, &software_deploy, &agent),
        )
        .await
        .unwrap();
        let software = software_deploy
            .open(
                store.clone(),
                deploy.clone(),
                ops.guard.clone(),
                transfer.clone(),
            )
            .await
            .unwrap();
        let ai_rollouts = ai_deploy
            .rollouts(
                store.clone(),
                deploy.clone(),
                ops.guard.clone(),
                transfer.clone(),
            )
            .with_software(software.clone());
        let ai_control = ai_deploy.control(
            deploy.clone(),
            store.clone(),
            ops.guard.clone(),
            agent.clone(),
        );
        let retrievals = crate::assembly::records::retrievals(
            &store,
            dir.path(),
            &registry,
            &agent,
            &ops,
            Arc::new(|| {}),
        )
        .await
        .unwrap();
        let (cache, filler) =
            crate::assembly::records::start_sortie_cache(&store, dir.path(), &registry, &ops)
                .await
                .unwrap();
        let judgments = crate::assembly::records::start_judgments(
            &store,
            dir.path(),
            &registry,
            &Catalog::new(store.clone()),
            &ops,
            &cache,
            Arc::new(crate::assembly::terrain::SortieGround {
                terrain: terrain.clone(),
                packages: world_packages.clone(),
            }),
        )
        .await
        .unwrap();
        let backups = crate::assembly::platform::backup::Backups::open(
            crate::assembly::platform::backup::BackupParts::product(
                store.clone(),
                dir.path(),
                ops.guard.clone(),
            ),
        )
        .await
        .unwrap();
        let sortie_archives = crate::assembly::records::sortie_archives(
            &store,
            &retrievals,
            dir.path(),
            &registry,
            &Catalog::new(store.clone()),
        )
        .await
        .unwrap();
        let field =
            crate::assembly::field_analysis::open(crate::assembly::field_analysis::FieldParts {
                store: &store,
                root: dir.path(),
                var: dir.path(),
                registry: &registry,
                ops: &ops,
                retrievals: &retrievals,
                sortie_archives: &sortie_archives,
                terrain: &terrain,
                world_packages: &world_packages,
                vworld: &host.vworld,
                identity: &identity,
            })
            .await
            .unwrap();
        let (router, _) = assemble(
            store.clone(),
            &Domains {
                accounts: &accounts,
                assistant: &assistant,
                catalog: &Catalog::new(store.clone()),
                models: &models,
                transfer: &transfer,
                profiles: &profiles,
                configs: &configs,
                runs: &runs,
                signings: &signings,
                work_profiles: &work_profiles,
                deploy: &deploy,
                ai_rollouts: &ai_rollouts,
                software: &software,
                ai_control: &ai_control,
                registry: &registry,
                agent: &agent,
                discovery: &Arc::new(Discovery::default()),
                ops: &ops,
                studio_link: &super::super::studio_link::StudioLink::new(
                    &identity,
                    accounts.clone(),
                ),
                identity: &identity,
                health: &health,
                retention: &crate::assembly::platform::retention::Retention::open(
                    crate::assembly::platform::retention::RetentionParts::product(
                        store.clone(),
                        dir.path(),
                        ops.recorder.clone(),
                    ),
                )
                .await
                .unwrap(),
                backups: &backups,
                exports: &crate::assembly::platform::backup::export::Exports::new(
                    crate::assembly::platform::backup::export::ExportParts::product(
                        backups.clone(),
                        models.clone(),
                        ops.guard.clone(),
                    ),
                ),
                restores: &crate::assembly::platform::restore::Restores::new(
                    crate::assembly::platform::restore::RestoreParts::product(
                        store.clone(),
                        backups.clone(),
                        dir.path(),
                        crate::MIGRATIONS,
                        ops.guard.clone(),
                        crate::assembly::platform::listener::LinksHeard::new(
                            ops.manager.vehicle_links(),
                            tokio::time::Instant::now(),
                        ),
                        crate::assembly::platform::first_run::RestartRequest::new().0,
                        &accounts,
                    ),
                ),
                upgrade_check: &crate::assembly::platform::upgrade_check::UpgradeChecker::new(
                    crate::assembly::platform::upgrade_check::UpgradeCheckParts {
                        guard: ops.guard.clone(),
                        links: crate::assembly::platform::listener::LinksHeard::new(
                            ops.manager.vehicle_links(),
                            tokio::time::Instant::now(),
                        ),
                        name_of: crate::namer(&registry),
                        listen: std::net::Ipv4Addr::LOCALHOST.into(),
                    },
                ),
                quit_check: &crate::assembly::platform::quit_check::QuitChecker::new(
                    crate::assembly::platform::quit_check::QuitCheckParts {
                        guard: ops.guard.clone(),
                        links: crate::assembly::platform::listener::LinksHeard::new(
                            ops.manager.vehicle_links(),
                            tokio::time::Instant::now(),
                        ),
                        name_of: crate::namer(&registry),
                    },
                ),
                model_files: &crate::assembly::platform::model_files::ModelFiles::new(
                    crate::assembly::platform::model_files::ModelFilesParts::product(
                        models.clone(),
                    ),
                ),
                host: &host,
                first_run: &first_run,
                terrain: &terrain,
                world_packages: &world_packages,
                retrievals: &retrievals,
                landing: &tokio::sync::watch::channel(ops_records::auto::LandingBook::new()).1,
                deletions: &crate::assembly::records::deletions(&retrievals, Some(&field.analyses)),
                archive_checks: &crate::assembly::records::archive_checks(
                    &retrievals,
                    &registry,
                    &ops,
                ),
                sortie_cache: &filler.handle(),
                sortie_archives: &sortie_archives,
                video: &crate::assembly::video::start(
                    dir.path(),
                    &crate::config::GcsConfig::default(),
                    crate::assembly::platform::settings::Settings::new(store.clone()),
                    registry.clone(),
                    &accounts,
                    ops.recorder.clone(),
                ),
                basemap: &crate::assembly::basemap::open(
                    dir.path(),
                    dir.path(),
                    host.vworld.clone(),
                    crate::assembly::platform::settings::Settings::new(store.clone()),
                )
                .await
                .unwrap(),
                inbox: &crate::assembly::platform::inbox::Inbox::open(
                    store.clone(),
                    accounts.clone(),
                    ops.recorder.clone(),
                )
                .await
                .unwrap(),
                derived_cache: &cache,
                judgments: &judgments,
                capability_facts: &crate::assembly::models::registry_facts(
                    registry.clone(),
                    agent.clone(),
                ),
                field: &field,
            },
            dir.path(),
            AllowedHosts::new(&[]),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = router
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(axum::serve(listener, service).into_future());
        let token = std::fs::read_to_string(&install_token).unwrap();
        let created = call(
            &router,
            "POST",
            "/api/auth/v1/first-admin",
            None,
            Some(serde_json::json!({
                "username": "admin",
                "password": PASSWORD,
                "install_token": token.trim(),
            })),
        )
        .await;
        assert!(created.0.is_success(), "first admin: {}", created.0);
        Served {
            router,
            addr,
            dir,
            models,
            accounts,
            registry,
        }
    }

    pub(crate) async fn call(
        router: &Router,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Option<String>, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost")
            .extension(ConnectInfo(FROM.parse::<SocketAddr>().unwrap()));
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, cookie, body)
    }

    pub(crate) async fn login(router: &Router) -> String {
        let (status, cookie, _) = call(
            router,
            "POST",
            "/api/auth/v1/login",
            None,
            Some(serde_json::json!({ "username": "admin", "password": PASSWORD })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        cookie.expect("a session cookie")
    }

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn open_stream(served: &Served, cookie: &str) -> Client {
        let mut request = format!("ws://{}/api/gcs/v1/stream", served.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("cookie", cookie.parse().unwrap());
        request
            .headers_mut()
            .insert("origin", format!("http://{}", served.addr).parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    /// The first snapshot within two seconds whose vehicle 3 has `registry` equal to `expected`.
    async fn registry_of_3_becomes(client: &mut Client, expected: &Value) {
        let waited = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let Some(Ok(Frame::Text(text))) = client.next().await else {
                    panic!("the stream ended");
                };
                if parse(&text)["data"]["vehicles"][0]["registry"] == *expected {
                    return;
                }
            }
        })
        .await;
        assert!(waited.is_ok(), "no frame showed {expected}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn registry_color_in_snapshot() {
        let served = serve(Arc::new(fleet_of([observed_vehicle(3, Stamp::now())]))).await;
        let cookie = login(&served.router).await;
        let mut client = open_stream(&served, &cookie).await;
        registry_of_3_becomes(&mut client, &Value::Null).await;

        let (status, _, _) = call(
            &served.router,
            "PATCH",
            "/api/fleet/v1/vehicles/3",
            Some(&cookie),
            Some(serde_json::json!({ "name": "Alpha", "color": "red" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        registry_of_3_becomes(
            &mut client,
            &serde_json::json!({ "name": "Alpha", "color": "red", "visible": true }),
        )
        .await;

        call(
            &served.router,
            "PATCH",
            "/api/fleet/v1/vehicles/3",
            Some(&cookie),
            Some(serde_json::json!({ "name": "Bravo", "color": "orange" })),
        )
        .await;
        registry_of_3_becomes(
            &mut client,
            &serde_json::json!({ "name": "Bravo", "color": "orange", "visible": true }),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_closes_4401_on_logout() {
        let served = serve(Arc::new(fleet_of([observed_vehicle(3, Stamp::now())]))).await;
        let cookie = login(&served.router).await;
        let mut client = open_stream(&served, &cookie).await;

        let mut snapshots = 0;
        while snapshots < 2 {
            let next = tokio::time::timeout(Duration::from_secs(2), client.next()).await;
            let Ok(Some(Ok(Frame::Text(text)))) = next else {
                panic!("expected a snapshot frame, got {next:?}");
            };
            let message = parse(&text);
            if message["type"] != "snapshot" {
                continue;
            }
            assert_eq!(message["data"]["vehicles"][0]["sysid"], 3);
            snapshots += 1;
        }

        let (status, _, _) = call(
            &served.router,
            "POST",
            "/api/auth/v1/logout",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        loop {
            let next = tokio::time::timeout(Duration::from_secs(2), client.next())
                .await
                .expect("closed in time");
            match next {
                Some(Ok(Frame::Text(_))) => {}
                Some(Ok(Frame::Close(Some(frame)))) => {
                    assert_eq!(u16::from(frame.code), 4401);
                    break;
                }
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn vehicles_are_read_by_sysid_over_http() {
        let served = serve(Arc::new(fleet_of([
            observed_vehicle(3, Stamp::now()),
            observed_vehicle(1, Stamp::now()),
        ])))
        .await;
        let cookie = login(&served.router).await;

        let (status, _, list) = call(
            &served.router,
            "GET",
            "/api/ops/v1/vehicles",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sysids: Vec<&Value> = list["vehicles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|vehicle| &vehicle["sysid"])
            .collect();
        assert_eq!(sysids, [1, 3]);
        assert!(list["server_time"]["wall_ms"].is_i64());

        let (status, _, one) = call(
            &served.router,
            "GET",
            "/api/ops/v1/vehicles/3",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(one["vehicle"]["sysid"], 3);
        assert_eq!(one["vehicle"]["gps"]["value"]["fix"], "rtk_fixed");
        assert_eq!(one["vehicle"]["status"], "flying");

        for missing in ["2", "0", "251"] {
            let (status, _, error) = call(
                &served.router,
                "GET",
                &format!("/api/ops/v1/vehicles/{missing}"),
                Some(&cookie),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
            assert_eq!(error["code"], "unknown_vehicle");
        }

        let (status, _, _) = call(&served.router, "GET", "/api/ops/v1/vehicles", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Polls `path` until `ready` accepts the body, for at most three seconds.
    async fn until(
        router: &Router,
        cookie: &str,
        path: &str,
        ready: impl Fn(&Value) -> bool,
    ) -> Value {
        for _ in 0..30 {
            let (status, _, body) = call(router, "GET", path, Some(cookie), None).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            if ready(&body) {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{path} never became ready");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn alerts_and_readiness_over_http_and_the_stream() {
        let mut low = observed_vehicle(3, Stamp::now());
        low.battery = Fresh::observed(
            Battery {
                voltage_v: Some(14.0),
                remaining_pct: Some(10.0),
                current_a: None,
            },
            Stamp::now(),
        );
        let fleet = Arc::new(fleet_of([low.clone()]));
        let served = serve(Arc::clone(&fleet)).await;
        let cookie = login(&served.router).await;

        let listed = until(&served.router, &cookie, "/api/ops/v1/alerts", |body| {
            body["alerts"].as_array().is_some_and(|a| !a.is_empty())
        })
        .await;
        let alert = &listed["alerts"][0];
        assert_eq!(alert["kind"], "low_battery");
        assert_eq!(alert["severity"], "critical");
        assert_eq!(alert["sysid"], 3);
        assert_eq!(alert["params"]["remaining_pct"], 10.0);
        assert_eq!(alert["acknowledged"], Value::Null);

        let id = alert["id"].as_u64().unwrap();
        let (status, _, acked) = call(
            &served.router,
            "POST",
            &format!("/api/ops/v1/alerts/{id}/ack"),
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{acked}");
        assert_eq!(acked["acknowledged"]["by"], "admin");
        let (_, _, again) = call(
            &served.router,
            "GET",
            "/api/ops/v1/alerts",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(
            again["alerts"][0]["id"], id,
            "an acknowledged alert stays listed"
        );
        assert_eq!(again["alerts"][0]["acknowledged"]["by"], "admin");
        let (status, _, missing) = call(
            &served.router,
            "POST",
            "/api/ops/v1/alerts/999999/ack",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(
            (status, missing["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("unknown_alert"))
        );

        let (status, _, readiness) = call(
            &served.router,
            "GET",
            "/api/ops/v1/vehicles/3/readiness",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{readiness}");
        let readiness = &readiness["readiness"];
        assert_eq!(readiness["status"], "not_ready");
        let battery = &readiness["checks"][0];
        assert_eq!(
            (&battery["id"], &battery["outcome"], &battery["reason_code"]),
            (
                &Value::from("battery"),
                &Value::from("fail"),
                &Value::from("battery_low")
            )
        );
        let (status, _, error) = call(
            &served.router,
            "GET",
            "/api/ops/v1/vehicles/9/readiness",
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(
            (status, error["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("unknown_vehicle"))
        );

        let (status, _, _) = call(
            &served.router,
            "PATCH",
            "/api/fleet/v1/vehicles/3",
            Some(&cookie),
            Some(serde_json::json!({ "name": "Low" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, team) = call(
            &served.router,
            "POST",
            "/api/fleet/v1/teams",
            Some(&cookie),
            Some(serde_json::json!({ "name": "Pier", "color": "red", "members": [3] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{team}");
        let team = team["id"].as_str().unwrap().to_owned();
        let (status, _, by_team) = call(
            &served.router,
            "GET",
            &format!("/api/fleet/v1/readiness?team={team}"),
            Some(&cookie),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a team is judged once its write returns: {by_team}"
        );
        assert_eq!(by_team["teams"][0]["status"], "not_ready");
        assert_eq!(by_team["teams"][0]["vehicles"][0]["failed"][0], "battery");

        let mut client = open_stream(&served, &cookie).await;
        low.link = LinkState::Lost {
            since: Stamp::now(),
            last_route: RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(0),
                signed: false,
            },
        };
        fleet
            .0
            .send_replace(Arc::new(BTreeMap::from([(low.sysid, Arc::new(low))])));
        let (mut alerted, mut unknown, mut team_unknown) = (false, false, false);
        let waited = tokio::time::timeout(Duration::from_secs(5), async {
            while !(alerted && unknown && team_unknown) {
                let Some(Ok(Frame::Text(text))) = client.next().await else {
                    panic!("the stream ended");
                };
                let message = parse(&text);
                match message["type"].as_str() {
                    Some("snapshot") => {
                        alerted |= message["data"]["alerts"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|a| a["kind"] == "link_loss" && a["sysid"] == 3);
                    }
                    Some("readiness_changed") => {
                        let vehicle = &message["data"]["vehicles"][0];
                        unknown |= vehicle["sysid"] == 3
                            && vehicle["status"] == "unknown"
                            && vehicle["checks"][0]["cause"] == "unreachable";
                    }
                    Some("fleet") if message["data"]["type"] == "readiness" => {
                        let team = &message["data"]["data"]["teams"][0];
                        team_unknown |= team["status"] == "unknown";
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "link_loss alerted: {alerted}, readiness unknown: {unknown}, team unknown:              {team_unknown}"
        );
    }
}
