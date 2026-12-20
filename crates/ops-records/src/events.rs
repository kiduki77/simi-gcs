//! `gcs_events` and the recorder that writes it and `message_log`.
//!
//! Senders hand the recorder events and STATUSTEXT chunks without waiting. The recorder writes
//! whatever has queued up as one transaction, so a slow disk makes batches larger rather than the
//! queue longer. What it loses becomes an event: `events_dropped` for events a sender missed or
//! the full queue refused, `messages_dropped` for refused STATUSTEXT.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::Json;
use axum::extract::{Query, State};
use ops_api::{
    Armed, Breach, ClearReason, FenceKind, Mode, Source, Stamp, SwitchReason, Sysid, VehicleStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{Actor, Role};
use simi_store::rusqlite::{self, Connection, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Notify, mpsc, oneshot};
use utoipa::{IntoParams, ToSchema};

use crate::message_log::{self, Joiner, Line, StatusText};
use crate::{RecordsError, mono_us, page_limit, unix_ms};

const QUEUE: usize = 1_024;
const BATCH: usize = 256;

/// Something the GCS saw happen. `sysid` is `None` for events about the GCS itself.
#[derive(Debug, Clone, PartialEq)]
pub struct GcsEvent {
    pub at: Stamp,
    pub sysid: Option<Sysid>,
    pub origin: RecordOrigin,
    pub kind: EventKind,
}

/// Whether an event is about a real vehicle or a sim one. Events about the GCS itself are real.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecordOrigin {
    Real,
    Sim,
}

impl RecordOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RecordOrigin::Real => "real",
            RecordOrigin::Sim => "sim",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [RecordOrigin::Real, RecordOrigin::Sim]
            .into_iter()
            .find(|origin| origin.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    ArmedChanged(Armed),
    ModeChanged(Mode),
    SourceSwitched {
        to: Source,
        reason: SwitchReason,
    },
    StatusChanged {
        from: VehicleStatus,
        to: VehicleStatus,
    },
    GeofenceBreached(Breach),
    GeofenceCleared {
        fence: String,
        reason: ClearReason,
    },
    /// Events lost before they reached the table.
    EventsDropped {
        count: u64,
    },
    /// STATUSTEXT lost before it reached the table.
    MessagesDropped {
        count: u64,
    },
    /// MediaMTX ended on its own and was started again. `restarts` counts since the GCS started.
    VideoServerRestarted {
        restarts: u32,
    },
    /// An archive check found problem sorties or orphans.
    ArchiveProblemsFound {
        depth: crate::check::CheckDepth,
        files_missing: u64,
        hash_mismatch: u64,
        orphans: u64,
    },
    /// Free space on the volume that holds `var` fell below the admin's threshold.
    StorageLow {
        free_bytes: u64,
        threshold_bytes: u64,
    },
    /// Free space rose back above the threshold plus 10%.
    StorageRecovered {
        free_bytes: u64,
    },
    /// Someone asked for an account. Only the request's id is kept, never the username, and only
    /// admins read these rows.
    SignupRequested {
        request_id: i64,
    },
    /// A TIMESYNC anchor of the vehicle's FC boot clock: the lowest-sigma one of its minute.
    ClockAnchor {
        fc_boot_ns: u64,
        utc_ns: i64,
        sigma_ns: u64,
    },
}

/// The `kind` column and the `kind` filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventKindName {
    ArmedChanged,
    ModeChanged,
    SourceSwitched,
    StatusChanged,
    GeofenceBreached,
    GeofenceCleared,
    EventsDropped,
    MessagesDropped,
    VideoServerRestarted,
    ArchiveProblemsFound,
    StorageLow,
    StorageRecovered,
    SignupRequested,
    ClockAnchor,
}

impl EventKindName {
    pub const ALL: [Self; 14] = [
        Self::ArmedChanged,
        Self::ModeChanged,
        Self::SourceSwitched,
        Self::StatusChanged,
        Self::GeofenceBreached,
        Self::GeofenceCleared,
        Self::EventsDropped,
        Self::MessagesDropped,
        Self::VideoServerRestarted,
        Self::ArchiveProblemsFound,
        Self::StorageLow,
        Self::StorageRecovered,
        Self::SignupRequested,
        Self::ClockAnchor,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::ArmedChanged => "armed_changed",
            Self::ModeChanged => "mode_changed",
            Self::SourceSwitched => "source_switched",
            Self::StatusChanged => "status_changed",
            Self::GeofenceBreached => "geofence_breached",
            Self::GeofenceCleared => "geofence_cleared",
            Self::EventsDropped => "events_dropped",
            Self::MessagesDropped => "messages_dropped",
            Self::VideoServerRestarted => "video_server_restarted",
            Self::ArchiveProblemsFound => "archive_problems_found",
            Self::StorageLow => "storage_low",
            Self::StorageRecovered => "storage_recovered",
            Self::SignupRequested => "signup_requested",
            Self::ClockAnchor => "clock_anchor",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|name| name.as_str() == text)
    }
}

impl EventKind {
    fn name(&self) -> EventKindName {
        match self {
            Self::ArmedChanged(_) => EventKindName::ArmedChanged,
            Self::ModeChanged(_) => EventKindName::ModeChanged,
            Self::SourceSwitched { .. } => EventKindName::SourceSwitched,
            Self::StatusChanged { .. } => EventKindName::StatusChanged,
            Self::GeofenceBreached(_) => EventKindName::GeofenceBreached,
            Self::GeofenceCleared { .. } => EventKindName::GeofenceCleared,
            Self::EventsDropped { .. } => EventKindName::EventsDropped,
            Self::MessagesDropped { .. } => EventKindName::MessagesDropped,
            Self::VideoServerRestarted { .. } => EventKindName::VideoServerRestarted,
            Self::ArchiveProblemsFound { .. } => EventKindName::ArchiveProblemsFound,
            Self::StorageLow { .. } => EventKindName::StorageLow,
            Self::StorageRecovered { .. } => EventKindName::StorageRecovered,
            Self::SignupRequested { .. } => EventKindName::SignupRequested,
            Self::ClockAnchor { .. } => EventKindName::ClockAnchor,
        }
    }

    fn params(&self) -> Value {
        match self {
            Self::ArmedChanged(armed) => json!({ "armed": armed_name(*armed) }),
            Self::ModeChanged(mode) => match mode {
                Mode::Known(known) => {
                    json!({ "mode": known.name(), "custom_mode": known.custom_mode() })
                }
                Mode::Unknown { custom_mode } => {
                    json!({ "mode": null, "custom_mode": custom_mode })
                }
            },
            Self::SourceSwitched { to, reason } => {
                json!({ "to": source_name(*to), "reason": reason_name(*reason) })
            }
            Self::StatusChanged { from, to } => {
                json!({ "from": status_name(*from), "to": status_name(*to) })
            }
            Self::GeofenceBreached(breach) => json!({
                "fence": breach.fence.as_str(),
                "kind": match breach.kind {
                    FenceKind::KeepIn => "keep_in",
                    FenceKind::KeepOut => "keep_out",
                },
                "distance_m": breach.distance_m,
                "lat_deg": breach.basis.position.lat_deg,
                "lon_deg": breach.basis.position.lon_deg,
                "source": source_name(breach.basis.source),
                "gps_fix": breach.basis.gps.map(|gps| gps.fix.to_mavlink()),
                "satellites": breach.basis.gps.and_then(|gps| gps.satellites),
            }),
            Self::GeofenceCleared { fence, reason } => json!({
                "fence": fence,
                "reason": match reason {
                    ClearReason::Returned => "returned",
                    ClearReason::FenceRemoved => "fence_removed",
                    ClearReason::FenceRedefined => "fence_redefined",
                },
            }),
            Self::EventsDropped { count } | Self::MessagesDropped { count } => {
                json!({ "count": count })
            }
            Self::VideoServerRestarted { restarts } => json!({ "restarts": restarts }),
            Self::ArchiveProblemsFound {
                depth,
                files_missing,
                hash_mismatch,
                orphans,
            } => json!({
                "depth": depth,
                "files_missing": files_missing,
                "hash_mismatch": hash_mismatch,
                "orphans": orphans,
            }),
            Self::SignupRequested { request_id } => json!({ "request_id": request_id }),
            Self::StorageLow {
                free_bytes,
                threshold_bytes,
            } => json!({ "free_bytes": free_bytes, "threshold_bytes": threshold_bytes }),
            Self::StorageRecovered { free_bytes } => json!({ "free_bytes": free_bytes }),
            Self::ClockAnchor {
                fc_boot_ns,
                utc_ns,
                sigma_ns,
            } => json!({ "fc_boot_ns": fc_boot_ns, "utc_ns": utc_ns, "sigma_ns": sigma_ns }),
        }
    }
}

fn armed_name(armed: Armed) -> &'static str {
    match armed {
        Armed::Armed => "armed",
        Armed::Disarmed => "disarmed",
    }
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Companion => "companion",
        Source::Mavlink => "mavlink",
    }
}

fn reason_name(reason: SwitchReason) -> &'static str {
    match reason {
        SwitchReason::CompanionHeard => "companion_heard",
        SwitchReason::CompanionSilent => "companion_silent",
    }
}

fn status_name(status: VehicleStatus) -> &'static str {
    match status {
        VehicleStatus::Unknown => "unknown",
        VehicleStatus::Offline => "offline",
        VehicleStatus::Landed => "landed",
        VehicleStatus::Ready => "ready",
        VehicleStatus::Flying => "flying",
        VehicleStatus::Returning => "returning",
    }
}

enum Input {
    Event(GcsEvent),
    Text(StatusText),
    Flush(oneshot::Sender<()>),
}

#[derive(Default)]
struct Dropped {
    events: AtomicU64,
    messages: AtomicU64,
    noticed: Notify,
}

/// The handle senders use. Clones share one recorder; it stops once every clone is gone.
#[derive(Clone)]
pub struct Recorder {
    inbox: mpsc::Sender<Input>,
    dropped: Arc<Dropped>,
}

impl Recorder {
    /// Starts the recorder on the current tokio runtime. Its monotonic clock counts from now.
    pub fn spawn(store: Store) -> Recorder {
        let (inbox, rx) = mpsc::channel(QUEUE);
        let dropped = Arc::new(Dropped::default());
        tokio::spawn(run(store, rx, Arc::clone(&dropped), Instant::now()));
        Recorder { inbox, dropped }
    }

    pub fn record(&self, event: GcsEvent) {
        if self.inbox.try_send(Input::Event(event)).is_err() {
            self.dropped.events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `count` events the sender never received, such as a lagging subscriber's
    /// `Delivery::Missed`.
    pub fn missed(&self, count: u64) {
        self.dropped.events.fetch_add(count, Ordering::Relaxed);
        self.dropped.noticed.notify_one();
    }

    pub fn status_text(&self, text: StatusText) {
        if self.inbox.try_send(Input::Text(text)).is_err() {
            self.dropped.messages.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Resolves once everything handed over before the call is written, or the write failed. A
    /// STATUSTEXT line still waiting for its next chunk stays waiting.
    pub async fn flush(&self) {
        let (done, written) = oneshot::channel();
        if self.inbox.send(Input::Flush(done)).await.is_ok() {
            let _ = written.await;
        }
    }
}

#[derive(Default)]
struct Batch {
    events: Vec<GcsEvent>,
    lines: Vec<Line>,
    flushed: Vec<oneshot::Sender<()>>,
}

impl Batch {
    fn add(&mut self, input: Input, joiner: &mut Joiner) {
        match input {
            Input::Event(event) => self.events.push(event),
            Input::Text(text) => joiner.push(&text, &mut self.lines),
            Input::Flush(done) => self.flushed.push(done),
        }
    }
}

async fn run(
    store: Store,
    mut inbox: mpsc::Receiver<Input>,
    dropped: Arc<Dropped>,
    epoch: Instant,
) {
    let mut joiner = Joiner::default();
    loop {
        let mut batch = Batch::default();
        tokio::select! {
            input = inbox.recv() => match input {
                Some(input) => batch.add(input, &mut joiner),
                None => {
                    joiner.finish(&mut batch.lines);
                    write(&store, epoch, &dropped, batch).await;
                    return;
                }
            },
            () = dropped.noticed.notified() => {}
        }
        while batch.events.len() + batch.lines.len() < BATCH {
            match inbox.try_recv() {
                Ok(input) => batch.add(input, &mut joiner),
                Err(_) => break,
            }
        }
        write(&store, epoch, &dropped, batch).await;
    }
}

async fn write(store: &Store, epoch: Instant, dropped: &Dropped, batch: Batch) {
    let Batch {
        mut events,
        lines,
        flushed,
    } = batch;
    let lost_events = dropped.events.swap(0, Ordering::Relaxed);
    let lost_messages = dropped.messages.swap(0, Ordering::Relaxed);
    let event_count = events.len() as u64;
    let line_count = lines.len() as u64;
    let now = Stamp::now();
    for (count, kind) in [
        (lost_events, EventKind::EventsDropped { count: lost_events }),
        (
            lost_messages,
            EventKind::MessagesDropped {
                count: lost_messages,
            },
        ),
    ] {
        if count > 0 {
            events.push(GcsEvent {
                at: now,
                sysid: None,
                origin: RecordOrigin::Real,
                kind,
            });
        }
    }
    if !events.is_empty() || !lines.is_empty() {
        let written = store
            .write(Durability::Normal, move |tx| {
                insert(tx, epoch, &events)?;
                message_log::insert(tx, epoch, &lines)?;
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, event_count, line_count, "event recorder could not write; counted as dropped");
            dropped
                .events
                .fetch_add(lost_events + event_count, Ordering::Relaxed);
            dropped
                .messages
                .fetch_add(lost_messages + line_count, Ordering::Relaxed);
        }
    }
    for done in flushed {
        let _ = done.send(());
    }
}

fn insert(tx: &Transaction<'_>, epoch: Instant, events: &[GcsEvent]) -> rusqlite::Result<()> {
    let mut statement = tx.prepare_cached(
        "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json, origin) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for event in events {
        statement.execute(params![
            unix_ms(event.at.wall),
            mono_us(epoch, event.at.mono),
            event.sysid.map(Sysid::get),
            event.kind.name().as_str(),
            event.kind.params().to_string(),
            event.origin.as_str(),
        ])?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RecordedEvent {
    pub id: i64,
    /// Unix milliseconds.
    pub at_wall: i64,
    /// Microseconds on the recorder's monotonic clock.
    pub at_mono: i64,
    pub sysid: Option<u8>,
    pub origin: RecordOrigin,
    pub kind: EventKindName,
    /// Depends on `kind`.
    #[schema(value_type = Object)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EventPage {
    /// Newest first.
    pub events: Vec<RecordedEvent>,
    /// Pass as `before` for the next older page. `None` when this page is the last.
    pub next_before: Option<i64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct EventQuery {
    /// Unix milliseconds, inclusive.
    from: Option<i64>,
    /// Unix milliseconds, exclusive.
    to: Option<i64>,
    #[param(inline)]
    kind: Option<EventKindName>,
    sysid: Option<u8>,
    /// Only events older than this id.
    before: Option<i64>,
    /// 1 to 500. Default 50.
    limit: Option<u32>,
}

/// Recorded GCS events, newest first. `signup_requested` rows are listed to admins only.
#[utoipa::path(get, path = "/events", params(EventQuery), responses((status = 200, body = EventPage)))]
pub(crate) async fn list_events(
    State(store): State<Store>,
    actor: Actor,
    Query(query): Query<EventQuery>,
) -> Result<Json<EventPage>, RecordsError> {
    let limit = page_limit(query.limit);
    let admin = matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    );
    let events = store
        .read(move |conn| select(conn, &query, limit, admin))
        .await?;
    let next_before = (events.len() == limit as usize)
        .then(|| events.last().map(|event| event.id))
        .flatten();
    Ok(Json(EventPage {
        events,
        next_before,
    }))
}

fn select(
    conn: &Connection,
    query: &EventQuery,
    limit: u32,
    admin: bool,
) -> Result<Vec<RecordedEvent>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, at_wall, at_mono, sysid, kind, params_json, origin FROM gcs_events \
         WHERE (?1 IS NULL OR at_wall >= ?1) AND (?2 IS NULL OR at_wall < ?2) \
         AND (?3 IS NULL OR kind = ?3) AND (?4 IS NULL OR sysid = ?4) \
         AND (?5 IS NULL OR id < ?5) AND (?7 OR kind <> 'signup_requested') \
         ORDER BY id DESC LIMIT ?6",
    )?;
    let rows = statement
        .query_map(
            params![
                query.from,
                query.to,
                query.kind.map(EventKindName::as_str),
                query.sysid,
                query.before,
                limit,
                admin,
            ],
            |row| {
                let kind: String = row.get(4)?;
                let params: String = row.get(5)?;
                let origin: String = row.get(6)?;
                Ok(RecordedEvent {
                    id: row.get(0)?,
                    at_wall: row.get(1)?,
                    at_mono: row.get(2)?,
                    sysid: row.get(3)?,
                    origin: RecordOrigin::parse(&origin).ok_or_else(|| {
                        rusqlite::Error::InvalidColumnType(6, origin, rusqlite::types::Type::Text)
                    })?,
                    kind: EventKindName::parse(&kind).ok_or_else(|| {
                        rusqlite::Error::InvalidColumnType(4, kind, rusqlite::types::Type::Text)
                    })?,
                    params: serde_json::from_str(&params).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            5,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                })
            },
        )?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}
