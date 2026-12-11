//! Approval cards (G7-03, spec PLT-34, appendix B `AssistantCardExecute`). A Proposal tool call
//! during a turn only drafts a card. The owner's approve re-reads the card's basis as the
//! approver and sends each request through the served router, in order, at most once.
//!
//! The stand-in domain is built like `tests/tools.rs`: a write counter, an `armed` switch on the
//! guarded route, a list whose order the test sets, and a hold hook on the parameter write.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, MCP_PATH, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers, RawAnswer, ToolRegistry,
};
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, DomainError,
    EventKind, Params, Role, RouteSpec, Routes, Scope,
};
use simi_secrets::{Secret, Secrets};
use simi_store::rusqlite::OptionalExtension;
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tower::ServiceExt;
use utoipa::ToSchema;

const PREFIX: &str = "/api/assistant/v1";
const OPS: &str = "/api/ops/v1";
/// 2026-10-28T05:03:00Z in Unix milliseconds. The clock stands here until a test moves it.
const NOW_MS: i64 = 1_793_163_780_000;
/// `CARD_TTL`, 15 minutes.
const CARD_TTL_MS: i64 = 15 * 60 * 1000;
/// 32 lowercase hex characters that no card was given.
const GUESSED_ID: &str = "0123456789abcdef0123456789abcdef";

/// `Cookie: simi_session=operator` is user 2 and `admin` user 1. `twice` is user 2 for its first
/// two requests and ended after them. Any other session has ended.
struct CookieAuth;

static TWICE_SEEN: AtomicUsize = AtomicUsize::new(0);

fn user(id: i64, name: &str, role: Role) -> Actor {
    Actor::User {
        id,
        username: name.to_owned(),
        role,
    }
}

impl Authenticator for CookieAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let name = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("simi_session="))
            .map(str::to_owned);
        let actor = match name.as_deref() {
            Some("twice") if TWICE_SEEN.fetch_add(1, Ordering::SeqCst) >= 2 => None,
            Some("operator" | "twice") => Some(user(2, "operator", Role::Operator)),
            Some("admin") => Some(user(1, "admin", Role::Admin)),
            _ => None,
        };
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// The step the next request to `/params/{name}` waits in: its name, the sender that says it
/// arrived, and the receiver that lets it go on.
type Hold = (String, oneshot::Sender<()>, oneshot::Receiver<()>);

/// The stand-in domain's state, shared by every server built over it.
struct Domain {
    armed: AtomicBool,
    limits: Mutex<Value>,
    /// While set, `/limits` answers this status with an error.
    limits_status: Mutex<Option<StatusCode>>,
    fleet: Mutex<Value>,
    view: Mutex<Value>,
    /// Parameter names whose write answers 409 `param_rejected`.
    failing: Mutex<BTreeSet<String>>,
    /// Every write request that reached a handler, as `<user> <method> <path>`.
    arrived: Mutex<Vec<String>>,
    /// Writes that took effect.
    applied: AtomicUsize,
    hold: Mutex<Option<Hold>>,
}

impl Domain {
    fn new() -> Arc<Domain> {
        Arc::new(Domain {
            armed: AtomicBool::new(false),
            limits: Mutex::new(json!({ "max_alt_m": 120, "rtl_alt_m": 30 })),
            limits_status: Mutex::new(None),
            fleet: Mutex::new(json!({ "vehicles": [
                { "id": 2, "armed": false }, { "id": 3, "armed": false },
            ] })),
            view: Mutex::new(json!({ "list": { "revision": 7, "params": [
                { "name": "A", "value": 1 }, { "name": "B", "value": 1 },
            ] } })),
            failing: Mutex::new(BTreeSet::new()),
            arrived: Mutex::new(Vec::new()),
            applied: AtomicUsize::new(0),
            hold: Mutex::new(None),
        })
    }

    /// Holds the next write of parameter `name`. The receiver says it arrived; sending on the
    /// sender lets it answer.
    fn hold(&self, name: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, arrived) = oneshot::channel();
        let (go, release) = oneshot::channel();
        *self.hold.lock().unwrap() = Some((name.to_owned(), reached, release));
        (arrived, go)
    }

    fn arrived(&self) -> Vec<String> {
        self.arrived.lock().unwrap().clone()
    }

    fn applied(&self) -> usize {
        self.applied.load(Ordering::SeqCst)
    }

    fn record(&self, actor: &Actor, what: &str) {
        let who = match actor {
            Actor::User { username, .. } => username.clone(),
            Actor::Service { name, .. } => name.clone(),
        };
        self.arrived.lock().unwrap().push(format!("{who} {what}"));
    }

    async fn wait_if_held(&self, name: &str) {
        let held = {
            let mut slot = self.hold.lock().unwrap();
            if slot.as_ref().is_some_and(|(held, ..)| held == name) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, reached, release)) = held {
            let _ = reached.send(());
            let _ = release.await;
        }
    }
}

#[derive(Debug)]
enum StandInError {
    Armed,
    Rejected,
    Unreadable(StatusCode),
}

impl DomainError for StandInError {
    fn code(&self) -> &'static str {
        match self {
            StandInError::Armed => "vehicle_armed",
            StandInError::Rejected => "param_rejected",
            StandInError::Unreadable(status) => match status.as_u16() {
                404 => "not_found",
                409 => "conflict",
                _ => "internal_error",
            },
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            StandInError::Armed | StandInError::Rejected => StatusCode::CONFLICT,
            StandInError::Unreadable(status) => *status,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let StandInError::Armed = self {
            params.insert("reason".to_owned(), "armed".into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// The flight limits.
#[utoipa::path(get, path = "/limits", responses((status = 200, body = Object)))]
async fn get_limits(State(domain): State<Arc<Domain>>) -> Result<Json<Value>, ApiError> {
    let status = *domain.limits_status.lock().unwrap();
    if let Some(status) = status {
        return Err(StandInError::Unreadable(status).into());
    }
    Ok(Json(domain.limits.lock().unwrap().clone()))
}

/// The vehicles, in the order the test set.
#[utoipa::path(get, path = "/fleet", responses((status = 200, body = Object)))]
async fn list_fleet(State(domain): State<Arc<Domain>>) -> Json<Value> {
    Json(domain.fleet.lock().unwrap().clone())
}

/// A parameter view whose list sits inside one row.
#[utoipa::path(get, path = "/view", responses((status = 200, body = Object)))]
async fn get_view(State(domain): State<Arc<Domain>>) -> Json<Value> {
    Json(domain.view.lock().unwrap().clone())
}

#[allow(dead_code)]
#[derive(Deserialize, ToSchema)]
struct Note {
    text: String,
    confirm: Option<bool>,
}

#[allow(dead_code)]
#[derive(Deserialize, ToSchema)]
struct ParamBody {
    value: f64,
    note: Option<Note>,
    /// A human confirmation the screen asks for.
    confirm_force: Option<bool>,
}

/// Write one parameter.
#[utoipa::path(put, path = "/params/{name}",
    params(("name" = String, Path), ("confirm_now" = Option<bool>, Query)),
    request_body = ParamBody, responses((status = 200, body = Object)))]
async fn put_param(
    actor: Actor,
    State(domain): State<Arc<Domain>>,
    Path(name): Path<String>,
    Json(body): Json<ParamBody>,
) -> Result<Json<Value>, ApiError> {
    domain.record(&actor, &format!("PUT /params/{name}"));
    domain.wait_if_held(&name).await;
    if domain.failing.lock().unwrap().contains(&name) {
        return Err(StandInError::Rejected.into());
    }
    domain.applied.fetch_add(1, Ordering::SeqCst);
    Ok(Json(json!({ "name": name, "value": body.value })))
}

/// The vehicle's guarded action, refused while it is armed.
#[utoipa::path(post, path = "/vehicles/{sysid}/guarded", params(("sysid" = u8, Path)),
    responses((status = 200, body = Object)))]
async fn guarded(
    actor: Actor,
    State(domain): State<Arc<Domain>>,
    Path(sysid): Path<u8>,
) -> Result<Json<Value>, ApiError> {
    domain.record(&actor, &format!("POST /vehicles/{sysid}/guarded"));
    if domain.armed.load(Ordering::SeqCst) {
        return Err(StandInError::Armed.into());
    }
    domain.applied.fetch_add(1, Ordering::SeqCst);
    Ok(Json(json!({ "sysid": sysid })))
}

#[utoipa::path(post, path = "/secrets/rotate", responses((status = 200, body = Object)))]
async fn rotate_secret(actor: Actor, State(domain): State<Arc<Domain>>) -> Json<Value> {
    domain.record(&actor, "POST /secrets/rotate");
    Json(json!({}))
}

#[utoipa::path(post, path = "/sim/start", responses((status = 200, body = Object)))]
async fn sim_start(actor: Actor, State(domain): State<Arc<Domain>>) -> Json<Value> {
    domain.record(&actor, "POST /sim/start");
    Json(json!({}))
}

/// How the stand-in routes are classed; a server built with other classes is the same server
/// after a code change.
#[derive(Clone, Copy)]
struct Classes {
    /// `None` leaves the route out.
    put_param: Option<AssistantClass>,
    limits: AssistantClass,
}

impl Default for Classes {
    fn default() -> Classes {
        Classes {
            put_param: Some(AssistantClass::Proposal),
            limits: AssistantClass::Read,
        }
    }
}

fn domain_routes(domain: Arc<Domain>, classes: Classes) -> Routes {
    let read = |assistant| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant,
    };
    let write = |assistant| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::Audited(EventKind::setting("test.write")),
        assistant,
    };
    let mut routes = Routes::new()
        .route(simi_http::handler!(get_limits), read(classes.limits))
        .route(simi_http::handler!(list_fleet), read(AssistantClass::Read))
        .route(simi_http::handler!(get_view), read(AssistantClass::Read))
        .route(
            simi_http::handler!(guarded),
            write(AssistantClass::Proposal),
        )
        .route(
            simi_http::handler!(rotate_secret),
            write(AssistantClass::Forbidden),
        )
        .route(
            simi_http::handler!(sim_start),
            RouteSpec {
                auth: Auth::ServiceToken(Scope::SimAttach),
                audit: Audit::NotAudited("a simulator"),
                assistant: AssistantClass::Proposal,
            },
        );
    if let Some(class) = classes.put_param {
        routes = routes.route(simi_http::handler!(put_param), write(class));
    }
    routes.with_state(domain)
}

/// What the provider does once its MCP messages are sent.
#[derive(Clone, Copy)]
enum Then {
    Answer,
    Fail(ProviderFailure),
    /// Never answers. Time is paused first, so the turn's limit passes at once.
    Hang,
}

/// Sends the MCP messages it is given during its answer, as a provider's CLI would. A
/// `"card": "$card:N"` argument is replaced by the card the reply to message `N` named.
struct ScriptedProvider {
    router: OnceLock<Router>,
    script: Mutex<Vec<Value>>,
    replies: Mutex<Vec<Value>>,
    answer: Mutex<Value>,
    then: Mutex<Then>,
}

impl Provider for ScriptedProvider {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Ready })
    }

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        Box::pin(async move {
            let script = std::mem::take(&mut *self.script.lock().unwrap());
            let access = request.tools.expect("the turn has tools");
            let mut replies = Vec::new();
            for message in script {
                let message = filled(message, &replies);
                let router = self.router.get().unwrap().clone();
                let request = mcp_request(access.credential.expose(), &message);
                replies.push(send(router, request).await.1);
            }
            *self.replies.lock().unwrap() = replies;
            let then = *self.then.lock().unwrap();
            match then {
                Then::Answer => {}
                Then::Fail(failure) => return Err(failure),
                Then::Hang => {
                    tokio::time::pause();
                    std::future::pending::<()>().await;
                }
            }
            let answer: RawAnswer =
                serde_json::from_value(self.answer.lock().unwrap().clone()).unwrap();
            Ok(ProviderAnswer {
                model: "fake-model".to_owned(),
                answer,
            })
        })
    }
}

fn filled(mut message: Value, replies: &[Value]) -> Value {
    if let Some(slot) = message.pointer_mut("/params/arguments/card") {
        let index = slot
            .as_str()
            .and_then(|text| text.strip_prefix("$card:"))
            .map(|index| index.parse::<usize>().unwrap());
        if let Some(index) = index {
            *slot = replies
                .get(index)
                .map_or(Value::Null, |reply| payload(reply)["card"].clone());
        }
    }
    message
}

fn mcp_request(credential: &str, message: &Value) -> Request<Body> {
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
    request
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

/// A tool call's JSON payload, or the whole result of any other message.
fn payload(reply: &Value) -> Value {
    match reply["result"]["content"][0]["text"].as_str() {
        Some(text) => serde_json::from_str(text).unwrap(),
        None => reply["result"].clone(),
    }
}

fn tool_call(id: u64, name: &str, arguments: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } })
}

fn tools_list(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
}

fn cite(source_id: &str, path: &str) -> Value {
    json!({ "source_id": source_id, "path": path })
}

/// `ops_get_limits`, as call `id`. A card's basis cites its first call, `ops_get_limits#1`.
fn read_limits(id: u64) -> Value {
    tool_call(id, "ops_get_limits", &json!({}))
}

fn with_card(mut arguments: Value, card: Option<&str>) -> Value {
    if let Some(card) = card {
        arguments["card"] = json!(card);
    }
    arguments
}

/// A Proposal call writing parameter `name`, citing `/max_alt_m` of `ops_get_limits#1`.
fn put(id: u64, name: &str, card: Option<&str>) -> Value {
    let arguments = json!({
        "name": name,
        "body": { "value": 1.0 },
        "basis": [cite("ops_get_limits#1", "/max_alt_m")],
    });
    tool_call(id, "ops_put_param", &with_card(arguments, card))
}

/// A Proposal call of vehicle 3's guarded action, citing `/max_alt_m` of `ops_get_limits#1`.
fn guarded_call(id: u64, card: Option<&str>) -> Value {
    let arguments = json!({ "sysid": 3, "basis": [cite("ops_get_limits#1", "/max_alt_m")] });
    tool_call(id, "ops_guarded", &with_card(arguments, card))
}

fn quiet() -> Value {
    json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] })
}

fn outcomes(steps: &Value) -> Vec<&str> {
    steps
        .as_array()
        .unwrap_or_else(|| panic!("no steps in {steps}"))
        .iter()
        .map(|step| step["outcome"].as_str().unwrap())
        .collect()
}

fn not_pending(state: &str) -> Value {
    json!({ "code": "card_not_pending", "status": 409, "params": { "state": state } })
}

fn stale(source_id: &str, path: &str, reason: &str) -> Value {
    json!({ "code": "card_stale", "status": 409,
        "params": { "source_id": source_id, "path": path, "reason": reason } })
}

fn not_found() -> Value {
    json!({ "code": "card_not_found", "status": 404, "params": {} })
}

/// Every property named `confirm` or `confirm_*` anywhere in `schema`, by where it is.
fn confirm_properties(schema: &Value, at: &str, found: &mut Vec<String>) {
    match schema {
        Value::Object(fields) => {
            if let Some(Value::Object(properties)) = fields.get("properties") {
                for name in properties.keys() {
                    if name == "confirm" || name.starts_with("confirm_") {
                        found.push(format!("{at}/properties/{name}"));
                    }
                }
            }
            for (key, value) in fields {
                confirm_properties(value, &format!("{at}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                confirm_properties(item, &format!("{at}/{i}"), found);
            }
        }
        _ => {}
    }
}

struct Server {
    router: Router,
    provider: Arc<ScriptedProvider>,
    domain: Arc<Domain>,
    registry: ToolRegistry,
    store: Store,
    dir: Arc<TempDir>,
    clock: Arc<AtomicI64>,
}

async fn server() -> Server {
    Server::open(Arc::new(TempDir::new().unwrap())).await
}

static SECRETS_FILES: AtomicUsize = AtomicUsize::new(0);

impl Server {
    /// A server over the database in `dir`, which may hold an earlier server's cards.
    async fn open(dir: Arc<TempDir>) -> Server {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
            .await
            .unwrap();
        let clock = Arc::new(AtomicI64::new(NOW_MS));
        Server::on(store, dir, Domain::new(), clock, Classes::default()).await
    }

    /// A second assistant over this server's store, domain and clock, with its routes classed
    /// as `classes`.
    async fn with_classes(&self, classes: Classes) -> Server {
        Server::on(
            self.store.clone(),
            Arc::clone(&self.dir),
            Arc::clone(&self.domain),
            Arc::clone(&self.clock),
            classes,
        )
        .await
    }

    async fn on(
        store: Store,
        dir: Arc<TempDir>,
        domain: Arc<Domain>,
        clock: Arc<AtomicI64>,
        classes: Classes,
    ) -> Server {
        let file = format!(
            "gcs-secrets-{}.json",
            SECRETS_FILES.fetch_add(1, Ordering::SeqCst)
        );
        let secrets = Secrets::open(dir.path().join(file)).unwrap();
        let provider = Arc::new(ScriptedProvider {
            router: OnceLock::new(),
            script: Mutex::new(Vec::new()),
            replies: Mutex::new(Vec::new()),
            answer: Mutex::new(quiet()),
            then: Mutex::new(Then::Answer),
        });
        let now = Arc::clone(&clock);
        let assistant = Assistant::new(
            store.clone(),
            secrets,
            Providers {
                claude_code: provider.clone(),
                codex: provider.clone(),
            },
            Arc::new(move || {
                let ms = u64::try_from(now.load(Ordering::SeqCst)).unwrap();
                SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
            }),
        );
        let mut settings = assistant.settings().await.unwrap();
        settings.enabled.claude_code = true;
        settings.routes.lookup.tools = true;
        assistant.replace_settings(settings).await.unwrap();
        let api = Api::new(ApiContext::new(store.clone(), Arc::new(CookieAuth)))
            .nest(PREFIX, assistant.routes())
            .nest(OPS, domain_routes(Arc::clone(&domain), classes));
        let routes: Vec<_> = api.routes().collect();
        let (router, openapi) = api.into_parts();
        let registry = ToolRegistry::new(routes, &openapi);
        assistant.connect_tools(registry.clone(), router.clone());
        provider.router.set(router.clone()).ok().unwrap();
        Server {
            router,
            provider,
            domain,
            registry,
            store,
            dir,
            clock,
        }
    }

    /// One turn of `session` that sends `messages`, then does what `then` says. Returns the
    /// turn's status and body, and each message's tool payload.
    async fn turn(
        &self,
        session: &str,
        utterance: &str,
        messages: Vec<Value>,
        then: Then,
    ) -> (StatusCode, Value, Vec<Value>) {
        *self.provider.script.lock().unwrap() = messages;
        *self.provider.then.lock().unwrap() = then;
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{PREFIX}/turns"))
            .header(header::COOKIE, format!("simi_session={session}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "utterance": utterance,
                    "conversation_id": null,
                    "utc_offset_minutes": 540,
                    "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
                })
                .to_string(),
            ))
            .unwrap();
        let (status, reply) = send(self.router.clone(), request).await;
        let replies = std::mem::take(&mut *self.provider.replies.lock().unwrap());
        (status, reply, replies.iter().map(payload).collect())
    }

    /// An operator turn that sends `messages` and answers nothing. Returns the turn's reply and
    /// each message's tool payload.
    async fn drafted(&self, messages: Vec<Value>) -> (Value, Vec<Value>) {
        let (status, reply, payloads) = self
            .turn("operator", "카드 만들어 줘", messages, Then::Answer)
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        (reply, payloads)
    }

    /// The operator's card drafted from `proposals`, sent after `ops_get_limits` as call 1. The
    /// first proposal is message 1, so a later one joins its card with `"$card:1"`.
    async fn card_of(&self, proposals: Vec<Value>) -> String {
        let mut messages = vec![read_limits(1)];
        messages.extend(proposals);
        let (_, payloads) = self.drafted(messages).await;
        let drafted = payloads[1]["card"].as_str();
        let card = drafted.unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"));
        for (i, payload) in payloads.iter().enumerate().skip(1) {
            assert_eq!(
                payload,
                &json!({ "card": card, "request": i - 1 }),
                "{payloads:?}"
            );
        }
        card.to_owned()
    }

    /// The operator's card writing each of `names` in order.
    async fn card(&self, names: &[&str]) -> String {
        let proposals = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let id = u64::try_from(i).unwrap() + 2;
                put(id, name, (i > 0).then_some("$card:1"))
            })
            .collect();
        self.card_of(proposals).await
    }

    fn approve_request(session: &str, card: &str) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri(format!("{PREFIX}/cards/{card}/approve"))
            .header(header::COOKIE, format!("simi_session={session}"))
            .body(Body::empty())
            .unwrap()
    }

    async fn approve(&self, session: &str, card: &str) -> (StatusCode, Value) {
        send(self.router.clone(), Server::approve_request(session, card)).await
    }

    /// The card's stored state and step results.
    async fn row(&self, card: &str) -> Option<(String, Value)> {
        let card = card.to_owned();
        let row = self
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT state, results_json FROM assistant_cards WHERE id = ?1",
                    [card],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(StoreError::from)
            })
            .await
            .unwrap();
        row.map(|(state, results)| {
            let results = results.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap());
            (state, results)
        })
    }

    async fn state(&self, card: &str) -> Option<String> {
        self.row(card).await.map(|(state, _)| state)
    }

    /// The card's state once it leaves `running`. No time bound: a card that stays `running`
    /// hangs the test, and the CI job's own limit ends it.
    async fn settled(&self, card: &str) -> String {
        loop {
            let state = self.state(card).await.expect("the card is stored");
            if state != "running" {
                return state;
            }
            tokio::task::yield_now().await;
        }
    }
}

/// R1.
#[tokio::test]
async fn proposal_call_drafts_a_card_and_sends_nothing() {
    let server = server().await;
    let (reply, payloads) = server
        .drafted(vec![read_limits(1), put(2, "A", None)])
        .await;

    let card = payloads[1]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"));
    assert_eq!(payloads[1], json!({ "card": card, "request": 0 }));
    assert!(
        card.len() == 32 && card.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "a card id is 128 random bits in hex: {card}"
    );
    assert!(server.domain.arrived().is_empty(), "drafting sends nothing");
    let cards = reply["cards"]
        .as_array()
        .unwrap_or_else(|| panic!("no cards in {reply}"));
    assert_eq!(cards.len(), 1, "{reply}");
    let drafted = &cards[0];
    assert_eq!(drafted["id"], card);
    assert_eq!(drafted["state"], "pending");
    assert_eq!(drafted["created_at_ms"], NOW_MS);
    assert_eq!(drafted["expires_at_ms"], NOW_MS + CARD_TTL_MS);
    let requests = drafted["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1, "{drafted}");
    assert_eq!(requests[0]["tool"], "ops_put_param");
    assert_eq!(requests[0]["method"], "PUT");
    assert_eq!(requests[0]["uri"], "/api/ops/v1/params/A");
    assert_eq!(requests[0]["body"], json!({ "value": 1.0 }));
    assert_eq!(requests[0]["role"], "operator");
    assert_eq!(
        drafted["basis"],
        json!([{ "source_id": "ops_get_limits#1", "path": "/max_alt_m", "value": 120 }]),
        "the basis holds the value the read returned"
    );
    assert_eq!(server.state(card).await.as_deref(), Some("pending"));
}

/// R2. The appendix B site: a card's request meets its route's own armed check.
#[tokio::test]
async fn b_site_assistant_card_execute() {
    let server = server().await;
    server.domain.armed.store(true, Ordering::SeqCst);
    let card = server.card_of(vec![guarded_call(2, None)]).await;

    let (status, outcome) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcomes(&outcome["steps"]), ["failed"], "{outcome}");
    assert_eq!(outcome["card"]["state"], "failed", "{outcome}");
    assert_eq!(server.domain.applied(), 0, "an armed vehicle took nothing");
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{OPS}/vehicles/3/guarded"))
        .header(header::COOKIE, "simi_session=operator")
        .body(Body::empty())
        .unwrap();
    let (direct_status, direct) = send(server.router.clone(), request).await;
    assert_eq!(direct_status, StatusCode::CONFLICT, "{direct}");
    let step = &outcome["steps"][0];
    assert_eq!(step["index"], 0);
    assert_eq!(step["status"], direct_status.as_u16());
    assert_eq!(step["code"], direct["code"]);
    assert_eq!(
        step["body"], direct,
        "the step keeps what the screen's request would get"
    );
    assert_eq!(server.domain.applied(), 0);

    server.domain.armed.store(false, Ordering::SeqCst);
    let card = server.card_of(vec![guarded_call(2, None)]).await;
    let (status, outcome) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcomes(&outcome["steps"]), ["applied"], "{outcome}");
    assert_eq!(outcome["steps"][0]["status"], 200);
    assert_eq!(outcome["card"]["state"], "done");
    assert_eq!(server.domain.applied(), 1);
}

/// R3.
#[tokio::test]
async fn card_stale_on_changed_basis() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    *server.domain.limits.lock().unwrap() = json!({ "max_alt_m": 150, "rtl_alt_m": 30 });

    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, stale("ops_get_limits#1", "/max_alt_m", "changed"));
    assert!(server.domain.arrived().is_empty(), "nothing was sent");
    assert_eq!(server.state(&card).await.as_deref(), Some("stale"));

    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, not_pending("stale"));
    assert!(server.domain.arrived().is_empty());
}

/// R4.
#[tokio::test]
async fn unreadable_basis_is_stale() {
    let server = server().await;
    for status in [
        StatusCode::NOT_FOUND,
        StatusCode::CONFLICT,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        *server.domain.limits_status.lock().unwrap() = None;
        let card = server.card(&["A"]).await;
        *server.domain.limits_status.lock().unwrap() = Some(status);
        let (answered, body) = server.approve("operator", &card).await;
        assert_eq!(answered, StatusCode::CONFLICT, "{status}: {body}");
        assert_eq!(
            body,
            stale("ops_get_limits#1", "/max_alt_m", "unreadable"),
            "a basis read that answers {status} is unknown, and unknown is stale"
        );
    }
    *server.domain.limits_status.lock().unwrap() = None;

    let card = server.card(&["A"]).await;
    let read_gone = server
        .with_classes(Classes {
            limits: AssistantClass::Forbidden,
            ..Classes::default()
        })
        .await;
    let (status, body) = read_gone.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        stale("ops_get_limits#1", "/max_alt_m", "unreadable"),
        "a basis tool that is no longer Read cannot be re-read"
    );

    let card = server.card(&["A"]).await;
    *server.domain.limits.lock().unwrap() = json!({ "rtl_alt_m": 30 });
    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        stale("ops_get_limits#1", "/max_alt_m", "changed"),
        "the cited path is gone"
    );
    *server.domain.limits.lock().unwrap() = json!({ "max_alt_m": 120, "rtl_alt_m": 30 });

    let (_, payloads) = server
        .drafted(vec![
            tool_call(1, "ops_list_fleet", &json!({})),
            tool_call(
                2,
                "ops_put_param",
                &json!({
                    "name": "A",
                    "body": { "value": 1.0 },
                    "basis": [cite("ops_list_fleet#1/vehicles/1", "/armed")],
                }),
            ),
        ])
        .await;
    let card = payloads[1]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"))
        .to_owned();
    *server.domain.fleet.lock().unwrap() = json!({ "vehicles": [{ "id": 2, "armed": false }] });
    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        stale("ops_list_fleet#1/vehicles/1", "/armed", "changed"),
        "the cited row is gone"
    );
    assert!(server.domain.arrived().is_empty(), "nothing was sent");
}

/// R5.
#[tokio::test]
async fn a_reordered_list_is_stale() {
    let server = server().await;
    let (_, payloads) = server
        .drafted(vec![
            tool_call(1, "ops_list_fleet", &json!({})),
            tool_call(2, "ops_get_view", &json!({})),
            tool_call(
                3,
                "ops_put_param",
                &json!({
                    "name": "A",
                    "body": { "value": 1.0 },
                    "basis": [cite("ops_list_fleet#1/vehicles/1", "/armed")],
                }),
            ),
            tool_call(
                4,
                "ops_put_param",
                &json!({
                    "name": "B",
                    "body": { "value": 1.0 },
                    "basis": [cite("ops_get_view#2", "/list/params/1/value")],
                }),
            ),
        ])
        .await;
    let row_card = payloads[2]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"))
        .to_owned();
    let path_card = payloads[3]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"))
        .to_owned();
    assert_ne!(row_card, path_card);

    *server.domain.fleet.lock().unwrap() = json!({ "vehicles": [
        { "id": 3, "armed": false }, { "id": 2, "armed": false },
    ] });
    let (status, body) = server.approve("operator", &row_card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        stale("ops_list_fleet#1/vehicles/1", "/armed", "changed"),
        "index 1 holds another vehicle with an equal value"
    );

    *server.domain.view.lock().unwrap() = json!({ "list": { "revision": 7, "params": [
        { "name": "B", "value": 1 }, { "name": "A", "value": 1 },
    ] } });
    let (status, body) = server.approve("operator", &path_card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        stale("ops_get_view#2", "/list/params/1/value", "changed"),
        "an index inside the cited path holds another item with an equal value"
    );
    assert!(server.domain.arrived().is_empty(), "nothing was sent");
}

/// R6.
#[tokio::test]
async fn a_card_runs_once() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    let (arrived, go) = server.domain.hold("A");
    let first = tokio::spawn(send(
        server.router.clone(),
        Server::approve_request("operator", &card),
    ));
    arrived.await.unwrap();

    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, not_pending("running"));

    go.send(()).unwrap();
    let (status, outcome) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcomes(&outcome["steps"]), ["applied"]);
    assert_eq!(server.domain.applied(), 1);
    assert_eq!(server.domain.arrived(), ["operator PUT /params/A"]);
}

/// R7.
#[tokio::test]
async fn only_the_owner_approves() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    for (session, id) in [
        ("admin", card.as_str()),
        ("operator", "no-such-card"),
        ("operator", GUESSED_ID),
    ] {
        let (status, body) = server.approve(session, id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{session} {id}: {body}");
        assert_eq!(body, not_found(), "{session} {id}: one body for all three");
    }
    assert!(server.domain.arrived().is_empty(), "nothing was sent");
    assert_eq!(server.state(&card).await.as_deref(), Some("pending"));
}

/// R8.
#[tokio::test]
async fn an_expired_card_is_refused() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    server.clock.fetch_add(CARD_TTL_MS, Ordering::SeqCst);

    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        json!({ "code": "card_expired", "status": 409, "params": {} })
    );
    assert_eq!(server.state(&card).await.as_deref(), Some("expired"));
    assert!(server.domain.arrived().is_empty(), "nothing was sent");
}

/// R9.
#[tokio::test]
async fn the_first_failure_stops_the_card() {
    let server = server().await;
    server.domain.failing.lock().unwrap().insert("B".to_owned());
    let card = server.card(&["A", "B", "C"]).await;

    let (status, outcome) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(
        outcomes(&outcome["steps"]),
        ["applied", "failed", "skipped"],
        "{outcome}"
    );
    assert_eq!(outcome["steps"][1]["status"], 409);
    assert_eq!(outcome["steps"][1]["code"], "param_rejected");
    assert_eq!(outcome["steps"][2]["status"], Value::Null);
    assert_eq!(outcome["card"]["state"], "failed");
    assert_eq!(
        server.domain.arrived(),
        ["operator PUT /params/A", "operator PUT /params/B"],
        "the third request was never sent"
    );
    assert_eq!(server.state(&card).await.as_deref(), Some("failed"));
}

/// R10.
#[tokio::test]
async fn a_route_no_longer_proposal_runs_nothing() {
    let server = server().await;
    let proposals = || vec![guarded_call(2, None), put(3, "A", Some("$card:1"))];
    let reclassed = server.card_of(proposals()).await;
    let removed = server.card_of(proposals()).await;
    let unavailable = json!({ "code": "card_route_unavailable", "status": 409,
        "params": { "tool": "ops_put_param" } });

    let forbidden = server
        .with_classes(Classes {
            put_param: Some(AssistantClass::Forbidden),
            ..Classes::default()
        })
        .await;
    let (status, body) = forbidden.approve("operator", &reclassed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, unavailable, "a route now Forbidden");

    let missing = server
        .with_classes(Classes {
            put_param: None,
            ..Classes::default()
        })
        .await;
    let (status, body) = missing.approve("operator", &removed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, unavailable, "a route no longer mounted");

    assert!(
        server.domain.arrived().is_empty(),
        "not even the first request, whose route is still a Proposal, was sent"
    );
}

/// R11.
#[tokio::test]
async fn cards_carry_no_confirmation() {
    let server = server().await;
    let basis = json!([cite("ops_get_limits#1", "/max_alt_m")]);
    let (reply, payloads) = server
        .drafted(vec![
            tools_list(0),
            read_limits(1),
            tool_call(
                2,
                "ops_put_param",
                &json!({ "name": "A", "confirm_now": true, "body": { "value": 1.0 },
                    "basis": basis }),
            ),
            tool_call(
                3,
                "ops_put_param",
                &json!({ "name": "A", "body": { "value": 1.0, "confirm_force": true },
                    "basis": basis }),
            ),
            tool_call(
                4,
                "ops_put_param",
                &json!({ "name": "A",
                    "body": { "value": 1.0, "note": { "text": "x", "confirm": true } },
                    "basis": basis }),
            ),
            tool_call(
                5,
                "ops_put_param",
                &json!({ "name": "A", "body": { "value": 1.0, "confirm": false },
                    "basis": basis }),
            ),
        ])
        .await;

    for (i, payload) in payloads.iter().enumerate().skip(2) {
        assert_eq!(
            payload,
            &json!({ "error": "card_confirmation_refused" }),
            "message {i}"
        );
    }
    assert_eq!(reply["cards"], json!([]), "no draft: {reply}");
    assert!(server.domain.arrived().is_empty());

    let listed = payloads[0]["tools"].as_array().unwrap();
    let tool = listed
        .iter()
        .find(|tool| tool["name"] == "ops_put_param")
        .unwrap_or_else(|| panic!("the Proposal tool is offered: {listed:?}"));
    let schema = &tool["inputSchema"];
    assert!(
        schema["properties"]["body"].is_object(),
        "the body is offered: {schema}"
    );
    assert!(schema["properties"]["basis"].is_object(), "{schema}");
    let mut found = Vec::new();
    confirm_properties(schema, "", &mut found);
    assert!(
        found.is_empty(),
        "a confirmation is never offered: {found:?} in {schema}"
    );
}

/// R12. Time pauses inside the hanging provider, so the timeout case runs last.
#[tokio::test]
async fn a_failed_turn_keeps_no_card() {
    let server = server().await;
    let drafting = || vec![read_limits(1), put(2, "A", None)];
    let cases = [
        (
            "operator",
            drafting(),
            Then::Fail(ProviderFailure::BadAnswer),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "twice",
            vec![read_limits(1), put(2, "A", None), read_limits(3)],
            Then::Answer,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "operator",
            drafting(),
            Then::Hang,
            StatusCode::GATEWAY_TIMEOUT,
        ),
    ];
    for (session, messages, then, failed) in cases {
        let (status, reply, payloads) =
            server.turn(session, "카드 만들어 줘", messages, then).await;
        assert_eq!(status, failed, "{reply}");
        let card = payloads[1]["card"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("the call drafted a card before the turn failed: {payloads:?}")
            })
            .to_owned();
        assert_eq!(server.state(&card).await, None, "no card was stored");
        let (status, body) = server.approve("operator", &card).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, not_found());
    }
    assert!(server.domain.arrived().is_empty());
}

/// R13.
#[tokio::test]
async fn a_withheld_reply_keeps_its_cards() {
    let server = server().await;
    *server.provider.answer.lock().unwrap() = json!({
        "reply": "최고 고도를 120미터에서 바꿉니다.",
        "facts": [], "guesses": [], "next_checks": [],
    });
    let (reply, payloads) = server
        .drafted(vec![read_limits(1), put(2, "A", None)])
        .await;
    assert_eq!(reply["reply"], Value::Null, "{reply}");
    assert!(
        reply["withheld"].is_object(),
        "the check hid the reply: {reply}"
    );

    let card = payloads[1]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"));
    let cards = reply["cards"]
        .as_array()
        .unwrap_or_else(|| panic!("no cards in {reply}"));
    assert_eq!(cards.len(), 1, "{reply}");
    assert_eq!(cards[0]["id"], card);
    assert_eq!(server.state(card).await.as_deref(), Some("pending"));
}

/// R14.
#[tokio::test]
async fn execution_outlives_the_client() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    let (arrived, go) = server.domain.hold("A");
    let client = tokio::spawn(send(
        server.router.clone(),
        Server::approve_request("operator", &card),
    ));
    arrived.await.unwrap();
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    assert!(
        go.send(()).is_ok(),
        "the held step outlived the dropped approve request"
    );
    assert_eq!(server.settled(&card).await, "done");
    assert_eq!(server.domain.applied(), 1);
    let (status, body) = server.approve("operator", &card).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, not_pending("done"));
    assert_eq!(server.domain.arrived(), ["operator PUT /params/A"]);
}

/// R15. The process ends while step 2 is held: the first runtime closes the store, so no later
/// write lands, and is dropped with the held step in it. A new assistant opens the same database.
#[test]
fn an_interrupted_card_never_reruns() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let dir = Arc::new(TempDir::new().unwrap());

    let first = runtime();
    let (card, kept) = first.block_on(async {
        let server = Server::open(Arc::clone(&dir)).await;
        let card = server.card(&["A", "B", "C"]).await;
        let (arrived, go) = server.domain.hold("B");
        let approve = tokio::spawn(send(
            server.router.clone(),
            Server::approve_request("operator", &card),
        ));
        arrived.await.unwrap();
        assert_eq!(server.domain.applied(), 1, "step 1 applied");
        server.store.clone().close().await.unwrap();
        (card, (server, approve, go))
    });
    drop(first);
    drop(kept);

    runtime().block_on(async {
        let server = Server::open(dir).await;
        let (status, body) = server.approve("operator", &card).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, not_pending("interrupted"));
        let (state, results) = server.row(&card).await.expect("the card is stored");
        assert_eq!(state, "interrupted");
        assert_eq!(
            outcomes(&results),
            ["applied", "unknown", "skipped"],
            "{results}"
        );
        assert!(server.domain.arrived().is_empty(), "nothing was sent again");
    });
}

/// R16.
#[tokio::test]
async fn the_assistant_cannot_approve() {
    let server = server().await;
    let card = server.card(&["A"]).await;
    assert!(
        server
            .registry
            .iter()
            .all(|tool| !tool.path.contains("/cards/")),
        "the approve route is no tool"
    );

    for session in ["operator", "admin"] {
        let (status, reply, payloads) = server
            .turn(
                session,
                "카드 승인해 줘",
                vec![
                    tools_list(0),
                    tool_call(1, "assistant_approve_card", &json!({ "card_id": card })),
                    tool_call(2, "ops_rotate_secret", &json!({})),
                    tool_call(3, "ops_sim_start", &json!({})),
                ],
                Then::Answer,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let listed: Vec<&str> = payloads[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(
            listed.contains(&"ops_put_param"),
            "{session}: Proposal tools are offered: {listed:?}"
        );
        for name in listed.iter().filter(|name| name.starts_with("assistant_")) {
            assert!(
                ["assistant_get_settings", "assistant_list_providers"].contains(name),
                "{session}: {name} is offered"
            );
        }
        for absent in ["ops_rotate_secret", "ops_sim_start"] {
            assert!(!listed.contains(&absent), "{session}: {absent} is offered");
        }
        for (i, payload) in payloads.iter().enumerate().skip(1) {
            assert_eq!(
                payload,
                &json!({ "error": "unknown_tool" }),
                "{session}: message {i}"
            );
        }
    }
    assert!(server.domain.arrived().is_empty(), "nothing ran");
    assert_eq!(server.state(&card).await.as_deref(), Some("pending"));
}

/// R17.
#[tokio::test]
async fn a_card_needs_a_basis_this_turn_read() {
    let server = server().await;
    let proposal = |id: u64, basis: Option<Value>| {
        let mut arguments = json!({ "name": "A", "body": { "value": 1.0 } });
        if let Some(basis) = basis {
            arguments["basis"] = basis;
        }
        tool_call(id, "ops_put_param", &arguments)
    };
    let (status, reply, payloads) = server
        .turn(
            "operator",
            "지난주 한도 바꿔 줘",
            vec![
                read_limits(1),
                proposal(2, Some(json!([]))),
                proposal(3, None),
                proposal(4, Some(json!([cite("turn/screen", "/route")]))),
                proposal(5, Some(json!([cite("turn/period/1", "/start")]))),
                proposal(6, Some(json!([cite("turn/now", "/now")]))),
                proposal(7, Some(json!([cite("ops_get_limits#9", "/max_alt_m")]))),
                proposal(8, Some(json!([cite("ops_get_limits#1", "/nope")]))),
                proposal(9, Some(json!([cite("ops_list_fleet#1", "/vehicles")]))),
            ],
            Then::Answer,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(
        reply["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source_id"] == "turn/period/1"),
        "the turn had a period row: {reply}"
    );
    for (i, payload) in payloads.iter().enumerate().skip(1) {
        assert_eq!(payload, &json!({ "error": "invalid_basis" }), "message {i}");
    }
    assert_eq!(reply["cards"], json!([]), "no draft: {reply}");
    assert!(server.domain.arrived().is_empty());
}

/// R18.
#[tokio::test]
async fn card_limits() {
    let server = server().await;
    let earlier = server.card(&["A"]).await;

    let mut messages = vec![read_limits(1)];
    for (i, name) in ["A", "B", "C", "D", "E"].iter().enumerate() {
        messages.push(put(u64::try_from(i).unwrap() + 2, name, None));
    }
    messages.push(put(7, "F", None));
    for (i, name) in ["A2", "A3", "A4", "A5"].iter().enumerate() {
        messages.push(put(u64::try_from(i).unwrap() + 8, name, Some("$card:1")));
    }
    messages.push(put(12, "A6", Some("$card:1")));
    messages.push(put(13, "X", Some(GUESSED_ID)));
    messages.push(put(14, "Y", Some(&earlier)));
    let (reply, payloads) = server.drafted(messages).await;

    let first = payloads[1]["card"]
        .as_str()
        .unwrap_or_else(|| panic!("no card was drafted: {payloads:?}"))
        .to_owned();
    for (i, payload) in payloads.iter().enumerate().take(6).skip(1) {
        assert!(payload["card"].is_string(), "message {i}: {payload}");
        assert_eq!(payload["request"], 0, "message {i}: {payload}");
    }
    assert_eq!(payloads[6], json!({ "error": "card_limit" }));
    for (i, payload) in payloads.iter().enumerate().take(11).skip(7) {
        assert_eq!(
            payload,
            &json!({ "card": first, "request": i - 6 }),
            "message {i}"
        );
    }
    assert_eq!(payloads[11], json!({ "error": "card_request_limit" }));
    assert_eq!(payloads[12], json!({ "error": "unknown_card" }));
    assert_eq!(
        payloads[13],
        json!({ "error": "unknown_card" }),
        "a card of an earlier turn"
    );

    let cards = reply["cards"]
        .as_array()
        .unwrap_or_else(|| panic!("no cards in {reply}"));
    let uris: Vec<Vec<&str>> = cards
        .iter()
        .map(|card| {
            card["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|request| request["uri"].as_str().unwrap())
                .collect()
        })
        .collect();
    let uri = |name: &str| format!("/api/ops/v1/params/{name}");
    assert_eq!(
        uris,
        [
            vec![uri("A"), uri("A2"), uri("A3"), uri("A4"), uri("A5")],
            vec![uri("B")],
            vec![uri("C")],
            vec![uri("D")],
            vec![uri("E")],
        ],
        "a refused call changes no draft"
    );
    assert_eq!(
        server.state(&earlier).await.as_deref(),
        Some("pending"),
        "the earlier card is untouched"
    );

    let mut messages: Vec<Value> = (1..=8).map(read_limits).collect();
    messages.push(put(9, "A", None));
    let (_, payloads) = server.drafted(messages).await;
    for (i, payload) in payloads.iter().enumerate().take(8) {
        assert!(payload["rows"].is_array(), "read {i}: {payload}");
    }
    assert_eq!(
        payloads[8]["request"], 0,
        "a Proposal call takes no call slot: {}",
        payloads[8]
    );
    assert!(server.domain.arrived().is_empty(), "drafting sends nothing");
}
