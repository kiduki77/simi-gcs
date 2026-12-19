mod common;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use simi_http::Routes;
use tower::ServiceExt;

use common::{HOME, HOST, TestServer, call, create_first_admin, server};

const PREFS: &str = "/api/auth/v1/me/preferences";

async fn admin() -> (TestServer, String) {
    let server = server(accounts::RESYNC_EVERY, Routes::new()).await;
    let first = create_first_admin(&server.router, "admin", "correct horse battery").await;
    assert_eq!(first.status, StatusCode::CREATED);
    let cookie = first.session_cookie();
    (server, cookie)
}

async fn patch(server: &TestServer, cookie: &str, body: Value) -> common::Reply {
    call(
        &server.router,
        "PATCH",
        PREFS,
        HOME,
        Some(cookie),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn empty_patch_answers_the_current_preferences() {
    let (server, cookie) = admin().await;
    let saved = patch(&server, &cookie, json!({ "theme": "light" })).await;
    assert_eq!(saved.status, StatusCode::OK);
    let empty = patch(&server, &cookie, json!({})).await;
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.json::<Value>(), saved.json::<Value>());
}

#[tokio::test]
async fn null_language_or_theme_is_an_invalid_value() {
    let (server, cookie) = admin().await;
    let reply = patch(&server, &cookie, json!({ "language": null, "theme": null })).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let envelope = reply.envelope();
    assert_eq!(envelope.code, "invalid_preferences");
    assert_eq!(
        envelope.params["errors"],
        json!([
            { "field": "language", "code": "invalid_value" },
            { "field": "theme", "code": "invalid_value" },
        ])
    );
}

#[tokio::test]
async fn oversized_and_malformed_bodies_are_refused() {
    let (server, cookie) = admin().await;
    let huge = patch(
        &server,
        &cookie,
        json!({ "language": "x".repeat(9 * 1024) }),
    )
    .await;
    assert_eq!(huge.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(huge.envelope().code, "payload_too_large");

    let request = Request::builder()
        .method("PATCH")
        .uri(PREFS)
        .header(header::HOST, HOST)
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(ConnectInfo(HOME.parse::<SocketAddr>().unwrap()))
        .body(Body::from(r#"{"language": "#))
        .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
