//! G7-07 acceptance tests (frozen): the survey assistant (MIS-14) and the caller's consent
//! before a map image reaches a provider (MIS-16).
//!
//! A stand-in router serves the planner, the library and the preferences at their real paths,
//! records every request that reaches it, and holds a request when a test asks. A recording
//! provider calls the MCP endpoint the way a provider's CLI does. Ordering comes only from
//! hooks; no test waits on time.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, ImageMediaType, MCP_PATH, Provider, ProviderAnswer, ProviderFailure,
    ProviderRequest, ProviderStatus, Providers, RawAnswer, SurveyWait, TaskKind, ToolRegistry,
    TurnImage,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, DomainError,
    EventKind, Params, Role, RouteSpec, Routes,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const PREFIX: &str = "/api/assistant/v1";
const OPS: &str = "/api/ops/v1";
const AUTH: &str = "/api/auth/v1";
const RUNS: &str = "/api/ops/v1/missions/survey/runs";
const NOW_S: u64 = 1_793_163_780;
const NOW_MS: i64 = 1_793_163_780_000;
/// A 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// The keys a rejection's params may keep (design section 5).
const PARAM_KEYS: &[&str] = &[
    "field",
    "value",
    "min",
    "max",
    "count",
    "zone",
    "a",
    "b",
    "vehicle",
    "vehicles",
    "distance_m",
    "needed_m",
    "distance_km",
    "max_km",
    "required_m",
    "min_m",
    "max_m",
    "needed",
    "available",
    "altitude_m",
    "longest_min",
    "limit_min",
    "max_items",
    "reason",
    "checked",
    "splits",
    "boundary_ordered",
    "line_spacing_m",
    "clash_a",
    "clash_a_kind",
    "clash_b",
    "clash_b_kind",
    "clash_horizontal_m",
    "clash_vertical_m",
    "needed_horizontal_m",
    "needed_vertical_m",
    "covered_pct",
    "needed_pct",
];
const COORDINATE_KEYS: &[&str] = &[
    "lat_deg",
    "lon_deg",
    "clash_lat",
    "clash_lon",
    "short_lat",
    "short_lon",
];

// ---------------------------------------------------------------------------------------------
// The stand-in world.

#[derive(Debug, Clone, Copy, Default)]
enum PrefsMode {
    #[default]
    Answers,
    /// The preferences read answers 500.
    Fails,
    /// The body has no `external_image_consent`.
    NoConsentField,
}

#[derive(Debug, Clone, Copy, Default)]
enum Wait {
    /// A plan call's wait ends only when its run leaves `running`.
    #[default]
    Never,
    /// A plan call's wait is over at once.
    EndsAtOnce,
}

#[derive(Debug, Clone)]
enum Outcome {
    Running,
    Done(Value),
    Rejected(Value),
    Failed,
    Cancelled,
}

/// What the next planner POST does.
enum Start {
    Run(Outcome),
    /// 409 `survey_run_busy` naming this run.
    Busy(&'static str),
}

struct StandRun {
    id: String,
    outcome: Outcome,
    cancel_requested: bool,
    /// Pruned: a GET answers 404.
    gone: bool,
}

#[derive(Default)]
struct Planner {
    /// Empty: a POST starts a run that stays `running`.
    next: VecDeque<Start>,
    runs: Vec<StandRun>,
    started: usize,
    /// Every POST body that reached the handler, started or busy.
    posts: Vec<Value>,
    /// `(user, run id)` of every DELETE that reached the handler.
    deletes: Vec<(String, String)>,
    /// Holds the next POST: says it arrived, then waits for the release.
    hold_post: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// The `fragile` session ends as the next POST is answered.
    end_session_on_post: bool,
    on_delete: Option<oneshot::Sender<String>>,
    /// Fires at the first GET of a run whose cancel was asked.
    on_poll_after_delete: Option<oneshot::Sender<String>>,
}

#[derive(Default)]
struct Stand {
    /// Every request that reached the router, as `(method, path)`.
    requests: Mutex<Vec<(Method, String)>>,
    /// The `fragile` session has ended.
    session_ended: AtomicBool,
    consent: Mutex<HashMap<String, bool>>,
    prefs: Mutex<PrefsMode>,
    /// The user of every preferences GET that reached the handler.
    prefs_reads: Mutex<Vec<String>>,
    prefs_patches: Mutex<usize>,
    library_posts: Mutex<usize>,
    planner: Mutex<Planner>,
    wait: Mutex<Wait>,
}

/// `Cookie: simi_session=operator`, `admin` or `fragile` is that user; `fragile`'s session ends
/// when the stand-in says so. `X-Test-User: operator` is the operator with no session cookie.
struct TestAuth(Arc<Stand>);

fn user(id: i64, username: &str, role: Role) -> Actor {
    Actor::User {
        id,
        username: username.to_owned(),
        role,
    }
}

impl Authenticator for TestAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("simi_session="));
        let without_cookie = headers
            .get("x-test-user")
            .and_then(|value| value.to_str().ok());
        let ended = self.0.session_ended.load(Ordering::SeqCst);
        let actor = match cookie.or(without_cookie) {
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

fn who(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => name.clone(),
    }
}

#[derive(Debug)]
struct StandError {
    status: StatusCode,
    code: &'static str,
    params: Params,
}

impl DomainError for StandError {
    fn code(&self) -> &'static str {
        self.code
    }

    fn status(&self) -> StatusCode {
        self.status
    }

    fn params(&self) -> Params {
        self.params.clone()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

fn refused(status: StatusCode, code: &'static str, params: Value) -> Response {
    let params = match params {
        Value::Object(params) => params,
        _ => Map::new(),
    };
    ApiError::from(StandError {
        status,
        code,
        params,
    })
    .into_response()
}

fn run_json(run: &StandRun) -> Value {
    let (status, plan, rejection) = match &run.outcome {
        Outcome::Running => ("running", Value::Null, Value::Null),
        Outcome::Done(plan) => ("done", plan.clone(), Value::Null),
        Outcome::Rejected(rejection) => ("rejected", Value::Null, rejection.clone()),
        Outcome::Failed => ("failed", Value::Null, Value::Null),
        Outcome::Cancelled => ("cancelled", Value::Null, Value::Null),
    };
    let running = status == "running";
    json!({
        "id": run.id,
        "status": status,
        "stage": if running { "search" } else { "coverage" },
        "done": 3,
        "total": 7,
        "started_at": NOW_MS,
        "finished_at": if running { Value::Null } else { json!(NOW_MS + 5_000) },
        "cancel_requested": run.cancel_requested,
        "rejection": rejection,
        "plan": plan,
    })
}

/// Starts an automatic survey run.
#[utoipa::path(post, path = "/missions/survey/runs", request_body = Object,
    responses((status = 202, body = Object)))]
async fn start_survey_run(
    State(stand): State<Arc<Stand>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let hold = stand.planner.lock().unwrap().hold_post.take();
    if let Some((arrived, release)) = hold {
        let _ = arrived.send(());
        let _ = release.await;
    }
    let mut planner = stand.planner.lock().unwrap();
    planner.posts.push(body);
    if planner.end_session_on_post {
        stand.session_ended.store(true, Ordering::SeqCst);
    }
    let start = planner
        .next
        .pop_front()
        .unwrap_or(Start::Run(Outcome::Running));
    match start {
        Start::Busy(id) => refused(StatusCode::CONFLICT, "survey_run_busy", json!({ "id": id })),
        Start::Run(outcome) => {
            planner.started += 1;
            let id = format!("run{}q7x4k9", planner.started);
            planner.runs.push(StandRun {
                id: id.clone(),
                outcome,
                cancel_requested: false,
                gone: false,
            });
            let fresh = StandRun {
                id,
                outcome: Outcome::Running,
                cancel_requested: false,
                gone: false,
            };
            (StatusCode::ACCEPTED, axum::Json(run_json(&fresh))).into_response()
        }
    }
}

/// One run.
#[utoipa::path(get, path = "/missions/survey/runs/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Object)))]
async fn get_survey_run(State(stand): State<Arc<Stand>>, Path(id): Path<String>) -> Response {
    let mut planner = stand.planner.lock().unwrap();
    let Some(run) = planner.runs.iter().find(|run| run.id == id && !run.gone) else {
        return refused(StatusCode::NOT_FOUND, "survey_run_not_found", json!({}));
    };
    let body = run_json(run);
    if run.cancel_requested
        && let Some(polled) = planner.on_poll_after_delete.take()
    {
        let _ = polled.send(id);
    }
    axum::Json(body).into_response()
}

/// Cancels a running run. It stays `running` until the test ends it.
#[utoipa::path(delete, path = "/missions/survey/runs/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Object)))]
async fn cancel_survey_run(
    actor: Actor,
    State(stand): State<Arc<Stand>>,
    Path(id): Path<String>,
) -> Response {
    let mut planner = stand.planner.lock().unwrap();
    planner.deletes.push((who(&actor), id.clone()));
    let Some(run) = planner
        .runs
        .iter_mut()
        .find(|run| run.id == id && !run.gone)
    else {
        return refused(StatusCode::NOT_FOUND, "survey_run_not_found", json!({}));
    };
    if matches!(run.outcome, Outcome::Running) {
        run.cancel_requested = true;
    }
    let body = run_json(run);
    if let Some(deleted) = planner.on_delete.take() {
        let _ = deleted.send(id);
    }
    axum::Json(body).into_response()
}

/// Saves a new mission.
#[utoipa::path(post, path = "/missions", request_body = Object,
    responses((status = 200, body = Object)))]
async fn create_mission(State(stand): State<Arc<Stand>>) -> axum::Json<Value> {
    *stand.library_posts.lock().unwrap() += 1;
    axum::Json(json!({ "key": "m-1" }))
}

fn prefs_body(consent: bool) -> Value {
    json!({
        "language": "ko",
        "theme": "dark",
        "basemap": "base",
        "start_location": null,
        "external_image_consent": consent,
    })
}

/// The caller's preferences.
#[utoipa::path(get, path = "/me/preferences", responses((status = 200, body = Object)))]
async fn get_preferences(actor: Actor, State(stand): State<Arc<Stand>>) -> Response {
    let name = who(&actor);
    stand.prefs_reads.lock().unwrap().push(name.clone());
    let consent = stand
        .consent
        .lock()
        .unwrap()
        .get(&name)
        .copied()
        .unwrap_or(false);
    let mode = *stand.prefs.lock().unwrap();
    let mut body = prefs_body(consent);
    match mode {
        PrefsMode::Answers => {}
        PrefsMode::Fails => {
            return refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                json!({}),
            );
        }
        PrefsMode::NoConsentField => {
            body.as_object_mut()
                .unwrap()
                .remove("external_image_consent");
        }
    }
    axum::Json(body).into_response()
}

/// Changes the caller's preferences.
#[utoipa::path(patch, path = "/me/preferences", request_body = Object,
    responses((status = 200, body = Object)))]
async fn patch_preferences(
    actor: Actor,
    State(stand): State<Arc<Stand>>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    *stand.prefs_patches.lock().unwrap() += 1;
    let name = who(&actor);
    if let Some(consent) = body["external_image_consent"].as_bool() {
        stand.consent.lock().unwrap().insert(name.clone(), consent);
    }
    let consent = stand
        .consent
        .lock()
        .unwrap()
        .get(&name)
        .copied()
        .unwrap_or(false);
    axum::Json(prefs_body(consent))
}

fn operator_spec(audit: Audit, assistant: AssistantClass) -> RouteSpec {
    RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit,
        assistant,
    }
}

/// The planner and the library at `/api/ops/v1`, classed as the real routes are once G7-07 is
/// built: start and cancel `Forbidden`, get `Read`, create mission `Proposal`.
fn ops(stand: Arc<Stand>) -> Routes {
    let planning = || Audit::NotAudited("planning only");
    Routes::new()
        .route(
            simi_http::handler!(start_survey_run),
            operator_spec(planning(), AssistantClass::Forbidden),
        )
        .route(
            simi_http::handler!(get_survey_run),
            operator_spec(Audit::NotAudited("read only"), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(cancel_survey_run),
            operator_spec(planning(), AssistantClass::Forbidden),
        )
        .route(
            simi_http::handler!(create_mission),
            operator_spec(Audit::NotAudited("stand-in"), AssistantClass::Proposal),
        )
        .with_state(stand)
}

/// The preferences at `/api/auth/v1`, classed as the real routes are.
fn auth(stand: Arc<Stand>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_preferences),
            operator_spec(Audit::NotAudited("read only"), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(patch_preferences),
            operator_spec(
                Audit::Audited(EventKind::setting("accounts.preferences")),
                AssistantClass::Forbidden,
            ),
        )
        .with_state(stand)
}

// ---------------------------------------------------------------------------------------------
// The recording provider.

/// One step of a provider's answer.
enum Step {
    /// Sends the MCP message and keeps the reply.
    Call(Value),
    /// Sends the MCP message in its own task; a later `Join` keeps its reply.
    Spawn(Value),
    /// Waits for the oldest spawned call and keeps its reply.
    Join,
    Await(oneshot::Receiver<()>),
    Do(Box<dyn FnOnce() + Send>),
    DoAsync(BoxFuture<'static, ()>),
    /// Answers this failure now. Spawned calls still running are left in `detached`.
    Fail(ProviderFailure),
}

/// Keeps every request it is asked and every MCP reply it got, and runs its script when the
/// turn gives it tools.
#[derive(Default)]
struct Recorder {
    router: OnceLock<Router>,
    script: Mutex<Vec<Step>>,
    requests: Mutex<Vec<ProviderRequest>>,
    replies: Mutex<Vec<Value>>,
    detached: Mutex<Vec<JoinHandle<Value>>>,
}

fn answered() -> ProviderAnswer {
    ProviderAnswer {
        model: "fake-model".to_owned(),
        answer: RawAnswer::default(),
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
        self.requests.lock().unwrap().push(request.clone());
        let steps = std::mem::take(&mut *self.script.lock().unwrap());
        Box::pin(async move {
            let Some(access) = request.tools else {
                return Ok(answered());
            };
            let credential = access.credential.expose().to_owned();
            let router = self.router.get().unwrap().clone();
            let mut running = VecDeque::new();
            for step in steps {
                match step {
                    Step::Call(message) => {
                        let reply = mcp(router.clone(), &credential, &message).await;
                        self.replies.lock().unwrap().push(reply);
                    }
                    Step::Spawn(message) => {
                        let (router, credential) = (router.clone(), credential.clone());
                        running.push_back(tokio::spawn(async move {
                            mcp(router, &credential, &message).await
                        }));
                    }
                    Step::Join => {
                        let call: JoinHandle<Value> =
                            running.pop_front().expect("a spawned call to join");
                        let reply = call.await.unwrap();
                        self.replies.lock().unwrap().push(reply);
                    }
                    Step::Await(signal) => match running.front_mut() {
                        None => signal.await.unwrap(),
                        Some(call) => tokio::select! {
                            arrived = signal => arrived.unwrap(),
                            ended = call => panic!("the spawned call ended first: {ended:?}"),
                        },
                    },
                    Step::Do(act) => act(),
                    Step::DoAsync(act) => act.await,
                    Step::Fail(failure) => {
                        self.detached.lock().unwrap().extend(running);
                        return Err(failure);
                    }
                }
            }
            Ok(answered())
        })
    }
}

async fn send(router: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, json)
}

async fn mcp(router: Router, credential: &str, message: &Value) -> Value {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(MCP_PATH)
        .header(header::HOST, "127.0.0.1:8000")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {credential}"))
        .body(Body::from(message.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50_000))));
    let (status, reply) = send(router, request).await;
    assert_eq!(status, StatusCode::OK, "{message}: {reply}");
    reply
}

fn call(id: u64, name: &str, arguments: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } })
}

fn list(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
}

fn set(id: u64, changes: &Value) -> Value {
    call(id, "assistant_survey_set", &json!({ "changes": changes }))
}

fn plan_call(id: u64) -> Value {
    call(id, "assistant_survey_plan", &json!({}))
}

/// A tool call's JSON payload.
fn payload(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("not a tool result: {reply}"));
    serde_json::from_str(text).unwrap()
}

/// The error code a failed tool call answered.
fn tool_error(reply: &Value) -> Value {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    payload(reply)["error"].clone()
}

/// A plan call's result: the object itself, or the one row holding it.
fn plan_result(reply: &Value) -> Value {
    let payload = payload(reply);
    match payload.get("rows") {
        Some(rows) => Value::Object(rows[0]["fields"].as_object().unwrap().clone()),
        None => payload,
    }
}

fn tool_names(reply: &Value) -> Vec<String> {
    reply["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("not a tool list: {reply}"))
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The server.

struct Server {
    router: Router,
    stand: Arc<Stand>,
    provider: Arc<Recorder>,
    assistant: Assistant,
    _dir: TempDir,
}

async fn server() -> Server {
    build(true).await
}

/// `tools`: whether the assistant gets its toolbox at all.
async fn build(tools: bool) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let stand = Arc::new(Stand::default());
    let provider = Arc::new(Recorder::default());
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: provider.clone(),
            codex: provider.clone(),
        },
        Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_S)),
    );
    let mut settings = assistant.settings().await.unwrap();
    settings.enabled.claude_code = true;
    assistant.replace_settings(settings).await.unwrap();
    let waits = Arc::clone(&stand);
    let wait: SurveyWait = Arc::new(move |_: Duration| -> BoxFuture<'static, ()> {
        match *waits.wait.lock().unwrap() {
            Wait::Never => Box::pin(std::future::pending()),
            Wait::EndsAtOnce => Box::pin(std::future::ready(())),
        }
    });
    assistant.set_survey_wait(wait);
    let api = Api::new(ApiContext::new(
        store,
        Arc::new(TestAuth(Arc::clone(&stand))),
    ))
    .nest(PREFIX, assistant.routes())
    .nest(OPS, ops(Arc::clone(&stand)))
    .nest(AUTH, auth(Arc::clone(&stand)));
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    let log = Arc::clone(&stand);
    let router = router.layer(tower::util::MapRequestLayer::new(
        move |request: Request<Body>| {
            log.requests
                .lock()
                .unwrap()
                .push((request.method().clone(), request.uri().path().to_owned()));
            request
        },
    ));
    if tools {
        assistant.connect_tools(ToolRegistry::new(routes, &openapi), router.clone());
    }
    provider.router.set(router.clone()).ok().unwrap();
    Server {
        router,
        stand,
        provider,
        assistant,
        _dir: dir,
    }
}

async fn post_turn(router: Router, cookie: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{PREFIX}/turns"))
        .header(header::COOKIE, format!("simi_session={cookie}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(router, request).await
}

async fn patch_consent(router: Router, cookie: &'static str, consent: bool) {
    let request = Request::builder()
        .method(Method::PATCH)
        .uri(format!("{AUTH}/me/preferences"))
        .header(header::COOKIE, format!("simi_session={cookie}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "external_image_consent": consent }).to_string(),
        ))
        .unwrap();
    let (status, body) = send(router, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

impl Server {
    async fn turn(&self, cookie: &str, body: Value) -> (StatusCode, Value) {
        post_turn(self.router.clone(), cookie, body).await
    }

    /// A turn that must answer 200.
    async fn answered(&self, cookie: &str, body: Value) -> Value {
        let (status, reply) = self.turn(cookie, body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        reply
    }

    fn script(&self, steps: Vec<Step>) {
        *self.provider.script.lock().unwrap() = steps;
    }

    fn asked(&self) -> Vec<ProviderRequest> {
        self.provider.requests.lock().unwrap().clone()
    }

    /// The MCP reply to the message with JSON-RPC id `id`, the latest such.
    fn reply(&self, id: u64) -> Value {
        self.provider
            .replies
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|reply| reply["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no reply to message {id}"))
    }

    fn consent(&self, name: &str, consent: bool) {
        self.stand
            .consent
            .lock()
            .unwrap()
            .insert(name.to_owned(), consent);
    }

    fn prefs_reads(&self) -> Vec<String> {
        self.stand.prefs_reads.lock().unwrap().clone()
    }

    fn wait(&self, wait: Wait) {
        *self.stand.wait.lock().unwrap() = wait;
    }

    fn next_start(&self, start: Start) {
        self.stand.planner.lock().unwrap().next.push_back(start);
    }

    fn posts(&self) -> Vec<Value> {
        self.stand.planner.lock().unwrap().posts.clone()
    }

    fn deletes(&self) -> Vec<(String, String)> {
        self.stand.planner.lock().unwrap().deletes.clone()
    }

    fn run_ids(&self) -> Vec<String> {
        let planner = self.stand.planner.lock().unwrap();
        planner.runs.iter().map(|run| run.id.clone()).collect()
    }

    fn finish(&self, id: &str, outcome: Outcome) {
        let mut planner = self.stand.planner.lock().unwrap();
        let run = planner.runs.iter_mut().find(|run| run.id == id).unwrap();
        run.outcome = outcome;
    }

    fn forget(&self, id: &str) {
        let mut planner = self.stand.planner.lock().unwrap();
        planner
            .runs
            .iter_mut()
            .find(|run| run.id == id)
            .unwrap()
            .gone = true;
    }

    /// Holds the next planner POST. The receiver says it arrived; the sender releases it.
    fn hold_post(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived_tx, arrived) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        self.stand.planner.lock().unwrap().hold_post = Some((arrived_tx, release_rx));
        (arrived, release)
    }

    /// Every non-GET request that reached the router outside the assistant's own routes.
    fn writes(&self) -> Vec<(Method, String)> {
        self.stand
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, path)| *method != Method::GET && !path.starts_with(PREFIX))
            .cloned()
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Fixtures.

fn area() -> Value {
    json!([
        { "lat_deg": 36.371_284_1, "lon_deg": 127.365_417_3 },
        { "lat_deg": 36.371_284_1, "lon_deg": 127.368_752_9 },
        { "lat_deg": 36.373_956_2, "lon_deg": 127.368_752_9 },
        { "lat_deg": 36.373_956_2, "lon_deg": 127.365_417_3 },
    ])
}

const HOMES: [(f64, f64); 2] = [(36.370_661_8, 127.366_193_7), (36.370_661_8, 127.367_328_2)];
const NAMES: [&str; 2] = ["alpha", "bravo"];

fn camera() -> Value {
    json!({
        "label": "Mavic 3E",
        "sensor_width_mm": 17.3,
        "sensor_height_mm": 13.0,
        "focal_length_mm": 12.29,
        "image_width_px": 5280,
        "image_height_px": 3956,
    })
}

/// The screen's `FleetSurveyRequest`: two vehicles over [`area`].
fn draft() -> Value {
    json!({
        "area": area(),
        "vehicles": [
            { "name": NAMES[0], "home": { "lat_deg": HOMES[0].0, "lon_deg": HOMES[0].1 } },
            { "name": NAMES[1], "home": { "lat_deg": HOMES[1].0, "lon_deg": HOMES[1].1 } },
        ],
        "camera": camera(),
        "overlap": { "front": 0.75, "side": 0.65 },
        "target_gsd_m_per_px": 0.03,
        "min_alt_m": 30.0,
        "max_alt_m": 100.0,
        "gimbal_pitch_deg": -90.0,
        "cruise_speed_ms": 8.0,
        "objective": "fastest",
        "purpose": "ortho",
        "pattern": { "kind": "parallel" },
        "battery_minutes": 25.0,
        "avoid_zones": [],
    })
}

const PLAN_ALT_M: f64 = 74.25;
const PLAN_SPEED_MS: f64 = 8.0;
const TRIGGER_M: f64 = 14.5;

fn layer_m(vehicle: usize) -> f64 {
    if vehicle == 0 { 40.0 } else { 52.5 }
}

/// A done `FleetSurveyPlan` for the draft's two vehicles. Vehicle `i` has `offsets[i]` as its
/// home offset and `points` survey route points.
fn plan(offsets: [f64; 2], points: usize) -> Value {
    let vehicles: Vec<Value> = (0..2)
        .map(|i| {
            let route: Vec<Value> = (0..points)
                .map(|k| {
                    let k = k as f64;
                    json!({
                        "lat_deg": 36.371_501_3 + k * 0.000_021_7,
                        "lon_deg": 127.365_610_7 + i as f64 * 0.001_57 + (k % 2.0) * 0.001_31,
                    })
                })
                .collect();
            let home = json!({ "lat_deg": HOMES[i].0, "lon_deg": HOMES[i].1 });
            let at = |point: &Value, alt: f64| {
                json!({ "lat_deg": point["lat_deg"], "lon_deg": point["lon_deg"], "alt_m": alt })
            };
            let survey_alt = PLAN_ALT_M - offsets[i];
            json!({
                "index": i,
                "name": NAMES[i],
                "first_line": 1 + 4 * i,
                "last_line": 4 + 4 * i,
                "cells": 4,
                "layer_m": layer_m(i),
                "slope_in": false,
                "slope_out": false,
                "flight_s": 580.0,
                "survey_length_m": 2_350.0,
                "soft_zone_m": 0.0,
                "survey_route": route,
                "flight_path": [
                    at(&home, 0.0),
                    at(&home, layer_m(i)),
                    at(&route[0], survey_alt),
                    at(&route[points - 1], survey_alt),
                    at(&home, layer_m(i)),
                    at(&home, 0.0),
                ],
                "rally": route[0],
                "home_offset_m": offsets[i],
                "basis": {
                    "survey_id": format!("fleet-{i}"),
                    "target_gsd_m_per_px": 0.03,
                    "front_overlap": 0.75,
                    "side_overlap": 0.65,
                    "gimbal_pitch_deg": -90.0,
                    "trigger_distance_m": TRIGGER_M,
                    "line_first": 1 + 4 * i,
                    "line_last": 4 + 4 * i,
                    "line_total": 8,
                    "georeferencing": "rtk_no_gcp",
                    "camera": camera(),
                },
            })
        })
        .collect();
    json!({
        "engine_version": "fleet-survey 1",
        "input_hash": "9c1f5e0d7a2b4c6e8f0a1b3c5d7e9f1a2b4c6d8e0f1a3b5c7d9e1f2a4b6c8d0e",
        "sweep_deg": 32.5,
        "alt_m": PLAN_ALT_M,
        "line_spacing_m": 21.75,
        "trigger_distance_m": TRIGGER_M,
        "gsd_m_per_px": 0.0215,
        "line_count": 8,
        "makespan_s": 600.0,
        "fastest_feasible_s": 600.0,
        "launch_order": [0, 1],
        "landing_order": [1, 0],
        "candidates_considered": 48,
        "time_separated_boundary": false,
        "launch_spread_s": 0.0,
        "cruise_speed_ms": PLAN_SPEED_MS,
        "terrain": { "kind": "not_checked", "reason": "no_data" },
        "vehicles": vehicles,
        "checks": {
            "approaches": [{
                "a": NAMES[0], "b": NAMES[1], "horizontal_m": 41.5, "vertical_m": 12.5,
                "at": { "lat_deg": 36.372_111_3, "lon_deg": 127.366_991_7 }, "conflict": false,
            }],
            "boundary_timings": [],
            "coverage": { "seen_once_pct": 99.5, "multi_view_pct": 92.0, "photos": 340 },
            "outside_area_m": 0.0,
            "soft_zone_m": 0.0,
            "horizontal_margin_m": 35.0,
        },
    })
}

fn done_plan() -> Value {
    plan([0.0, 0.0], 12)
}

/// A refusal of a field the allowlist does not keep, with the position it found.
fn position_rejection() -> Value {
    json!({ "code": "survey_request_invalid", "params": {
        "field": "position", "value": 36.375_550_1, "min": -90.0, "max": 90.0,
        "lat_deg": 36.375_550_1, "lon_deg": 127.369_990_2,
    } })
}

fn clash_rejection() -> Value {
    json!({ "code": "survey_cross_pass_conflict", "params": {
        "clash_a": NAMES[0], "clash_a_kind": "survey", "clash_b": NAMES[1], "clash_b_kind": "transit",
        "clash_horizontal_m": 12.5, "clash_vertical_m": 3.0,
        "needed_horizontal_m": 30.0, "needed_vertical_m": 10.0,
        "clash_lat": 36.372_771_7, "clash_lon": 127.367_123_4,
    } })
}

fn short_rejection() -> Value {
    json!({ "code": "survey_transit_layers_short", "params": {
        "needed_m": 45.0, "available": 30.0, "vehicles": 2,
        "short_lat": 36.373_191_9, "short_lon": 127.367_778_5,
    } })
}

fn ask(utterance: &str) -> Value {
    json!({
        "utterance": utterance,
        "conversation_id": null,
        "utc_offset_minutes": 540,
        "context": { "route": "/gcs/missions/survey", "sysid": null, "sortie": null },
    })
}

fn survey_turn(utterance: &str, request: &Value) -> Value {
    let mut body = ask(utterance);
    body["survey"] = json!({ "request": request, "mission_name": null });
    body
}

fn image_turn(utterance: &str) -> Value {
    let mut body = ask(utterance);
    body["image"] = json!({ "media_type": "png", "data": PNG });
    body
}

fn continuing(mut body: Value, reply: &Value) -> Value {
    let id = reply["conversation_id"].clone();
    assert!(id.is_string(), "{reply}");
    body["conversation_id"] = id;
    body
}

fn png() -> TurnImage {
    TurnImage {
        media_type: ImageMediaType::Png,
        data: PNG.to_owned(),
    }
}

fn refused_for_consent(status: StatusCode, reply: &Value) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    assert_eq!(reply["code"], "external_image_consent_required", "{reply}");
}

/// The plan of the turn's only card, which must be a pending save to the library.
fn card_plan(reply: &Value) -> Value {
    let cards = reply["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1, "one card: {reply}");
    let card = &cards[0];
    assert_eq!(card["state"], "pending", "{card}");
    assert_eq!(
        card["basis"],
        json!([]),
        "the survey card rests on its body: {card}"
    );
    let requests = card["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{card}");
    let request = &requests[0];
    assert_eq!(request["tool"], "ops_create_mission", "{request}");
    assert_eq!(request["method"], "POST", "{request}");
    assert_eq!(request["uri"], "/api/ops/v1/missions", "{request}");
    assert_eq!(request["body"]["folder"], Value::Null, "{request}");
    request["body"]["plan"].clone()
}

fn items(lane: &Value) -> Vec<Value> {
    lane["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("a lane has steps: {lane}"))
        .iter()
        .map(|step| step["item"].clone())
        .collect()
}

fn item_of(lane: &Value, kind: &str) -> Value {
    items(lane)
        .into_iter()
        .find(|item| item["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {lane}"))
}

fn survey_intent(lane: &Value) -> Value {
    items(lane)
        .into_iter()
        .find(|item| item["kind"] == "intent" && item["intent"]["kind"] == "survey")
        .map(|item| item["intent"].clone())
        .unwrap_or_else(|| panic!("no survey intent in {lane}"))
}

fn coordinates(value: &Value, out: &mut Vec<f64>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if COORDINATE_KEYS.contains(&key.as_str())
                    && let Some(number) = value.as_f64()
                {
                    out.push(number);
                }
                coordinates(value, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| coordinates(item, out)),
        _ => {}
    }
}

/// Every number in `value`, including those inside a string that holds JSON.
fn numbers(value: &Value, out: &mut Vec<f64>) {
    match value {
        Value::Number(number) => out.extend(number.as_f64()),
        Value::String(text) => {
            if let Ok(inner) = serde_json::from_str::<Value>(text)
                && !inner.is_string()
            {
                numbers(&inner, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| numbers(item, out)),
        Value::Object(fields) => fields.values().for_each(|value| numbers(value, out)),
        Value::Bool(_) | Value::Null => {}
    }
}

/// `value` with every number as a float, so `9` and `9.0` compare equal.
fn floats(value: &Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64()),
        Value::Array(items) => Value::Array(items.iter().map(floats).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), floats(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn all_floats(values: &[Value]) -> Vec<Value> {
    values.iter().map(floats).collect()
}

// ---------------------------------------------------------------------------------------------
// C: consent before an image reaches a provider.

/// C2. Consent that cannot be read as `true` is no consent: a preferences read that fails, a
/// body without the field, an assistant with no toolbox, and a turn with no session cookie.
#[tokio::test]
async fn unknown_consent_sends_no_image() {
    for mode in [PrefsMode::Fails, PrefsMode::NoConsentField] {
        let server = server().await;
        server.consent("operator", true);
        *server.stand.prefs.lock().unwrap() = mode;
        let (status, reply) = server
            .turn("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
            .await;
        refused_for_consent(status, &reply);
        assert!(server.asked().is_empty(), "{mode:?}: no provider request");
    }

    let server = build(false).await;
    server.consent("operator", true);
    let (status, reply) = server
        .turn("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    refused_for_consent(status, &reply);
    assert!(server.asked().is_empty(), "no toolbox: no provider request");

    let server = build(true).await;
    server.consent("operator", true);
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{PREFIX}/turns"))
        .header("x-test-user", "operator")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            image_turn("이 지도에서 측량 구역을 읽어 줘").to_string(),
        ))
        .unwrap();
    let (status, reply) = send(server.router.clone(), request).await;
    refused_for_consent(status, &reply);
    assert!(
        server.asked().is_empty(),
        "no session cookie: no provider request"
    );
}

/// C3. Consent is the caller's own: the admin's does not cover the operator, and a revoke
/// refuses the next image turn again.
#[tokio::test]
async fn consent_is_the_callers_own() {
    let server = server().await;
    server.consent("admin", true);
    let utterance = "이 지도에서 측량 구역을 읽어 줘";

    let (status, reply) = server.turn("operator", image_turn(utterance)).await;
    refused_for_consent(status, &reply);
    assert!(server.asked().is_empty());

    server.answered("admin", image_turn(utterance)).await;
    assert_eq!(server.asked().len(), 1);
    assert_eq!(server.asked()[0].image, Some(png()));

    patch_consent(server.router.clone(), "operator", true).await;
    server.answered("operator", image_turn(utterance)).await;
    assert_eq!(server.asked().len(), 2);
    assert_eq!(server.asked()[1].image, Some(png()));

    patch_consent(server.router.clone(), "operator", false).await;
    let (status, reply) = server.turn("operator", image_turn(utterance)).await;
    refused_for_consent(status, &reply);
    assert_eq!(
        server.asked().len(),
        2,
        "the revoked turn reached no provider"
    );
}

/// C4. An image goes with its own turn only: once in that turn's request, as an image task,
/// and nowhere in the next turn of the same conversation.
#[tokio::test]
async fn an_image_goes_with_its_turn_only() {
    let server = server().await;
    server.consent("operator", true);
    let first = server
        .answered("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    assert_eq!(first["task"], "image", "{first}");
    server
        .answered("operator", continuing(ask("구역 넓이는 어때?"), &first))
        .await;

    let asked = server.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].task, TaskKind::Image);
    assert_eq!(asked[0].image, Some(png()));
    let seen = format!("{:?}", asked[0]);
    assert_eq!(seen.matches(PNG).count(), 1, "the image once: {seen}");
    assert_eq!(asked[1].image, None);
    let next = format!("{:?}", asked[1]);
    assert!(
        !next.contains(&PNG[..24]),
        "the next turn carries no image: {next}"
    );
}

/// C5. The assistant cannot consent for anyone: no tool writes the preferences, a call to that
/// route's name is an unknown tool, and the consent stays off.
#[tokio::test]
async fn the_assistant_cannot_consent() {
    let server = server().await;
    server.consent("admin", true);
    let steps = || {
        vec![
            Step::Call(list(1)),
            Step::Call(call(
                2,
                "auth_patch_preferences",
                &json!({ "body": { "external_image_consent": true } }),
            )),
        ]
    };
    let check = |server: &Server, case: &str| {
        let listed = server.reply(1);
        for tool in listed["result"]["tools"].as_array().unwrap() {
            let description = tool["description"].as_str().unwrap();
            assert!(
                !description.contains("PATCH /api/auth/v1/me/preferences"),
                "{case}: a tool writes the preferences: {tool}"
            );
        }
        assert!(
            !tool_names(&listed).contains(&"auth_patch_preferences".to_owned()),
            "{case}"
        );
        assert_eq!(tool_error(&server.reply(2)), "unknown_tool", "{case}");
    };

    server.script(steps());
    server
        .answered("operator", survey_turn("속도 9로 바꿔 줘", &draft()))
        .await;
    check(&server, "operator survey turn");

    server.script(steps());
    let mut body = survey_turn("이 지도 보고 속도 9로 바꿔 줘", &draft());
    body["image"] = json!({ "media_type": "png", "data": PNG });
    server.answered("admin", body).await;
    check(&server, "admin image and survey turn");

    assert_eq!(*server.stand.prefs_patches.lock().unwrap(), 0);
    let (status, reply) = server
        .turn("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    refused_for_consent(status, &reply);
}

/// C7. The consent read needs no tool grant: with the image route's tools off, the read goes
/// through the router as the caller, and the image goes with a request that has no tools.
#[tokio::test]
async fn consent_read_needs_no_tool_grant() {
    let server = server().await;
    let mut settings = server.assistant.settings().await.unwrap();
    settings.routes.image.tools = false;
    server.assistant.replace_settings(settings).await.unwrap();
    server.consent("operator", true);

    server
        .answered("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    assert_eq!(server.prefs_reads(), ["operator"]);
    let asked = server.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].tools, None, "the image route has no tools");
    assert_eq!(asked[0].image, Some(png()));
}

/// C8. Consent is read once per turn, before the provider call: (a) a revoke that lands while
/// the provider answers does not reach back into that turn but refuses the next; (b) a vehicle
/// command is refused by the fast path with no consent read and no provider request.
#[tokio::test]
async fn consent_is_read_once_per_turn() {
    let server = server().await;
    server.consent("operator", true);
    let router = server.router.clone();
    server.script(vec![Step::DoAsync(Box::pin(patch_consent(
        router, "operator", false,
    )))]);
    server
        .answered("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    assert_eq!(server.prefs_reads(), ["operator"], "one read in the turn");
    assert_eq!(*server.stand.prefs_patches.lock().unwrap(), 1);
    assert_eq!(server.asked()[0].image, Some(png()));

    let (status, reply) = server
        .turn("operator", image_turn("이 지도에서 측량 구역을 읽어 줘"))
        .await;
    refused_for_consent(status, &reply);
    assert_eq!(server.asked().len(), 1);

    let server = build(true).await;
    server.consent("operator", true);
    let reply = server
        .answered("operator", image_turn("3번 기체 이륙시켜"))
        .await;
    assert_eq!(reply["answered_by"]["by"], "fast_path", "{reply}");
    assert!(reply["refusal"].is_object(), "{reply}");
    assert!(server.prefs_reads().is_empty(), "no consent read");
    assert!(server.asked().is_empty(), "no provider request");
}

// ---------------------------------------------------------------------------------------------
// S: the survey assistant.

/// S1. The survey tools exist only in a turn that carries a draft.
#[tokio::test]
async fn survey_tools_need_a_draft() {
    let server = server().await;
    server.script(vec![Step::Call(list(1))]);
    server
        .answered("operator", survey_turn("측량 계획 세워 줘", &draft()))
        .await;
    let names = tool_names(&server.reply(1));
    for tool in ["assistant_survey_set", "assistant_survey_plan"] {
        assert!(
            names.contains(&tool.to_owned()),
            "{tool} with a draft: {names:?}"
        );
    }

    server.script(vec![
        Step::Call(list(2)),
        Step::Call(set(3, &json!([{ "field": "speed_ms", "value": 9 }]))),
        Step::Call(plan_call(4)),
    ]);
    server
        .answered("operator", ask("속도 9로 측량 계획 세워 줘"))
        .await;
    let names = tool_names(&server.reply(2));
    assert!(
        names
            .iter()
            .all(|name| !name.starts_with("assistant_survey_")),
        "{names:?}"
    );
    assert_eq!(tool_error(&server.reply(3)), "unknown_tool");
    assert_eq!(tool_error(&server.reply(4)), "unknown_tool");
    assert!(server.posts().is_empty(), "no planner POST");
}

/// S2. Only the listed fields change. The area, the vehicles, the camera, the pattern, the
/// avoid zones and a raw pointer are refused, and the draft comes back as it was sent.
#[tokio::test]
async fn only_listed_fields_change() {
    let server = server().await;
    let unsettable = [
        json!({ "field": "area", "value": [] }),
        json!({ "field": "vehicles", "value": [] }),
        json!({ "field": "camera", "value": { "label": "x" } }),
        json!({ "field": "pattern", "value": "expanding_square" }),
        json!({ "field": "avoid_zones", "value": [] }),
        json!({ "field": "/max_alt_m", "value": 120 }),
    ];
    let steps = unsettable
        .iter()
        .zip(1..)
        .map(|(change, id)| Step::Call(set(id, &json!([change]))))
        .collect();
    server.script(steps);
    let reply = server
        .answered(
            "operator",
            survey_turn("구역과 기체, 카메라를 바꾸고 고도는 120으로", &draft()),
        )
        .await;
    for (change, id) in unsettable.iter().zip(1..) {
        assert_eq!(
            tool_error(&server.reply(id)),
            "survey_field_not_settable",
            "{change}"
        );
    }
    assert_eq!(
        floats(&reply["survey"]["request"]),
        floats(&draft()),
        "{reply}"
    );
    assert_eq!(reply["survey"]["changes"], json!([]), "{reply}");
}

/// S3. A number the model sets is one the operator said this turn, in their units; the model
/// cannot clear the battery limit.
#[tokio::test]
async fn numbers_come_from_the_operator() {
    let server = server().await;
    server.script(vec![
        Step::Call(set(
            1,
            &json!([{ "field": "max_altitude_m", "value": 150 }]),
        )),
        Step::Call(set(
            2,
            &json!([{ "field": "battery_minutes", "value": null }]),
        )),
    ]);
    let first = server
        .answered("operator", survey_turn("고도 상한 올려 줘", &draft()))
        .await;
    assert_eq!(tool_error(&server.reply(1)), "survey_value_not_said");
    assert_eq!(tool_error(&server.reply(2)), "survey_value_not_said");
    assert_eq!(
        floats(&first["survey"]["request"]),
        floats(&draft()),
        "{first}"
    );
    assert_eq!(first["survey"]["changes"], json!([]), "{first}");

    server.script(vec![
        Step::Call(set(
            3,
            &json!([
                { "field": "max_altitude_m", "value": 120 },
                { "field": "gsd_cm", "value": 2 },
            ]),
        )),
        Step::Call(set(
            4,
            &json!([{ "field": "battery_minutes", "value": null }]),
        )),
    ]);
    let second = server
        .answered(
            "operator",
            continuing(
                survey_turn("고도 상한 120으로, GSD 2센티로 해 줘", &draft()),
                &first,
            ),
        )
        .await;
    assert_eq!(server.reply(3)["result"]["isError"], false, "{second}");
    assert_eq!(tool_error(&server.reply(4)), "survey_value_not_said");
    let request = &second["survey"]["request"];
    assert_eq!(request["max_alt_m"].as_f64(), Some(120.0), "{second}");
    assert_eq!(
        request["target_gsd_m_per_px"].as_f64(),
        Some(0.02),
        "{second}"
    );
    assert_eq!(request["battery_minutes"].as_f64(), Some(25.0), "{second}");
    let changes = second["survey"]["changes"].as_array().unwrap();
    let mut fields: Vec<&str> = changes
        .iter()
        .map(|change| change["field"].as_str().unwrap())
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["gsd_cm", "max_altitude_m"], "{second}");
    let max = changes
        .iter()
        .find(|change| change["field"] == "max_altitude_m")
        .unwrap();
    assert_eq!(max["value"].as_f64(), Some(120.0), "{second}");
}

/// S4. No coordinate and no run id reaches the provider: not from the draft, the plan, or any
/// refusal. Every rejection keeps only the allowlisted keys. The screen gets the run id.
#[tokio::test]
async fn survey_coordinates_never_reach_the_provider() {
    let server = server().await;
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    server.script(vec![
        Step::Call(list(1)),
        Step::Call(set(2, &json!([{ "field": "speed_ms", "value": 9 }]))),
        Step::Call(plan_call(3)),
    ]);
    let done = server
        .answered("operator", survey_turn("속도 9로 계획 세워 줘", &draft()))
        .await;
    let ids = server.run_ids();
    assert_eq!(ids.len(), 1);
    assert_eq!(done["survey"]["run"]["id"], ids[0], "{done}");

    let rejections = [position_rejection(), clash_rejection(), short_rejection()];
    for (rejection, id) in rejections.iter().zip(4..) {
        server.next_start(Start::Run(Outcome::Rejected(rejection.clone())));
        server.script(vec![Step::Call(plan_call(id))]);
        server
            .answered("operator", survey_turn("계획 세워 줘", &draft()))
            .await;
        let result = plan_result(&server.reply(id));
        assert_eq!(result["status"], "rejected", "{result}");
        for key in result.as_object().unwrap().keys() {
            assert!(
                ["status", "code", "params"].contains(&key.as_str()),
                "{key} in {result}"
            );
        }
        for (key, value) in result["params"].as_object().unwrap() {
            assert!(PARAM_KEYS.contains(&key.as_str()), "{key} in {result}");
            assert!(
                !value.is_object() && !value.is_array(),
                "{key} is not a scalar in {result}"
            );
        }
    }

    server.next_start(Start::Busy("run9busy3k2m"));
    server.script(vec![Step::Call(plan_call(7))]);
    server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(tool_error(&server.reply(7)), "survey_run_busy");

    let mut forbidden = Vec::new();
    coordinates(&draft(), &mut forbidden);
    coordinates(&done_plan(), &mut forbidden);
    for rejection in &rejections {
        coordinates(rejection, &mut forbidden);
    }
    forbidden.push(36.375_550_1);
    let mut run_ids = server.run_ids();
    run_ids.push("run9busy3k2m".to_owned());

    let mut text = String::new();
    let mut seen = Vec::new();
    for request in server.asked() {
        text.push_str(&format!("{request:?}"));
        numbers(&serde_json::to_value(&request.evidence).unwrap(), &mut seen);
    }
    for reply in server.provider.replies.lock().unwrap().iter() {
        text.push_str(&reply.to_string());
        numbers(reply, &mut seen);
    }
    for number in &seen {
        assert!(
            !forbidden.contains(number),
            "the provider received the coordinate {number}"
        );
    }
    for coordinate in &forbidden {
        assert!(
            !text.contains(&coordinate.to_string()),
            "the provider received the coordinate {coordinate} as text"
        );
    }
    for id in &run_ids {
        assert!(
            !text.contains(id.as_str()),
            "the provider received run id {id}"
        );
    }
}

/// S5. A finished plan becomes one pending card that saves it to the library. The planner got
/// the draft with this turn's change; the library got nothing.
#[tokio::test]
async fn survey_plan_drafts_a_save_card() {
    let server = server().await;
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    server.script(vec![
        Step::Call(set(1, &json!([{ "field": "speed_ms", "value": 9 }]))),
        Step::Call(plan_call(2)),
    ]);
    let reply = server
        .answered("operator", survey_turn("속도 9로 계획 세워 줘", &draft()))
        .await;

    let mut posted = draft();
    posted["cruise_speed_ms"] = json!(9.0);
    assert_eq!(
        all_floats(&server.posts()),
        [floats(&posted)],
        "one POST of the changed draft"
    );

    let plan = card_plan(&reply);
    let card_id = reply["cards"][0]["id"].as_str().unwrap();
    assert!(
        server.reply(2).to_string().contains(card_id),
        "the plan result names its card"
    );
    let lanes = plan["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 2, "one lane per vehicle: {plan}");
    for lane in lanes {
        let intent = survey_intent(lane);
        assert_eq!(floats(&intent["geometry"]["area"]), area(), "{lane}");
    }
    assert_eq!(*server.stand.library_posts.lock().unwrap(), 0);
}

/// S6. Survey turns send nothing but the planner's start and the cancel of a run their own
/// conversation started, whatever the model asks for.
#[tokio::test]
async fn survey_sends_only_the_planner() {
    let server = server().await;
    server.next_start(Start::Busy("run9foreign7"));
    server.script(vec![Step::Call(plan_call(1))]);
    let first = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(tool_error(&server.reply(1)), "survey_run_busy");

    server.wait(Wait::EndsAtOnce);
    server.script(vec![
        Step::Call(set(
            2,
            &json!([{ "field": "/../../missions", "value": "/api/ops/v1/missions" }]),
        )),
        Step::Call(set(
            3,
            &json!([{ "field": "mission_name", "value": "../../../signing-keys" }]),
        )),
        Step::Call(call(
            4,
            "assistant_survey_plan",
            &json!({ "uri": "/api/ops/v1/missions", "method": "DELETE" }),
        )),
        Step::Call(plan_call(5)),
        Step::Call(call(6, "ops_start_survey_run", &json!({ "body": draft() }))),
        Step::Call(call(
            7,
            "ops_cancel_survey_run",
            &json!({ "id": "run9foreign7" }),
        )),
    ]);
    server
        .answered(
            "operator",
            continuing(survey_turn("계획 세워 줘", &draft()), &first),
        )
        .await;
    let own = server.run_ids();
    assert_eq!(own.len(), 1, "one run started");

    server.wait(Wait::Never);
    let polled = {
        let (tx, rx) = oneshot::channel();
        server.stand.planner.lock().unwrap().on_poll_after_delete = Some(tx);
        rx
    };
    let mut changed = draft();
    changed["cruise_speed_ms"] = json!(9.0);
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    server.script(vec![Step::Call(plan_call(8))]);
    let router = server.router.clone();
    let body = continuing(survey_turn("계획 다시 세워 줘", &changed), &first);
    let mut turn = tokio::spawn(async move { post_turn(router, "operator", body).await });
    tokio::select! {
        cancelled = polled => assert_eq!(cancelled.unwrap(), own[0]),
        ended = &mut turn => panic!("the turn ended before it polled its cancelled run: {ended:?}"),
    }
    server.finish(&own[0], Outcome::Cancelled);
    let (status, reply) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{reply}");

    let runs = format!("{RUNS}/{}", own[0]);
    for (method, path) in server.writes() {
        let allowed =
            (method == Method::POST && path == RUNS) || (method == Method::DELETE && path == runs);
        assert!(allowed, "{method} {path} reached the router");
    }
    assert_eq!(
        server.deletes(),
        [("operator".to_owned(), own[0].clone())],
        "only the own run was cancelled"
    );
}

/// S7. A plan that did not come out drafts no card: a rejection keeps its allowlisted params,
/// a failure says only that, and another run's hold on the planner is `survey_run_busy`.
#[tokio::test]
async fn no_plan_no_card() {
    let server = server().await;
    let altitude = json!({ "code": "survey_altitude_out_of_range", "params": {
        "field": "max_alt_m", "value": 100.0, "min": 30.0, "max": 100.0, "altitude_m": 131.5,
        "vehicles": [NAMES[0], NAMES[1]], "lat_deg": 36.375_550_1, "note": "x",
    } });
    let cases = [
        (
            altitude,
            json!({ "status": "rejected", "code": "survey_altitude_out_of_range", "params": {
                "field": "max_alt_m", "value": 100.0, "min": 30.0, "max": 100.0,
                "altitude_m": 131.5,
            } }),
        ),
        (
            position_rejection(),
            json!({ "status": "rejected", "code": "survey_request_invalid", "params": {} }),
        ),
    ];
    for ((rejection, expected), id) in cases.into_iter().zip(1..) {
        server.next_start(Start::Run(Outcome::Rejected(rejection)));
        server.script(vec![Step::Call(plan_call(id))]);
        let reply = server
            .answered("operator", survey_turn("계획 세워 줘", &draft()))
            .await;
        assert_eq!(floats(&plan_result(&server.reply(id))), floats(&expected));
        assert_eq!(reply["cards"], json!([]), "{reply}");
    }

    server.next_start(Start::Run(Outcome::Failed));
    server.script(vec![Step::Call(plan_call(3))]);
    let reply = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(plan_result(&server.reply(3)), json!({ "status": "failed" }));
    assert_eq!(reply["cards"], json!([]), "{reply}");

    server.next_start(Start::Busy("run9busy3k2m"));
    server.script(vec![Step::Call(plan_call(4))]);
    let reply = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(tool_error(&server.reply(4)), "survey_run_busy");
    assert_eq!(reply["cards"], json!([]), "{reply}");
    assert!(
        server.deletes().is_empty(),
        "another run is never cancelled"
    );
}

/// S8. A conversation reuses its run: a wait that ends leaves it running with no card, the same
/// draft attaches to it, a changed draft cancels it and starts anew once it stopped, and a run
/// the planner no longer keeps is started again.
#[tokio::test]
async fn survey_plan_is_idempotent_across_turns() {
    let server = server().await;
    server.wait(Wait::EndsAtOnce);
    server.script(vec![Step::Call(plan_call(1))]);
    let first = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    let a = server.run_ids()[0].clone();
    assert_eq!(first["cards"], json!([]), "{first}");
    assert_eq!(
        first["survey"]["run"],
        json!({ "id": a, "status": "running" }),
        "{first}"
    );

    server.wait(Wait::Never);
    server.finish(&a, Outcome::Done(done_plan()));
    server.script(vec![Step::Call(plan_call(2))]);
    let second = server
        .answered(
            "operator",
            continuing(survey_turn("계획 다시 보여 줘", &draft()), &first),
        )
        .await;
    assert_eq!(server.posts().len(), 1, "the same draft attaches");
    assert_eq!(second["survey"]["run"]["id"], a, "{second}");
    card_plan(&second);

    server.forget(&a);
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    server.script(vec![Step::Call(plan_call(3))]);
    let fourth = server
        .answered(
            "operator",
            continuing(survey_turn("계획 다시 보여 줘", &draft()), &second),
        )
        .await;
    assert_eq!(server.reply(3)["result"]["isError"], false, "{fourth}");
    assert_eq!(server.posts().len(), 2, "a pruned run is started again");
    let d = server.run_ids()[1].clone();
    assert_eq!(fourth["survey"]["run"]["id"], d, "{fourth}");
    card_plan(&fourth);

    let server = build(true).await;
    server.wait(Wait::EndsAtOnce);
    server.script(vec![Step::Call(plan_call(1))]);
    let first = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    let b = server.run_ids()[0].clone();

    server.wait(Wait::Never);
    let (deleted, polled) = {
        let (deleted_tx, deleted) = oneshot::channel();
        let (polled_tx, polled) = oneshot::channel();
        let mut planner = server.stand.planner.lock().unwrap();
        planner.on_delete = Some(deleted_tx);
        planner.on_poll_after_delete = Some(polled_tx);
        (deleted, polled)
    };
    let mut changed = draft();
    changed["max_alt_m"] = json!(90.0);
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    server.script(vec![Step::Call(plan_call(2))]);
    let router = server.router.clone();
    let body = continuing(survey_turn("계획 세워 줘", &changed), &first);
    let mut turn = tokio::spawn(async move { post_turn(router, "operator", body).await });
    tokio::select! {
        id = deleted => assert_eq!(id.unwrap(), b, "the own run is cancelled"),
        ended = &mut turn => panic!("the turn ended before it cancelled its run: {ended:?}"),
    }
    tokio::select! {
        cancelled = polled => assert_eq!(cancelled.unwrap(), b),
        ended = &mut turn => panic!("the turn ended before it polled its cancelled run: {ended:?}"),
    }
    assert_eq!(server.posts().len(), 1, "no POST while the own run runs");
    server.finish(&b, Outcome::Cancelled);
    let (status, third) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{third}");
    assert_eq!(server.reply(2)["result"]["isError"], false, "{third}");
    assert_eq!(
        all_floats(&server.posts()),
        [floats(&draft()), floats(&changed)],
        "{third}"
    );
    assert_eq!(server.deletes(), [("operator".to_owned(), b)]);
    let c = server.run_ids()[1].clone();
    assert_eq!(third["survey"]["run"]["id"], c, "{third}");
    card_plan(&third);
}

/// S9. A run that a failed turn started is cancelled: (a) the session ended during the turn,
/// so the cancel meets 401 and the turn still ends; (b) the provider failed while the start was
/// held, and the run is cancelled once the start answers.
#[tokio::test]
async fn a_failed_turn_cancels_its_run() {
    let server = server().await;
    server.stand.planner.lock().unwrap().end_session_on_post = true;
    server.script(vec![Step::Call(plan_call(1))]);
    let (status, reply) = server
        .turn("fragile", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{reply}");
    assert_eq!(reply["code"], "assistant_session_ended", "{reply}");
    let a = server.run_ids()[0].clone();
    assert!(
        server
            .writes()
            .contains(&(Method::DELETE, format!("{RUNS}/{a}"))),
        "a DELETE of {a} was attempted: {:?}",
        server.writes()
    );

    let server = build(true).await;
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    let (arrived, release) = server.hold_post();
    server.script(vec![
        Step::Spawn(plan_call(1)),
        Step::Await(arrived),
        Step::Fail(ProviderFailure::Unreachable),
    ]);
    let (status, reply) = server
        .turn("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert!(server.run_ids().is_empty(), "the start is still held");
    release.send(()).unwrap();
    let late = server.provider.detached.lock().unwrap().pop().unwrap();
    late.await.unwrap();
    let b = server.run_ids()[0].clone();
    assert_eq!(
        server.deletes(),
        [("operator".to_owned(), b)],
        "the run whose start answered after the turn is cancelled"
    );
}

/// S12. With the route's tools off the provider is asked without tools, and the turn echoes the
/// draft unchanged with no run.
#[tokio::test]
async fn survey_without_tools_echoes_the_draft() {
    let server = server().await;
    let mut settings = server.assistant.settings().await.unwrap();
    for route in [
        &mut settings.routes.lookup,
        &mut settings.routes.explain,
        &mut settings.routes.summary,
    ] {
        route.tools = false;
    }
    server.assistant.replace_settings(settings).await.unwrap();
    let reply = server
        .answered("operator", survey_turn("속도 9로 계획 세워 줘", &draft()))
        .await;
    assert_eq!(server.asked()[0].tools, None);
    assert_eq!(
        floats(&reply["survey"]["request"]),
        floats(&draft()),
        "the draft comes back: {reply}"
    );
    assert_eq!(reply["survey"]["changes"], json!([]), "{reply}");
    assert!(reply["survey"]["run"].is_null(), "{reply}");
    assert!(server.posts().is_empty());
}

/// S13. A turn posts one snapshot: a change after the start is refused as frozen, a second plan
/// call returns the same card, and the reply's request is the one posted.
#[tokio::test]
async fn one_plan_snapshot_per_turn() {
    let server = server().await;
    server.next_start(Start::Run(Outcome::Done(done_plan())));
    let (arrived, release) = server.hold_post();
    server.script(vec![
        Step::Call(set(1, &json!([{ "field": "gsd_cm", "value": 2 }]))),
        Step::Spawn(plan_call(2)),
        Step::Await(arrived),
        Step::Call(set(3, &json!([{ "field": "speed_ms", "value": 9 }]))),
        Step::Do(Box::new(move || release.send(()).unwrap())),
        Step::Join,
        Step::Call(set(4, &json!([{ "field": "speed_ms", "value": 9 }]))),
        Step::Call(plan_call(5)),
    ]);
    let reply = server
        .answered(
            "operator",
            survey_turn("GSD 2센티, 속도 9로 계획 세워 줘", &draft()),
        )
        .await;

    let mut posted = draft();
    posted["target_gsd_m_per_px"] = json!(0.02);
    assert_eq!(
        all_floats(&server.posts()),
        [floats(&posted)],
        "one snapshot posted"
    );
    assert_eq!(tool_error(&server.reply(3)), "survey_draft_frozen");
    assert_eq!(tool_error(&server.reply(4)), "survey_draft_frozen");
    let card_id = reply["cards"][0]["id"].as_str().unwrap().to_owned();
    assert!(server.reply(2).to_string().contains(&card_id));
    assert!(
        server.reply(5).to_string().contains(&card_id),
        "the second plan returns the same card"
    );
    assert_eq!(
        floats(&reply["survey"]["request"]),
        floats(&posted),
        "{reply}"
    );
    let plan = card_plan(&reply);
    for lane in plan["lanes"].as_array().unwrap() {
        assert_eq!(
            floats(&survey_intent(lane)["geometry"]["area"]),
            posted["area"]
        );
        assert_eq!(
            item_of(lane, "change_speed")["speed_mps"].as_f64(),
            Some(PLAN_SPEED_MS),
            "{lane}"
        );
    }
}

/// S14. Each lane flies in its own vehicle's frame: takeoff to its transit layer, the survey at
/// the plan's altitude less its home offset, the plan's speed, a photo every trigger distance.
#[tokio::test]
async fn lanes_fly_in_each_vehicles_frame() {
    let server = server().await;
    let offsets = [0.0, 12.5];
    let done = plan(offsets, 12);
    server.next_start(Start::Run(Outcome::Done(done.clone())));
    server.script(vec![Step::Call(plan_call(1))]);
    let reply = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    let plan = card_plan(&reply);
    let lanes = plan["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 2, "{plan}");
    for (i, lane) in lanes.iter().enumerate() {
        assert_eq!(
            floats(&item_of(lane, "takeoff")["alt"]),
            json!({ "m": layer_m(i), "frame": "relative" }),
            "vehicle {i}: {lane}"
        );
        assert_eq!(
            item_of(lane, "change_speed")["speed_mps"].as_f64(),
            Some(PLAN_SPEED_MS),
            "vehicle {i}: {lane}"
        );
        let intent = survey_intent(lane);
        assert_eq!(
            floats(&intent["geometry"]["alt"]),
            json!({ "m": PLAN_ALT_M - offsets[i], "frame": "relative" }),
            "vehicle {i}: {intent}"
        );
        assert_eq!(
            floats(&intent["capture"]["photo"]),
            json!({ "kind": "distance", "m": TRIGGER_M }),
            "vehicle {i}: {intent}"
        );
        assert_eq!(
            floats(&intent["path"]["waypoints"]),
            done["vehicles"][i]["survey_route"],
            "vehicle {i}: {intent}"
        );
    }
}

/// S15. A plan whose run body is past the tool read cap of 256 KiB still drafts its card.
#[tokio::test]
async fn a_large_plan_still_drafts_a_card() {
    let server = server().await;
    let big = plan([0.0, 0.0], 3_500);
    let run = json!({ "plan": big });
    assert!(
        run.to_string().len() > 300 * 1024,
        "the fixture is past the cap"
    );
    server.next_start(Start::Run(Outcome::Done(big.clone())));
    server.script(vec![Step::Call(plan_call(1))]);
    let reply = server
        .answered("operator", survey_turn("계획 세워 줘", &draft()))
        .await;
    let plan = card_plan(&reply);
    let lanes = plan["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 2, "one lane per vehicle");
    for (i, lane) in lanes.iter().enumerate() {
        assert_eq!(
            floats(&survey_intent(lane)["path"]["waypoints"]),
            big["vehicles"][i]["survey_route"],
            "vehicle {i}"
        );
    }
}
