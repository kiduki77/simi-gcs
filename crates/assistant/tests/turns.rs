//! `/api/assistant/v1` over HTTP, with a fake provider. No test reaches a real provider.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, Fleet, MAX_CONVERSATIONS_PER_USER, Provider, ProviderAnswer,
    ProviderFailure, ProviderRequest, ProviderStatus, Providers, RawAnswer, Speaker,
};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, AssistantClass, Authenticator, Role};
use simi_secrets::{Secret, Secrets};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/assistant/v1";
/// 2026-10-28T05:03:00Z, a Wednesday: 14:03 in Seoul.
const NOW_S: u64 = 1_793_163_780;
const SEOUL: i16 = 540;

/// `x-test-actor: admin`, `operator`, or `other` is a logged-in user.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: match name {
                    "admin" => 1,
                    "operator" => 2,
                    _ => 3,
                },
                username: name.to_owned(),
                role: if name == "admin" {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct FakeProvider {
    status: Mutex<ProviderStatus>,
    status_hangs: Mutex<bool>,
    answer: Mutex<Result<RawAnswer, ProviderFailure>>,
    seen: Mutex<Vec<ProviderRequest>>,
}

impl FakeProvider {
    fn new(status: ProviderStatus) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            status: Mutex::new(status),
            status_hangs: Mutex::new(false),
            answer: Mutex::new(Ok(RawAnswer::default())),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn answers(&self, answer: Value) {
        *self.answer.lock().unwrap() = Ok(serde_json::from_value(answer).unwrap());
    }

    fn fails(&self, failure: ProviderFailure) {
        *self.answer.lock().unwrap() = Err(failure);
    }

    fn last_request(&self) -> ProviderRequest {
        self.seen.lock().unwrap().last().cloned().unwrap()
    }
}

impl Provider for FakeProvider {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        let status = *self.status.lock().unwrap();
        let hangs = *self.status_hangs.lock().unwrap();
        Box::pin(async move {
            if hangs {
                std::future::pending::<()>().await;
            }
            status
        })
    }

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        self.seen.lock().unwrap().push(request);
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move {
            answer.map(|answer| ProviderAnswer {
                model: "fake-model".to_owned(),
                answer,
            })
        })
    }
}

struct Server {
    router: Router,
    store: Store,
    claude: Arc<FakeProvider>,
    codex: Arc<FakeProvider>,
    dir: TempDir,
}

impl Server {
    async fn call(
        &self,
        method: Method,
        path: &str,
        actor: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header("x-test-actor", actor);
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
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

    async fn turn(
        &self,
        actor: &str,
        utterance: &str,
        conversation_id: Option<&str>,
    ) -> (StatusCode, Value) {
        self.turn_on("/gcs/ops", actor, utterance, conversation_id)
            .await
    }

    async fn turn_on(
        &self,
        route: &str,
        actor: &str,
        utterance: &str,
        conversation_id: Option<&str>,
    ) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            "/turns",
            actor,
            Some(json!({
                "utterance": utterance,
                "conversation_id": conversation_id,
                "utc_offset_minutes": SEOUL,
                "context": { "route": route, "sysid": 3, "sortie": null },
            })),
        )
        .await
    }

    async fn enable(&self, claude_code: bool, codex: bool) {
        let mut settings = self.call(Method::GET, "/settings", "admin", None).await.1;
        settings["enabled"] = json!({ "claude_code": claude_code, "codex": codex });
        let (status, _) = self
            .call(Method::PUT, "/settings", "admin", Some(settings))
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn audit_kinds(&self) -> Vec<String> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare("SELECT kind FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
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
    let claude = FakeProvider::new(ProviderStatus::Ready);
    let codex = FakeProvider::new(ProviderStatus::NotInstalled);
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: claude.clone(),
            codex: codex.clone(),
        },
        Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_S)),
    );
    assistant.connect_vehicles(Arc::new(|| {
        Fleet::from([(3, Some("Hawk".to_owned())), (4, None)])
    }));
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, assistant.routes())
        .into_parts();
    Server {
        router,
        store,
        claude,
        codex,
        dir,
    }
}

fn row<'a>(reply: &'a Value, source_id: &str) -> &'a Value {
    reply["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source_id"] == source_id)
        .unwrap_or_else(|| panic!("no {source_id} row in {reply}"))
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

#[tokio::test]
async fn a_turn_returns_with_its_evidence_rows() {
    let server = server().await;
    server.enable(true, false).await;
    server.claude.answers(json!({
        "reply": "현재 시각은 카드에 있습니다.",
        "facts": [{ "source_id": "turn/now", "path": "/now" }],
        "guesses": [],
        "next_checks": [],
    }));

    let (status, reply) = server.turn("operator", "지금 몇 시야?", None).await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], "현재 시각은 카드에 있습니다.");
    assert_eq!(reply["withheld"], Value::Null);
    assert_eq!(
        reply["answered_by"],
        json!({ "by": "provider", "provider": "claude_code", "model": "fake-model" })
    );
    assert_eq!(reply["task"], "lookup");
    assert_eq!(
        reply["facts"],
        json!([{
            "vehicle": null,
            "source_id": "turn/now",
            "quantity": { "kind": "field", "path": "/now" },
            "value": { "type": "text", "value": "2026-10-28T14:03:00+09:00" },
            "freshness": { "basis": "read", "at_ms": NOW_S * 1000 },
        }]),
        "the time of day reaches the operator only as a card"
    );
    assert_eq!(
        row(&reply, "turn/now")["fields"],
        json!({ "now": "2026-10-28T14:03:00+09:00", "utc_offset": "+09:00" })
    );
    assert_eq!(
        row(&reply, "turn/screen")["fields"],
        json!({ "route": "/gcs/ops", "sysid": 3 })
    );
    let seen = server.claude.last_request();
    assert_eq!(seen.utterance, "지금 몇 시야?");
    assert_eq!(
        serde_json::to_value(&seen.evidence).unwrap(),
        reply["evidence"],
        "the provider sees the same rows the answer cites"
    );
}

#[tokio::test]
async fn the_provider_sees_the_turn_rows() {
    let server = server().await;
    server.enable(true, false).await;
    server
        .claude
        .answers(json!({ "reply": "네.", "facts": [], "guesses": [], "next_checks": [] }));

    let (status, reply) = server
        .turn("operator", "지난주 비행 몇 번 했어?", None)
        .await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    let seen = server.claude.last_request();
    assert_eq!(seen.tools, None, "this server has no tools");
    let ids: Vec<&str> = seen
        .evidence
        .iter()
        .map(|row| row.source_id.as_str())
        .collect();
    assert_eq!(ids, ["turn/now", "turn/period/1", "turn/screen"]);
}

#[tokio::test]
async fn evidence_rows_required_for_dates() {
    let server = server().await;
    server.enable(true, false).await;
    let period = |path: &str| json!({ "source_id": "turn/period/1", "path": path });
    server.claude.answers(json!({
        "reply": "지난주에는 비행 기록이 없습니다.",
        "facts": [period("/start"), period("/end")],
        "guesses": [],
        "next_checks": [],
    }));

    let (status, reply) = server
        .turn("operator", "지난주 비행 몇 번 했어?", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], "지난주에는 비행 기록이 없습니다.");
    assert_eq!(
        row(&reply, "turn/period/1")["fields"],
        json!({ "asked": "지난주", "start": "2026-10-19", "end": "2026-10-25" })
    );
    assert_eq!(
        card(&reply, "turn/period/1", "/start")["value"],
        json!({ "type": "text", "value": "2026-10-19" })
    );
    assert_eq!(
        card(&reply, "turn/period/1", "/end")["value"],
        json!({ "type": "text", "value": "2026-10-25" }),
        "the dates are the server's own period row"
    );

    for written in [
        "10월 19일부터 비행 기록이 없습니다.",
        "지난주 7일 동안 기록이 없습니다.",
    ] {
        server.claude.answers(json!({
            "reply": written,
            "facts": [period("/start")],
            "guesses": [],
            "next_checks": [],
        }));
        let (_, reply) = server
            .turn("operator", "지난주 비행 몇 번 했어?", None)
            .await;
        assert_eq!(reply["reply"], Value::Null, "{written}: {reply}");
        assert_eq!(
            reply["withheld"],
            json!({ "reason": "number_in_prose" }),
            "{written}"
        );
        assert_eq!(reply["facts"].as_array().unwrap().len(), 1, "{reply}");
    }

    server.claude.answers(json!({
        "reply": "기록이 없습니다.",
        "facts": [period("/start")],
        "guesses": [],
        "next_checks": [],
    }));
    let (_, reply) = server.turn("operator", "배터리 상태 어때?", None).await;
    assert_eq!(reply["facts"], json!([]), "no period was asked: {reply}");
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }])
    );
}

#[tokio::test]
async fn cards_survive_a_withheld_reply() {
    let server = server().await;
    server.enable(true, false).await;
    server.claude.answers(json!({
        "reply": "지금은 14시 3분이고 지난주는 10월 19일에 시작했습니다.",
        "facts": [
            { "source_id": "turn/now", "path": "/now" },
            { "source_id": "turn/period/1", "path": "/start" },
        ],
        "guesses": [],
        "next_checks": ["비행 기록을 다시 확인하세요.", "배터리를 두 번 확인하세요."],
    }));

    let (status, reply) = server
        .turn("operator", "지난주 비행 몇 번 했어?", None)
        .await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], Value::Null);
    assert_eq!(reply["withheld"], json!({ "reason": "number_in_prose" }));
    assert_eq!(reply["facts"].as_array().unwrap().len(), 2, "{reply}");
    card(&reply, "turn/now", "/now");
    card(&reply, "turn/period/1", "/start");
    assert_eq!(
        reply["next_checks"],
        json!(["비행 기록을 다시 확인하세요."])
    );
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "next_check", "problem": { "reason": "number_in_prose" } }])
    );
}

#[tokio::test]
async fn a_model_value_never_becomes_a_card() {
    let server = server().await;
    server.enable(true, false).await;
    server.claude.answers(json!({
        "reply": "지난주 기록은 카드에 있습니다.",
        "facts": [{ "source_id": "turn/period/1", "path": "/start", "value": "2026-10-01" }],
        "guesses": [{
            "text": "기록이 없을 수 있습니다.",
            "facts": [{ "source_id": "turn/period/1", "path": "/end", "value": 99 }],
        }],
        "next_checks": [],
    }));

    let (status, reply) = server
        .turn("operator", "지난주 비행 몇 번 했어?", None)
        .await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        card(&reply, "turn/period/1", "/start")["value"],
        json!({ "type": "text", "value": "2026-10-19" })
    );
    assert_eq!(
        reply["guesses"][0]["facts"][0]["value"],
        json!({ "type": "text", "value": "2026-10-25" })
    );
    assert!(
        !reply.to_string().contains("2026-10-01"),
        "nothing the model wrote as a value reaches the operator: {reply}"
    );
}

#[tokio::test]
async fn facts_and_guesses_must_name_rows_that_hold_them() {
    let server = server().await;
    server.enable(true, false).await;
    server.claude.answers(json!({
        "reply": null,
        "facts": [
            { "source_id": "turn/screen", "path": "/sysid" },
            { "source_id": "turn/now", "path": "/utc_offset" },
            { "source_id": "vehicle/3", "path": "/battery" },
        ],
        "guesses": [
            { "text": "{{vehicle:3}}를 보고 있습니다.", "facts": [{ "source_id": "turn/now", "path": "/now" }] },
            { "text": "3번 기체를 보고 있습니다.", "facts": [{ "source_id": "turn/now", "path": "/now" }] },
            { "text": "배터리가 약합니다.", "facts": [] },
        ],
        "next_checks": ["KARI-12 점검표를 보세요."],
    }));

    let (status, reply) = server.turn("operator", "이 기체 상태", None).await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["facts"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(
        card(&reply, "turn/now", "/utc_offset")["value"],
        json!({ "type": "text", "value": "+09:00" })
    );
    assert_eq!(reply["guesses"].as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(
        reply["guesses"][0]["text"], "3번 기체를 보고 있습니다.",
        "the screen's vehicle may be named by token, and only by token"
    );
    assert_eq!(reply["next_checks"], json!([]));
    assert_eq!(
        reply["dropped"],
        json!([
            { "part": "fact", "problem": { "reason": "not_a_fact" } },
            { "part": "fact", "problem": { "reason": "unknown_fact" } },
            { "part": "guess", "problem": { "reason": "number_in_prose" } },
            { "part": "guess", "problem": { "reason": "unknown_fact" } },
            { "part": "next_check", "problem": { "reason": "number_in_prose" } },
        ])
    );
}

#[tokio::test]
async fn provider_down_reports_status() {
    let server = server().await;
    server.enable(true, false).await;
    *server.claude.status.lock().unwrap() = ProviderStatus::Unreachable;

    let (status, list) = server
        .call(Method::GET, "/providers", "operator", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list,
        json!({ "providers": [
            { "provider": "claude_code", "enabled": true, "status": { "state": "unreachable" }, "key": null },
            { "provider": "codex", "enabled": false, "status": { "state": "not_installed" }, "key": null },
        ]})
    );
    let (status, error) = server.turn("operator", "지금 몇 시야?", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error["code"], "assistant_no_provider");
    assert!(
        server.claude.seen.lock().unwrap().is_empty(),
        "a provider that is down is never asked"
    );

    *server.claude.status.lock().unwrap() = ProviderStatus::Ready;
    server.claude.fails(ProviderFailure::Unreachable);
    let (status, error) = server.turn("operator", "지금 몇 시야?", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error["code"], "assistant_unreachable");
    assert_eq!(error["params"], json!({ "provider": "claude_code" }));
}

#[tokio::test]
async fn a_task_goes_to_the_other_provider_when_its_own_is_not_ready() {
    let server = server().await;
    server.enable(true, true).await;
    *server.claude.status.lock().unwrap() = ProviderStatus::NotLoggedIn;
    *server.codex.status.lock().unwrap() = ProviderStatus::Ready;
    server.codex.answers(
        json!({ "reply": "확인했습니다.", "facts": [], "guesses": [], "next_checks": [] }),
    );

    let (status, reply) = server.turn("operator", "왜 시동이 안 걸려?", None).await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["answered_by"]["provider"], "codex");
    assert_eq!(reply["task"], "explain");
    assert_eq!(server.codex.last_request().model, None);
}

#[tokio::test]
async fn settings_are_read_by_operators_and_written_by_admins() {
    let server = server().await;
    let (status, settings) = server
        .call(Method::GET, "/settings", "operator", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        settings["enabled"],
        json!({ "claude_code": false, "codex": false })
    );

    let mut changed = settings.clone();
    changed["routes"]["summary"] =
        json!({ "provider": "codex", "model": "gpt-5.1", "tools": false });
    let (status, _) = server
        .call(Method::PUT, "/settings", "operator", Some(changed.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, saved) = server
        .call(Method::PUT, "/settings", "admin", Some(changed.clone()))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved, changed);
    assert_eq!(
        server
            .call(Method::GET, "/settings", "operator", None)
            .await
            .1,
        changed
    );
    assert_eq!(server.audit_kinds().await, ["assistant.settings.update"]);

    let mut bad = changed;
    bad["routes"]["lookup"]["model"] = json!("--dangerous");
    let (status, _) = server
        .call(Method::PUT, "/settings", "admin", Some(bad))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn provider_keys_live_in_the_secrets_file_and_are_never_shown() {
    let server = server().await;
    let key = "sk-test-not-a-real-key";
    let path = "/providers/codex/key";

    let (status, _) = server
        .call(Method::PUT, path, "operator", Some(json!({ "key": key })))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, info) = server
        .call(Method::PUT, path, "admin", Some(json!({ "key": key })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["version"], 1);
    let (_, list) = server
        .call(Method::GET, "/providers", "operator", None)
        .await;
    assert_eq!(list["providers"][1]["key"]["version"], 1);
    assert!(!list.to_string().contains(key));
    let file = std::fs::read_to_string(server.dir.path().join("gcs-secrets.json")).unwrap();
    assert!(file.contains("secret://assistant/codex"));

    let (status, error) = server
        .call(Method::PUT, path, "admin", Some(json!({ "key": "  " })))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["code"], "invalid_provider_key");
    let (status, error) = server
        .call(
            Method::PUT,
            "/providers/gemini/key",
            "admin",
            Some(json!({ "key": key })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "unknown_assistant_provider");

    let (status, _) = server.call(Method::DELETE, path, "admin", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = server
        .call(Method::GET, "/providers", "operator", None)
        .await;
    assert_eq!(list["providers"][1]["key"], Value::Null);
    assert!(
        server
            .audit_kinds()
            .await
            .contains(&"assistant.provider_key.clear".to_owned())
    );
}

#[tokio::test]
async fn a_conversation_continues_only_for_its_owner() {
    let server = server().await;
    server.enable(true, false).await;
    server
        .claude
        .answers(json!({ "reply": "네.", "facts": [], "guesses": [], "next_checks": [] }));

    let (_, first) = server.turn("operator", "안녕", None).await;
    let id = first["conversation_id"].as_str().unwrap().to_owned();

    let (status, error) = server.turn("other", "이어서", Some(&id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "assistant_conversation_not_found");
    let (status, _) = server
        .call(
            Method::DELETE,
            &format!("/conversations/{id}"),
            "other",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, second) = server.turn("operator", "이어서", Some(&id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["conversation_id"], id.as_str());
    let history = server.claude.last_request().history;
    assert_eq!(
        history
            .iter()
            .map(|m| (m.speaker, m.text.as_str()))
            .collect::<Vec<_>>(),
        [(Speaker::Operator, "안녕"), (Speaker::Assistant, "네.")]
    );

    let (status, _) = server
        .call(
            Method::DELETE,
            &format!("/conversations/{id}"),
            "operator",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = server.turn("operator", "또", Some(&id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_assistant_may_only_read_its_own_routes() {
    let server = server().await;
    let api = Api::new(ApiContext::new(server.store.clone(), Arc::new(FakeAuth)));
    let api = api.nest(PREFIX, Assistant::routes(&assistant_for(&server)));
    for route in api.routes() {
        let reads = route.method == Method::GET;
        let expected = if reads {
            AssistantClass::Read
        } else {
            AssistantClass::Forbidden
        };
        assert_eq!(route.assistant, expected, "{} {}", route.method, route.path);
    }
}

fn assistant_for(server: &Server) -> Assistant {
    Assistant::new(
        server.store.clone(),
        Secrets::open(server.dir.path().join("other-secrets.json")).unwrap(),
        Providers {
            claude_code: server.claude.clone(),
            codex: server.codex.clone(),
        },
        Arc::new(SystemTime::now),
    )
}

#[tokio::test]
async fn the_screen_route_is_never_evidence_for_a_number() {
    let server = server().await;
    server.enable(true, false).await;
    server.claude.answers(json!({
        "reply": "화면 값은 44입니다.",
        "facts": [{ "source_id": "turn/screen", "path": "/route" }],
        "guesses": [],
        "next_checks": [],
    }));

    let (status, reply) = server
        .turn_on("/gcs/vehicles/44", "operator", "이 기체 뭐야?", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["reply"], Value::Null);
    assert_eq!(reply["withheld"], json!({ "reason": "number_in_prose" }));
    assert_eq!(reply["facts"], json!([]));
    assert_eq!(
        reply["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "not_a_fact" } }]),
        "the route the operator is on is operator text"
    );

    let (status, reply) = server
        .turn_on("/m/\u{ff11}\u{ff12}", "operator", "이 기체 뭐야?", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

#[tokio::test]
async fn a_provider_whose_status_never_comes_is_unreachable() {
    let server = server().await;
    server.enable(true, false).await;
    *server.claude.status_hangs.lock().unwrap() = true;
    tokio::time::pause();

    let (status, list) = server
        .call(Method::GET, "/providers", "operator", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list["providers"][0]["status"],
        json!({ "state": "unreachable" })
    );
    let (status, error) = server.turn("operator", "지금 몇 시야?", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error["code"], "assistant_no_provider");
}

async fn open_conversation(server: &Server) -> String {
    let (status, reply) = server.turn("operator", "안녕", None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply["conversation_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn conversations_are_capped_per_user_and_failed_turns_open_none() {
    let server = server().await;
    server.enable(true, false).await;
    let ok = json!({ "reply": "네.", "facts": [], "guesses": [], "next_checks": [] });
    server.claude.answers(ok.clone());

    let kept = open_conversation(&server).await;
    server.claude.fails(ProviderFailure::Unreachable);
    for _ in 0..MAX_CONVERSATIONS_PER_USER {
        let (status, _) = server.turn("operator", "안녕", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    server.claude.answers(ok);
    let mut others = Vec::new();
    for _ in 1..MAX_CONVERSATIONS_PER_USER {
        others.push(open_conversation(&server).await);
    }
    let (status, _) = server.turn("operator", "이어서", Some(&kept)).await;
    assert_eq!(status, StatusCode::OK, "failed turns took no place");

    open_conversation(&server).await;
    let (status, _) = server.turn("operator", "이어서", Some(&others[0])).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the least recently used conversation made room"
    );
    let (status, _) = server.turn("operator", "이어서", Some(&kept)).await;
    assert_eq!(status, StatusCode::OK);
}
