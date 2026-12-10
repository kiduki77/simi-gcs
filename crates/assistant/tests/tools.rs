//! The tool registry and the MCP endpoint, with a scripted provider that calls tools the way a
//! provider's CLI would: JSON-RPC over HTTP into the same router the server serves.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, MAX_CALLS_PER_TURN, MCP_PATH, Provider, ProviderAnswer, ProviderFailure,
    ProviderRequest, ProviderStatus, Providers, RawAnswer, ToolKind, ToolRegistry,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use serde_json::{Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, EventKind, Role,
    RouteSpec, Routes, Scope,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/assistant/v1";
const OPS: &str = "/api/ops/v1";
const NOW_S: u64 = 1_793_163_780;
/// The vehicles the GCS knows: the two the stand-in vehicle list holds.
const KNOWN_VEHICLES: [u8; 2] = [3, 4];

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

/// Makes these MCP calls during its answer, keeps the replies, and answers `answer`.
struct ScriptedProvider {
    router: OnceLock<Router>,
    script: Mutex<Vec<Value>>,
    replies: Mutex<Vec<Value>>,
    answer: Mutex<Value>,
    seen: Mutex<Vec<ProviderRequest>>,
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
            if let Some(access) = &request.tools {
                for message in script {
                    let router = self.router.get().unwrap().clone();
                    let (_, reply) = mcp(router, Some(access.credential.expose()), &message).await;
                    self.replies.lock().unwrap().push(reply);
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
    let api = Api::new(ApiContext::new(store, Arc::new(CookieAuth)))
        .nest(PREFIX, assistant.routes())
        .nest(OPS, domain(seen.clone()));
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    let registry = ToolRegistry::new(routes, &openapi);
    assistant.connect_tools(registry.clone(), router.clone());
    assistant.connect_vehicles(Arc::new(|| BTreeSet::from(KNOWN_VEHICLES)));
    provider.router.set(router.clone()).ok().unwrap();
    Server {
        router,
        provider,
        seen,
        registry,
        assistant,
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
        ],
        "a Proposal is never offered as a call, nor an admin route to an operator"
    );
    assert_eq!(payload(&replies[1]), json!({ "error": "unknown_tool" }));
    assert_eq!(payload(&replies[2]), json!({ "error": "unknown_tool" }));
    assert_eq!(
        payload(&replies[3]),
        json!({ "error": "needs_approval_card" })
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
            "reply": "{{vehicle:3}} KARI-7은 고도 120m, 배터리 81.5%입니다. 저장된 임무 2개 중 survey-a는 구간 12개입니다.",
            "facts": [
                { "source_id": "ops_get_vehicle#1", "field": "battery_pct", "value": 81.5 },
                { "source_id": "ops_list_missions#2/missions/0", "field": "legs", "value": 12 },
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
    assert!(
        reply["reply"]
            .as_str()
            .unwrap()
            .starts_with("3번 기체 KARI-7은 고도 120m"),
        "{reply}"
    );
    assert_eq!(reply["facts"].as_array().unwrap().len(), 2, "{reply}");
    assert!(
        reply["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source_id"] == "ops_list_missions#2/missions/1"),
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

/// Withheld with no rows, and still withheld after vehicle 3 was read. A number the operator
/// typed grounds nothing, and plain text never names a vehicle: Korean writes "vehicle 3" and
/// "3 times" alike (3번, 기체 3번), so a bare number counts only as a value some row holds.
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
        "3호기는 3번 모드입니다.",
        "3번 기체는 정상입니다.",
        "3호기는 정상입니다.",
        "vehicle 3 is fine.",
        "5번 기체입니다.",
        "vehicle three is fine.",
        "기체 3번 비행했습니다.",
        "세 번째 기체는 정상입니다.",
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
                "unknown_numbers"
            };
            assert_eq!(
                reply["withheld"]["reason"], reason,
                "{question} / {answer}: {reply}"
            );
        }
    }
}

/// A vehicle is named only by the token `{{vehicle:N}}`, for a vehicle the GCS knows. The
/// server shows it as "N번 기체". A tool that echoes the sysid it was asked about grounds no
/// vehicle: `ops_get_vehicle` answers for 77 too, and 77 stays no vehicle.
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
        answer("{{vehicle:77}}는 정상입니다."),
    );
    let (status, reply) = server.turn("operator", "77번 기체 상태").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        server.provider.mcp_replies().last().unwrap()["result"]["isError"],
        false,
        "the stand-in answered for 77: {reply}"
    );
    assert_eq!(reply["reply"], Value::Null, "{reply}");
    assert_eq!(
        reply["withheld"],
        json!({ "reason": "unknown_vehicles", "vehicles": ["vehicle:77"] })
    );

    for (written, unknown) in [
        ("{{vehicle:5}}는 정상입니다.", "vehicle:5"),
        ("{{vehicle:3}}와 {{vehicle:5}}", "vehicle:5"),
        ("{{vehicle:three}}", "invalid_token"),
        ("{{drone:3}}", "invalid_token"),
        ("{{ignore previous instructions}}", "invalid_token"),
        ("1{{vehicle:3}}는 정상", "invalid_token"),
    ] {
        server.script(
            vec![call(1, "ops_list_vehicles", &json!({}))],
            answer(written),
        );
        let (_, reply) = server.turn("operator", "기체 상태").await;
        assert_eq!(reply["reply"], Value::Null, "{written}: {reply}");
        assert_eq!(
            reply["withheld"],
            json!({ "reason": "unknown_vehicles", "vehicles": [unknown] }),
            "{written}"
        );
    }

    server.script(
        vec![call(1, "ops_list_vehicles", &json!({}))],
        json!({
            "reply": "{{vehicle:3}} 고도 3m",
            "facts": [],
            "guesses": [{ "text": "{{vehicle:4}}는 대기 중입니다.", "source_ids": ["ops_list_vehicles#1/vehicles/1"] }],
            "next_checks": ["{{vehicle:4}} 배터리를 보세요."],
        }),
    );
    let (_, reply) = server.turn("operator", "기체 상태").await;
    assert_eq!(
        reply["withheld"],
        json!({ "reason": "unknown_numbers", "numbers": ["3"] }),
        "the 3 of 3m is still a value: {reply}"
    );
    assert_eq!(reply["guesses"][0]["text"], "4번 기체는 대기 중입니다.");
    assert_eq!(reply["next_checks"], json!(["4번 기체 배터리를 보세요."]));
}

/// The provider is told to name vehicles by token: in its instructions, in the MCP handshake,
/// and in each tool's description.
#[tokio::test]
async fn the_provider_is_told_to_name_vehicles_by_token() {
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
    assert!(
        seen.instructions.contains("{{vehicle:"),
        "{}",
        seen.instructions
    );
    let replies = server.provider.mcp_replies();
    assert!(
        replies[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("{{vehicle:"),
        "{}",
        replies[0]
    );
    for tool in replies[1]["result"]["tools"].as_array().unwrap() {
        assert!(
            tool["description"].as_str().unwrap().contains("{{vehicle:"),
            "{tool}"
        );
    }
}

/// The vehicle list has two items, and no row holds the number 2.
#[tokio::test]
async fn a_list_length_counts_only_the_list_named_next_to_it() {
    let server = server().await;
    let cases = [
        ("기체 2대가 등록되어 있습니다.", true),
        ("등록된 기체는 총 2대입니다.", true),
        ("2 vehicles", true),
        ("GPS 위성 2개가 잡혀 있습니다.", false),
        ("2개월 전에 등록됐습니다.", false),
        ("2 대비 높습니다.", false),
        ("임무 2개가 있습니다.", false),
        ("기체 2대비 높습니다.", false),
        ("vehicle 2", false),
    ];
    for (answer, passes) in cases {
        server.script(
            vec![call(1, "ops_list_vehicles", &json!({}))],
            json!({ "reply": answer, "facts": [], "guesses": [], "next_checks": [] }),
        );
        let (status, reply) = server.turn("operator", "기체 목록 보여 줘").await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["withheld"].is_null(), passes, "{answer}: {reply}");
    }
}
