//! `/api/platform/v1/inbox`: every user's notices, derived from `gcs_events` at read time, with
//! per-user read marks in `inbox` (spec PLT-38, PLT-39). New notices go out on the app stream
//! already decided for the connection's user: toast or not, sound or not.
//!
//! A poll every [`FRAME_EVERY`] reads the events recorded past its cursor and publishes their
//! notices into a [`NoticeBook`] under contiguous sequence numbers. The cursor starts at the newest
//! event, so a restart never toasts old events. Each connection reads the book from the sequence
//! it opened at, and is closed with [`CLOSE_RESYNC`] when its next notice already left the book.
//!
//! Preferences decide toasts, sound and the list only. When they cannot be read, every kind the
//! user may see is listed, toasted and sounded.

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use accounts::{
    Accounts, NoticeKind, NoticeKindPreferences, NotificationPreferences, NotificationSound,
};
use axum::Json;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use ops_api::Stamp;
use ops_records::{EventKind, GcsEvent, RecordOrigin, Recorder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, HttpError, Params, Role, RouteSpec,
    Routes,
};
use simi_store::rusqlite::{self, Connection, OptionalExtension as _, Row, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::time::MissedTickBehavior;
use utoipa::{IntoParams, ToSchema};

use crate::assembly::stream::{CLOSE_RESYNC, FRAME_EVERY, GcsStreamMessage, PlatformMessage};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod own_tests;

/// The `inbox` read-mark table.
pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("platform_inbox", ["0005_inbox"]);

/// Notices older than this are neither listed nor counted.
const WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 200;
/// Rows one poll query reads; a poll repeats the query until it reads fewer.
const POLL_ROWS: u32 = 512;
/// Published notices the book keeps. A fleet-wide link loss is tens.
const BOOK: usize = 256;

/// The notice kind of a `gcs_events` row, or `NULL` for an event that is no notice. The list, the
/// count, the read check and the poll all use it.
const NOTICE_KIND: &str = "CASE \
     WHEN kind = 'status_changed' AND json_extract(params_json, '$.to') = 'offline' \
     THEN 'link_lost' \
     WHEN kind IN ('geofence_breached', 'signup_requested', 'archive_problems_found', \
     'video_server_restarted') THEN kind \
     WHEN kind IN ('events_dropped', 'messages_dropped') THEN 'records_dropped' \
     END";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Critical,
    Warning,
    Info,
}

/// Each kind's severity and the least role that sees it.
fn catalog(kind: NoticeKind) -> (NoticeSeverity, Role) {
    match kind {
        NoticeKind::LinkLost | NoticeKind::GeofenceBreached => {
            (NoticeSeverity::Critical, Role::Operator)
        }
        NoticeKind::SignupRequested => (NoticeSeverity::Info, Role::Admin),
        NoticeKind::ArchiveProblemsFound
        | NoticeKind::VideoServerRestarted
        | NoticeKind::RecordsDropped => (NoticeSeverity::Warning, Role::Admin),
    }
}

fn visible(kind: NoticeKind, role: Role) -> bool {
    role >= catalog(kind).1
}

/// What unreadable preferences become: every kind listed and toasted, every sound on.
fn over_notify() -> NotificationPreferences {
    NotificationPreferences {
        kinds: NoticeKindPreferences::default(),
        sound: NotificationSound {
            critical: true,
            warning: true,
        },
    }
}

/// One notice, built from one recorded event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct NoticeView {
    /// The event's id in `gcs_events`.
    pub id: i64,
    /// Unix milliseconds.
    pub at_wall: i64,
    pub kind: NoticeKind,
    pub severity: NoticeSeverity,
    /// `null` for a GCS notice.
    #[schema(required = true)]
    pub sysid: Option<u8>,
    pub origin: RecordOrigin,
    /// The event's params. `records_dropped` adds `dropped`, `events` or `messages`.
    #[schema(value_type = Object)]
    pub params: Value,
    /// Unix milliseconds. `null` while unread.
    #[schema(required = true)]
    pub read_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct InboxPage {
    /// Newest first.
    pub notices: Vec<NoticeView>,
    /// Unread notices of the listed kinds in the window, on every page.
    pub unread: u32,
    /// Pass as `before` for the next older page. `null` on the last page.
    #[schema(required = true)]
    pub next_before: Option<i64>,
}

/// A new notice on the app stream, decided for the connection's user.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NoticeFrame {
    pub notice: NoticeView,
    /// Show it as a toast.
    pub toast: bool,
    /// Play the sound. Never without a toast, never for `info`.
    pub sound: bool,
}

/// The newest published notices, each under its sequence. `next_seq` is the sequence the next
/// notice gets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NoticeBook {
    pub next_seq: u64,
    pub recent: VecDeque<(u64, NoticeView)>,
}

impl NoticeBook {
    fn publish(&mut self, notices: Vec<NoticeView>) {
        for notice in notices {
            self.recent.push_back((self.next_seq, notice));
            self.next_seq += 1;
        }
        while self.recent.len() > BOOK {
            self.recent.pop_front();
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct InboxQuery {
    /// Only notices older than this id.
    before: Option<i64>,
    /// 1 to 200. Default 50.
    limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboxError {
    NoticeNotFound,
    StoreUnavailable,
}

impl DomainError for InboxError {
    fn code(&self) -> &'static str {
        match self {
            InboxError::NoticeNotFound => "notice_not_found",
            InboxError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            InboxError::NoticeNotFound => StatusCode::NOT_FOUND,
            InboxError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        Params::new()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl From<StoreError> for InboxError {
    fn from(error: StoreError) -> InboxError {
        tracing::error!(%error, "inbox store access failed");
        InboxError::StoreUnavailable
    }
}

impl From<rusqlite::Error> for InboxError {
    fn from(error: rusqlite::Error) -> InboxError {
        InboxError::from(StoreError::from(error))
    }
}

/// The inbox: its routes, the poll that publishes new notices, and the signup forwarder.
#[derive(Clone)]
pub struct Inbox {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    accounts: Accounts,
    /// The newest event id the poll has read past.
    cursor: Mutex<i64>,
    book: watch::Sender<NoticeBook>,
    #[cfg(test)]
    forwarded: watch::Sender<Option<i64>>,
}

impl Inbox {
    /// Starts the poll cursor at the newest recorded event and starts forwarding each signup
    /// request to `recorder`. Polls only when asked; see [`Inbox::spawn_poller`].
    pub async fn open(
        store: Store,
        accounts: Accounts,
        recorder: Recorder,
    ) -> Result<Inbox, StoreError> {
        let cursor = store
            .read(|conn| {
                Ok::<i64, StoreError>(conn.query_row(
                    "SELECT COALESCE(MAX(id), 0) FROM gcs_events",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await?;
        let forwarded = watch::Sender::new(None);
        tokio::spawn(forward_signups(
            accounts.signups(),
            recorder,
            forwarded.clone(),
        ));
        Ok(Inbox {
            inner: Arc::new(Inner {
                store,
                accounts,
                cursor: Mutex::new(cursor),
                book: watch::Sender::new(NoticeBook::default()),
                #[cfg(test)]
                forwarded,
            }),
        })
    }

    /// Polls every `FRAME_EVERY` while the inbox lives.
    pub fn spawn_poller(&self) {
        let inner: Weak<Inner> = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(FRAME_EVERY);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                Inbox { inner }.poll().await;
            }
        });
    }

    /// One poll now: publishes every notice recorded since the last poll.
    pub async fn poll(&self) {
        let mut cursor = self.inner.cursor.lock().await;
        loop {
            let after = *cursor;
            let read = self
                .inner
                .store
                .read(move |conn| recorded_since(conn, after))
                .await;
            let (notices, through) = match read {
                Ok(read) => read,
                Err(error) => {
                    tracing::warn!(%error, "inbox poll failed, retrying next tick");
                    return;
                }
            };
            *cursor = through;
            let more = notices.len() == POLL_ROWS as usize;
            if !notices.is_empty() {
                self.inner.book.send_modify(|book| book.publish(notices));
            }
            if !more {
                return;
            }
        }
    }

    /// The published notices.
    pub fn notices(&self) -> watch::Receiver<NoticeBook> {
        self.inner.book.subscribe()
    }

    /// The id of the last signup request handed to the recorder. `None` before the first.
    #[cfg(test)]
    pub fn signups_forwarded(&self) -> watch::Receiver<Option<i64>> {
        self.inner.forwarded.subscribe()
    }

    /// `GET /inbox` and `POST /inbox/{id}/read`, to nest under `/api/platform/v1`.
    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(
                simi_http::handler!(get_inbox),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Read,
                },
            )
            .route(
                simi_http::handler!(read_notice),
                RouteSpec {
                    auth: Auth::Session(Role::Operator),
                    audit: Audit::NotAudited("a user's own read mark"),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }

    /// The user's preferences, or [`over_notify`] when they cannot be read.
    async fn preferences(&self, user_id: i64) -> NotificationPreferences {
        preferences_of(&self.inner.accounts, user_id).await
    }
}

async fn preferences_of(accounts: &Accounts, user_id: i64) -> NotificationPreferences {
    match accounts.notification_preferences(user_id).await {
        Ok(prefs) => prefs,
        Err(error) => {
            tracing::warn!(
                ?error,
                user = user_id,
                "notification preferences unreadable, notifying everything"
            );
            over_notify()
        }
    }
}

/// Hands each signup request to the recorder as a `signup_requested` event, until accounts stop.
async fn forward_signups(
    mut signups: broadcast::Receiver<accounts::SignupNotice>,
    recorder: Recorder,
    forwarded: watch::Sender<Option<i64>>,
) {
    loop {
        match signups.recv().await {
            Ok(notice) => {
                recorder.record(GcsEvent {
                    at: Stamp::now(),
                    sysid: None,
                    origin: RecordOrigin::Real,
                    kind: EventKind::SignupRequested {
                        request_id: notice.request_id,
                    },
                });
                forwarded.send_replace(Some(notice.request_id));
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => recorder.missed(missed),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The caller as a user. The gate admits only users on these routes.
fn user_of(actor: &Actor) -> Result<(i64, Role), ApiError> {
    match actor {
        Actor::User { id, role, .. } => Ok((*id, *role)),
        Actor::Service { .. } => Err(HttpError::Forbidden.into()),
    }
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// The kinds `role` may see whose inbox switch is on, as a JSON array for `json_each`.
fn listed_kinds(role: Role, prefs: &NotificationPreferences) -> String {
    let kinds: Vec<NoticeKind> = NoticeKind::ALL
        .into_iter()
        .filter(|kind| visible(*kind, role) && prefs.kinds.of(*kind).inbox)
        .collect();
    serde_json::to_string(&kinds).expect("notice kinds serialize")
}

fn conversion(index: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}

/// A row of `id, at_wall, sysid, origin, kind, params_json, notice, read_at`.
fn notice_of(row: &Row<'_>) -> rusqlite::Result<NoticeView> {
    let origin: String = row.get(3)?;
    let event: String = row.get(4)?;
    let params: String = row.get(5)?;
    let notice: String = row.get(6)?;
    let kind: NoticeKind =
        serde_json::from_value(Value::String(notice)).map_err(|error| conversion(6, error))?;
    let mut params: Value = serde_json::from_str(&params).map_err(|error| conversion(5, error))?;
    if kind == NoticeKind::RecordsDropped
        && let Value::Object(params) = &mut params
    {
        let dropped = if event == "events_dropped" {
            "events"
        } else {
            "messages"
        };
        params.insert("dropped".to_owned(), dropped.into());
    }
    Ok(NoticeView {
        id: row.get(0)?,
        at_wall: row.get(1)?,
        kind,
        severity: catalog(kind).0,
        sysid: row.get(2)?,
        origin: serde_json::from_value(Value::String(origin))
            .map_err(|error| conversion(3, error))?,
        params,
        read_at: row.get(7)?,
    })
}

/// The notices recorded after `after`, oldest first, at most [`POLL_ROWS`], and the event id the
/// cursor moves to.
fn recorded_since(conn: &Connection, after: i64) -> Result<(Vec<NoticeView>, i64), StoreError> {
    let newest: i64 = conn.query_row(
        "SELECT COALESCE(MAX(id), ?1) FROM gcs_events",
        [after],
        |row| row.get(0),
    )?;
    let mut statement = conn.prepare_cached(&format!(
        "SELECT id, at_wall, sysid, origin, kind, params_json, notice, NULL FROM \
         (SELECT *, {NOTICE_KIND} AS notice FROM gcs_events WHERE id > ?1 AND id <= ?2) \
         WHERE notice IS NOT NULL ORDER BY id LIMIT ?3"
    ))?;
    let notices: Vec<NoticeView> = statement
        .query_map(params![after, newest, POLL_ROWS], notice_of)?
        .collect::<Result<_, _>>()?;
    let through = match notices.last() {
        Some(last) if notices.len() == POLL_ROWS as usize => last.id,
        _ => newest,
    };
    Ok((notices, through))
}

/// One page of the user's listed notices and the unread count of the whole window.
fn page(
    conn: &Connection,
    user_id: i64,
    kinds: &str,
    since: i64,
    before: Option<i64>,
    limit: u32,
) -> Result<InboxPage, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT n.id, n.at_wall, n.sysid, n.origin, n.kind, n.params_json, n.notice, i.read_at \
         FROM (SELECT *, {NOTICE_KIND} AS notice FROM gcs_events \
         WHERE at_wall >= ?1 AND (?2 IS NULL OR id < ?2)) n \
         LEFT JOIN inbox i ON i.event_id = n.id AND i.user_id = ?3 \
         WHERE n.notice IN (SELECT value FROM json_each(?4)) ORDER BY n.id DESC LIMIT ?5"
    ))?;
    let notices: Vec<NoticeView> = statement
        .query_map(params![since, before, user_id, kinds, limit], notice_of)?
        .collect::<Result<_, _>>()?;
    let unread: u32 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM (SELECT id, {NOTICE_KIND} AS notice FROM gcs_events \
             WHERE at_wall >= ?1) n \
             WHERE n.notice IN (SELECT value FROM json_each(?2)) \
             AND NOT EXISTS (SELECT 1 FROM inbox i WHERE i.user_id = ?3 AND i.event_id = n.id)"
        ),
        params![since, kinds, user_id],
        |row| row.get(0),
    )?;
    let next_before = match notices.last() {
        Some(last) if notices.len() == limit as usize => Some(last.id),
        _ => None,
    };
    Ok(InboxPage {
        notices,
        unread,
        next_before,
    })
}

/// The caller's notices of the last 7 days, newest first.
#[utoipa::path(get, path = "/inbox", params(InboxQuery), responses(
    (status = 200, body = InboxPage),
    (status = 503, description = "`store_unavailable`"),
))]
async fn get_inbox(
    State(inbox): State<Inbox>,
    actor: Actor,
    Query(query): Query<InboxQuery>,
) -> Result<Json<InboxPage>, ApiError> {
    let (user_id, role) = user_of(&actor)?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let kinds = listed_kinds(role, &inbox.preferences(user_id).await);
    let since = unix_ms(SystemTime::now().checked_sub(WINDOW).unwrap_or(UNIX_EPOCH));
    let before = query.before;
    let page = inbox
        .inner
        .store
        .read(move |conn| page(conn, user_id, &kinds, since, before, limit))
        .await
        .map_err(InboxError::from)?;
    Ok(Json(page))
}

/// Marks one of the caller's notices read. Marking it again keeps the first time.
#[utoipa::path(post, path = "/inbox/{id}/read", params(("id" = i64, Path)), responses(
    (status = 204),
    (status = 404, description = "`notice_not_found`: no notice by that id for the caller"),
    (status = 503, description = "`store_unavailable`"),
))]
async fn read_notice(
    State(inbox): State<Inbox>,
    actor: Actor,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let (user_id, role) = user_of(&actor)?;
    let read_at = unix_ms(SystemTime::now());
    inbox
        .inner
        .store
        .write(Durability::Normal, move |tx| {
            let notice: Option<Option<String>> = tx
                .query_row(
                    &format!("SELECT {NOTICE_KIND} FROM gcs_events WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            let kind = notice.flatten().and_then(|notice| {
                serde_json::from_value::<NoticeKind>(Value::String(notice)).ok()
            });
            if !kind.is_some_and(|kind| visible(kind, role)) {
                return Err(InboxError::NoticeNotFound);
            }
            tx.execute(
                "INSERT INTO inbox (user_id, event_id, read_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (user_id, event_id) DO NOTHING",
                params![user_id, id, read_at],
            )?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The frame for `notice` under `prefs`, or none when the kind's inbox and toast are both off.
fn frame(notice: NoticeView, prefs: &NotificationPreferences) -> Option<Message> {
    let switches = prefs.kinds.of(notice.kind);
    if !switches.inbox && !switches.toast {
        return None;
    }
    let sounds = match notice.severity {
        NoticeSeverity::Critical => prefs.sound.critical,
        NoticeSeverity::Warning => prefs.sound.warning,
        NoticeSeverity::Info => false,
    };
    let message = GcsStreamMessage::Platform(PlatformMessage::Notice(NoticeFrame {
        toast: switches.toast,
        sound: switches.toast && sounds,
        notice,
    }));
    let text = serde_json::to_string(&message).expect("a notice frame serializes");
    Some(Message::Text(text.into()))
}

/// Each notice published from this connection's cursor on that the user may see and has the
/// kind's `inbox` or `toast` on, as one `platform` `notice` frame each. The cursor starts at the
/// book's `next_seq` when the connection opens. A connection whose next notice already left the
/// book is closed with `CLOSE_RESYNC`.
pub(crate) fn notice_messages(
    book: watch::Receiver<NoticeBook>,
    accounts: Accounts,
    user_id: i64,
    role: Role,
) -> BoxStream<'static, Message> {
    let cursor = book.borrow().next_seq;
    let batches = stream::unfold(Some((book, cursor)), move |state| {
        let accounts = accounts.clone();
        async move {
            let (mut book, mut cursor) = state?;
            loop {
                book.changed().await.ok()?;
                let fresh: Vec<NoticeView> = {
                    let book = book.borrow_and_update();
                    let missed = book.next_seq > cursor
                        && book.recent.front().is_none_or(|(seq, _)| *seq > cursor);
                    if missed {
                        let close = Message::Close(Some(CloseFrame {
                            code: CLOSE_RESYNC,
                            reason: Utf8Bytes::from_static("resync"),
                        }));
                        return Some((stream::iter(vec![close]), None));
                    }
                    let fresh = book
                        .recent
                        .iter()
                        .filter(|(seq, notice)| *seq >= cursor && visible(notice.kind, role))
                        .map(|(_, notice)| notice.clone())
                        .collect();
                    cursor = book.next_seq;
                    fresh
                };
                if fresh.is_empty() {
                    continue;
                }
                let prefs = preferences_of(&accounts, user_id).await;
                let batch: Vec<Message> = fresh
                    .into_iter()
                    .filter_map(|notice| frame(notice, &prefs))
                    .collect();
                return Some((stream::iter(batch), Some((book, cursor))));
            }
        }
    });
    batches.flatten().boxed()
}
