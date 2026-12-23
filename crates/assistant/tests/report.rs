//! G7-06 acceptance tests (frozen): one held sortie's flight report (PLT-36), rows R1 to R12 of
//! design G7-06.
//!
//! A stand-in router serves the sortie view and its judgment at their real paths, under the real
//! handler names and classed `Read` as the real routes are, and records every request that
//! reaches it. Judgment bodies are the parity fixture's, read at test time. A recording provider
//! keeps every request it is asked. Ordering comes from hooks and a paused clock; no test waits
//! on time.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, Fleet, INSTRUCTIONS, ModelName, Provider, ProviderAnswer,
    ProviderFailure, ProviderId, ProviderRequest, ProviderStatus, Providers, REPORT_ASK,
    REPORT_READ_MAX, RawAnswer, RawFact, RawGuess, TaskKind, TaskRoute, ToolRegistry,
};
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, Role, RouteSpec,
    Routes,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/assistant/v1";
const OPS: &str = "/api/ops/v1";
const NOW_S: u64 = 1_793_763_000;
/// The fixture sortie's arm time; its judgment's flight starts 4 s later.
const ARMED: i64 = 1_793_759_240_000;
const DISARMED: i64 = ARMED + 600_000;
const COMPUTED: i64 = 1_793_760_000_000;
const SYSID: u8 = 3;
/// Strings of the view that no provider may see.
const FILE_PATH: &str = "archive/dev/sortie/zz-file-path-q8v3.ulg";
const DETAIL: &str = "zz-event-detail-k2m9";
const PARAM: &str = "zz-gcs-param-w7r4";
/// No row the provider gets has a key by these names (design I4).
const NEVER_KEYS: [&str; 7] = [
    "map",
    "reinspect",
    "footprint",
    "polygon",
    "params",
    "detail",
    "path",
];
/// The judged section's fields copied from the judgment as they are (design section 5).
const HEADER_KEYS: [&str; 27] = [
    "root_device_id",
    "root_sortie_id",
    "group_sortie_ids",
    "verdict",
    "judged_grade",
    "blocked_capabilities",
    "camera_source",
    "target_gsd_cm",
    "photo_total",
    "usable_photo_total",
    "excluded_photo_total",
    "photo_issue_total",
    "shutters_planned",
    "missed_shutter_total",
    "shutter_seq_gap_total",
    "judged_area_m2",
    "pass_area_m2",
    "warn_area_m2",
    "cannot_judge_area_m2",
    "reshoot_area_m2",
    "not_flown_area_m2",
    "area_total",
    "reshoot_area_total",
    "reshoot_est_flight_min_total",
    "reinspection_flight_total",
    "remaining_reshoot_area_total",
    "remaining_reshoot_area_m2",
];
/// A reshoot area's cost fields; no other area carries them.
const COST_KEYS: [&str; 5] = [
    "missed_shutter_total",
    "est_flight_min",
    "est_batteries",
    "remaining_m2",
    "closed",
];

// ---------------------------------------------------------------------------------------------
// The stand-in world.

/// What a stand-in read answers.
#[derive(Debug, Clone)]
enum Answer {
    Json(StatusCode, Value),
    Bytes(StatusCode, &'static str, Vec<u8>),
    /// An error as a real route gives it: an `ApiError`, which the HTTP layer passes on as is.
    Refused(StatusCode, &'static str),
    /// Never answers.
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    View,
    Judgment,
}

/// One request that reached the router.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: Method,
    path: String,
    query: Option<String>,
    /// The `simi_session` cookie it carried.
    session: Option<String>,
}

struct Stand {
    requests: Mutex<Vec<Seen>>,
    view: Mutex<Answer>,
    judgment: Mutex<Answer>,
    /// The `fragile` session has ended.
    session_ended: AtomicBool,
    /// The `fragile` session ends as this read reaches the router, before its gate.
    end_session_at: Mutex<Option<Read>>,
    fleet: Mutex<Fleet>,
}

impl Default for Stand {
    fn default() -> Self {
        Stand {
            requests: Mutex::new(Vec::new()),
            view: Mutex::new(Answer::Json(StatusCode::OK, view("dev", "sortie"))),
            judgment: Mutex::new(Answer::Json(
                StatusCode::OK,
                judged(&fixture("sitl_flat_ground")),
            )),
            session_ended: AtomicBool::new(false),
            end_session_at: Mutex::new(None),
            fleet: Mutex::new(BTreeMap::from([(SYSID, None)])),
        }
    }
}

/// `Cookie: simi_session=operator`, `admin` or `fragile` is that user; `fragile`'s session ends
/// when the stand-in says so. No cookie is nobody.
struct TestAuth(Arc<Stand>);

fn user(id: i64, username: &str, role: Role) -> Actor {
    Actor::User {
        id,
        username: username.to_owned(),
        role,
    }
}

fn session_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("simi_session="))
        .map(str::to_owned)
}

impl Authenticator for TestAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let ended = self.0.session_ended.load(Ordering::SeqCst);
        let actor = match session_of(headers).as_deref() {
            Some("operator") => Some(user(2, "operator", Role::Operator)),
            Some("admin") => Some(user(1, "admin", Role::Admin)),
            Some("fragile") if !ended => Some(user(3, "fragile", Role::Operator)),
            _ => None,
        };
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

async fn answer(answer: Answer) -> Response {
    match answer {
        Answer::Json(status, body) => (status, axum::Json(body)).into_response(),
        Answer::Bytes(status, content_type, bytes) => {
            (status, [(header::CONTENT_TYPE, content_type)], bytes).into_response()
        }
        Answer::Refused(status, code) => ApiError::from(Refusal(status, code)).into_response(),
        Answer::Never => std::future::pending().await,
    }
}

/// A route's refusal by status and code.
struct Refusal(StatusCode, &'static str);

impl simi_http::DomainError for Refusal {
    fn code(&self) -> &'static str {
        self.1
    }

    fn status(&self) -> StatusCode {
        self.0
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// One held sortie in detail.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path),
        ("with" = Option<String>, Query,
            description = "Comma-separated `device_id/sortie_id` to compare with")),
    responses((status = 200, body = Object)))]
async fn sortie_view(State(stand): State<Arc<Stand>>) -> Response {
    let reply = stand.view.lock().unwrap().clone();
    answer(reply).await
}

/// The sortie's judgment.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/judgment",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses((status = 200, body = Object)))]
async fn sortie_judgment(State(stand): State<Arc<Stand>>) -> Response {
    let reply = stand.judgment.lock().unwrap().clone();
    answer(reply).await
}

fn operator_read(assistant: AssistantClass) -> RouteSpec {
    RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant,
    }
}

/// The two reads at `/api/ops/v1`, classed as `build` says.
fn ops(stand: Arc<Stand>, build: Build) -> Routes {
    Routes::new()
        .route(simi_http::handler!(sortie_view), operator_read(build.view))
        .route(
            simi_http::handler!(sortie_judgment),
            operator_read(build.judgment),
        )
        .with_state(stand)
}

// ---------------------------------------------------------------------------------------------
// The recording provider.

/// Keeps every request it is asked and answers what the test set.
struct Recorder {
    answer: Mutex<Result<RawAnswer, ProviderFailure>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl Default for Recorder {
    fn default() -> Self {
        Recorder {
            answer: Mutex::new(Ok(RawAnswer::default())),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for Recorder {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Ready })
    }

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        self.requests.lock().unwrap().push(request);
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move {
            answer.map(|answer| ProviderAnswer {
                model: "fake-model".to_owned(),
                answer,
            })
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The server.

#[derive(Debug, Clone, Copy)]
struct Build {
    view: AssistantClass,
    judgment: AssistantClass,
    /// Whether the assistant gets its toolbox at all.
    tools: bool,
}

const REAL: Build = Build {
    view: AssistantClass::Read,
    judgment: AssistantClass::Read,
    tools: true,
};

struct Server {
    router: Router,
    stand: Arc<Stand>,
    /// The lookup route's provider.
    claude: Arc<Recorder>,
    /// The summary route's provider.
    codex: Arc<Recorder>,
    assistant: Assistant,
    _dir: TempDir,
}

async fn server() -> Server {
    build(REAL).await
}

async fn build(build: Build) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let stand = Arc::new(Stand::default());
    let claude = Arc::new(Recorder::default());
    let codex = Arc::new(Recorder::default());
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: claude.clone(),
            codex: codex.clone(),
        },
        Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_S)),
    );
    let mut settings = assistant.settings().await.unwrap();
    settings.enabled.claude_code = true;
    settings.enabled.codex = true;
    settings.routes.summary = TaskRoute {
        provider: ProviderId::Codex,
        model: Some(ModelName::try_from("summary-model".to_owned()).unwrap()),
        tools: true,
    };
    assistant.replace_settings(settings).await.unwrap();
    let known = Arc::clone(&stand);
    assistant.connect_vehicles(Arc::new(move || known.fleet.lock().unwrap().clone()));
    let api = Api::new(ApiContext::new(
        store,
        Arc::new(TestAuth(Arc::clone(&stand))),
    ))
    .nest(PREFIX, assistant.routes())
    .nest(OPS, ops(Arc::clone(&stand), build));
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    let log = Arc::clone(&stand);
    let router = router.layer(tower::util::MapRequestLayer::new(
        move |request: Request<Body>| {
            let path = request.uri().path().to_owned();
            let read = if path.ends_with("/judgment") {
                Some(Read::Judgment)
            } else if path.starts_with(&format!("{OPS}/sorties/")) {
                Some(Read::View)
            } else {
                None
            };
            if read.is_some() && *log.end_session_at.lock().unwrap() == read {
                log.session_ended.store(true, Ordering::SeqCst);
            }
            log.requests.lock().unwrap().push(Seen {
                method: request.method().clone(),
                path,
                query: request.uri().query().map(str::to_owned),
                session: session_of(request.headers()),
            });
            request
        },
    ));
    if build.tools {
        assistant.connect_tools(ToolRegistry::new(routes, &openapi), router.clone());
    }
    Server {
        router,
        stand,
        claude,
        codex,
        assistant,
        _dir: dir,
    }
}

impl Server {
    async fn report(
        &self,
        session: Option<&str>,
        device: &str,
        sortie: &str,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("{PREFIX}/flight-reports"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(session) = session {
            request = request.header(header::COOKIE, format!("simi_session={session}"));
        }
        let request = request
            .body(Body::from(
                json!({ "device_id": device, "sortie_id": sortie }).to_string(),
            ))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, body)
    }

    /// The report of `dev`/`sortie` as the operator, which must answer 200.
    async fn reported(&self) -> Value {
        let (status, report) = self.report(Some("operator"), "dev", "sortie").await;
        assert_eq!(status, StatusCode::OK, "{report}");
        report
    }

    fn view(&self, answer: Answer) {
        *self.stand.view.lock().unwrap() = answer;
    }

    fn judgment(&self, answer: Answer) {
        *self.stand.judgment.lock().unwrap() = answer;
    }

    fn summary_answers(&self, answer: Result<RawAnswer, ProviderFailure>) {
        *self.codex.answer.lock().unwrap() = answer;
    }

    /// Every request that reached the router outside the assistant's own routes.
    fn reads(&self) -> Vec<Seen> {
        self.stand
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| !seen.path.starts_with(PREFIX))
            .cloned()
            .collect()
    }

    fn forget_reads(&self) {
        self.stand.requests.lock().unwrap().clear();
    }

    /// Every request either provider was asked.
    fn asked(&self) -> Vec<ProviderRequest> {
        let mut asked = self.claude.requests.lock().unwrap().clone();
        asked.extend(self.codex.requests.lock().unwrap().iter().cloned());
        asked
    }

    async fn enable(&self, on: bool) {
        let mut settings = self.assistant.settings().await.unwrap();
        settings.enabled.claude_code = on;
        settings.enabled.codex = on;
        self.assistant.replace_settings(settings).await.unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Fixtures.

fn fixtures() -> &'static BTreeMap<String, Value> {
    static CASES: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    CASES.get_or_init(|| {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../parity/fixtures/records/judgment_assembly.json"
        ))
        .unwrap();
        let document: Value = serde_json::from_str(&text).unwrap();
        document["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|case| case.get("expected").is_some())
            .map(|case| {
                (
                    case["name"].as_str().unwrap().to_owned(),
                    case["expected"].clone(),
                )
            })
            .collect()
    })
}

/// A fixture case's judgment, as `GET .../judgment` carries it.
fn fixture(name: &str) -> Value {
    fixtures()
        .get(name)
        .unwrap_or_else(|| panic!("no fixture case {name}"))
        .clone()
}

fn judged(judgment: &Value) -> Value {
    json!({
        "state": "judged",
        "input_key": "input-1",
        "computed_at_ms": COMPUTED,
        "judgment": judgment,
    })
}

fn refusal(status: StatusCode, code: &'static str) -> Answer {
    Answer::Refused(status, code)
}

fn vehicle_event(
    at_ms: i64,
    name: &str,
    label: &str,
    severity: Option<i64>,
    error_code: Option<&str>,
) -> Value {
    json!({
        "at_ms": at_ms,
        "name": name,
        "label": label,
        "detail": DETAIL,
        "severity": severity,
        "error_code": error_code,
    })
}

fn gcs_event(at_ms: i64, kind: &str) -> Value {
    json!({ "at_ms": at_ms, "kind": kind, "origin": "real", "params": { "note": PARAM } })
}

fn ready(events: &[Value]) -> Value {
    json!({
        "state": "ready",
        "channel_state": "present",
        "events": events,
        "reaches": [{ "at_ms": ARMED + 30_000, "seq": 1 }],
        "flew_mission": true,
    })
}

fn listed(events: &[Value]) -> Value {
    json!({ "state": "listed", "events": events })
}

fn view_of(device: &str, sortie: &str, facts: &Value, gcs_events: &Value) -> Value {
    json!({
        "sortie": {
            "device_id": device,
            "sortie_id": sortie,
            "sysid": SYSID,
            "origin": "real",
            "generation": 1,
            "armed_at_ms": ARMED,
            "disarmed_at_ms": DISARMED,
            "flight_s": 600,
            "end_reason": "disarm",
            "holding": "all",
            "archive_state": "ok",
        },
        "with": [],
        "files": [{ "path": FILE_PATH, "role": "events", "bytes": 48_213 }],
        "facts": facts,
        "gcs_events": gcs_events,
    })
}

/// A held sortie with a few vehicle events and one GCS event.
fn view(device: &str, sortie: &str) -> Value {
    view_of(
        device,
        sortie,
        &ready(&[
            vehicle_event(
                ARMED + 1_000,
                "fc.mode_changed",
                "STABILIZE → AUTO",
                None,
                None,
            ),
            vehicle_event(ARMED + 2_000, "fc.message", "Mission: 1 WP", Some(6), None),
            vehicle_event(ARMED + 500_000, "fc.failsafe", "battery on", None, None),
        ]),
        &listed(&[gcs_event(ARMED + 3_500, "ops.command.sent")]),
    )
}

// ---------------------------------------------------------------------------------------------
// What the design says a report holds.

/// `value` with every `null` member removed, at any depth: an absent optional field and a `null`
/// one say the same.
fn strip_nulls(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.clone(), strip_nulls(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(strip_nulls).collect()),
        other => other.clone(),
    }
}

fn assert_same(actual: &Value, expected: &Value, what: &str) {
    assert_eq!(strip_nulls(actual), strip_nulls(expected), "{what}");
}

/// The `sortie` section of a view (design section 5).
fn expected_sortie(view: &Value) -> Value {
    let sortie = &view["sortie"];
    let mut out = Map::new();
    for key in [
        "device_id",
        "sortie_id",
        "sysid",
        "origin",
        "armed_at_ms",
        "disarmed_at_ms",
        "flight_s",
        "end_reason",
        "holding",
        "archive_state",
    ] {
        out.insert(key.to_owned(), sortie[key].clone());
    }
    Value::Object(out)
}

/// The `judged` section of a judged answer (design section 5).
fn expected_judged(answer: &Value) -> Value {
    let judgment = &answer["judgment"];
    let mut out = Map::new();
    out.insert("state".to_owned(), json!("judged"));
    out.insert(
        "computed_at_ms".to_owned(),
        answer["computed_at_ms"].clone(),
    );
    for key in HEADER_KEYS {
        out.insert(key.to_owned(), judgment[key].clone());
    }
    let findings = judgment["findings"].as_array().unwrap();
    let areas: Vec<Value> = judgment["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|area| {
            let lead = findings
                .iter()
                .find(|finding| finding["evidence_id"] == area["lead_finding_id"]);
            let mut row = Map::new();
            for key in [
                "sortie_id",
                "evidence_id",
                "verdict",
                "area_m2",
                "at_ms",
                "finding_total",
            ] {
                row.insert(key.to_owned(), area[key].clone());
            }
            row.insert(
                "metric".to_owned(),
                lead.map_or(Value::Null, |finding| finding["metric"].clone()),
            );
            if area["verdict"] == "reshoot" {
                for key in COST_KEYS {
                    row.insert(key.to_owned(), area[key].clone());
                }
            }
            Value::Object(row)
        })
        .collect();
    out.insert("areas".to_owned(), Value::Array(areas));
    let not_flown: Vec<Value> = judgment["not_flown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            json!({
                "evidence_id": row["evidence_id"],
                "area_m2": row["area_m2"],
                "line_first": row["line_first"],
                "line_last": row["line_last"],
            })
        })
        .collect();
    out.insert("not_flown".to_owned(), Value::Array(not_flown));
    let checks: Vec<Value> = judgment["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let reason = row.get("reason").unwrap_or(&row["input"]);
            json!({ "check": row["check"], "state": row["state"], "reason": reason })
        })
        .collect();
    out.insert("checks".to_owned(), Value::Array(checks));
    Value::Object(out)
}

/// The evidence row by `source_id`: its fields.
fn row<'a>(report: &'a Value, source_id: &str) -> Option<&'a Value> {
    report["evidence"]
        .as_array()
        .unwrap_or_else(|| panic!("no evidence: {report}"))
        .iter()
        .find(|row| row["source_id"] == source_id)
        .map(|row| &row["fields"])
}

fn row_ids(report: &Value) -> Vec<String> {
    report["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["source_id"].as_str().unwrap().to_owned())
        .collect()
}

fn fact(source_id: &str, path: &str) -> RawFact {
    RawFact {
        source_id: source_id.to_owned(),
        path: path.to_owned(),
    }
}

fn citing(facts: Vec<RawFact>) -> RawAnswer {
    RawAnswer {
        reply: None,
        facts,
        guesses: Vec::new(),
        next_checks: Vec::new(),
    }
}

/// The written summary, which must be written.
fn written(report: &Value) -> &Value {
    let summary = &report["summary"];
    assert_eq!(summary["state"], "written", "{summary}");
    summary
}

/// `(source_id, path, value)` of each card.
fn cards(facts: &Value) -> Vec<(String, String, Value)> {
    facts
        .as_array()
        .unwrap_or_else(|| panic!("not a card list: {facts}"))
        .iter()
        .map(|card| {
            assert_eq!(card["quantity"]["kind"], "field", "{card}");
            (
                card["source_id"].as_str().unwrap().to_owned(),
                card["quantity"]["path"].as_str().unwrap().to_owned(),
                card["value"]["value"].clone(),
            )
        })
        .collect()
}

/// Every `(lon, lat)` pair anywhere in `value`: the map, the polygons, the reinspection areas.
fn coordinates(value: &Value, out: &mut Vec<f64>) {
    match value {
        Value::Array(items) => {
            if let [lon, lat] = items.as_slice()
                && let (Some(lon), Some(lat)) = (lon.as_f64(), lat.as_f64())
                && (120.0..135.0).contains(&lon)
                && (30.0..40.0).contains(&lat)
            {
                out.extend([lon, lat]);
                return;
            }
            items.iter().for_each(|item| coordinates(item, out));
        }
        Value::Object(fields) => fields.values().for_each(|value| coordinates(value, out)),
        _ => {}
    }
}

fn numbers(value: &Value, out: &mut Vec<f64>) {
    match value {
        Value::Number(number) => out.extend(number.as_f64()),
        Value::Array(items) => items.iter().for_each(|item| numbers(item, out)),
        Value::Object(fields) => fields.values().for_each(|value| numbers(value, out)),
        _ => {}
    }
}

fn keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| keys(item, out)),
        Value::Object(fields) => {
            for (key, value) in fields {
                out.push(key.clone());
                keys(value, out);
            }
        }
        _ => {}
    }
}

/// The judgment section never says `judged`, and no row carries a verdict or an area.
fn assert_never_judged(report: &Value, expected: &Value, what: &str) {
    assert_same(&report["judgment"], expected, what);
    if let Some(header) = row(report, "report/judgment") {
        assert!(header.get("verdict").is_none(), "{what}: {header}");
    }
    let ids = row_ids(report);
    assert!(
        ids.iter()
            .all(|id| !id.starts_with("report/judgment/areas/")),
        "{what}: {ids:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// R1.

#[tokio::test]
async fn report_cites_sortie_values() {
    let server = server().await;
    let expected = fixture("sitl_flat_ground");
    assert_eq!(expected["verdict"], "reshoot", "the fixture's premise");
    assert_eq!(expected["reshoot_area_m2"], 5816);
    assert_eq!(expected["areas"][0]["area_m2"], 1440);
    server.summary_answers(Ok(citing(vec![
        fact("report/judgment", "/reshoot_area_m2"),
        fact("report/judgment/areas/0", "/area_m2"),
        fact("report/sortie", "/flight_s"),
        fact("report/judgment/areas/99", "/area_m2"),
    ])));

    let report = server.reported().await;

    assert_eq!(
        report["judgment"]["state"], "judged",
        "{}",
        report["judgment"]
    );
    assert_same(
        &report["judgment"],
        &expected_judged(&judged(&expected)),
        "every header field, area and check is the judgment's",
    );
    assert_same(
        &report["sortie"],
        &expected_sortie(&view("dev", "sortie")),
        "the sortie is the view's summary",
    );
    let summary = written(&report);
    assert_eq!(
        cards(&summary["facts"]),
        [
            (
                "report/judgment".to_owned(),
                "/reshoot_area_m2".to_owned(),
                json!(5816)
            ),
            (
                "report/judgment/areas/0".to_owned(),
                "/area_m2".to_owned(),
                json!(1440)
            ),
            (
                "report/sortie".to_owned(),
                "/flight_s".to_owned(),
                json!(600)
            ),
        ],
        "{summary}"
    );
    assert_eq!(
        summary["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }]),
        "an area the report has not got is no card"
    );
}

// ---------------------------------------------------------------------------------------------
// R2.

#[tokio::test]
async fn unknown_judgment_is_never_judged() {
    let server = server().await;
    let flat = fixture("sitl_flat_ground");
    let bad_response = json!({ "state": "unavailable", "code": "bad_response" });

    let mut over_cap = judged(&flat);
    over_cap["judgment"]["padding"] = json!("");
    let base = serde_json::to_vec(&over_cap).unwrap().len();
    over_cap["judgment"]["padding"] = json!("x".repeat(REPORT_READ_MAX + 1 - base));
    let over_cap = serde_json::to_vec(&over_cap).unwrap();
    assert_eq!(over_cap.len(), REPORT_READ_MAX + 1);

    let mut excellent = flat.clone();
    excellent["verdict"] = json!("excellent");
    let mut no_verdict = flat.clone();
    no_verdict.as_object_mut().unwrap().remove("verdict");
    let mut other_sortie = flat.clone();
    other_sortie["sortie_id"] = json!("other-sortie");

    let cases = [
        (
            "pending",
            Answer::Json(
                StatusCode::OK,
                json!({ "state": "pending", "input_key": "input-1", "started_at_ms": COMPUTED }),
            ),
            json!({ "state": "pending", "started_at_ms": COMPUTED }),
        ),
        (
            "failed",
            Answer::Json(
                StatusCode::OK,
                json!({ "state": "failed", "input_key": "input-1",
                    "failed_at_ms": COMPUTED + 7, "retried": true }),
            ),
            json!({ "state": "failed", "failed_at_ms": COMPUTED + 7 }),
        ),
        (
            "records unavailable",
            refusal(StatusCode::SERVICE_UNAVAILABLE, "records_unavailable"),
            json!({ "state": "unavailable", "code": "records_unavailable" }),
        ),
        (
            "not held",
            refusal(StatusCode::NOT_FOUND, "sortie_not_held"),
            json!({ "state": "unavailable", "code": "sortie_not_held" }),
        ),
        (
            "one byte over the cap",
            Answer::Bytes(StatusCode::OK, "application/json", over_cap),
            bad_response.clone(),
        ),
        (
            "a verdict outside the set",
            Answer::Json(StatusCode::OK, judged(&excellent)),
            bad_response.clone(),
        ),
        (
            "no verdict",
            Answer::Json(StatusCode::OK, judged(&no_verdict)),
            bad_response.clone(),
        ),
        (
            "another sortie's judgment",
            Answer::Json(StatusCode::OK, judged(&other_sortie)),
            bad_response.clone(),
        ),
    ];
    for (what, answer, expected) in cases {
        server.judgment(answer);
        let report = server.reported().await;
        assert_never_judged(&report, &expected, what);
    }
}

// ---------------------------------------------------------------------------------------------
// R3.

#[tokio::test]
async fn the_provider_sees_only_report_rows() {
    let server = server().await;
    let report = server.reported().await;

    assert!(server.claude.requests.lock().unwrap().is_empty());
    let asked = server.codex.requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "one summary call, on the summary route");
    let request = &asked[0];
    assert_eq!(request.task, TaskKind::Summary);
    assert_eq!(request.instructions, INSTRUCTIONS);
    assert_eq!(
        request.model.as_ref().map(ModelName::as_str),
        Some("summary-model"),
        "the summary route's model"
    );
    assert!(
        request.tools.is_none(),
        "no tools, though the summary route allows them"
    );
    assert!(request.image.is_none());
    assert!(request.history.is_empty());
    let evidence = serde_json::to_value(&request.evidence).unwrap();
    assert_eq!(
        evidence, report["evidence"],
        "the provider gets the report's rows"
    );
    assert!(!report["evidence"].as_array().unwrap().is_empty());

    let mut lonlat = Vec::new();
    coordinates(&fixture("sitl_flat_ground"), &mut lonlat);
    assert!(lonlat.len() > 100, "the fixture has its map");
    let mut shown = Vec::new();
    numbers(&evidence, &mut shown);
    for number in shown {
        assert!(
            !lonlat.contains(&number),
            "{number} is a coordinate of the judgment"
        );
    }
    let mut names = Vec::new();
    keys(&evidence, &mut names);
    for name in NEVER_KEYS {
        assert!(!names.iter().any(|key| key == name), "a row has key {name}");
    }
    let text = evidence.to_string();
    for secret in [FILE_PATH, DETAIL, PARAM] {
        assert!(!text.contains(secret), "{secret} reached the provider");
    }
}

// ---------------------------------------------------------------------------------------------
// R4.

#[tokio::test]
async fn a_report_needs_no_provider() {
    let server = server().await;
    let baseline = server.reported().await;
    assert_eq!(baseline["judgment"]["state"], "judged", "{baseline}");
    written(&baseline);

    server.enable(false).await;
    let mut cases = vec![("no_provider", server.reported().await)];
    server.enable(true).await;
    for (reason, failure) in [
        ("unreachable", ProviderFailure::Unreachable),
        ("rate_limited", ProviderFailure::RateLimited),
        ("output_rejected", ProviderFailure::BadAnswer),
    ] {
        server.summary_answers(Err(failure));
        cases.push((reason, server.reported().await));
    }
    for (reason, report) in cases {
        assert_eq!(
            report["summary"],
            json!({ "state": "unavailable", "reason": reason }),
            "{reason}"
        );
        for section in ["sortie", "events", "judgment"] {
            assert_eq!(report[section], baseline[section], "{reason}: {section}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// R5.

#[tokio::test]
async fn a_report_reads_as_the_caller() {
    let server = server().await;
    let read = |path: &str, session: &str| Seen {
        method: Method::GET,
        path: path.to_owned(),
        query: None,
        session: Some(session.to_owned()),
    };
    for caller in ["operator", "admin"] {
        server.forget_reads();
        let (status, report) = server.report(Some(caller), "dev", "sortie").await;
        assert_eq!(status, StatusCode::OK, "{caller}: {report}");
        assert_eq!(
            server.reads(),
            [
                read("/api/ops/v1/sorties/dev/sortie", caller),
                read("/api/ops/v1/sorties/dev/sortie/judgment", caller),
            ],
            "{caller}: the view with no query, then the judgment, each once"
        );
    }

    server.forget_reads();
    let asked = server.asked().len();
    let (status, error) = server.report(None, "dev", "sortie").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{error}");
    assert_eq!(error["code"], "unauthorized");
    assert_eq!(
        server.reads(),
        Vec::<Seen>::new(),
        "no read without a session"
    );
    assert_eq!(server.asked().len(), asked);
}

// ---------------------------------------------------------------------------------------------
// R10.

#[tokio::test]
async fn a_report_ends_with_the_session() {
    for read in [Read::View, Read::Judgment] {
        let server = server().await;
        *server.stand.end_session_at.lock().unwrap() = Some(read);
        let (status, error) = server.report(Some("fragile"), "dev", "sortie").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{read:?}: {error}");
        assert_eq!(error["code"], "assistant_session_ended", "{read:?}");
        assert!(
            server.stand.session_ended.load(Ordering::SeqCst),
            "{read:?}: the read met the gate after the session ended"
        );
        assert!(server.asked().is_empty(), "{read:?}");
    }

    let server = server().await;
    server.judgment(refusal(StatusCode::FORBIDDEN, "forbidden"));
    let (status, error) = server.report(Some("operator"), "dev", "sortie").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert_eq!(error["code"], "forbidden");
    assert!(server.asked().is_empty());
}

// ---------------------------------------------------------------------------------------------
// R6.

#[tokio::test]
async fn a_report_reads_only_by_read_tools() {
    let judgment_path = "/api/ops/v1/sorties/dev/sortie/judgment";
    let view_path = "/api/ops/v1/sorties/dev/sortie";

    let server = build(Build {
        judgment: AssistantClass::Forbidden,
        ..REAL
    })
    .await;
    let report = server.reported().await;
    assert_never_judged(
        &report,
        &json!({ "state": "unavailable", "code": "tool_missing" }),
        "no judgment tool",
    );
    let paths: Vec<String> = server.reads().into_iter().map(|seen| seen.path).collect();
    assert!(
        paths.iter().all(|path| path != judgment_path),
        "the judgment route is never asked: {paths:?}"
    );
    assert_eq!(paths, [view_path]);

    let server = build(Build {
        view: AssistantClass::Forbidden,
        ..REAL
    })
    .await;
    let (status, error) = server.report(Some("operator"), "dev", "sortie").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
    assert_eq!(error["code"], "flight_report_unavailable");
    assert_eq!(error["params"], json!({ "reason": "tool_missing" }));
    assert!(
        server.reads().iter().all(|seen| seen.path != view_path),
        "{:?}",
        server.reads()
    );
    assert!(server.asked().is_empty());

    let server = build(Build {
        tools: false,
        ..REAL
    })
    .await;
    let (status, error) = server.report(Some("operator"), "dev", "sortie").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
    assert_eq!(error["code"], "flight_report_unavailable");
    assert_eq!(error["params"], json!({ "reason": "tools_not_connected" }));
    assert_eq!(server.reads(), Vec::<Seen>::new());
    assert!(server.asked().is_empty());
}

// ---------------------------------------------------------------------------------------------
// R7.

#[tokio::test]
async fn view_errors_answer_as_the_view() {
    let server = server().await;
    let unreadable = (
        StatusCode::SERVICE_UNAVAILABLE,
        "flight_report_unavailable",
        json!({ "reason": "unreadable" }),
    );
    let cases = [
        (
            refusal(StatusCode::NOT_FOUND, "sortie_not_held"),
            (StatusCode::NOT_FOUND, "sortie_not_held", json!({})),
        ),
        (
            refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sortie_key"),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_sortie_key",
                json!({}),
            ),
        ),
        (
            refusal(StatusCode::SERVICE_UNAVAILABLE, "records_unavailable"),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "records_unavailable",
                json!({}),
            ),
        ),
        (
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            unreadable.clone(),
        ),
        (
            Answer::Bytes(StatusCode::OK, "text/plain", b"not json".to_vec()),
            unreadable.clone(),
        ),
    ];
    for (answer, (status, code, params)) in cases {
        server.forget_reads();
        server.view(answer.clone());
        let (got, error) = server.report(Some("operator"), "dev", "sortie").await;
        assert_eq!(got, status, "{answer:?}: {error}");
        assert_eq!(error["code"], code, "{answer:?}");
        assert_eq!(error["params"], params, "{answer:?}");
        let paths: Vec<String> = server.reads().into_iter().map(|seen| seen.path).collect();
        assert_eq!(
            paths,
            ["/api/ops/v1/sorties/dev/sortie"],
            "{answer:?}: the judgment is not read"
        );
        assert!(server.asked().is_empty(), "{answer:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// R8.

/// A report event as design section 5 shows it.
fn shown(event: &Value) -> Value {
    match event.get("kind") {
        Some(kind) => json!({ "at_ms": event["at_ms"], "source": "gcs", "name": kind }),
        None => json!({
            "at_ms": event["at_ms"],
            "source": "vehicle",
            "name": event["name"],
            "label": event["label"],
            "severity": event["severity"],
            "error_code": event["error_code"],
        }),
    }
}

/// `kept`, shown, in time order.
fn in_time_order(mut kept: Vec<Value>) -> Value {
    kept.sort_by_key(|event| event["at_ms"].as_i64().unwrap());
    Value::Array(kept.iter().map(shown).collect())
}

#[tokio::test]
async fn notable_events_are_never_crowded_out() {
    let server = server().await;
    let at = |i: i64| ARMED + 1_000 + i * 1_000;

    // (i) 100 routine, 45 tier-3, 15 tier-1/2 vehicle events and 3 GCS events.
    let mut events = Vec::new();
    let mut seen = 0;
    let mut next = || {
        seen += 1;
        at(seen)
    };
    let mut infos = Vec::new();
    let mut notable = Vec::new();
    for k in 0..45 {
        events.push(vehicle_event(
            next(),
            "fc.command_seen",
            "MAV_CMD_NAV_WAYPOINT",
            None,
            None,
        ));
        let info = vehicle_event(next(), "fc.message", "Reached waypoint", Some(6), None);
        infos.push(info.clone());
        events.push(info);
        events.push(vehicle_event(
            next(),
            "fc.command_seen",
            "MAV_CMD_DO_SET_CAM_TRIGG_DIST",
            None,
            None,
        ));
        if [5, 20, 40].contains(&k) {
            let mode = vehicle_event(next(), "fc.mode_changed", "AUTO → LOITER", None, None);
            notable.push(mode.clone());
            events.push(mode);
        }
        if [2, 10, 18, 30, 44].contains(&k) {
            let ack = vehicle_event(
                next(),
                "fc.command_ack",
                "MAV_CMD_DO_SET_MODE: DENIED",
                None,
                Some("DENIED"),
            );
            notable.push(ack.clone());
            events.push(ack);
        }
    }
    for _ in 0..10 {
        events.push(vehicle_event(
            next(),
            "fc.command_seen",
            "MAV_CMD_NAV_WAYPOINT",
            None,
            None,
        ));
    }
    for (name, label, severity) in [
        ("fc.failsafe", "battery on", None),
        ("fc.message", "PreArm: Battery low", Some(2)),
        ("fc.message", "Crash: Disarming", Some(2)),
        ("fc.failsafe", "radio on", None),
        ("fc.message", "EKF variance", Some(2)),
        ("fc.message", "Vibration compensation", Some(2)),
        ("fc.message", "Motor failure", Some(2)),
    ] {
        let late = vehicle_event(next(), name, label, severity, None);
        notable.push(late.clone());
        events.push(late);
    }
    assert_eq!(events.len(), 160);
    assert_eq!(notable.len(), 15);
    let gcs: Vec<Value> = [7_500, 60_500, 140_500]
        .into_iter()
        .map(|offset| gcs_event(ARMED + offset, "ops.command.sent"))
        .collect();
    server.view(Answer::Json(
        StatusCode::OK,
        view_of("dev", "sortie", &ready(&events), &listed(&gcs)),
    ));
    let report = server.reported().await;
    let mut kept = notable.clone();
    kept.extend(gcs);
    kept.extend(infos[..22].iter().cloned());
    assert_same(
        &report["events"],
        &json!({
            "state": "listed",
            "events": in_time_order(kept),
            "routine_total": 100,
            "left_out_total": 23,
        }),
        "every tier-1/2 event, the GCS events and the earliest tier-3 ones",
    );
    let text = report.to_string();
    for secret in [PARAM, DETAIL] {
        assert!(!text.contains(secret), "{secret} is in the report");
    }

    // (ii) 50 early mode changes, then two failsafes last; no GCS window.
    let mut modes = Vec::new();
    for i in 0..50 {
        modes.push(vehicle_event(
            at(i),
            "fc.mode_changed",
            "AUTO → GUIDED",
            None,
            None,
        ));
    }
    let failsafes = vec![
        vehicle_event(at(50), "fc.failsafe", "gcs on", None, None),
        vehicle_event(at(51), "fc.failsafe", "battery on", None, None),
    ];
    let mut events = modes.clone();
    events.extend(failsafes.clone());
    server.view(Answer::Json(
        StatusCode::OK,
        view_of(
            "dev",
            "sortie",
            &ready(&events),
            &json!({ "state": "no_window" }),
        ),
    ));
    let report = server.reported().await;
    let mut kept = failsafes;
    kept.extend(modes[..38].iter().cloned());
    assert_same(
        &report["events"],
        &json!({
            "state": "listed",
            "events": in_time_order(kept),
            "routine_total": 0,
            "left_out_total": 12,
        }),
        "late failsafes outrank early mode changes",
    );

    // (iii) facts not derived yet.
    server.view(Answer::Json(
        StatusCode::OK,
        view_of(
            "dev",
            "sortie",
            &json!({ "state": "not_ready" }),
            &listed(&[gcs_event(ARMED + 3_500, "ops.command.sent")]),
        ),
    ));
    let report = server.reported().await;
    assert_eq!(
        report["events"],
        json!({ "state": "not_ready" }),
        "never an empty list"
    );
}

// ---------------------------------------------------------------------------------------------
// R9.

#[tokio::test]
async fn report_prose_meets_the_turn_rules() {
    let server = server().await;
    server.summary_answers(Ok(RawAnswer {
        reply: Some("재촬영 구역이 3곳입니다.".to_owned()),
        facts: vec![fact("report/judgment", "/reshoot_area_total")],
        guesses: vec![RawGuess {
            text: "다시 촬영해야 할 것으로 보입니다.".to_owned(),
            facts: vec![fact("report/judgment", "/verdict")],
        }],
        next_checks: Vec::new(),
    }));
    let report = server.reported().await;
    let summary = written(&report);
    assert_eq!(summary["reply"], Value::Null, "{summary}");
    assert_eq!(summary["withheld"], json!({ "reason": "number_in_prose" }));
    assert_eq!(
        cards(&summary["facts"]),
        [(
            "report/judgment".to_owned(),
            "/reshoot_area_total".to_owned(),
            json!(5)
        )],
        "a withheld reply keeps its cards"
    );
    assert_eq!(
        summary["guesses"][0]["text"],
        "다시 촬영해야 할 것으로 보입니다."
    );
    assert_eq!(
        cards(&summary["guesses"][0]["facts"]),
        [(
            "report/judgment".to_owned(),
            "/verdict".to_owned(),
            json!("reshoot")
        )],
        "{summary}"
    );

    let token = RawAnswer {
        reply: Some("{{vehicle:3}}를 점검했습니다.".to_owned()),
        facts: vec![fact("report/sortie", "/flight_s")],
        guesses: Vec::new(),
        next_checks: Vec::new(),
    };
    server.summary_answers(Ok(token.clone()));
    let report = server.reported().await;
    let summary = written(&report);
    assert_eq!(summary["reply"], "3번 기체를 점검했습니다.", "{summary}");
    assert_eq!(summary["facts"][0]["source_id"], "report/sortie");
    assert_eq!(
        summary["facts"][0]["vehicle"],
        Value::Null,
        "a card from the sortie row names no vehicle"
    );

    *server.stand.fleet.lock().unwrap() = BTreeMap::new();
    server.summary_answers(Ok(token));
    let report = server.reported().await;
    let summary = written(&report);
    assert_eq!(summary["reply"], Value::Null, "{summary}");
    assert_eq!(summary["withheld"], json!({ "reason": "unknown_vehicle" }));
}

// ---------------------------------------------------------------------------------------------
// R11.

#[tokio::test]
async fn a_resume_chain_report_shows_the_chain() {
    let server = server().await;
    let chain = fixture("synthetic_resume_group_resumed");
    assert_eq!(
        chain["group_sortie_ids"],
        json!(["s-1", "s-2"]),
        "the fixture's premise"
    );
    server.view(Answer::Json(StatusCode::OK, view("dev-9", "s-2")));
    server.judgment(Answer::Json(StatusCode::OK, judged(&chain)));

    let (status, report) = server.report(Some("operator"), "dev-9", "s-2").await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_same(
        &report["judgment"],
        &expected_judged(&judged(&chain)),
        "the chain's judgment",
    );
    let header = row(&report, "report/judgment").expect("a judgment row");
    for key in ["root_device_id", "root_sortie_id", "group_sortie_ids"] {
        assert_eq!(header[key], chain[key], "{key}");
        assert_eq!(report["judgment"][key], chain[key], "{key}");
    }
    let areas = chain["areas"].as_array().unwrap();
    assert!(!areas.is_empty());
    for (i, area) in areas.iter().enumerate() {
        let shown = row(&report, &format!("report/judgment/areas/{i}"))
            .unwrap_or_else(|| panic!("area row {i}"));
        assert_eq!(shown["sortie_id"], area["sortie_id"], "area {i}");
    }
    let asked = server.codex.requests.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        serde_json::to_value(&asked[0].evidence).unwrap(),
        report["evidence"]
    );
    assert_eq!(asked[0].utterance, REPORT_ASK);
    assert!(
        REPORT_ASK.contains("group_sortie_ids"),
        "the ask says when the totals are the chain's: {REPORT_ASK:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// R12.

#[tokio::test(start_paused = true)]
async fn a_read_past_its_deadline_is_unavailable() {
    let server = server().await;
    server.view(Answer::Never);
    let (status, error) = server.report(Some("operator"), "dev", "sortie").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
    assert_eq!(error["code"], "flight_report_unavailable");
    assert_eq!(error["params"], json!({ "reason": "unreadable" }));
    let paths: Vec<String> = server.reads().into_iter().map(|seen| seen.path).collect();
    assert_eq!(paths, ["/api/ops/v1/sorties/dev/sortie"]);
    assert!(server.asked().is_empty());

    server.view(Answer::Json(StatusCode::OK, view("dev", "sortie")));
    server.judgment(Answer::Never);
    let report = server.reported().await;
    assert_never_judged(
        &report,
        &json!({ "state": "unavailable", "code": "timeout" }),
        "a judgment past its deadline",
    );
}
