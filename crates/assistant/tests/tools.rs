//! The tool registry and the MCP endpoint, with a scripted provider that calls tools the way a
//! provider's CLI would: JSON-RPC over HTTP into the same router the server serves.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, Fleet, MAX_CALLS_PER_TURN, MCP_PATH, Provider, ProviderAnswer,
    ProviderFailure, ProviderRequest, ProviderStatus, Providers, RawAnswer, ToolKind, ToolRegistry,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, RawQuery, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use serde_json::{Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, EventKind, Role,
    RouteSpec, Routes, Scope,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const PREFIX: &str = "/api/assistant/v1";
const OPS: &str = "/api/ops/v1";
const NOW_S: u64 = 1_793_163_780;
/// 2026-10-28T05:03:00Z in Unix milliseconds: every call's read time, since the clock stands.
const NOW_MS: i64 = 1_793_163_780_000;

/// `Cookie: simi_session=operator` or `admin` is that user. `once` is an operator whose session
/// ends right after its first request. Any other session has ended.
struct CookieAuth;

static ONCE_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
            Some("once") if ONCE_USED.swap(true, std::sync::atomic::Ordering::SeqCst) => None,
            Some("operator" | "once") => Some(Actor::User {
                id: 2,
                username: "operator".to_owned(),
                role: Role::Operator,
            }),
            Some("admin") => Some(Actor::User {
                id: 1,
                username: "admin".to_owned(),
                role: Role::Admin,
            }),
            _ => None,
        };
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Requests the stand-in domain's handlers saw: `(username, path)`.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn who(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => name.clone(),
    }
}

/// The vehicle's state.
#[utoipa::path(get, path = "/vehicles/{sysid}", params(("sysid" = u8, Path)),
    responses((status = 200, body = Object)))]
async fn get_vehicle(
    actor: Actor,
    State(seen): State<Seen>,
    Path(sysid): Path<u8>,
) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), format!("/vehicles/{sysid}")));
    axum::Json(json!({ "sysid": sysid, "battery_pct": 81.5, "alt_m": 120, "name": "KARI-7" }))
}

/// The vehicles.
#[utoipa::path(get, path = "/vehicles", responses((status = 200, body = Object)))]
async fn list_vehicles(actor: Actor, State(seen): State<Seen>) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), "/vehicles".to_owned()));
    axum::Json(json!({ "vehicles": [
        { "sysid": 3, "name": "KARI-7" }, { "sysid": 4, "name": "KARI-8" },
    ] }))
}

/// Saved missions.
#[utoipa::path(get, path = "/missions", responses((status = 200, body = Object)))]
async fn list_missions(actor: Actor, State(seen): State<Seen>) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), "/missions".to_owned()));
    axum::Json(json!({ "missions": [
        { "key": "survey-a", "legs": 12 }, { "key": "patrol", "legs": 9 },
    ] }))
}

#[utoipa::path(get, path = "/admin-report", responses((status = 200, body = Object)))]
async fn admin_report(actor: Actor, State(seen): State<Seen>) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), "/admin-report".to_owned()));
    axum::Json(json!({}))
}

#[utoipa::path(get, path = "/reports/{kind}", params(("kind" = String, Path)),
    responses((status = 200, body = Object)))]
async fn get_report(
    actor: Actor,
    State(seen): State<Seen>,
    Path(kind): Path<String>,
) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), format!("/reports/{kind}")));
    axum::Json(json!({}))
}

#[utoipa::path(get, path = "/signing-keys", responses((status = 200, body = Object)))]
async fn list_signing_keys(actor: Actor, State(seen): State<Seen>) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), "/signing-keys".to_owned()));
    axum::Json(json!({ "keys": [] }))
}

#[utoipa::path(get, path = "/sim-only", responses((status = 200, body = Object)))]
async fn sim_only(State(seen): State<Seen>) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push(("service".to_owned(), "/sim-only".to_owned()));
    axum::Json(json!({}))
}

#[utoipa::path(put, path = "/params/{name}", params(("name" = String, Path)),
    responses((status = 200, body = Object)))]
async fn put_param(
    actor: Actor,
    State(seen): State<Seen>,
    Path(name): Path<String>,
) -> axum::Json<Value> {
    seen.lock()
        .unwrap()
        .push((who(&actor), format!("/params/{name}")));
    axum::Json(json!({}))
}

fn domain(seen: Seen) -> Routes {
    let spec = |auth, assistant| RouteSpec {
        auth,
        audit: Audit::NotAudited("read only"),
        assistant,
    };
    Routes::new()
        .route(
            simi_http::handler!(get_vehicle),
            spec(Auth::Session(Role::Operator), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(list_vehicles),
            spec(Auth::Session(Role::Operator), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(list_missions),
            spec(Auth::Session(Role::Operator), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(admin_report),
            spec(Auth::Session(Role::Admin), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(get_report),
            spec(
                Auth::Session(Role::Operator),
                AssistantClass::ReadWithin {
                    param: "kind",
                    values: &["daily", "weekly"],
                },
            ),
        )
        .route(
            simi_http::handler!(list_signing_keys),
            spec(Auth::Session(Role::Operator), AssistantClass::Forbidden),
        )
        .route(
            simi_http::handler!(sim_only),
            spec(Auth::ServiceToken(Scope::SimAttach), AssistantClass::Read),
        )
        .route(
            simi_http::handler!(put_param),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(EventKind::setting("test.param.write")),
                assistant: AssistantClass::Proposal,
            },
        )
        .with_state(seen)
}

/// A second stand-in domain, `/api/probe/v1`, for results the main one never gives: one held
/// until the test lets it answer, one over the size cap, one that echoes a time argument, and a
/// firmware name with digits.
#[derive(Default)]
struct Probe {
    reached: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Probe {
    /// Holds the next `/slow` request. The first receiver says it arrived; sending on the second
    /// lets it answer.
    fn hold(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, arrived) = oneshot::channel();
        let (go, release) = oneshot::channel();
        *self.reached.lock().unwrap() = Some(reached);
        *self.release.lock().unwrap() = Some(release);
        (arrived, go)
    }
}

/// Vehicle 3's altitude, once the test lets it answer.
#[utoipa::path(get, path = "/slow", responses((status = 200, body = Object)))]
async fn slow(State(probe): State<Arc<Probe>>) -> axum::Json<Value> {
    let reached = probe.reached.lock().unwrap().take();
    if let Some(reached) = reached {
        let _ = reached.send(());
    }
    let release = probe.release.lock().unwrap().take();
    if let Some(release) = release {
        let _ = release.await;
    }
    axum::Json(json!({ "sysid": 3, "alt_m": 55 }))
}

/// A body over the result cap.
#[utoipa::path(get, path = "/big", responses((status = 200, body = Object)))]
async fn big(State(_): State<Arc<Probe>>) -> axum::Json<Value> {
    axum::Json(json!({ "sysid": 3, "blob": "x".repeat(300 * 1024) }))
}

/// The vehicle's mounts at `at`, which the answer repeats in UTC milliseconds as the fleet
/// registry's mounts route does.
#[utoipa::path(get, path = "/vehicles/{sysid}/mounts",
    params(("sysid" = u8, Path), ("at" = String, Query)),
    responses((status = 200, body = Object)))]
async fn vehicle_mounts(
    State(_): State<Arc<Probe>>,
    Path(sysid): Path<u8>,
    RawQuery(query): RawQuery,
) -> axum::Json<Value> {
    let query = query.unwrap_or_default();
    let at = query.strip_prefix("at=").unwrap_or_default();
    let at = percent_encoding::percent_decode_str(at)
        .decode_utf8()
        .unwrap();
    let at = OffsetDateTime::parse(&at, &Rfc3339)
        .unwrap()
        .to_offset(UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap();
    axum::Json(
        json!({ "sysid": sysid, "at": at, "mounts": [{ "slot": "gimbal", "part": "cam-1" }] }),
    )
}

/// The vehicle's autopilot.
#[utoipa::path(get, path = "/firmware/{sysid}", params(("sysid" = u8, Path)),
    responses((status = 200, body = Object)))]
async fn firmware(State(_): State<Arc<Probe>>, Path(sysid): Path<u8>) -> axum::Json<Value> {
    axum::Json(json!({ "sysid": sysid, "autopilot": "PX4" }))
}

fn probe_domain(probe: Arc<Probe>) -> Routes {
    let spec = || RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(slow), spec())
        .route(simi_http::handler!(big), spec())
        .route(simi_http::handler!(vehicle_mounts), spec())
        .route(simi_http::handler!(firmware), spec())
        .with_state(probe)
}

/// A call sent in its own task before the script, still running when the script starts. With
/// `release`, the provider lets it answer after the script and waits for it before answering.
struct Background {
    message: Value,
    arrived: oneshot::Receiver<()>,
    release: Option<oneshot::Sender<()>>,
}

/// Makes these MCP calls during its answer, keeps the replies, and answers `answer`.
struct ScriptedProvider {
    router: OnceLock<Router>,
    script: Mutex<Vec<Value>>,
    replies: Mutex<Vec<Value>>,
    answer: Mutex<Value>,
    seen: Mutex<Vec<ProviderRequest>>,
    background: Mutex<Option<Background>>,
    /// A background call the provider answered without waiting for.
    running: Mutex<Option<JoinHandle<Value>>>,
    /// The reply to a background call the provider waited for.
    background_reply: Mutex<Option<Value>>,
}

impl ScriptedProvider {
    fn mcp_replies(&self) -> Vec<Value> {
        self.replies.lock().unwrap().clone()
    }

    fn credential(&self) -> Secret {
        self.seen
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .tools
            .clone()
            .unwrap()
            .credential
    }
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
        self.seen.lock().unwrap().push(request.clone());
        Box::pin(async move {
            let script = self.script.lock().unwrap().clone();
            let background = self.background.lock().unwrap().take();
            let mut waited = None;
            if let (Some(access), Some(background)) = (&request.tools, background) {
                let router = self.router.get().unwrap().clone();
                let credential = access.credential.expose().to_owned();
                let message = background.message;
                let call =
                    tokio::spawn(async move { mcp(router, Some(&credential), &message).await.1 });
                background.arrived.await.unwrap();
                match background.release {
                    Some(go) => waited = Some((go, call)),
                    None => *self.running.lock().unwrap() = Some(call),
                }
            }
            if let Some(access) = &request.tools {
                for message in script {
                    let router = self.router.get().unwrap().clone();
                    let (_, reply) = mcp(router, Some(access.credential.expose()), &message).await;
                    self.replies.lock().unwrap().push(reply);
                }
            }
            if let Some((go, call)) = waited {
                go.send(()).unwrap();
                let reply = call.await.unwrap();
                *self.background_reply.lock().unwrap() = Some(reply);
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

fn mcp_request(credential: Option<&str>, body: String) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(MCP_PATH)
        .header(header::HOST, "127.0.0.1:8000")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(credential) = credential {
        request = request.header(header::AUTHORIZATION, format!("Bearer {credential}"));
    }
    let mut request = request.body(Body::from(body)).unwrap();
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

async fn mcp(router: Router, credential: Option<&str>, message: &Value) -> (StatusCode, Value) {
    send(router, mcp_request(credential, message.to_string())).await
}

fn call(id: u64, name: &str, arguments: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": arguments } })
}

/// The tool result's JSON payload.
fn payload(reply: &Value) -> Value {
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

struct Server {
    router: Router,
    provider: Arc<ScriptedProvider>,
    seen: Seen,
    registry: ToolRegistry,
    assistant: Assistant,
    /// Present on a [`probe_server`].
    probe: Option<Arc<Probe>>,
    _dir: TempDir,
}

impl Server {
    fn script(&self, messages: Vec<Value>, answer: Value) {
        *self.provider.script.lock().unwrap() = messages;
        *self.provider.answer.lock().unwrap() = answer;
    }

    async fn turn(&self, session: &str, utterance: &str) -> (StatusCode, Value) {
        self.turn_in(session, utterance, None).await
    }

    async fn turn_in(
        &self,
        session: &str,
        utterance: &str,
        conversation: Option<&str>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{PREFIX}/turns"))
            .header(header::COOKIE, format!("simi_session={session}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "utterance": utterance,
                    "conversation_id": conversation,
                    "utc_offset_minutes": 540,
                    "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
                })
                .to_string(),
            ))
            .unwrap();
        send(self.router.clone(), request).await
    }
}

async fn server() -> Server {
    build(None).await
}

/// A server with the probe domain mounted too.
async fn probe_server() -> Server {
    build(Some(Arc::new(Probe::default()))).await
}

async fn build(probe: Option<Arc<Probe>>) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let provider = Arc::new(ScriptedProvider {
        router: OnceLock::new(),
        script: Mutex::new(Vec::new()),
        replies: Mutex::new(Vec::new()),
        answer: Mutex::new(json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] })),
        seen: Mutex::new(Vec::new()),
        background: Mutex::new(None),
        running: Mutex::new(None),
        background_reply: Mutex::new(None),
    });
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
    settings.routes.lookup.tools = true;
    assistant.replace_settings(settings).await.unwrap();
    let seen = Seen::default();
    let mut api = Api::new(ApiContext::new(store, Arc::new(CookieAuth)))
        .nest(PREFIX, assistant.routes())
        .nest(OPS, domain(seen.clone()));
    if let Some(probe) = &probe {
        api = api.nest("/api/probe/v1", probe_domain(Arc::clone(probe)));
    }
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    let registry = ToolRegistry::new(routes, &openapi);
    assistant.connect_tools(registry.clone(), router.clone());
    assistant.connect_vehicles(Arc::new(|| {
        Fleet::from([(3, Some("Hawk".to_owned())), (4, None)])
    }));
    provider.router.set(router.clone()).ok().unwrap();
    Server {
        router,
        provider,
        seen,
        registry,
        assistant,
        probe,
        _dir: dir,
    }
}

#[tokio::test]
async fn forbidden_routes_absent() {
    let server = server().await;
    let names: Vec<(&str, ToolKind)> = server
        .registry
        .iter()
        .map(|tool| (tool.name.as_str(), tool.kind))
        .collect();
    assert_eq!(
        names,
        [
            ("assistant_get_settings", ToolKind::Read),
            ("assistant_list_providers", ToolKind::Read),
            ("ops_admin_report", ToolKind::Read),
            ("ops_get_report", ToolKind::Read),
            ("ops_get_vehicle", ToolKind::Read),
            ("ops_list_missions", ToolKind::Read),
            ("ops_list_vehicles", ToolKind::Read),
            ("ops_put_param", ToolKind::Proposal),
        ],
        "Forbidden routes and service-token routes are not tools"
    );
    assert_eq!(
        server.registry.get("ops_get_report").unwrap().input_schema["properties"]["kind"],
        json!({ "type": "string", "enum": ["daily", "weekly"] }),
        "a ReadWithin parameter offers only its listed values"
    );
    let vehicle = server.registry.get("ops_get_vehicle").unwrap();
    assert_eq!(
        vehicle.input_schema["required"],
        json!(["sysid"]),
        "{}",
        vehicle.input_schema
    );
    assert!(vehicle.description.starts_with("The vehicle's state."));

    server.script(
        vec![
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            call(2, "ops_list_signing_keys", &json!({})),
            call(3, "ops_sim_only", &json!({})),
            call(4, "ops_put_param", &json!({ "name": "FS_THR_ENABLE" })),
            call(5, "ops_get_report", &json!({ "kind": "secrets" })),
        ],
        json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] }),
    );
    let (status, reply) = server.turn("operator", "도구 보여").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let replies = server.provider.mcp_replies();
    let listed: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [
            "assistant_get_settings",
            "assistant_list_providers",
            "ops_get_report",
            "ops_get_vehicle",
            "ops_list_missions",
            "ops_list_vehicles",
            "ops_put_param",
        ],
        "a Proposal is offered as a card tool, never an admin route to an operator"
    );
    assert_eq!(payload(&replies[1]), json!({ "error": "unknown_tool" }));
    assert_eq!(payload(&replies[2]), json!({ "error": "unknown_tool" }));
    assert_eq!(
        payload(&replies[3]),
        json!({ "error": "invalid_basis" }),
        "a Proposal call without a basis drafts nothing (G7-03)"
    );
    assert_eq!(
        payload(&replies[4]),
        json!({ "error": "invalid_arguments" })
    );
    assert!(
        server.seen.lock().unwrap().is_empty(),
        "no forbidden, service, proposal, or unlisted route ran"
    );

    server.script(
        vec![json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })],
        json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] }),
    );
    let (status, reply) = server.turn("admin", "도구 보여").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let replies = server.provider.mcp_replies();
    assert!(
        replies.last().unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "ops_admin_report"),
        "an admin is offered admin routes"
    );
}

/// The card the reply shows for `path` of `source_id`.
fn card<'a>(reply: &'a Value, source_id: &str, path: &str) -> &'a Value {
    reply["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["source_id"] == source_id && card["quantity"]["path"] == path)
        .unwrap_or_else(|| panic!("no card for {source_id} {path} in {reply}"))
}

fn address(source_id: &str, path: &str) -> Value {
    json!({ "source_id": source_id, "path": path })
}

fn has_row(reply: &Value, prefix: &str) -> bool {
    reply["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["source_id"].as_str().unwrap().starts_with(prefix))
}

#[tokio::test]
async fn tool_calls_go_through_http_stack() {
    let server = server().await;
    server.script(
        vec![
            call(1, "ops_get_vehicle", &json!({ "sysid": 3 })),
            call(2, "ops_list_missions", &json!({})),
            call(3, "ops_admin_report", &json!({})),
            call(4, "ops_get_vehicle", &json!({ "sysid": "x" })),
        ],
        json!({
            "reply": "{{vehicle:3}}의 배터리와 고도는 카드에 있습니다.",
            "facts": [
                { "source_id": "ops_get_vehicle#1", "path": "/battery_pct", "value": 99 },
                address("ops_get_vehicle#1", "/alt_m"),
                address("ops_list_missions#2/missions/0", "/legs"),
                address("ops_list_missions#2", "/missions"),
            ],
            "guesses": [],
            "next_checks": [],
        }),
    );

    let (status, reply) = server
        .turn("operator", "3번 기체 상태랑 임무 목록 알려줘")
        .await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["withheld"], Value::Null, "{reply}");
    assert_eq!(
        reply["reply"],
        "3번 기체의 배터리와 고도는 카드에 있습니다."
    );
    assert_eq!(
        card(&reply, "ops_get_vehicle#1", "/battery_pct"),
        &json!({
            "vehicle": 3,
            "source_id": "ops_get_vehicle#1",
            "quantity": { "kind": "field", "path": "/battery_pct" },
            "value": { "type": "number", "value": 81.5, "unit": "percent" },
            "freshness": { "basis": "read", "at_ms": NOW_MS },
        }),
        "the row's value, never the model's"
    );
    assert_eq!(
        card(&reply, "ops_get_vehicle#1", "/alt_m")["value"],
        json!({ "type": "number", "value": 120, "unit": "meters" })
    );
    assert_eq!(
        card(&reply, "ops_list_missions#2/missions/0", "/legs")["value"],
        json!({ "type": "number", "value": 12, "unit": null })
    );
    let missions = reply["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|card| card["quantity"]["kind"] == "list_length")
        .unwrap();
    assert_eq!(
        missions,
        &json!({
            "vehicle": null,
            "source_id": "ops_list_missions#2",
            "quantity": { "kind": "list_length", "list": "missions" },
            "value": { "type": "number", "value": 2, "unit": null },
            "freshness": { "basis": "read", "at_ms": NOW_MS },
        })
    );
    assert!(
        has_row(&reply, "ops_list_missions#2/missions/1"),
        "tool results are evidence rows"
    );
    assert_eq!(
        *server.seen.lock().unwrap(),
        [
            ("operator".to_owned(), "/vehicles/3".to_owned()),
            ("operator".to_owned(), "/missions".to_owned()),
        ],
        "each call ran as the operator, and the admin route refused them"
    );
    let replies = server.provider.mcp_replies();
    assert_eq!(
        payload(&replies[0]),
        json!({ "rows": [{
            "source_id": "ops_get_vehicle#1",
            "fields": { "sysid": 3, "battery_pct": 81.5, "alt_m": 120, "name": "KARI-7" },
        }] }),
        "the model reads rows, as before cards"
    );
    assert_eq!(replies[0]["result"]["isError"], false);
    assert_eq!(payload(&replies[2]), json!({ "error": "forbidden" }));
    assert_eq!(
        payload(&replies[3]),
        json!({ "error": "bad_request" }),
        "the route's own extractor judged the argument"
    );

    let after = server.provider.credential();
    let (status, _) = mcp(
        server.router.clone(),
        Some(after.expose()),
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the credential ended with the turn"
    );
}

#[tokio::test]
async fn a_session_that_ends_during_a_turn_closes_the_conversation() {
    let server = server().await;
    let (status, opened) = server.turn("operator", "안녕").await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let conversation = opened["conversation_id"].as_str().unwrap();
    server.script(
        vec![
            call(1, "ops_get_vehicle", &json!({ "sysid": 3 })),
            call(2, "ops_list_missions", &json!({})),
        ],
        json!({ "reply": "확인했습니다.", "facts": [], "guesses": [], "next_checks": [] }),
    );

    let (status, error) = server.turn_in("once", "3번 기체", Some(conversation)).await;

    assert_eq!(
        (status, error["code"].clone()),
        (StatusCode::UNAUTHORIZED, json!("assistant_session_ended")),
        "{error}"
    );
    let replies = server.provider.mcp_replies();
    assert_eq!(payload(&replies[0]), json!({ "error": "unauthorized" }));
    assert_eq!(
        payload(&replies[1]),
        json!({ "error": "unauthorized" }),
        "no call is sent once the session ended"
    );
    assert!(server.seen.lock().unwrap().is_empty());
    let (status, error) = server.turn_in("operator", "계속", Some(conversation)).await;
    assert_eq!(
        (status, error["code"].clone()),
        (
            StatusCode::NOT_FOUND,
            json!("assistant_conversation_not_found")
        ),
        "the conversation was closed"
    );
}

#[tokio::test]
async fn a_turn_makes_a_bounded_number_of_tool_calls() {
    let server = server().await;
    let calls = (1..=MAX_CALLS_PER_TURN as u64 + 1)
        .map(|id| call(id, "ops_get_vehicle", &json!({ "sysid": 3 })))
        .collect();
    server.script(
        calls,
        json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] }),
    );
    let (status, _) = server.turn("operator", "계속 읽어").await;
    assert_eq!(status, StatusCode::OK);
    let replies = server.provider.mcp_replies();
    assert_eq!(
        payload(replies.last().unwrap()),
        json!({ "error": "tool_call_limit" })
    );
    assert_eq!(server.seen.lock().unwrap().len(), MAX_CALLS_PER_TURN);
}

#[tokio::test]
async fn the_mcp_endpoint_answers_only_a_local_cli_with_a_running_turn() {
    let server = server().await;
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string();

    let (status, _) = send(server.router.clone(), mcp_request(None, list.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        server.router.clone(),
        mcp_request(Some("made-up"), list.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let mut remote = mcp_request(Some("made-up"), list.clone());
    remote
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 168, 0, 9], 50_000))));
    let (status, error) = send(server.router.clone(), remote).await;
    assert_eq!(
        (status, error["code"].clone()),
        (StatusCode::FORBIDDEN, json!("local_only"))
    );

    let mut browser = mcp_request(Some("made-up"), list.clone());
    browser
        .headers_mut()
        .insert("sec-fetch-site", "same-origin".parse().unwrap());
    let (status, error) = send(server.router.clone(), browser).await;
    assert_eq!(
        (status, error["code"].clone()),
        (StatusCode::FORBIDDEN, json!("browser_refused"))
    );

    let mut no_peer = mcp_request(Some("made-up"), list);
    no_peer.extensions_mut().remove::<ConnectInfo<SocketAddr>>();
    let (status, _) = send(server.router.clone(), no_peer).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unknown peer is not local"
    );
}

#[tokio::test]
async fn a_vehicle_command_is_refused_without_any_provider() {
    let server = server().await;
    let mut settings = server.assistant.settings().await.unwrap();
    settings.enabled.claude_code = false;
    server.assistant.replace_settings(settings).await.unwrap();
    let (status, _) = server.turn("operator", "3번 기체 상태").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "no provider is on");

    let (status, reply) = server.turn("operator", "3번 기체 이륙시켜").await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["answered_by"], json!({ "by": "fast_path" }));
    assert_eq!(
        reply["refusal"],
        json!({ "kind": "vehicle_command", "sysids": [3] })
    );
    assert_eq!(reply["reply"], Value::Null);
    assert!(
        server.provider.seen.lock().unwrap().is_empty(),
        "no model saw it"
    );
}

/// Withheld with no rows, and still withheld after vehicle 3 was read: prose holds no number,
/// and plain text never names a vehicle.
#[tokio::test]
async fn numbers_the_operator_typed_are_not_evidence() {
    let server = server().await;
    let cases = [
        ("ARMING_CHECK 0 맞지", "네, ARMING_CHECK는 0입니다."),
        ("GPS 12개 잡혀?", "네, GPS 위성 12개가 잡혀 있습니다."),
        ("BATT_LOW_VOLT 14 확인해", "BATT_LOW_VOLT 값은 14입니다."),
        ("GPS 몇 번 끊겼어? 3번?", "GPS가 3번 끊겼습니다."),
        ("3번 기체 오늘 몇 번 비행했어?", "오늘 3번 비행했습니다."),
        (
            "3번 기체 오늘 몇 번 비행했어? 3번?",
            "기체 3번 비행했습니다.",
        ),
        ("3호기 모드 3번?", "3호기는 3번 모드입니다."),
        ("배터리 14번이야?", "네, 배터리는 14번입니다."),
        ("3번 기체 상태", "기체 3대가 비행 중입니다."),
        ("3번 기체 상태", "3번 기체는 정상입니다."),
        ("3번 기체 상태", "3호기는 정상입니다."),
        ("3번 기체 상태", "vehicle 3 is fine."),
        ("기체 3 고도?", "기체 3.5m"),
        ("구간 1.5번", "5번 기체입니다."),
        ("최근 3일 GPS 몇 번 끊겼어? 3번?", "GPS가 3번 끊겼습니다."),
        ("최근 3일 GPS 몇 번 끊겼어? 3번?", "3번 끊겼습니다."),
        ("최근 14일 배터리 경고 14번이야?", "네, 14번입니다."),
        ("오늘 몇 번 비행했어?", "오늘 1번 비행했습니다."),
        ("지난주 GPS 몇 번 끊겼어?", "지난주 GPS가 7번 끊겼습니다."),
        ("이번 달 비행 몇 번?", "이번 달 31번 비행했습니다."),
        (
            "last 5 days how many GPS losses? 5?",
            "GPS was lost 5 times.",
        ),
        ("GPS 몇 번 끊겼어? 세 번?", "GPS가 세 번 끊겼습니다."),
        ("3번 기체 상태", "세 번째 기체는 정상입니다."),
        ("3번 기체 상태", "vehicle three is fine."),
    ];
    let vehicle_forms = [
        "기체 3번 비행했습니다.",
        "3호기는 3번 모드입니다.",
        "기체 3대가 비행 중입니다.",
        "3호기는 정상입니다.",
        "vehicle 3 is fine.",
        "기체 3.5m",
        "vehicle three is fine.",
    ];
    for read_vehicle in [false, true] {
        for (question, answer) in cases {
            let calls = if read_vehicle {
                vec![call(1, "ops_get_vehicle", &json!({ "sysid": 3 }))]
            } else {
                Vec::new()
            };
            server.script(
                calls,
                json!({ "reply": answer, "facts": [], "guesses": [], "next_checks": [] }),
            );
            let (status, reply) = server.turn("operator", question).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_eq!(
                reply["reply"],
                Value::Null,
                "{question} / {answer} (vehicle read: {read_vehicle}): {reply}"
            );
            let reason = if vehicle_forms.contains(&answer) {
                "plain_vehicle_name"
            } else {
                "number_in_prose"
            };
            assert_eq!(
                reply["withheld"],
                json!({ "reason": reason }),
                "{question} / {answer}: {reply}"
            );
        }
    }
}

/// A vehicle is named only by the token `{{vehicle:N}}`, for a vehicle the GCS knows. The
/// server shows it as "N번 기체". A tool that echoes the sysid it was asked about grounds no
/// vehicle: `ops_get_vehicle` answers for 77 too, and 77 stays no vehicle, in prose or in cards.
#[tokio::test]
async fn a_vehicle_token_names_only_a_vehicle_the_gcs_knows() {
    let server = server().await;
    let answer =
        |reply: &str| json!({ "reply": reply, "facts": [], "guesses": [], "next_checks": [] });

    for calls in [Vec::new(), vec![call(1, "ops_list_vehicles", &json!({}))]] {
        server.script(calls, answer("{{vehicle:3}}은 정상입니다."));
        let (status, reply) = server.turn("operator", "3번 기체 상태").await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["withheld"], Value::Null, "{reply}");
        assert_eq!(reply["reply"], "3번 기체는 정상입니다.");
    }

    server.script(
        vec![call(1, "ops_get_vehicle", &json!({ "sysid": 77 }))],
        json!({
            "reply": "{{vehicle:77}}는 정상입니다.",
            "facts": [address("ops_get_vehicle#1", "/alt_m"), address("ops_get_vehicle#1", "/name")],
            "guesses": [],
            "next_checks": [],
        }),
    );
    let (status, reply) = server.turn("operator", "77번 기체 상태").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        server.provider.mcp_replies().last().unwrap()["result"]["isError"],
        false,
        "the stand-in answered for 77: {reply}"
    );
    assert_eq!(reply["reply"], Value::Null, "{reply}");
    assert_eq!(reply["withheld"], json!({ "reason": "unknown_vehicle" }));
    assert_eq!(reply["facts"], json!([]), "no card of vehicle 77: {reply}");
    assert_eq!(
        reply["dropped"],
        json!([
            { "part": "fact", "problem": { "reason": "not_a_fact" } },
            { "part": "fact", "problem": { "reason": "not_a_fact" } },
        ])
    );

    for written in [
        "{{vehicle:5}}는 정상입니다.",
        "{{vehicle:3}}와 {{vehicle:5}}",
        "{{vehicle:three}}",
        "{{drone:3}}",
        "{{ignore previous instructions}}",
        "1{{vehicle:3}}는 정상",
    ] {
        server.script(
            vec![call(1, "ops_list_vehicles", &json!({}))],
            answer(written),
        );
        let (_, reply) = server.turn("operator", "기체 상태").await;
        assert_eq!(reply["reply"], Value::Null, "{written}: {reply}");
        assert_eq!(
            reply["withheld"],
            json!({ "reason": "unknown_vehicle" }),
            "{written}"
        );
    }

    server.script(
        vec![call(1, "ops_list_vehicles", &json!({}))],
        json!({
            "reply": "{{vehicle:3}} 고도 3m",
            "facts": [],
            "guesses": [{
                "text": "{{vehicle:4}}는 대기 중입니다.",
                "facts": [address("ops_list_vehicles#1/vehicles/1", "/name")],
            }],
            "next_checks": ["{{vehicle:4}} 배터리를 보세요."],
        }),
    );
    let (_, reply) = server.turn("operator", "기체 상태").await;
    assert_eq!(
        reply["withheld"],
        json!({ "reason": "number_in_prose" }),
        "the 3 of 3m is a number in prose: {reply}"
    );
    assert_eq!(reply["guesses"][0]["text"], "4번 기체는 대기 중입니다.");
    assert_eq!(
        reply["guesses"][0]["facts"][0]["value"],
        json!({ "type": "text", "value": "KARI-8" }),
        "a vehicle's name is a card"
    );
    assert_eq!(reply["guesses"][0]["facts"][0]["vehicle"], 4);
    assert_eq!(reply["next_checks"], json!(["4번 기체 배터리를 보세요."]));
}

/// The provider is told the card rule, the number rule and the vehicle rule: in its
/// instructions, in the MCP handshake, and in each tool's description.
#[tokio::test]
async fn the_provider_is_told_the_card_and_vehicle_rules() {
    let server = server().await;
    server.script(
        vec![
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" } }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ],
        json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] }),
    );
    let (status, reply) = server.turn("operator", "기체 상태").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let seen = server.provider.seen.lock().unwrap().last().unwrap().clone();
    for rule in [
        "Reply in Korean",
        "{\"source_id\": id, \"path\": path}",
        "JSON Pointer",
        "Write no value.",
        "hold no numbers at all",
        "\"하나도\"",
        "\"첫번째\"",
        "{{vehicle:N}}",
        "or the name it was registered under",
        "A vehicle's name is a card.",
        "never \"1.\"",
    ] {
        assert!(
            seen.instructions.contains(rule),
            "{rule}: {}",
            seen.instructions
        );
    }
    let replies = server.provider.mcp_replies();
    assert_eq!(
        replies[0]["result"]["instructions"], seen.instructions,
        "the MCP handshake carries the same instructions"
    );
    for tool in replies[1]["result"]["tools"].as_array().unwrap() {
        let description = tool["description"].as_str().unwrap();
        assert!(
            description.contains("A vehicle's name is a card."),
            "{tool}"
        );
        assert!(
            description.ends_with(
                "Cite a value by its row's source_id and its JSON Pointer in facts, and write no number."
            ),
            "{tool}"
        );
    }
}

/// The vehicle list has two items. Its length is a card; prose never says it.
#[tokio::test]
async fn a_cited_list_length_is_a_card() {
    let server = server().await;
    server.script(
        vec![call(1, "ops_list_vehicles", &json!({}))],
        json!({
            "reply": "등록된 기체 수는 카드에 있습니다.",
            "facts": [address("ops_list_vehicles#1", "/vehicles")],
            "guesses": [],
            "next_checks": [],
        }),
    );
    let (status, reply) = server.turn("operator", "기체 목록 보여 줘").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], "등록된 기체 수는 카드에 있습니다.");
    assert_eq!(
        reply["facts"],
        json!([{
            "vehicle": null,
            "source_id": "ops_list_vehicles#1",
            "quantity": { "kind": "list_length", "list": "vehicles" },
            "value": { "type": "number", "value": 2, "unit": null },
            "freshness": { "basis": "read", "at_ms": NOW_MS },
        }])
    );

    for (written, reason) in [
        ("기체 2대가 등록되어 있습니다.", "plain_vehicle_name"),
        ("등록된 기체는 총 2대입니다.", "number_in_prose"),
        ("2 vehicles", "plain_vehicle_name"),
    ] {
        server.script(
            vec![call(1, "ops_list_vehicles", &json!({}))],
            json!({ "reply": written, "facts": [], "guesses": [], "next_checks": [] }),
        );
        let (_, reply) = server.turn("operator", "기체 목록 보여 줘").await;
        assert_eq!(
            reply["withheld"],
            json!({ "reason": reason }),
            "{written}: {reply}"
        );
    }
}

#[tokio::test]
async fn an_oversized_result_is_not_a_source() {
    let server = probe_server().await;
    server.script(
        vec![call(1, "probe_big", &json!({}))],
        json!({
            "reply": "결과가 너무 큽니다.",
            "facts": [address("probe_big#1", "/blob")],
            "guesses": [],
            "next_checks": [],
        }),
    );

    let (status, reply) = server.turn("operator", "큰 값 보여 줘").await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    let replies = server.provider.mcp_replies();
    assert_eq!(payload(&replies[0]), json!({ "error": "result_too_large" }));
    assert_eq!(replies[0]["result"]["isError"], true);
    assert!(!has_row(&reply, "probe_big#1"), "{reply}");
    assert_eq!(reply["facts"], json!([]));
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }])
    );
}

#[tokio::test]
async fn concurrent_calls_keep_their_own_rows() {
    let server = probe_server().await;
    let (arrived, go) = server.probe.as_ref().unwrap().hold();
    *server.provider.background.lock().unwrap() = Some(Background {
        message: call(1, "probe_slow", &json!({})),
        arrived,
        release: Some(go),
    });
    server.script(
        vec![
            call(2, "ops_admin_report", &json!({})),
            call(3, "ops_get_vehicle", &json!({ "sysid": 4 })),
        ],
        json!({
            "reply": "{{vehicle:3}}과 {{vehicle:4}}의 값은 카드에 있습니다.",
            "facts": [
                address("probe_slow#1", "/alt_m"),
                address("ops_get_vehicle#3", "/battery_pct"),
                address("ops_admin_report#2", "/total"),
            ],
            "guesses": [],
            "next_checks": [],
        }),
    );

    let (status, reply) = server.turn("operator", "두 기체 상태").await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    let replies = server.provider.mcp_replies();
    assert_eq!(payload(&replies[0]), json!({ "error": "forbidden" }));
    assert_eq!(
        payload(&replies[1])["rows"][0]["source_id"],
        "ops_get_vehicle#3",
        "the refused call took ordinal 2, and ordinals never go back"
    );
    let held = server
        .provider
        .background_reply
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(payload(&held)["rows"][0]["source_id"], "probe_slow#1");
    assert_eq!(
        card(&reply, "probe_slow#1", "/alt_m")["value"],
        json!({ "type": "number", "value": 55, "unit": "meters" })
    );
    assert_eq!(card(&reply, "probe_slow#1", "/alt_m")["vehicle"], 3);
    assert_eq!(
        card(&reply, "ops_get_vehicle#3", "/battery_pct")["value"],
        json!({ "type": "number", "value": 81.5, "unit": "percent" })
    );
    assert_eq!(
        card(&reply, "ops_get_vehicle#3", "/battery_pct")["vehicle"],
        4
    );
    assert_eq!(reply["facts"].as_array().unwrap().len(), 2, "{reply}");
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }]),
        "the refused call kept nothing"
    );
    assert!(has_row(&reply, "probe_slow#1") && has_row(&reply, "ops_get_vehicle#3"));
    assert!(!has_row(&reply, "ops_admin_report#2"), "{reply}");
}

#[tokio::test]
async fn a_call_still_running_is_not_a_source() {
    let server = probe_server().await;
    let (arrived, go) = server.probe.as_ref().unwrap().hold();
    *server.provider.background.lock().unwrap() = Some(Background {
        message: call(1, "probe_slow", &json!({})),
        arrived,
        release: None,
    });
    server.script(
        Vec::new(),
        json!({
            "reply": "{{vehicle:3}}의 고도는 카드에 있습니다.",
            "facts": [address("probe_slow#1", "/alt_m")],
            "guesses": [],
            "next_checks": [],
        }),
    );

    let (status, reply) = server.turn("operator", "고도 알려줘").await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["facts"], json!([]), "{reply}");
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }]),
        "its rows were not kept when the provider answered"
    );
    assert!(!has_row(&reply, "probe_slow#1"), "{reply}");

    go.send(()).unwrap();
    let late = server.provider.running.lock().unwrap().take().unwrap();
    let late = late.await.unwrap();
    assert!(late["result"].is_object(), "{late}");
}

#[tokio::test]
async fn a_source_from_another_turn_is_unknown() {
    let server = server().await;
    let answer = json!({
        "reply": "{{vehicle:3}}의 배터리는 카드에 있습니다.",
        "facts": [address("ops_get_vehicle#1", "/battery_pct")],
        "guesses": [],
        "next_checks": [],
    });
    server.script(
        vec![call(1, "ops_get_vehicle", &json!({ "sysid": 3 }))],
        answer.clone(),
    );
    let (status, first) = server.turn("operator", "3번 기체 배터리").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["facts"].as_array().unwrap().len(), 1, "{first}");

    server.script(Vec::new(), answer);
    let (status, second) = server.turn("operator", "3번 기체 배터리").await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["facts"], json!([]), "{second}");
    assert_eq!(
        second["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }]),
        "kept rows belong to one turn"
    );
}

#[tokio::test]
async fn a_mounts_time_the_model_chose_is_not_a_card() {
    let server = probe_server().await;
    server.script(
        vec![call(
            1,
            "probe_vehicle_mounts",
            &json!({ "sysid": 3, "at": "2026-10-19T00:00:00+09:00" }),
        )],
        json!({
            "reply": "장착 시각은 카드에 있습니다.",
            "facts": [address("probe_vehicle_mounts#1", "/at")],
            "guesses": [],
            "next_checks": [],
        }),
    );

    let (status, reply) = server.turn("operator", "지난주 장착 상태").await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    let replies = server.provider.mcp_replies();
    assert_eq!(
        payload(&replies[0])["rows"][0]["fields"]["at"],
        "2026-10-18T15:00:00.000Z",
        "the route answers the time it was given, in UTC milliseconds"
    );
    assert_eq!(reply["facts"], json!([]), "{reply}");
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "not_a_fact" } }]),
        "a time the model chose cannot stand in for a date the server read"
    );
}

#[tokio::test]
async fn firmware_names_with_digits_are_cards_not_prose() {
    let server = probe_server().await;
    server.script(
        vec![call(1, "probe_firmware", &json!({ "sysid": 3 }))],
        json!({
            "reply": "{{vehicle:3}}의 펌웨어는 카드에 있습니다.",
            "facts": [address("probe_firmware#1", "/autopilot")],
            "guesses": [],
            "next_checks": [],
        }),
    );
    let (status, reply) = server.turn("operator", "펌웨어 뭐야?").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], "3번 기체의 펌웨어는 카드에 있습니다.");
    assert_eq!(
        card(&reply, "probe_firmware#1", "/autopilot")["value"],
        json!({ "type": "text", "value": "PX4" })
    );

    server.script(
        vec![call(1, "probe_firmware", &json!({ "sysid": 3 }))],
        json!({
            "reply": "{{vehicle:3}}는 PX4 펌웨어입니다.",
            "facts": [address("probe_firmware#1", "/autopilot")],
            "guesses": [],
            "next_checks": [],
        }),
    );
    let (_, reply) = server.turn("operator", "펌웨어 뭐야?").await;
    assert_eq!(reply["reply"], Value::Null);
    assert_eq!(reply["withheld"], json!({ "reason": "number_in_prose" }));
    assert_eq!(reply["facts"].as_array().unwrap().len(), 1, "{reply}");
}
