//! GCS health (spec PLT-26) and metrics (PLT-27). Liveness says the process answers. Readiness
//! says it can do its job: the store reads and writes, the link manager and the fleet run, and
//! the main API listener serves. The installer and the desktop shell read both without logging
//! in. An admin also gets the detail and the Prometheus text.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ops_api::{
    Armed, BlockReason, Blocker, FleetSnapshot, Freshness, LinkControl, LinkPhase, LinkState,
    LinkStatus, VehicleStates,
};
use ops_link::LinkManager;
use serde::Serialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, Authenticator, DomainError, HttpError, Params,
    Role, RouteSpec, Routes,
};
use simi_store::{Durability, Store, StoreError};
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use utoipa::ToSchema;

use super::listener::ListenerState;

/// A store that takes longer than this to answer counts as down.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// 256 bits, 64 hex characters.
const SCRAPE_TOKEN_BYTES: usize = 32;

/// Upper bounds of the request duration histogram, in seconds.
const DURATION_BUCKETS_S: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// What the health routes read. Cheap to clone.
#[derive(Clone)]
pub struct Health(Arc<Inner>);

struct Inner {
    store: Store,
    manager: LinkManager,
    vehicles: Arc<dyn VehicleStates>,
    listener: watch::Receiver<ListenerState>,
    started: Instant,
    http: HttpMetrics,
    authenticator: Arc<dyn Authenticator>,
    scrape_token: Option<ScrapeToken>,
}

impl Health {
    /// `scrape_token` is the bearer token a metrics collector may send instead of an admin
    /// session; `None` admits only admins.
    pub fn new(
        store: Store,
        ops: &super::super::ops::Ops,
        listener: watch::Receiver<ListenerState>,
        authenticator: Arc<dyn Authenticator>,
        scrape_token: Option<ScrapeToken>,
    ) -> Health {
        Health(Arc::new(Inner {
            store,
            manager: ops.manager.clone(),
            vehicles: Arc::clone(&ops.vehicles),
            listener,
            started: Instant::now(),
            http: HttpMetrics::default(),
            authenticator,
            scrape_token,
        }))
    }

    async fn observe(&self) -> Observed {
        let inner = &self.0;
        let store = probe_store(&inner.store).await;
        // Each actor holds the sending half of its watch, so a closed watch is a stopped actor.
        let link_manager = up(inner.manager.vehicle_links().has_changed().is_ok());
        let mut fleet_watch = inner.vehicles.subscribe();
        let fleet = up(fleet_watch.has_changed().is_ok());
        let vehicles = fleet_watch.borrow_and_update().clone();
        Observed {
            store,
            link_manager,
            fleet,
            vehicles,
            links: inner.manager.link_statuses(),
            listener: inner.listener.borrow().clone(),
        }
    }

    /// Times every routed request, labelled by its route template rather than its path, so ids in
    /// paths neither multiply the series nor appear in them.
    pub async fn time_request(
        State(health): State<Health>,
        request: Request,
        next: Next,
    ) -> Response {
        let route = request
            .extensions()
            .get::<MatchedPath>()
            .map_or_else(|| "unmatched".to_owned(), |path| path.as_str().to_owned());
        let method = request.method().as_str().to_owned();
        let started = Instant::now();
        let response = next.run(request).await;
        health
            .0
            .http
            .observe(method, route, response.status(), started.elapsed());
        response
    }
}

fn up(running: bool) -> PartState {
    if running {
        PartState::Up
    } else {
        PartState::Down
    }
}

/// Up only if a read and a write transaction both complete in time. The write commits nothing.
async fn probe_store(store: &Store) -> PartState {
    let read = store.read(|conn| {
        conn.query_row("SELECT 1", [], |_| Ok(()))
            .map_err(StoreError::from)
    });
    let write = store.write(Durability::Normal, |_| Ok::<_, StoreError>(()));
    let probes = async { read.await.and(write.await) };
    match tokio::time::timeout(PROBE_TIMEOUT, probes).await {
        Ok(Ok(())) => PartState::Up,
        Ok(Err(error)) => {
            tracing::warn!(%error, "store probe failed");
            PartState::Down
        }
        Err(_) => {
            tracing::warn!("store probe timed out");
            PartState::Down
        }
    }
}

struct Observed {
    store: PartState,
    link_manager: PartState,
    fleet: PartState,
    vehicles: FleetSnapshot,
    links: Vec<LinkStatus>,
    listener: ListenerState,
}

impl Observed {
    fn ready(&self) -> ReadyState {
        let (listener, hold_vehicles) = match &self.listener {
            ListenerState::Serving => (ListenerView::Serving, 0),
            ListenerState::HoldingForFlight(blockers) => {
                (ListenerView::HoldingForFlight, count(blockers.len()))
            }
            ListenerState::Stopping => (ListenerView::Stopping, 0),
        };
        ReadyState {
            ready: self.store == PartState::Up
                && self.link_manager == PartState::Up
                && self.fleet == PartState::Up
                && listener == ListenerView::Serving,
            store: self.store,
            link_manager: self.link_manager,
            fleet: self.fleet,
            vehicle_actors: count(self.vehicles.len()),
            listener,
            hold_vehicles,
        }
    }

    fn hold_blockers(&self) -> Vec<HoldBlocker> {
        match &self.listener {
            ListenerState::HoldingForFlight(blockers) => {
                blockers.iter().map(HoldBlocker::from).collect()
            }
            ListenerState::Serving | ListenerState::Stopping => Vec::new(),
        }
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListenerView {
    Serving,
    /// Lost, and shutdown waits while a vehicle may be flying (spec appendix B,
    /// `ListenerLostHold`).
    HoldingForFlight,
    /// Lost, and the process is exiting so its service restarts it.
    Stopping,
}

/// What readiness checks. `ready` is true only when every part is up and the listener serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReadyState {
    pub ready: bool,
    /// A read and a write transaction both completed within 2 s.
    pub store: PartState,
    pub link_manager: PartState,
    pub fleet: PartState,
    /// Vehicles the fleet holds an actor for.
    pub vehicle_actors: u32,
    pub listener: ListenerView,
    /// How many vehicles hold the shutdown. 0 unless the listener is `holding_for_flight`.
    pub hold_vehicles: u32,
}

/// Readiness failed. The envelope's `params` carry the [`ReadyState`].
struct NotReady(ReadyState);

impl DomainError for NotReady {
    fn code(&self) -> &'static str {
        "gcs_not_ready"
    }

    fn status(&self) -> StatusCode {
        StatusCode::SERVICE_UNAVAILABLE
    }

    fn params(&self) -> Params {
        match serde_json::to_value(&self.0) {
            Ok(serde_json::Value::Object(params)) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// One vehicle holding the shutdown, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct HoldBlocker {
    pub sysid: u8,
    pub reason: HoldReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

impl From<&Blocker> for HoldBlocker {
    fn from(blocker: &Blocker) -> HoldBlocker {
        HoldBlocker {
            sysid: blocker.sysid.get(),
            reason: match blocker.reason {
                BlockReason::Armed => HoldReason::Armed,
                BlockReason::ArmedUnknown => HoldReason::ArmedUnknown,
                BlockReason::Stale => HoldReason::Stale,
                BlockReason::LinkLost => HoldReason::LinkLost,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HealthLinkPhase {
    Opening,
    Alive,
    Dead,
}

impl From<&LinkPhase> for HealthLinkPhase {
    fn from(phase: &LinkPhase) -> HealthLinkPhase {
        match phase {
            LinkPhase::Opening { .. } => HealthLinkPhase::Opening,
            LinkPhase::Alive { .. } => HealthLinkPhase::Alive,
            LinkPhase::Dead { .. } => HealthLinkPhase::Dead,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct LinkHealth {
    pub id: u32,
    pub phase: HealthLinkPhase,
    /// Vehicles heard on the link.
    pub vehicles: u32,
    pub signed: bool,
}

/// The admin's view: readiness, and what is behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct HealthDetail {
    pub version: String,
    pub uptime_s: u64,
    pub ready: ReadyState,
    /// Size of `gcs.db` without its WAL. Absent when the store is down.
    pub db_bytes: Option<u64>,
    pub links: Vec<LinkHealth>,
    /// The vehicles holding the shutdown, in sysid order.
    pub hold_blockers: Vec<HoldBlocker>,
}

/// The process answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Liveness {
    pub version: String,
}

pub fn routes(health: Health) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(live),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(ready),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(detail),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(metrics),
            RouteSpec {
                // The handler admits an admin session or the scrape token; a collector has no
                // session (spec PLT-27).
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(health)
}

/// Liveness: the process answers. It says nothing about the store.
#[utoipa::path(get, path = "/health/live", responses((status = 200, body = Liveness)))]
async fn live() -> Json<Liveness> {
    Json(Liveness {
        version: env!("CARGO_PKG_VERSION").to_owned(),
    })
}

/// Readiness. 503 `gcs_not_ready` carries the same fields in `params`.
#[utoipa::path(get, path = "/health/ready", responses((status = 200, body = ReadyState)))]
async fn ready(State(health): State<Health>) -> Result<Json<ReadyState>, ApiError> {
    let state = health.observe().await.ready();
    if state.ready {
        Ok(Json(state))
    } else {
        Err(NotReady(state).into())
    }
}

#[utoipa::path(get, path = "/health/detail", responses((status = 200, body = HealthDetail)))]
async fn detail(State(health): State<Health>) -> Json<HealthDetail> {
    let observed = health.observe().await;
    let db_bytes = if observed.store == PartState::Up {
        db_bytes(&health.0.store).await
    } else {
        None
    };
    Json(HealthDetail {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_s: health.0.started.elapsed().as_secs(),
        ready: observed.ready(),
        db_bytes,
        links: observed
            .links
            .iter()
            .map(|link| LinkHealth {
                id: link.id.get(),
                phase: HealthLinkPhase::from(&link.phase),
                vehicles: count(link.vehicles.len()),
                signed: link.signing.is_some(),
            })
            .collect(),
        hold_blockers: observed.hold_blockers(),
    })
}

async fn db_bytes(store: &Store) -> Option<u64> {
    let size = store.read(|conn| {
        conn.query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(StoreError::from)
    });
    match tokio::time::timeout(PROBE_TIMEOUT, size).await {
        Ok(Ok(bytes)) => u64::try_from(bytes).ok(),
        _ => None,
    }
}

/// Prometheus text, every name prefixed `simi_`. Labels carry sysids, link ids, HTTP methods and
/// route templates; never a user, vehicle or link name. Send an admin session, or the token in
/// `var/metrics-token` as `Authorization: Bearer`. The server writes a new token at every start.
#[utoipa::path(
    get,
    path = "/metrics",
    responses((status = 200, content_type = "text/plain", body = String)),
)]
async fn metrics(State(health): State<Health>, headers: HeaderMap) -> Result<Response, ApiError> {
    admit_scraper(&health, &headers).await?;
    let observed = health.observe().await;
    let text = exposition(&health, &observed);
    let mut response = text.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    Ok(response)
}

async fn admit_scraper(health: &Health, headers: &HeaderMap) -> Result<(), ApiError> {
    if let Some(token) = &health.0.scrape_token
        && let Some(sent) = bearer(headers)
        && token.matches(sent)
    {
        return Ok(());
    }
    match health.0.authenticator.identify(headers).await? {
        Some(Actor::User {
            role: Role::Admin, ..
        }) => Ok(()),
        Some(_) => Err(HttpError::Forbidden.into()),
        None => Err(HttpError::Unauthorized.into()),
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// The metrics collector's credential. Made new at every start and handed over only through a
/// file that only this account, SYSTEM and Administrators can read.
pub struct ScrapeToken(String);

impl ScrapeToken {
    /// Writes a fresh token to `path`, replacing the last start's. A collector rereads the file
    /// on every scrape, so a restart needs nothing from it.
    pub fn write(path: &Path) -> io::Result<ScrapeToken> {
        let mut bytes = [0u8; SCRAPE_TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let token = hex::encode(bytes);
        let staging = path.with_extension("staging");
        match std::fs::remove_file(&staging) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = crate::install_token::create_private(&staging)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staging, path)?;
        Ok(ScrapeToken(token))
    }

    fn matches(&self, sent: &str) -> bool {
        self.0.as_bytes().ct_eq(sent.as_bytes()).into()
    }
}

fn exposition(health: &Health, observed: &Observed) -> String {
    let ready = observed.ready();
    let mut out = Exposition::default();
    out.sample(
        "simi_build_info",
        "gauge",
        "Always 1; the version is the label.",
        &[("version", env!("CARGO_PKG_VERSION"))],
        1.0,
    );
    out.sample(
        "simi_uptime_seconds",
        "gauge",
        "Seconds since the process started serving.",
        &[],
        health.0.started.elapsed().as_secs_f64(),
    );
    out.sample(
        "simi_ready",
        "gauge",
        "1 when /health/ready answers 200.",
        &[],
        flag(ready.ready),
    );
    for (name, help, part) in [
        (
            "simi_store_up",
            "1 when a store read and write both completed within 2 s.",
            ready.store,
        ),
        (
            "simi_link_manager_up",
            "1 while the link manager runs.",
            ready.link_manager,
        ),
        (
            "simi_fleet_up",
            "1 while the vehicle fleet runs.",
            ready.fleet,
        ),
    ] {
        out.sample(name, "gauge", help, &[], flag(part == PartState::Up));
    }
    out.sample(
        "simi_listener_holding",
        "gauge",
        "1 while the lost main API listener holds shutdown for a vehicle that may be flying.",
        &[],
        flag(ready.listener == ListenerView::HoldingForFlight),
    );
    let mut phases = BTreeMap::from([("alive", 0u32), ("dead", 0), ("opening", 0)]);
    for link in &observed.links {
        let phase = match HealthLinkPhase::from(&link.phase) {
            HealthLinkPhase::Opening => "opening",
            HealthLinkPhase::Alive => "alive",
            HealthLinkPhase::Dead => "dead",
        };
        *phases.entry(phase).or_default() += 1;
    }
    for (phase, links) in phases {
        out.sample(
            "simi_links",
            "gauge",
            "Links by phase.",
            &[("phase", phase)],
            f64::from(links),
        );
    }
    out.sample(
        "simi_vehicle_actors",
        "gauge",
        "Vehicles the fleet holds an actor for.",
        &[],
        f64::from(ready.vehicle_actors),
    );
    let now = Instant::now();
    for (sysid, vehicle) in observed.vehicles.iter() {
        let sysid = sysid.get().to_string();
        let labels = [("sysid", sysid.as_str())];
        out.sample(
            "simi_vehicle_link_alive",
            "gauge",
            "1 while the vehicle has a live route.",
            &labels,
            flag(matches!(vehicle.link, LinkState::Alive { .. })),
        );
        if let Freshness::Fresh {
            value: (armed, _), ..
        } = vehicle.armed.as_of(now)
        {
            out.sample(
                "simi_vehicle_armed",
                "gauge",
                "1 armed, 0 disarmed. Absent while the armed state is not fresh.",
                &labels,
                flag(*armed == Armed::Armed),
            );
        }
    }
    health.0.http.write(&mut out);
    out.text
}

fn flag(on: bool) -> f64 {
    if on { 1.0 } else { 0.0 }
}

/// Prometheus text format 0.0.4. `HELP` and `TYPE` go out once per name, before its first sample.
#[derive(Default)]
struct Exposition {
    text: String,
    declared: HashSet<&'static str>,
}

impl Exposition {
    fn sample(
        &mut self,
        name: &'static str,
        kind: &str,
        help: &str,
        labels: &[(&str, &str)],
        value: f64,
    ) {
        self.declare(name, kind, help);
        self.line(name, labels, value);
    }

    fn declare(&mut self, name: &'static str, kind: &str, help: &str) {
        if self.declared.insert(name) {
            let _ = writeln!(self.text, "# HELP {name} {help}");
            let _ = writeln!(self.text, "# TYPE {name} {kind}");
        }
    }

    fn line(&mut self, name: &str, labels: &[(&str, &str)], value: f64) {
        self.text.push_str(name);
        if !labels.is_empty() {
            self.text.push('{');
            for (i, (key, value)) in labels.iter().enumerate() {
                if i > 0 {
                    self.text.push(',');
                }
                let _ = write!(self.text, "{key}=\"{}\"", escape_label(value));
            }
            self.text.push('}');
        }
        let _ = writeln!(self.text, " {value}");
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[derive(Default)]
struct HttpMetrics(Mutex<BTreeMap<RequestKey, Histogram>>);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RequestKey {
    method: String,
    route: String,
    class: &'static str,
}

#[derive(Default)]
struct Histogram {
    buckets: [u64; DURATION_BUCKETS_S.len()],
    count: u64,
    sum_s: f64,
}

impl HttpMetrics {
    fn observe(&self, method: String, route: String, status: StatusCode, elapsed: Duration) {
        let class = match status.as_u16() / 100 {
            1 => "1xx",
            2 => "2xx",
            3 => "3xx",
            4 => "4xx",
            _ => "5xx",
        };
        let seconds = elapsed.as_secs_f64();
        let mut series = self.0.lock().expect("metrics lock");
        let histogram = series
            .entry(RequestKey {
                method,
                route,
                class,
            })
            .or_default();
        histogram.count += 1;
        histogram.sum_s += seconds;
        for (bucket, bound) in histogram.buckets.iter_mut().zip(DURATION_BUCKETS_S) {
            if seconds <= bound {
                *bucket += 1;
            }
        }
    }

    fn write(&self, out: &mut Exposition) {
        const NAME: &str = "simi_http_request_duration_seconds";
        out.declare(
            NAME,
            "histogram",
            "Seconds until the response head, by method, route template and status class.",
        );
        let series = self.0.lock().expect("metrics lock");
        for (key, histogram) in series.iter() {
            let labels = [
                ("method", key.method.as_str()),
                ("route", key.route.as_str()),
                ("status", key.class),
            ];
            for (count, bound) in histogram.buckets.iter().zip(DURATION_BUCKETS_S) {
                let le = bound.to_string();
                let mut with_le = labels.to_vec();
                with_le.push(("le", &le));
                out.line(&format!("{NAME}_bucket"), &with_le, *count as f64);
            }
            let mut with_le = labels.to_vec();
            with_le.push(("le", "+Inf"));
            out.line(&format!("{NAME}_bucket"), &with_le, histogram.count as f64);
            out.line(&format!("{NAME}_sum"), &labels, histogram.sum_s);
            out.line(&format!("{NAME}_count"), &labels, histogram.count as f64);
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use simi_http::{Api, ApiContext, BoxFuture};
    use tower::ServiceExt;

    use super::*;
    use crate::assembly::ops::Ops;

    struct NoOne;

    impl Authenticator for NoOne {
        fn identify<'a>(
            &'a self,
            _: &'a HeaderMap,
        ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
            Box::pin(async { Ok(None) })
        }

        fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
            Box::pin(std::future::pending())
        }
    }

    async fn ready(router: &Router) -> (StatusCode, serde_json::Value) {
        let request = Request::get("/api/platform/v1/health/ready")
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn ready_reports_store_down() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                ops_link::MIGRATIONS,
                ops_records::MIGRATIONS,
            ])
            .await
            .unwrap();
        let ops = Ops::start(
            store.clone(),
            crate::config::GcsConfig::default().mavlink_ports,
            Arc::new(|sysid: ops_api::Sysid| sysid.get().to_string()),
        )
        .await
        .unwrap();
        let (listener, listener_seen) = watch::channel(ListenerState::Serving);
        let health = Health::new(store.clone(), &ops, listener_seen, Arc::new(NoOne), None);
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(NoOne)))
            .nest("/api/platform/v1", routes(health))
            .into_parts();

        let (status, body) = ready(&router).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ready"], true);
        assert_eq!(body["store"], "up");
        assert_eq!(body["link_manager"], "up");

        listener.send_replace(ListenerState::HoldingForFlight(vec![Blocker {
            sysid: ops_api::Sysid::new(7).unwrap(),
            reason: BlockReason::Armed,
        }]));
        let (status, body) = ready(&router).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "a held shutdown is not ready"
        );
        assert_eq!(body["code"], "gcs_not_ready");
        assert_eq!(body["params"]["listener"], "holding_for_flight");
        assert_eq!(body["params"]["hold_vehicles"], 1);
        listener.send_replace(ListenerState::Serving);

        store.clone().close().await.unwrap();
        let (status, body) = ready(&router).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "gcs_not_ready");
        assert_eq!(body["params"]["ready"], false);
        assert_eq!(body["params"]["store"], "down");
        assert_eq!(
            body["params"]["link_manager"], "up",
            "only the store is down"
        );
    }

    #[test]
    fn exposition_escapes_label_values_and_declares_each_name_once() {
        let mut out = Exposition::default();
        out.sample("simi_x", "gauge", "X.", &[("route", r#"a"b\c"#)], 1.0);
        out.sample("simi_x", "gauge", "X.", &[("route", "d\ne")], 0.0);
        assert_eq!(
            out.text,
            concat!(
                "# HELP simi_x X.\n",
                "# TYPE simi_x gauge\n",
                r#"simi_x{route="a\"b\\c"} 1"#,
                "\n",
                r#"simi_x{route="d\ne"} 0"#,
                "\n",
            )
        );
    }
}
