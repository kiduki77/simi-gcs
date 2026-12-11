//! `/api/platform/v1/inbox`: every user's notices, derived from `gcs_events` at read time, with
//! per-user read marks in `inbox` (spec PLT-38, PLT-39). New notices go out on the app stream
//! already decided for the connection's user: toast or not, sound or not.
#![expect(
    dead_code,
    reason = "G3-08 acceptance-test scaffolding; the implementation wires the inbox and removes this"
)]

use std::collections::VecDeque;

use accounts::{Accounts, NoticeKind};
use axum::Json;
use axum::extract::ws::Message;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use futures_util::stream::BoxStream;
use ops_records::{RecordOrigin, Recorder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_store::{Store, StoreError};
use tokio::sync::watch;
use utoipa::{IntoParams, ToSchema};

#[cfg(test)]
mod tests;

/// The `inbox` read-mark table.
pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("platform_inbox", ["0003_inbox"]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Critical,
    Warning,
    Info,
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

/// The newest published notices, each under its sequence. `next_seq` is the sequence the next
/// notice gets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NoticeBook {
    pub next_seq: u64,
    pub recent: VecDeque<(u64, NoticeView)>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct InboxQuery {
    /// Only notices older than this id.
    before: Option<i64>,
    /// 1 to 200. Default 50.
    limit: Option<u32>,
}

/// The inbox: its routes, the poll that publishes new notices, and the signup forwarder.
#[derive(Clone)]
pub struct Inbox {
    store: Store,
    accounts: Accounts,
}

impl Inbox {
    /// Starts the poll cursor at the newest recorded event and starts forwarding each signup
    /// request to `recorder`. Polls only when asked; see [`Inbox::spawn_poller`].
    pub async fn open(
        _store: Store,
        _accounts: Accounts,
        _recorder: Recorder,
    ) -> Result<Inbox, StoreError> {
        todo!("G3-08")
    }

    /// Polls every `FRAME_EVERY` while the inbox lives.
    pub fn spawn_poller(&self) {
        todo!("G3-08")
    }

    /// One poll now: publishes every notice recorded since the last poll.
    pub async fn poll(&self) {
        todo!("G3-08")
    }

    /// The published notices.
    pub fn notices(&self) -> watch::Receiver<NoticeBook> {
        todo!("G3-08")
    }

    /// The id of the last signup request handed to the recorder. `None` before the first.
    pub fn signups_forwarded(&self) -> watch::Receiver<Option<i64>> {
        todo!("G3-08")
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
}

/// The caller's notices of the last 7 days, newest first.
#[utoipa::path(get, path = "/inbox", params(InboxQuery), responses(
    (status = 200, body = InboxPage),
    (status = 503, description = "`store_unavailable`"),
))]
async fn get_inbox(
    State(_inbox): State<Inbox>,
    _actor: Actor,
    Query(_query): Query<InboxQuery>,
) -> Result<Json<InboxPage>, ApiError> {
    todo!("G3-08")
}

/// Marks one of the caller's notices read. Marking it again keeps the first time.
#[utoipa::path(post, path = "/inbox/{id}/read", params(("id" = i64, Path)), responses(
    (status = 204),
    (status = 404, description = "`notice_not_found`: no notice by that id for the caller"),
    (status = 503, description = "`store_unavailable`"),
))]
async fn read_notice(
    State(_inbox): State<Inbox>,
    _actor: Actor,
    Path(_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    todo!("G3-08")
}

/// Each notice published from this connection's cursor on that the user may see and has the
/// kind's `inbox` or `toast` on, as one `platform` `notice` frame each. The cursor starts at the
/// book's `next_seq` when the connection opens. A connection whose next notice already left the
/// book is closed with `CLOSE_RESYNC`.
pub(crate) fn notice_messages(
    _book: watch::Receiver<NoticeBook>,
    _accounts: Accounts,
    _user_id: i64,
    _role: Role,
) -> BoxStream<'static, Message> {
    todo!("G3-08")
}
