mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, AuditCloser, AuditOutcome, Auth, DomainError,
    EventKind, Params, Role, RouteSpec, Routes, Scope,
};
use simi_store::Store;
use tower::ServiceExt;

use common::{audit_rows, envelope, request, send, test_api};

#[derive(Clone)]
struct Probe {
    store: Store,
    runs: Arc<AtomicUsize>,
}

enum ThingError {
    Locked { retry_after_s: u32 },
}

impl DomainError for ThingError {
    fn code(&self) -> &'static str {
        "thing_locked"
    }

    fn status(&self) -> StatusCode {
        StatusCode::CONFLICT
    }

    fn params(&self) -> Params {
        let ThingError::Locked { retry_after_s } = self;
        Params::from_iter([("retry_after_s".to_owned(), (*retry_after_s).into())])
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

#[utoipa::path(get, path = "/things")]
async fn list_things() -> &'static str {
    "[]"
}

#[derive(Deserialize, utoipa::ToSchema)]
struct NewThing {
    #[allow(dead_code)]
    name: String,
}

/// Answers with the audit results visible while it runs.
#[utoipa::path(put, path = "/things/{id}", params(("id" = u32, Path)))]
async fn set_thing(
    State(probe): State<Probe>,
    Path(id): Path<u32>,
    Json(_): Json<NewThing>,
) -> Result<Json<Vec<String>>, ApiError> {
    probe.runs.fetch_add(1, Ordering::SeqCst);
    if id == 0 {
        return Err(ThingError::Locked { retry_after_s: 30 }.into());
    }
    let seen = probe
        .store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT result FROM audit_events ORDER BY id")?;
            let rows = statement
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, simi_store::StoreError>(rows)
        })
        .await
        .unwrap();
    Ok(Json(seen))
}

#[utoipa::path(post, path = "/vehicles/{sysid}/command", params(("sysid" = u8, Path)))]
async fn command(State(probe): State<Probe>, actor: Actor, body: String) -> String {
    probe.runs.fetch_add(1, Ordering::SeqCst);
    format!("{actor:?} {body}")
}

/// A command the handler can tell more about once it ran.
#[utoipa::path(post, path = "/vehicles/{sysid}/confirmed", params(("sysid" = u8, Path)))]
async fn confirmed() -> (axum::Extension<AuditOutcome>, StatusCode) {
    let outcome = serde_json::json!({"confirmed_by": "telemetry"});
    let serde_json::Value::Object(outcome) = outcome else {
        unreachable!("an object literal")
    };
    (axum::Extension(AuditOutcome(outcome)), StatusCode::OK)
}

#[utoipa::path(post, path = "/sim/attach")]
async fn attach() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[utoipa::path(get, path = "/things/{id}", params(("id" = u32, Path)))]
async fn get_thing(State(probe): State<Probe>) -> &'static str {
    probe.runs.fetch_add(1, Ordering::SeqCst);
    "{}"
}

#[utoipa::path(get, path = "/me")]
async fn whoami(actor: Actor) -> String {
    format!("{actor:?}")
}

#[utoipa::path(post, path = "/explode")]
async fn explode() -> StatusCode {
    panic!("handler bug");
}

fn routes(probe: Probe) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_thing),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(explode),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("test.explode")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(list_things),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(set_thing),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("test.thing.set")),
                assistant: AssistantClass::Proposal,
            },
        )
        .route(
            simi_http::handler!(command),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(EventKind::flight_command("test.vehicle.command")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(confirmed),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::Audited(EventKind::flight_command("test.vehicle.confirmed")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(whoami),
            RouteSpec {
                auth: Auth::OwnAccount,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(attach),
            RouteSpec {
                auth: Auth::ServiceToken(Scope::SimAttach),
                audit: Audit::NotAudited("test"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(probe)
}

async fn api() -> (common::TestApi, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let probe_runs = Arc::clone(&runs);
    let api = test_api(|store| {
        routes(Probe {
            store,
            runs: probe_runs,
        })
    })
    .await;
    (api, runs)
}

fn put_thing(id: u32, actor: &str) -> axum::http::Request<Body> {
    request("PUT", &format!("/api/test/v1/things/{id}"))
        .header("x-test-actor", actor)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"a"}"#))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn origin_rejected_on_write() {
    let (api, runs) = api().await;

    let foreign = request("POST", "/api/test/v1/vehicles/3/command")
        .header("x-test-actor", "operator")
        .header("origin", "http://evil.example")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&api.router, foreign).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(envelope(&body).code, "origin_mismatch");
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "a refused write never reaches the handler"
    );
    assert!(
        audit_rows(&api.store).await.is_empty(),
        "a refused write leaves no audit row"
    );

    for origin in [
        Some("http://gcs.local:8000"),
        Some("https://GCS.local:8000"),
        None,
    ] {
        let mut same =
            request("POST", "/api/test/v1/vehicles/3/command").header("x-test-actor", "operator");
        if let Some(origin) = origin {
            same = same.header("origin", origin);
        }
        let (status, _) = send(&api.router, same.body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::OK, "origin {origin:?}");
    }

    let foreign_read = request("GET", "/api/test/v1/things")
        .header("x-test-actor", "operator")
        .header("origin", "http://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&api.router, foreign_read).await.0,
        StatusCode::OK,
        "reads are not origin checked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn route_auth_refuses_missing_and_insufficient_credentials() {
    let (api, _) = api().await;
    let cases = [
        (
            "GET",
            "/api/test/v1/things",
            None,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        (
            "GET",
            "/api/test/v1/things",
            Some("service"),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "GET",
            "/api/test/v1/things",
            Some("broken"),
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        ),
        (
            "PUT",
            "/api/test/v1/things/1",
            Some("operator"),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "POST",
            "/api/test/v1/sim/attach",
            Some("admin"),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            "POST",
            "/api/test/v1/sim/attach",
            None,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
    ];
    for (method, path, actor, status, code) in cases {
        let mut builder = request(method, path);
        if let Some(actor) = actor {
            builder = builder.header("x-test-actor", actor);
        }
        let (got, body) = send(&api.router, builder.body(Body::empty()).unwrap()).await;
        assert_eq!(
            (got, envelope(&body).code.as_str()),
            (status, code),
            "{method} {path} as {actor:?}"
        );
    }

    let admin_reads = request("GET", "/api/test/v1/things").header("x-test-actor", "admin");
    assert_eq!(
        send(&api.router, admin_reads.body(Body::empty()).unwrap())
            .await
            .0,
        StatusCode::OK
    );
    let service = request("POST", "/api/test/v1/sim/attach").header("x-test-actor", "service");
    assert_eq!(
        send(&api.router, service.body(Body::empty()).unwrap())
            .await
            .0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_who_must_change_their_password_reaches_only_own_account_routes() {
    let (api, _) = api().await;
    let cases = [
        ("/api/test/v1/me", Some("must_change"), StatusCode::OK),
        (
            "/api/test/v1/things",
            Some("must_change"),
            StatusCode::FORBIDDEN,
        ),
        ("/api/test/v1/me", Some("operator"), StatusCode::OK),
        ("/api/test/v1/me", Some("service"), StatusCode::FORBIDDEN),
        ("/api/test/v1/me", None, StatusCode::UNAUTHORIZED),
    ];
    for (path, actor, status) in cases {
        let mut builder = request("GET", path);
        if let Some(actor) = actor {
            builder = builder.header("x-test-actor", actor);
        }
        let (got, _) = send(&api.router, builder.body(Body::empty()).unwrap()).await;
        assert_eq!(got, status, "GET {path} as {actor:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_leave_as_code_envelopes_without_prose() {
    let (api, _) = api().await;

    let (status, body) = send(&api.router, put_thing(0, "admin")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"code": "thing_locked", "status": 409, "params": {"retry_after_s": 30}})
    );

    let syntax = request("PUT", "/api/test/v1/things/1")
        .header("x-test-actor", "admin")
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let (status, body) = send(&api.router, syntax).await;
    assert_eq!(
        (status, envelope(&body).code.as_str()),
        (StatusCode::BAD_REQUEST, "bad_request")
    );

    let shape = request("PUT", "/api/test/v1/things/1")
        .header("x-test-actor", "admin")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"nom":"a"}"#))
        .unwrap();
    let (status, body) = send(&api.router, shape).await;
    assert_eq!(
        (status, envelope(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            simi_http::ErrorEnvelope {
                code: "validation_error".to_owned(),
                status: 422,
                params: Params::new()
            }
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_two_phase() {
    let (api, _) = api().await;

    let (status, body) = send(&api.router, put_thing(7, "admin")).await;
    assert_eq!(status, StatusCode::OK);
    let seen: Vec<String> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        seen,
        ["result_unknown"],
        "the row exists before the handler runs"
    );

    let (status, _) = send(&api.router, put_thing(0, "admin")).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let rows = audit_rows(&api.store).await;
    let expect = |id: &str, result: &str| {
        (
            "user:admin".to_owned(),
            "test.thing.set".to_owned(),
            format!("/api/test/v1/things/{id}"),
            format!(r#"{{"id":"{id}"}}"#),
            result.to_owned(),
        )
    };
    assert_eq!(rows, [expect("7", "accepted"), expect("0", "rejected")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn config_write_503_when_audit_fails() {
    let (api, runs) = api().await;
    api.store.clone().close().await.unwrap();

    let (status, body) = send(&api.router, put_thing(7, "admin")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(envelope(&body).code, "audit_unavailable");
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "the setting write did not run"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn flight_command_runs_when_audit_fails() {
    let (api, runs) = api().await;
    api.store.clone().close().await.unwrap();

    let command = request("POST", "/api/test/v1/vehicles/3/command")
        .header("x-test-actor", "operator")
        .body(Body::empty())
        .unwrap();
    let (status, _) = send(&api.router, command).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the command ran without its audit row"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn flight_command_is_audited_with_its_actor() {
    let (api, _) = api().await;
    let command = request("POST", "/api/test/v1/vehicles/3/command")
        .header("x-test-actor", "operator")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&api.router, command).await.0, StatusCode::OK);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = audit_rows(&api.store).await;
        if rows.first().is_some_and(|row| row.4 == "accepted") {
            assert_eq!(rows[0].0, "user:operator");
            assert_eq!(rows[0].3, r#"{"sysid":"3"}"#);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "command audit never closed: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// What the handler learned by running goes into the row; the response does not carry it.
#[tokio::test(flavor = "multi_thread")]
async fn a_handler_outcome_goes_into_the_row() {
    let (api, _) = api().await;
    let command = request("POST", "/api/test/v1/vehicles/3/confirmed")
        .header("x-test-actor", "operator")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&api.router, command).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = audit_rows(&api.store).await;
        if rows.first().is_some_and(|row| row.4 == "accepted") {
            assert_eq!(
                rows[0].3,
                r#"{"sysid":"3","outcome":{"confirmed_by":"telemetry"}}"#
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "command audit never closed: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The row says what was asked, and the handler still gets the whole body.
#[tokio::test(flavor = "multi_thread")]
async fn flight_command_row_carries_its_body() {
    let (api, _) = api().await;
    for body in [r#"{"verb":"takeoff","alt_m":10}"#, r#"["arm"]"#, "not json"] {
        let command = request("POST", "/api/test/v1/vehicles/3/command")
            .header("x-test-actor", "operator")
            .body(Body::from(body))
            .unwrap();
        let (status, answer) = send(&api.router, command).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            String::from_utf8(answer).unwrap().ends_with(body),
            "the handler reads the body the gate read"
        );
    }
    // A flight command's row is written after the answer.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let rows = loop {
        let rows = audit_rows(&api.store).await;
        if rows.len() == 3 || tokio::time::Instant::now() > deadline {
            break rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let params: Vec<String> = rows.into_iter().map(|row| row.3).collect();
    assert_eq!(
        params,
        [
            r#"{"body":{"alt_m":10,"verb":"takeoff"},"sysid":"3"}"#.to_owned(),
            r#"{"sysid":"3"}"#.to_owned(),
            r#"{"sysid":"3"}"#.to_owned(),
        ],
        "only a JSON object goes into the row"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_method_is_405_before_auth_and_audit() {
    let (api, runs) = api().await;
    // /things/{id} declares a public GET and an audited admin PUT. axum runs
    // any other method through one of those routes' gates.
    let cases = [
        ("DELETE", "/api/test/v1/things/7", None),
        ("DELETE", "/api/test/v1/things/7", Some("admin")),
        ("PATCH", "/api/test/v1/things/7", None),
        ("PATCH", "/api/test/v1/things/7", Some("admin")),
        ("DELETE", "/api/test/v1/things", None),
        ("POST", "/api/test/v1/things", Some("operator")),
    ];
    for (method, path, actor) in cases {
        let mut builder = request(method, path);
        if let Some(actor) = actor {
            builder = builder.header("x-test-actor", actor);
        }
        let (status, body) = send(&api.router, builder.body(Body::empty()).unwrap()).await;
        assert_eq!(
            (status, envelope(&body).code.as_str()),
            (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            "{method} {path} as {actor:?}"
        );
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "no handler ran");
    assert!(
        audit_rows(&api.store).await.is_empty(),
        "an undeclared method leaves no audit row"
    );

    let head = request("HEAD", "/api/test/v1/things").header("x-test-actor", "operator");
    assert_eq!(
        send(&api.router, head.body(Body::empty()).unwrap()).await.0,
        StatusCode::OK,
        "HEAD is served by the GET route"
    );

    api.store.clone().close().await.unwrap();
    let patch = request("PATCH", "/api/test/v1/things/7").header("x-test-actor", "admin");
    assert_eq!(
        send(&api.router, patch.body(Body::empty()).unwrap())
            .await
            .0,
        StatusCode::METHOD_NOT_ALLOWED,
        "not 503 when the audit store is down"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_path_is_a_404_envelope() {
    let (api, _) = api().await;
    for path in [
        "/nope",
        "/api/test/v1/nope",
        "/api/test/v1/things/",
        "/api/test/v1//things",
        "/api//test/v1/things",
        "/api/test/v1/./things",
    ] {
        let unknown = request("GET", path).header("x-test-actor", "operator");
        let (status, body) = send(&api.router, unknown.body(Body::empty()).unwrap()).await;
        assert_eq!(
            (status, envelope(&body)),
            (
                StatusCode::NOT_FOUND,
                simi_http::ErrorEnvelope {
                    code: "not_found".to_owned(),
                    status: 404,
                    params: Params::new()
                }
            ),
            "{path}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_handler_answers_500_and_leaves_its_audit_row_unknown() {
    let (api, _) = api().await;
    let boom = request("POST", "/api/test/v1/explode").header("x-test-actor", "admin");
    let (status, body) = send(&api.router, boom.body(Body::empty()).unwrap()).await;
    assert_eq!(
        (status, envelope(&body).code.as_str()),
        (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    );
    let rows = audit_rows(&api.store).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].4, "result_unknown",
        "it may have changed something before it panicked"
    );

    let after = request("GET", "/api/test/v1/things").header("x-test-actor", "operator");
    assert_eq!(
        send(&api.router, after.body(Body::empty()).unwrap())
            .await
            .0,
        StatusCode::OK,
        "the server keeps serving"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn origin_falls_back_to_the_uri_authority_without_host() {
    let (api, runs) = api().await;
    for (origin, expect) in [
        ("http://gcs.local:8000", StatusCode::OK),
        ("http://evil.example", StatusCode::FORBIDDEN),
    ] {
        let h2 = axum::http::Request::builder()
            .method("POST")
            .uri("http://gcs.local:8000/api/test/v1/vehicles/3/command")
            .header("x-test-actor", "operator")
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&api.router, h2).await.0, expect, "origin {origin}");
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let forwarded = request("POST", "/api/test/v1/vehicles/3/command")
        .header("x-test-actor", "operator")
        .header("origin", "http://evil.example")
        .header("x-forwarded-host", "evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&api.router, forwarded).await.0,
        StatusCode::FORBIDDEN,
        "X-Forwarded-Host is ignored"
    );
}

/// Handlers that finish a command on a task of their own and own its audit row.
#[derive(Clone, Default)]
struct Detached {
    finish: Arc<tokio::sync::Notify>,
    ran: Arc<AtomicUsize>,
}

fn outcome(value: serde_json::Value) -> AuditOutcome {
    let serde_json::Value::Object(outcome) = value else {
        unreachable!("an object literal")
    };
    AuditOutcome(outcome)
}

/// Closes its row from its task once told to finish, whether or not the client still waits.
#[utoipa::path(post, path = "/vehicles/{sysid}/detached", params(("sysid" = u8, Path)))]
async fn detached(State(state): State<Detached>, closer: AuditCloser) -> StatusCode {
    state.ran.fetch_add(1, Ordering::SeqCst);
    let task = tokio::spawn(async move {
        state.finish.notified().await;
        closer.close(
            StatusCode::OK,
            Some(outcome(serde_json::json!({"confirmed_by": "ack"}))),
        );
    });
    let _ = task.await;
    StatusCode::OK
}

/// Loses its closer, as a task that died without a panic would.
#[utoipa::path(post, path = "/vehicles/{sysid}/dropped", params(("sysid" = u8, Path)))]
async fn dropped(State(state): State<Detached>, closer: AuditCloser) -> StatusCode {
    state.ran.fetch_add(1, Ordering::SeqCst);
    drop(closer);
    StatusCode::OK
}

/// Its command task panics holding the closer, and the handler passes the panic on.
#[utoipa::path(post, path = "/vehicles/{sysid}/crashed", params(("sysid" = u8, Path)))]
async fn crashed(State(state): State<Detached>, closer: AuditCloser) -> StatusCode {
    state.ran.fetch_add(1, Ordering::SeqCst);
    let task = tokio::spawn(async move {
        let _closer = closer;
        panic!("command task bug");
    });
    match task.await {
        Ok(()) => StatusCode::OK,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// A flight command the gate closes itself.
#[utoipa::path(post, path = "/vehicles/{sysid}/plain", params(("sysid" = u8, Path)))]
async fn plain() -> StatusCode {
    StatusCode::OK
}

fn detached_routes(state: Detached) -> Routes {
    let flight = |name| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::Audited(EventKind::flight_command(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(detached),
            flight("test.vehicle.detached"),
        )
        .route(simi_http::handler!(dropped), flight("test.vehicle.dropped"))
        .route(simi_http::handler!(crashed), flight("test.vehicle.crashed"))
        .route(simi_http::handler!(plain), flight("test.vehicle.plain"))
        .with_state(state)
}

fn flight_post(path: &str) -> axum::http::Request<Body> {
    request("POST", &format!("/api/test/v1/vehicles/3/{path}"))
        .header("x-test-actor", "operator")
        .body(Body::empty())
        .unwrap()
}

/// Every audit row once row `index` has left `result_unknown`, within five seconds.
async fn rows_once_closed(store: &Store, index: usize) -> Vec<common::AuditRow> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let rows = audit_rows(store).await;
        if rows.get(index).is_some_and(|row| row.4 != "result_unknown") {
            return rows;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "row {index} never closed: {rows:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A handler that takes the closer owns its row: the command's end is recorded even after the
/// client went away, with what the command learned.
#[tokio::test(flavor = "multi_thread")]
async fn a_closer_records_the_outcome_after_the_client_left() {
    let state = Detached::default();
    let api = test_api(|_| detached_routes(state.clone())).await;
    let call = tokio::spawn(api.router.clone().oneshot(flight_post("detached")));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while state.ran.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the handler never ran"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    call.abort();
    let _ = call.await;
    state.finish.notify_one();
    let rows = rows_once_closed(&api.store, 0).await;
    assert_eq!(rows[0].4, "accepted");
    assert_eq!(
        rows[0].3,
        r#"{"sysid":"3","outcome":{"confirmed_by":"ack"}}"#
    );
}

/// A closer dropped without closing, as when the process loses the task, leaves the row
/// `result_unknown`, though the handler answered: nobody knows how the command ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_closer_leaves_the_row_result_unknown() {
    let state = Detached::default();
    let api = test_api(|_| detached_routes(state.clone())).await;
    let (status, _) = send(&api.router, flight_post("dropped")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state.ran.load(Ordering::SeqCst), 1);
    let (status, _) = send(&api.router, flight_post("plain")).await;
    assert_eq!(status, StatusCode::OK);
    let rows = rows_once_closed(&api.store, 1).await;
    assert_eq!(rows[1].4, "accepted", "the gate closes a plain command");
    assert_eq!(
        rows[0].4, "result_unknown",
        "the gate never closes a row it handed over"
    );
}

/// A command task that panics holding the closer leaves the row `result_unknown`, and the
/// handler that passes the panic on answers 500.
#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_command_task_leaves_the_row_result_unknown() {
    let state = Detached::default();
    let api = test_api(|_| detached_routes(state.clone())).await;
    let (status, body) = send(&api.router, flight_post("crashed")).await;
    assert_eq!(
        (status, envelope(&body).code.as_str()),
        (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    );
    assert_eq!(state.ran.load(Ordering::SeqCst), 1, "the handler ran");
    let (status, _) = send(&api.router, flight_post("plain")).await;
    assert_eq!(status, StatusCode::OK);
    let rows = rows_once_closed(&api.store, 1).await;
    assert_eq!(rows[0].4, "result_unknown");
}
