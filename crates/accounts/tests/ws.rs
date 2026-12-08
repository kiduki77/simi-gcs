mod common;

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::ws::Message;
use futures_util::{StreamExt, stream};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes, Socket, WsUpgrade};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use common::{HOME, TestServer, call, create_first_admin, login, plant_session, server};

const PASSWORD: &str = "correct horse battery";
const RESYNC: Duration = Duration::from_millis(200);

/// Sends one frame, then keeps the socket open until the session ends.
#[utoipa::path(get, path = "/stream")]
async fn stream_route(ws: WsUpgrade) -> axum::response::Response {
    ws.on_upgrade(|socket: Socket| {
        socket.run(stream::iter([Message::Text("hello".into())]).chain(stream::pending()))
    })
}

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_stream(addr: SocketAddr, cookie: &str) -> Client {
    let mut request = format!("ws://{addr}/api/test/v1/stream")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("cookie", cookie.parse().unwrap());
    headers.insert("origin", format!("http://{addr}").parse().unwrap());
    let mut client = tokio_tungstenite::connect_async(request).await.unwrap().0;
    let first = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
    assert!(
        matches!(first, Ok(Some(Ok(Frame::Text(ref text)))) if text.as_str() == "hello"),
        "expected the hello frame, got {first:?}"
    );
    client
}

/// The close code, or a panic if the socket stays open past `within`.
async fn closes_with(client: &mut Client, within: Duration) -> u16 {
    loop {
        let next = tokio::time::timeout(within, client.next())
            .await
            .expect("the socket closed in time");
        match next {
            Some(Ok(Frame::Close(Some(frame)))) => return u16::from(frame.code),
            Some(Ok(_)) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

/// A server with an admin, listening on TCP so WebSockets can connect.
async fn served(resync_every: Duration) -> (TestServer, SocketAddr) {
    let spec = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Forbidden,
    };
    let server = server(
        resync_every,
        Routes::new().route(simi_http::handler!(stream_route), spec),
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = server
        .router
        .clone()
        .into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(axum::serve(listener, service).into_future());
    create_first_admin(&server.router, "admin", PASSWORD).await;
    (server, addr)
}

#[tokio::test(flavor = "multi_thread")]
async fn session_revoked_closes_ws() {
    // The production resync period, so only the logout itself can close it.
    let (server, addr) = served(accounts::RESYNC_EVERY).await;
    let router = &server.router;
    let cookie = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let mut client = open_stream(addr, &cookie).await;
    let out = call(
        router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(out.status, axum::http::StatusCode::NO_CONTENT);
    assert_eq!(
        closes_with(&mut client, Duration::from_secs(2)).await,
        4401,
        "logout closes the stream"
    );

    // The account CLI writes the table directly while the server holds the
    // store lock. The resync must pick that up and close the stream.
    let (server, addr) = served(RESYNC).await;
    let router = &server.router;
    let cookie = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let mut client = open_stream(addr, &cookie).await;
    let revoked = server
        .cli()
        .execute(
            "UPDATE sessions SET revoked = 1 WHERE user_id = (SELECT id FROM users WHERE username = 'admin') AND revoked = 0",
            [],
        )
        .unwrap();
    assert_eq!(revoked, 2, "the first-admin session and the second login");
    assert_eq!(
        closes_with(&mut client, RESYNC * 10).await,
        4401,
        "a revocation by another process closes the stream"
    );
    let after = call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None).await;
    assert_eq!(after.envelope().code, "session_expired");
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_closes_only_that_sessions_streams() {
    let (server, addr) = served(accounts::RESYNC_EVERY).await;
    let router = &server.router;
    let laptop = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let tablet = login(router, "10.0.0.8:1", "admin", PASSWORD)
        .await
        .session_cookie();
    let mut laptop_stream = open_stream(addr, &laptop).await;
    let mut tablet_stream = open_stream(addr, &tablet).await;
    call(
        router,
        "POST",
        "/api/auth/v1/logout",
        HOME,
        Some(&laptop),
        None,
    )
    .await;
    assert_eq!(
        closes_with(&mut laptop_stream, Duration::from_secs(2)).await,
        4401
    );
    let quiet = tokio::time::timeout(Duration::from_millis(500), tablet_stream.next()).await;
    assert!(
        quiet.is_err(),
        "the tablet stream stays open, got {quiet:?}"
    );
    let me = call(router, "GET", "/api/auth/v1/me", HOME, Some(&tablet), None).await;
    assert_eq!(me.status, axum::http::StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_absolute_lifetime_closes_an_open_stream_within_one_sweep() {
    let (server, addr) = served(RESYNC).await;
    let left = Duration::from_secs(2);
    let cookie = plant_session(
        &server,
        Duration::from_secs(24 * 3600) - left,
        Duration::ZERO,
    );
    let mut client = open_stream(addr, &cookie).await;
    server.clock.advance(left - Duration::from_millis(1));
    let quiet = tokio::time::timeout(RESYNC * 3, client.next()).await;
    assert!(
        quiet.is_err(),
        "the stream stays open until the deadline, got {quiet:?}"
    );
    server.clock.advance(Duration::from_millis(1));
    assert_eq!(
        closes_with(&mut client, Duration::from_secs(5)).await,
        4401,
        "the sweep after the deadline closes the stream"
    );
}

/// An operator account named `pilot`, made through signup and approval.
async fn add_operator(server: &TestServer, admin: &str) -> i64 {
    let router = &server.router;
    let form = serde_json::json!({
        "username": "pilot",
        "password": PASSWORD,
        "name": "Kim Pilot",
        "contact": "010-0000-0000",
    });
    call(
        router,
        "POST",
        "/api/auth/v1/signup",
        HOME,
        None,
        Some(form),
    )
    .await;
    let directory: accounts::UserDirectory =
        call(router, "GET", "/api/auth/v1/users", HOME, Some(admin), None)
            .await
            .json();
    let path = format!(
        "/api/auth/v1/signup-requests/{}/approve",
        directory.signup_requests[0].id
    );
    call(router, "POST", &path, HOME, Some(admin), None)
        .await
        .json::<accounts::User>()
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_changes_end_the_users_sessions_and_streams() {
    // The production resync period, so only the admin's change can close it.
    let (server, addr) = served(accounts::RESYNC_EVERY).await;
    let router = &server.router;
    let admin = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let id = add_operator(&server, &admin).await;
    let mut admin_stream = open_stream(addr, &admin).await;

    let changes = [
        (
            "PATCH",
            format!("/api/auth/v1/users/{id}"),
            Some(serde_json::json!({ "role": "admin" })),
            PASSWORD,
        ),
        (
            "POST",
            format!("/api/auth/v1/users/{id}/reset-password"),
            Some(serde_json::json!({ "password": "temporary pass" })),
            "temporary pass",
        ),
        ("DELETE", format!("/api/auth/v1/users/{id}"), None, ""),
    ];
    let mut password = PASSWORD;
    for (method, path, body, next_password) in changes {
        let reply = login(router, "10.0.0.40:1", "pilot", password).await;
        let cookie = reply.session_cookie();
        if reply.json::<accounts::Me>().must_change {
            change_password(router, &cookie, password, "a new password").await;
        }
        let mut stream = open_stream(addr, &cookie).await;
        let out = call(router, method, &path, HOME, Some(&admin), body).await;
        assert!(out.status.is_success(), "{method} {path}: {}", out.status);
        assert_eq!(
            closes_with(&mut stream, Duration::from_secs(2)).await,
            4401,
            "{method} {path} closes the user's stream"
        );
        let me = call(router, "GET", "/api/auth/v1/me", HOME, Some(&cookie), None).await;
        assert_eq!(me.envelope().code, "session_expired", "{method} {path}");
        password = next_password;
    }
    let quiet = tokio::time::timeout(Duration::from_millis(300), admin_stream.next()).await;
    assert!(
        quiet.is_err(),
        "the admin's own stream stays open, got {quiet:?}"
    );
}

async fn change_password(router: &axum::Router, cookie: &str, current: &str, new: &str) {
    let changed = call(
        router,
        "POST",
        "/api/auth/v1/me/password",
        HOME,
        Some(cookie),
        Some(serde_json::json!({ "current_password": current, "new_password": new })),
    )
    .await;
    assert_eq!(changed.status, axum::http::StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_must_change_its_password_gets_4403_until_it_does() {
    let (server, addr) = served(accounts::RESYNC_EVERY).await;
    let router = &server.router;
    let admin = login(router, HOME, "admin", PASSWORD)
        .await
        .session_cookie();
    let id = add_operator(&server, &admin).await;
    call(
        router,
        "POST",
        &format!("/api/auth/v1/users/{id}/reset-password"),
        HOME,
        Some(&admin),
        Some(serde_json::json!({ "password": "temporary pass" })),
    )
    .await;
    let cookie = login(router, "10.0.0.40:1", "pilot", "temporary pass")
        .await
        .session_cookie();

    let mut request = format!("ws://{addr}/api/test/v1/stream")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    let mut refused = tokio_tungstenite::connect_async(request).await.unwrap().0;
    assert_eq!(
        closes_with(&mut refused, Duration::from_secs(2)).await,
        4403
    );

    change_password(router, &cookie, "temporary pass", "a new password").await;
    open_stream(addr, &cookie).await;
}
