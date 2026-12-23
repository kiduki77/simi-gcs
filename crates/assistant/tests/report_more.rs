//! Flight report rows the design leaves to the implementer: request validation, two reports of
//! one sortie at once, a provider that never answers, and the cards' freshness.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use assistant::{
    Assistant, BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers, RawAnswer, RawFact, ToolRegistry,
};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, Role, RouteSpec,
    Routes,
};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const NOW_S: u64 = 1_793_763_000;

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let known = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            == Some("simi_session=operator");
        Box::pin(async move {
            Ok(known.then(|| Actor::User {
                id: 2,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// One held sortie with a failsafe, and a judgment still computing.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses((status = 200, body = Object)))]
async fn sortie_view() -> Response {
    axum::Json(json!({
        "sortie": {
            "device_id": "dev", "sortie_id": "sortie", "sysid": 3, "origin": "real",
            "generation": 1, "armed_at_ms": 1_000, "disarmed_at_ms": 601_000, "flight_s": 600,
            "end_reason": "disarm", "holding": "all", "archive_state": "ok",
        },
        "with": [],
        "files": [],
        "facts": { "state": "ready", "channel_state": "present", "reaches": [],
            "flew_mission": true, "events": [{ "at_ms": 5_000, "name": "fc.failsafe",
            "label": "battery on", "detail": "", "severity": null, "error_code": null }] },
        "gcs_events": { "state": "no_window" },
    }))
    .into_response()
}

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/judgment",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses((status = 200, body = Object)))]
async fn sortie_judgment() -> Response {
    axum::Json(json!({ "state": "pending", "input_key": "k", "started_at_ms": 7_000 }))
        .into_response()
}

fn read() -> RouteSpec {
    RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    }
}

enum Reply {
    Cites(&'static str, &'static str),
    Never,
}

struct Fake(Mutex<Reply>);

impl Provider for Fake {
    fn status<'a>(&'a self, _: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        Box::pin(async { ProviderStatus::Ready })
    }

    fn answer<'a>(
        &'a self,
        _: ProviderRequest,
        _: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        let answer = match *self.0.lock().unwrap() {
            Reply::Cites(source_id, path) => Some(RawAnswer {
                reply: None,
                facts: vec![RawFact {
                    source_id: source_id.to_owned(),
                    path: path.to_owned(),
                }],
                guesses: Vec::new(),
                next_checks: Vec::new(),
            }),
            Reply::Never => None,
        };
        Box::pin(async move {
            match answer {
                Some(answer) => Ok(ProviderAnswer {
                    model: "fake".to_owned(),
                    answer,
                }),
                None => std::future::pending().await,
            }
        })
    }
}

struct Server {
    router: Router,
    _dir: TempDir,
}

async fn server(reply: Reply) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let provider: Arc<dyn Provider> = Arc::new(Fake(Mutex::new(reply)));
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: Arc::clone(&provider),
            codex: provider,
        },
        Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_S)),
    );
    let mut settings = assistant.settings().await.unwrap();
    settings.enabled.claude_code = true;
    assistant.replace_settings(settings).await.unwrap();
    let ops = Routes::new()
        .route(simi_http::handler!(sortie_view), read())
        .route(simi_http::handler!(sortie_judgment), read());
    let api = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest("/api/assistant/v1", assistant.routes())
        .nest("/api/ops/v1", ops);
    let routes: Vec<_> = api.routes().collect();
    let (router, openapi) = api.into_parts();
    assistant.connect_tools(ToolRegistry::new(routes, &openapi), router.clone());
    Server { router, _dir: dir }
}

impl Server {
    async fn post(&self, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/assistant/v1/flight-reports")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, "simi_session=operator")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn report(&self) -> Value {
        let (status, report) = self
            .post(json!({ "device_id": "dev", "sortie_id": "sortie" }))
            .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        report
    }
}

#[tokio::test]
async fn a_request_names_one_sortie_and_nothing_else() {
    let server = server(Reply::Cites("report/sortie", "/flight_s")).await;
    for body in [
        json!({ "device_id": "", "sortie_id": "sortie" }),
        json!({ "device_id": "dev", "sortie_id": "x".repeat(129) }),
        json!({ "device_id": "dev" }),
        json!({ "device_id": "dev", "sortie_id": "sortie", "date": "2026-12-24" }),
    ] {
        let (status, error) = server.post(body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {error}");
    }
}

#[tokio::test]
async fn two_reports_of_one_sortie_both_answer() {
    let server = server(Reply::Cites("report/sortie", "/flight_s")).await;
    let (first, second) = tokio::join!(server.report(), server.report());
    assert_eq!(first, second);
    assert_eq!(
        first["judgment"],
        json!({ "state": "pending", "started_at_ms": 7_000 })
    );
}

#[tokio::test(start_paused = true)]
async fn a_summary_that_never_comes_ends_at_the_turn_timeout() {
    let server = server(Reply::Never).await;
    let report = server.report().await;
    assert_eq!(
        report["summary"],
        json!({ "state": "unavailable", "reason": "timeout" })
    );
    assert_eq!(report["events"]["events"][0]["name"], "fc.failsafe");
}

#[tokio::test]
async fn a_card_is_read_when_the_report_was_made() {
    let server = server(Reply::Cites("report/sortie", "/flight_s")).await;
    let report = server.report().await;
    let generated = i64::try_from(NOW_S * 1000).unwrap();
    assert_eq!(report["generated_at_ms"], generated);
    let card = &report["summary"]["facts"][0];
    assert_eq!(card["value"]["value"], 600, "{card}");
    assert_eq!(
        card["freshness"],
        json!({ "basis": "read", "at_ms": generated })
    );
}
