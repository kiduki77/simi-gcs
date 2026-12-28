//! Reading the audit log (spec PLT-25): filter by time, actor and kind, page newest first, and
//! download as CSV. A vehicle's history (FLT-37) is the same pages filtered to the rows whose
//! params name that vehicle, whichever domain wrote them: as `sysid` for a change to one
//! vehicle (a path parameter's digits or a number), or in `sysids` for a change to several.
//!
//! A sysid outlives the vehicles registered under it. A vehicle's history is the rows since the
//! newest registry delete of its sysid (`fleet.registry.delete`), so a vehicle registered again
//! under a deleted vehicle's number starts with an empty history. The delete's own row ends the
//! old vehicle's history, which stays readable by naming that row.
//!
//! Pages use a keyset cursor on the row id, which only grows. A row written while an admin pages
//! has a larger id than every row already shown, so it never pushes a row onto the next page
//! twice or off it. The CSV export walks the same keyset in chunks and streams them, so a large
//! range never sits in memory, and it stops at the newest row that existed when it began.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use simi_store::rusqlite::{self, Connection, OptionalExtension};
use simi_store::{Store, StoreError};
use utoipa::{IntoParams, ToSchema};

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;
const CSV_CHUNK: u32 = 1000;
const MAX_FILTER_LEN: usize = 256;

pub fn routes(store: Store) -> Routes {
    // Forbidden to the assistant: rows name the people who acted.
    Routes::new()
        .route(
            simi_http::handler!(list_audit),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(audit_csv),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(store)
}

/// `GET /vehicles/{sysid}/history`, for the fleet API.
pub fn vehicle_history_routes(store: Store) -> Routes {
    // Operators see a vehicle's history; still not the assistant, since rows name people.
    Routes::new()
        .route(
            simi_http::handler!(vehicle_history),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(store)
}

/// Filters for the audit page. Every filter is optional and they combine with AND.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuditPageQuery {
    /// Earliest time, inclusive, RFC 3339 (`2026-12-08T09:00:00+09:00`).
    pub from: Option<String>,
    /// Latest time, exclusive, RFC 3339.
    pub to: Option<String>,
    /// One actor exactly, as rows name it: `user:<name>`, `service:<name>`, `local`.
    pub actor: Option<String>,
    /// A kind, or a dotted prefix of kinds: `ops.link` matches `ops.link.add`.
    pub kind: Option<String>,
    /// The `next_cursor` of the previous page.
    pub cursor: Option<String>,
    /// Rows per page, 1 to 500. Default 100.
    pub limit: Option<u32>,
}

/// Filters for one vehicle's history: the page filters without the actor.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct HistoryPageQuery {
    /// Earliest time, inclusive, RFC 3339.
    pub from: Option<String>,
    /// Latest time, exclusive, RFC 3339.
    pub to: Option<String>,
    /// A kind, or a dotted prefix of kinds: `fleet.payload` matches mounts and unmounts.
    pub kind: Option<String>,
    /// The `deletion` a registry delete of this sysid answered. Reads the history of the
    /// vehicle that delete removed, ending with the delete, instead of the current vehicle's.
    pub deletion: Option<i64>,
    /// The `next_cursor` of the previous page.
    pub cursor: Option<String>,
    /// Rows per page, 1 to 500. Default 100.
    pub limit: Option<u32>,
}

/// Filters for the CSV download: the page filters without paging.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuditCsvQuery {
    /// Earliest time, inclusive, RFC 3339.
    pub from: Option<String>,
    /// Latest time, exclusive, RFC 3339.
    pub to: Option<String>,
    /// One actor exactly.
    pub actor: Option<String>,
    /// A kind, or a dotted prefix of kinds.
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditResult {
    Accepted,
    Rejected,
    /// Nobody knows whether the change took effect: the process stopped, the client went away,
    /// or the handler panicked while it ran.
    ResultUnknown,
}

impl AuditResult {
    fn parse(column: &str) -> Option<AuditResult> {
        match column {
            "accepted" => Some(AuditResult::Accepted),
            "rejected" => Some(AuditResult::Rejected),
            "result_unknown" => Some(AuditResult::ResultUnknown),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            AuditResult::Accepted => "accepted",
            AuditResult::Rejected => "rejected",
            AuditResult::ResultUnknown => "result_unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AuditEvent {
    pub id: i64,
    /// UTC, `2026-12-08T00:00:00.000Z`.
    pub at: String,
    pub actor: String,
    pub kind: String,
    /// The request path.
    pub target: String,
    pub result: AuditResult,
    /// Path parameters, and a flight command's body. Never a password, token or settings body.
    #[schema(value_type = Object)]
    pub params: Value,
}

/// Newest first. `next_cursor` is absent on the last page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AuditPage {
    pub events: Vec<AuditEvent>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuditError {
    /// `field` names the query parameter.
    InvalidQuery {
        field: &'static str,
    },
    /// Not a vehicle's sysid, 1..=250.
    InvalidSysid,
    StoreUnavailable,
}

impl DomainError for AuditError {
    fn code(&self) -> &'static str {
        match self {
            AuditError::InvalidQuery { .. } => "invalid_audit_query",
            AuditError::InvalidSysid => "invalid_sysid",
            AuditError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            AuditError::InvalidQuery { .. } => StatusCode::BAD_REQUEST,
            AuditError::InvalidSysid => StatusCode::UNPROCESSABLE_ENTITY,
            AuditError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let AuditError::InvalidQuery { field } = self {
            params.insert("field".into(), (*field).into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &["audit_events_list_audit_events_storage_unavailable"]
    }
}

impl From<StoreError> for AuditError {
    fn from(error: StoreError) -> AuditError {
        tracing::error!(%error, "audit log read failed");
        AuditError::StoreUnavailable
    }
}

impl From<rusqlite::Error> for AuditError {
    fn from(error: rusqlite::Error) -> AuditError {
        AuditError::from(StoreError::from(error))
    }
}

/// A validated filter. Times are still as the admin wrote them; SQLite normalizes them to the
/// `at` column's form inside the read.
#[derive(Debug, Clone, Default)]
struct Filter {
    from: Option<String>,
    to: Option<String>,
    actor: Option<String>,
    kind: Option<String>,
    /// Only rows of one vehicle's history.
    vehicle: Option<VehicleLife>,
}

/// One vehicle among those registered under a sysid over time.
#[derive(Debug, Clone, Copy)]
struct VehicleLife {
    sysid: u8,
    /// The registry delete's audit row that ended it. `None` for the vehicle registered now.
    deletion: Option<i64>,
}

impl Filter {
    fn parse(
        from: Option<String>,
        to: Option<String>,
        actor: Option<String>,
        kind: Option<String>,
    ) -> Result<Filter, AuditError> {
        let invalid = |field| AuditError::InvalidQuery { field };
        if from.as_deref().is_some_and(|time| !is_rfc3339(time)) {
            return Err(invalid("from"));
        }
        if to.as_deref().is_some_and(|time| !is_rfc3339(time)) {
            return Err(invalid("to"));
        }
        if actor
            .as_deref()
            .is_some_and(|actor| actor.is_empty() || actor.len() > MAX_FILTER_LEN)
        {
            return Err(invalid("actor"));
        }
        if kind.as_deref().is_some_and(|kind| !is_kind(kind)) {
            return Err(invalid("kind"));
        }
        Ok(Filter {
            from,
            to,
            actor,
            kind,
            vehicle: None,
        })
    }
}

/// The shape of `YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`. Whether the date exists is SQLite's call.
fn is_rfc3339(time: &str) -> bool {
    let bytes = time.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    let shaped = digits(0..4)
        && bytes.get(4) == Some(&b'-')
        && digits(5..7)
        && bytes.get(7) == Some(&b'-')
        && digits(8..10)
        && bytes.get(10) == Some(&b'T')
        && digits(11..13)
        && bytes.get(13) == Some(&b':')
        && digits(14..16)
        && bytes.get(16) == Some(&b':')
        && digits(17..19);
    if !shaped {
        return false;
    }
    let mut rest = &time[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let end = fraction
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(fraction.len());
        if end == 0 {
            return false;
        }
        rest = &fraction[end..];
    }
    match rest.as_bytes() {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            [h1, h2, m1, m2].iter().all(|digit| digit.is_ascii_digit())
        }
        _ => false,
    }
}

/// Lowercase words joined by `.` or `_`, as every audit kind is.
fn is_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= MAX_FILTER_LEN
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn parse_cursor(cursor: Option<&str>) -> Result<Option<i64>, AuditError> {
    cursor
        .map(|cursor| {
            cursor
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0 && cursor.bytes().all(|b| b.is_ascii_digit()))
                .ok_or(AuditError::InvalidQuery { field: "cursor" })
        })
        .transpose()
}

/// Up to `limit` rows matching `filter` with an id below `before`, newest first.
fn read_rows(
    conn: &Connection,
    filter: &Filter,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<AuditEvent>, AuditError> {
    let from = normalize(conn, filter.from.as_deref(), "from")?;
    let to = normalize(conn, filter.to.as_deref(), "to")?;
    let deleted = fleet_registry::VEHICLE_DELETE.name();
    if let Some(VehicleLife {
        sysid,
        deletion: Some(deletion),
    }) = filter.vehicle
    {
        let found = conn
            .query_row(
                "SELECT 1 FROM audit_events WHERE id = ?1 AND kind = ?2
                   AND json_extract(params_json, '$.sysid') = ?3",
                (deletion, deleted, sysid),
                |_| Ok(()),
            )
            .optional()?;
        if found.is_none() {
            return Err(AuditError::InvalidQuery { field: "deletion" });
        }
    }
    let mut statement = conn.prepare_cached(
        "SELECT id, at, actor, kind, target, result, params_json FROM audit_events
         WHERE (?1 IS NULL OR at >= ?1)
           AND (?2 IS NULL OR at < ?2)
           AND (?3 IS NULL OR actor = ?3)
           AND (?4 IS NULL OR kind = ?4 OR substr(kind, 1, length(?4) + 1) = ?4 || '.')
           AND (?5 IS NULL OR id < ?5)
           AND (?7 IS NULL
                OR ((json_extract(params_json, '$.sysid') IN (?7, CAST(?7 AS TEXT))
                     OR EXISTS (SELECT 1 FROM json_each(params_json, '$.sysids') WHERE value = ?7))
                    AND id > coalesce((SELECT max(d.id) FROM audit_events d
                                       WHERE d.kind = ?9
                                         AND json_extract(d.params_json, '$.sysid') = ?7
                                         AND (?8 IS NULL OR d.id < ?8)), 0)
                    AND (?8 IS NULL OR id <= ?8)))
         ORDER BY id DESC
         LIMIT ?6",
    )?;
    let rows = statement.query_map(
        (
            from,
            to,
            filter.actor.as_deref(),
            filter.kind.as_deref(),
            before,
            limit,
            filter.vehicle.map(|vehicle| vehicle.sysid),
            filter.vehicle.and_then(|vehicle| vehicle.deletion),
            deleted,
        ),
        |row| {
            let result: String = row.get(5)?;
            let params: String = row.get(6)?;
            Ok(AuditEvent {
                id: row.get(0)?,
                at: row.get(1)?,
                actor: row.get(2)?,
                kind: row.get(3)?,
                target: row.get(4)?,
                result: AuditResult::parse(&result).unwrap_or(AuditResult::ResultUnknown),
                params: serde_json::from_str(&params).unwrap_or(Value::Null),
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// `time` in the `at` column's form, UTC with milliseconds, or the field's error when no such
/// time exists (month 13).
fn normalize(
    conn: &Connection,
    time: Option<&str>,
    field: &'static str,
) -> Result<Option<String>, AuditError> {
    let Some(time) = time else {
        return Ok(None);
    };
    let normalized: Option<String> = conn
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1)", [time], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();
    normalized
        .map(Some)
        .ok_or(AuditError::InvalidQuery { field })
}

#[utoipa::path(
    get,
    path = "/audit",
    params(AuditPageQuery),
    responses((status = 200, body = AuditPage)),
)]
async fn list_audit(
    State(store): State<Store>,
    Query(query): Query<AuditPageQuery>,
) -> Result<Json<AuditPage>, ApiError> {
    let filter = Filter::parse(query.from, query.to, query.actor, query.kind)?;
    page(store, filter, query.cursor, query.limit).await
}

/// Everything audited about one vehicle, newest first: registration, design, mounts, and any
/// other change whose row names the vehicle in `sysid` or `sysids`. Rows from before the newest
/// registry delete of the sysid belong to the deleted vehicle; `deletion` reads those.
#[utoipa::path(
    get,
    path = "/vehicles/{sysid}/history",
    params(("sysid" = u8, Path), HistoryPageQuery),
    responses((status = 200, body = AuditPage)),
)]
async fn vehicle_history(
    State(store): State<Store>,
    Path(sysid): Path<u8>,
    Query(query): Query<HistoryPageQuery>,
) -> Result<Json<AuditPage>, ApiError> {
    if ops_api::Sysid::new(sysid).is_none() {
        return Err(AuditError::InvalidSysid.into());
    }
    if query.deletion.is_some_and(|id| id <= 0) {
        return Err(AuditError::InvalidQuery { field: "deletion" }.into());
    }
    let filter = Filter {
        vehicle: Some(VehicleLife {
            sysid,
            deletion: query.deletion,
        }),
        ..Filter::parse(query.from, query.to, None, query.kind)?
    };
    page(store, filter, query.cursor, query.limit).await
}

async fn page(
    store: Store,
    filter: Filter,
    cursor: Option<String>,
    limit: Option<u32>,
) -> Result<Json<AuditPage>, ApiError> {
    let before = parse_cursor(cursor.as_deref())?;
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(AuditError::InvalidQuery { field: "limit" }.into());
    }
    // One row past the page says whether another page follows.
    let mut events = store
        .read(move |conn| read_rows(conn, &filter, before, limit + 1))
        .await?;
    let next_cursor = if events.len() > limit as usize {
        events.truncate(limit as usize);
        events.last().map(|event| event.id.to_string())
    } else {
        None
    };
    Ok(Json(AuditPage {
        events,
        next_cursor,
    }))
}

/// Every row matching the filters, newest first, as CSV for a spreadsheet: UTF-8 with a byte
/// order mark, every cell quoted, and a cell that a spreadsheet would run as a formula prefixed
/// with `'`.
#[utoipa::path(
    get,
    path = "/audit.csv",
    params(AuditCsvQuery),
    responses((status = 200, content_type = "text/csv", body = String)),
)]
async fn audit_csv(
    State(store): State<Store>,
    Query(query): Query<AuditCsvQuery>,
) -> Result<Response, ApiError> {
    let filter = Filter::parse(query.from, query.to, query.actor, query.kind)?;
    // The first chunk is read before answering, so a bad filter or a down store is an error
    // response and not a truncated file.
    let first = {
        let filter = filter.clone();
        store
            .read(move |conn| read_rows(conn, &filter, None, CSV_CHUNK))
            .await?
    };
    let mut head = String::from("\u{feff}");
    push_record(
        &mut head,
        &["id", "at", "actor", "kind", "target", "result", "params"],
    );
    let chunks = futures_util::stream::unfold(Chunks::First { head, rows: first }, move |state| {
        next_chunk(store.clone(), filter.clone(), state)
    });
    let mut response = Body::from_stream(chunks).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"simi-audit.csv\""),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

enum Chunks {
    First { head: String, rows: Vec<AuditEvent> },
    After(i64),
    Done,
}

async fn next_chunk(
    store: Store,
    filter: Filter,
    state: Chunks,
) -> Option<(Result<Bytes, std::io::Error>, Chunks)> {
    let (mut text, rows) = match state {
        Chunks::Done => return None,
        Chunks::First { head, rows } => (head, rows),
        Chunks::After(before) => {
            let read = store
                .read(move |conn| read_rows(conn, &filter, Some(before), CSV_CHUNK))
                .await;
            match read {
                Ok(rows) => (String::new(), rows),
                Err(_) => {
                    // The response has started; ending it short is all that is left.
                    let error = std::io::Error::other("audit log read failed mid-export");
                    return Some((Err(error), Chunks::Done));
                }
            }
        }
    };
    let next = match rows.last() {
        Some(last) if rows.len() == CSV_CHUNK as usize => Chunks::After(last.id),
        _ => Chunks::Done,
    };
    for row in &rows {
        push_record(
            &mut text,
            &[
                &row.id.to_string(),
                &row.at,
                &row.actor,
                &row.kind,
                &row.target,
                row.result.as_str(),
                &row.params.to_string(),
            ],
        );
    }
    Some((Ok(Bytes::from(text)), next))
}

fn push_record(out: &mut String, cells: &[&str]) {
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_cell(out, cell);
    }
    out.push_str("\r\n");
}

/// One RFC 4180 cell, always quoted, so a comma or line break inside stays inside. A cell a
/// spreadsheet would read as a formula (`=`, `+`, `-`, `@`, tab, carriage return first) gets a
/// leading `'`, which makes it text (OWASP CSV injection).
fn push_cell(out: &mut String, cell: &str) {
    out.push('"');
    if cell.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        out.push('\'');
    }
    for c in cell.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::to_bytes;
    use axum::http::{HeaderMap, Request};
    use serde_json::json;
    use simi_http::{Actor, Api, ApiContext, Authenticator, BoxFuture};
    use simi_store::Durability;
    use tower::ServiceExt;

    use super::*;

    struct Admin;

    impl Authenticator for Admin {
        fn identify<'a>(
            &'a self,
            _: &'a HeaderMap,
        ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
            Box::pin(async {
                Ok(Some(Actor::User {
                    id: 1,
                    username: "admin".into(),
                    role: Role::Admin,
                }))
            })
        }

        fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
            Box::pin(std::future::pending())
        }
    }

    struct World {
        store: Store,
        router: Router,
        _dir: tempfile::TempDir,
    }

    impl World {
        async fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("gcs.db")).unwrap();
            store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
            let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
                .nest("/api/platform/v1", routes(store.clone()))
                .into_parts();
            World {
                store,
                router,
                _dir: dir,
            }
        }

        async fn insert(&self, rows: &[(&str, &str, &str, &str)]) {
            let rows: Vec<(String, String, String, String)> = rows
                .iter()
                .map(|(at, actor, kind, target)| {
                    (
                        (*at).into(),
                        (*actor).into(),
                        (*kind).into(),
                        (*target).into(),
                    )
                })
                .collect();
            self.store
                .write(Durability::Normal, move |tx| {
                    for (at, actor, kind, target) in rows {
                        tx.execute(
                            "INSERT INTO audit_events (at, actor, kind, target, params_json, result)
                             VALUES (?1, ?2, ?3, ?4, '{\"note\":\"=1+1\"}', 'accepted')",
                            (at, actor, kind, target),
                        )?;
                    }
                    Ok::<_, StoreError>(())
                })
                .await
                .unwrap();
        }

        async fn get(&self, uri: &str) -> (StatusCode, HeaderMap, Bytes) {
            let request = Request::get(uri)
                .header(header::HOST, "localhost")
                .body(Body::empty())
                .unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            (
                status,
                headers,
                to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            )
        }

        async fn page(&self, uri: &str) -> AuditPage {
            let (status, _, body) = self.get(uri).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            serde_json::from_slice(&body).unwrap()
        }
    }

    fn ids(page: &AuditPage) -> Vec<i64> {
        page.events.iter().map(|event| event.id).collect()
    }

    #[tokio::test]
    async fn audit_filters_by_time_actor_and_kind() {
        let w = World::new().await;
        w.insert(&[
            (
                "2026-12-08T00:00:00.000Z",
                "user:alice",
                "ops.link.add",
                "/a",
            ),
            (
                "2026-12-08T01:00:00.000Z",
                "user:bob",
                "ops.link.remove",
                "/b",
            ),
            (
                "2026-12-08T02:00:00.000Z",
                "user:alice",
                "ops.linkage",
                "/c",
            ),
            (
                "2026-12-08T03:00:00.000Z",
                "local",
                "accounts.cli_password_reset",
                "/d",
            ),
        ])
        .await;
        let targets = |page: AuditPage| -> Vec<String> {
            page.events.into_iter().map(|event| event.target).collect()
        };
        let base = "/api/platform/v1/audit";
        assert_eq!(
            targets(w.page(base).await),
            ["/d", "/c", "/b", "/a"],
            "newest first"
        );
        assert_eq!(
            targets(w.page(&format!("{base}?actor=user:alice")).await),
            ["/c", "/a"]
        );
        assert_eq!(
            targets(w.page(&format!("{base}?kind=ops.link")).await),
            ["/b", "/a"],
            "a kind prefix matches whole dotted words only"
        );
        assert_eq!(
            targets(w.page(&format!("{base}?kind=ops.link.add")).await),
            ["/a"]
        );
        assert_eq!(
            targets(
                w.page(&format!(
                    "{base}?from=2026-12-08T10:00:00%2B09:00&to=2026-12-08T03:00:00Z"
                ))
                .await
            ),
            ["/c", "/b"],
            "from is inclusive, to exclusive, and an offset converts to UTC"
        );

        for (query, field) in [
            ("from=yesterday", "from"),
            ("to=2026-13-01T00:00:00Z", "to"),
            ("kind=Ops", "kind"),
            ("cursor=-1", "cursor"),
            ("cursor=abc", "cursor"),
            ("limit=0", "limit"),
            ("limit=501", "limit"),
        ] {
            let (status, _, body) = w.get(&format!("{base}?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], "invalid_audit_query", "{query}");
            assert_eq!(body["params"]["field"], field, "{query}");
        }
    }

    #[tokio::test]
    async fn audit_pages_stay_stable_while_rows_are_written() {
        let w = World::new().await;
        let rows: Vec<(String, String)> = (0..5)
            .map(|i| (format!("2026-12-08T00:00:0{i}.000Z"), format!("/{i}")))
            .collect();
        let rows: Vec<(&str, &str, &str, &str)> = rows
            .iter()
            .map(|(at, target)| (at.as_str(), "user:alice", "ops.link.add", target.as_str()))
            .collect();
        w.insert(&rows).await;

        let first = w.page("/api/platform/v1/audit?limit=2").await;
        assert_eq!(ids(&first), [5, 4]);
        w.insert(&[(
            "2026-12-08T00:00:09.000Z",
            "user:bob",
            "ops.link.add",
            "/new",
        )])
        .await;
        let cursor = first.next_cursor.unwrap();
        let second = w
            .page(&format!("/api/platform/v1/audit?limit=2&cursor={cursor}"))
            .await;
        assert_eq!(
            ids(&second),
            [3, 2],
            "a new row shifts nothing onto this page"
        );
        let cursor = second.next_cursor.unwrap();
        let last = w
            .page(&format!("/api/platform/v1/audit?limit=2&cursor={cursor}"))
            .await;
        assert_eq!(ids(&last), [1]);
        assert_eq!(last.next_cursor, None, "the last page says so");
    }

    #[tokio::test]
    async fn audit_csv_escapes() {
        let w = World::new().await;
        w.insert(&[
            (
                "2026-12-08T00:00:00.000Z",
                "user:=HYPERLINK(\"x\")",
                "ops.link.add",
                "/a,b",
            ),
            (
                "2026-12-08T00:00:01.000Z",
                "user:line\nbreak",
                "ops.link.add",
                "+cmd",
            ),
            ("2026-12-08T00:00:02.000Z", "@sum", "ops.link.add", "-2"),
        ])
        .await;
        let (status, headers, body) = w.get("/api/platform/v1/audit.csv").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/csv; charset=utf-8");
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
        let text = String::from_utf8(body.to_vec()).unwrap();
        let text = text
            .strip_prefix('\u{feff}')
            .expect("a byte order mark for spreadsheets");
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(
            lines[0],
            r#""id","at","actor","kind","target","result","params""#
        );
        assert_eq!(
            lines[1],
            r#""3","2026-12-08T00:00:02.000Z","'@sum","ops.link.add","'-2","accepted","{""note"":""=1+1""}""#
        );
        assert_eq!(
            lines[2],
            "\"2\",\"2026-12-08T00:00:01.000Z\",\"user:line\nbreak\",\"ops.link.add\",\"'+cmd\",\"accepted\",\"{\"\"note\"\":\"\"=1+1\"\"}\"",
            "a line break stays inside its quoted cell"
        );
        assert_eq!(
            lines[3],
            r#""1","2026-12-08T00:00:00.000Z","user:=HYPERLINK(""x"")","ops.link.add","/a,b","accepted","{""note"":""=1+1""}""#
        );
        assert_eq!(lines[4], "", "the file ends with a line break");
    }

    struct Fleet {
        store: Store,
        router: Router,
        _dir: tempfile::TempDir,
    }

    impl Fleet {
        async fn new() -> Fleet {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("gcs.db")).unwrap();
            store
                .migrate(&[
                    simi_http::MIGRATIONS,
                    catalog::MIGRATIONS,
                    fleet_registry::MIGRATIONS,
                ])
                .await
                .unwrap();
            let catalog = catalog::Catalog::new(store.clone());
            catalog.seed_shipped().await.unwrap();
            let registry = fleet_registry::Registry::open(store.clone()).await.unwrap();
            let payloads = fleet_registry::Payloads::new(registry.clone(), Arc::new(catalog));
            let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
                .nest("/api/fleet/v1", registry.routes())
                .nest("/api/fleet/v1", payloads.routes())
                .nest("/api/fleet/v1", vehicle_history_routes(store.clone()))
                .into_parts();
            Fleet {
                store,
                router,
                _dir: dir,
            }
        }

        async fn send(&self, method: &str, uri: &str, body: Value) -> Value {
            let request = Request::builder()
                .method(method)
                .uri(format!("/api/fleet/v1{uri}"))
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert!(
                status.is_success(),
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
            serde_json::from_slice(&body).unwrap()
        }

        /// A row as another domain writes it, with `params` as given.
        async fn insert(&self, kind: &'static str, target: &'static str, params: Value) {
            self.store
                .write(Durability::Normal, move |tx| {
                    tx.execute(
                        "INSERT INTO audit_events (actor, kind, target, params_json, result)
                         VALUES ('user:admin', ?1, ?2, ?3, 'accepted')",
                        (kind, target, params.to_string()),
                    )?;
                    Ok::<_, StoreError>(())
                })
                .await
                .unwrap();
        }

        async fn history(&self, sysid: u8, query: &str) -> AuditPage {
            let page = self
                .send(
                    "GET",
                    &format!("/vehicles/{sysid}/history{query}"),
                    Value::Null,
                )
                .await;
            serde_json::from_value(page).unwrap()
        }
    }

    fn kinds(page: &AuditPage) -> Vec<&str> {
        page.events
            .iter()
            .map(|event| event.kind.as_str())
            .collect()
    }

    /// The param write, calibration, team and setting-apply rows are written as their units
    /// will write them: through the gate on a `/vehicles/{sysid}/..` route (the path parameter
    /// as text), in the change's transaction (a number), or for several vehicles at once.
    #[tokio::test]
    async fn history_includes_param_writes() {
        let w = Fleet::new().await;
        w.send("PATCH", "/vehicles/3", json!({ "name": "Alpha" }))
            .await;
        w.send("PATCH", "/vehicles/30", json!({ "name": "Thirty" }))
            .await;
        let camera: Value = w
            .store
            .read(|conn| {
                conn.query_row(
                    "SELECT json_object('id', id, 'revision', revision) FROM catalog_parts
                     WHERE kind = 'camera' ORDER BY id LIMIT 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .map_err(StoreError::from)
            })
            .await
            .map(|text| serde_json::from_str(&text).unwrap())
            .unwrap();
        let unit = w
            .send(
                "POST",
                "/payload-units",
                json!({ "part": camera, "serial": "S1" }),
            )
            .await;
        w.send(
            "POST",
            "/vehicles/3/mounts",
            json!({ "station": "primary", "unit": unit["id"] }),
        )
        .await;
        w.insert(
            "fleet.params.write",
            "/api/fleet/v1/vehicles/3/params",
            json!({ "sysid": "3", "body": { "name": "MPC_XY_VEL_MAX", "value": 8.0 } }),
        )
        .await;
        w.insert(
            "fleet.params.write",
            "/api/fleet/v1/vehicles/30/params",
            json!({ "sysid": "30", "body": { "name": "MPC_XY_VEL_MAX", "value": 9.0 } }),
        )
        .await;
        w.insert(
            "fleet.calibration.finish",
            "/api/fleet/v1/vehicles/3/calibrations/c1",
            json!({ "sysid": 3, "kind": "compass", "result": "accepted" }),
        )
        .await;
        w.insert(
            "fleet.team.update",
            "/api/fleet/v1/teams/t1",
            json!({ "team": "t1", "sysids": [3, 7] }),
        )
        .await;
        w.insert(
            "fleet.config.apply",
            "/api/fleet/v1/vehicles/3/config/apply",
            json!({ "sysid": "3", "plan_digest": "ab" }),
        )
        .await;
        w.insert("ops.link.add", "/api/ops/v1/links/1", json!({ "link": 1 }))
            .await;

        let history = w.history(3, "").await;
        assert_eq!(
            kinds(&history),
            [
                "fleet.config.apply",
                "fleet.team.update",
                "fleet.calibration.finish",
                "fleet.params.write",
                "fleet.payload.mount",
                "fleet.registry.register",
            ],
            "newest first, only rows naming vehicle 3, never 30"
        );
        assert_eq!(history.events[3].params["body"]["value"], 8.0);
        assert_eq!(
            kinds(&w.history(30, "").await),
            ["fleet.params.write", "fleet.registry.register"]
        );
        assert_eq!(
            kinds(&w.history(3, "?kind=fleet.params").await),
            ["fleet.params.write"]
        );

        let first = w.history(3, "?limit=4").await;
        assert_eq!(first.events.len(), 4);
        let cursor = first.next_cursor.unwrap();
        let rest = w.history(3, &format!("?limit=4&cursor={cursor}")).await;
        assert_eq!(
            kinds(&rest),
            ["fleet.payload.mount", "fleet.registry.register"]
        );
        assert_eq!(rest.next_cursor, None);

        let request = Request::get("/api/fleet/v1/vehicles/251/history")
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let response = w.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// A delete row as `DELETE /vehicles/{sysid}` writes it splits the sysid's rows between the
    /// deleted vehicle and the one registered after it.
    #[tokio::test]
    async fn history_after_sysid_reuse() {
        let w = Fleet::new().await;
        w.send("PATCH", "/vehicles/3", json!({ "name": "Alpha" }))
            .await;
        w.insert(
            "fleet.params.write",
            "/api/fleet/v1/vehicles/3/params",
            json!({ "sysid": "3", "body": { "name": "A", "value": 1.0 } }),
        )
        .await;
        let delete = |name: &'static str| {
            w.insert(
                "fleet.registry.delete",
                "/api/fleet/v1/vehicles/3",
                json!({ "sysid": 3, "name": name, "device_id": null, "mounts": [] }),
            )
        };
        let last_id = || async {
            w.store
                .read(|conn| {
                    conn.query_row("SELECT max(id) FROM audit_events", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(StoreError::from)
                })
                .await
                .unwrap()
        };
        delete("Alpha").await;
        let alpha_deleted = last_id().await;
        assert!(
            w.history(3, "").await.events.is_empty(),
            "a deleted vehicle's rows are not the sysid's next vehicle's"
        );

        w.send("PATCH", "/vehicles/3", json!({ "name": "Bravo" }))
            .await;
        w.insert(
            "fleet.team.update",
            "/api/fleet/v1/teams/t1",
            json!({ "team": "t1", "sysids": [3] }),
        )
        .await;
        assert_eq!(
            kinds(&w.history(3, "").await),
            ["fleet.team.update", "fleet.registry.update"],
            "only rows since the last delete"
        );
        let alpha = w.history(3, &format!("?deletion={alpha_deleted}")).await;
        assert_eq!(
            kinds(&alpha),
            [
                "fleet.registry.delete",
                "fleet.params.write",
                "fleet.registry.register"
            ],
            "the deleted vehicle's history reads to its delete"
        );

        delete("Bravo").await;
        let bravo = w
            .history(3, &format!("?deletion={}", last_id().await))
            .await;
        assert_eq!(
            kinds(&bravo),
            [
                "fleet.registry.delete",
                "fleet.team.update",
                "fleet.registry.update"
            ],
            "a later vehicle's history starts after the earlier delete"
        );
        assert_eq!(
            kinds(
                &w.history(3, &format!("?deletion={alpha_deleted}&limit=1"))
                    .await
            ),
            ["fleet.registry.delete"]
        );

        for bad in [format!("{}", alpha_deleted - 1), "0".to_owned()] {
            let request = Request::get(format!("/api/fleet/v1/vehicles/3/history?deletion={bad}"))
                .header(header::HOST, "localhost")
                .body(Body::empty())
                .unwrap();
            let response = w.router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "deletion={bad}");
        }
        let request = Request::get(format!(
            "/api/fleet/v1/vehicles/4/history?deletion={alpha_deleted}"
        ))
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
        let response = w.router.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "another sysid's delete names no vehicle of this one"
        );
    }

    #[tokio::test]
    async fn audit_csv_streams_past_one_chunk_and_honours_filters() {
        let w = World::new().await;
        let count = CSV_CHUNK as usize * 2 + 7;
        let rows: Vec<(&str, &str, &str, &str)> = (0..count)
            .map(|i| {
                let actor = if i % 2 == 0 { "user:alice" } else { "user:bob" };
                ("2026-12-08T00:00:00.000Z", actor, "ops.link.add", "/x")
            })
            .collect();
        w.insert(&rows).await;
        let (status, _, body) = w.get("/api/platform/v1/audit.csv").await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(
            text.matches("\r\n").count(),
            count + 1,
            "every row and the header"
        );

        let (_, _, body) = w.get("/api/platform/v1/audit.csv?actor=user:bob").await;
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(text.matches("\r\n").count(), count / 2 + 1);
        assert!(!text.contains("alice"));

        let (status, _, _) = w.get("/api/platform/v1/audit.csv?from=soon").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
