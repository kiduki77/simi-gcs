mod common;

use std::time::Duration;

use axum::extract::ws::Message;
use futures_util::{StreamExt, stream};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes, Socket, WsUpgrade};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// Sends one frame naming the actor, then keeps the socket open.
#[utoipa::path(get, path = "/stream")]
async fn stream_route(ws: WsUpgrade) -> axum::response::Response {
    let hello = Message::Text(format!("{:?}", ws.actor()).into());
    ws.on_upgrade(move |socket: Socket| socket.run(stream::iter([hello]).chain(stream::pending())))
}

async fn serve() -> (String, common::TestApi) {
    let api = common::test_api(|_| {
        Routes::new().route(
            simi_http::routes!(stream_route),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
    })
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, api.router.clone()).into_future());
    (format!("ws://{addr}/api/test/v1/stream"), api)
}

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(url: &str, headers: &[(&'static str, &str)]) -> Client {
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

/// The close code of the next close frame, skipping data frames.
async fn close_code(client: &mut Client) -> u16 {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
        match next.expect("socket closed in time") {
            Some(Ok(Frame::Close(Some(frame)))) => return u16::from(frame.code),
            Some(Ok(Frame::Close(None))) => return u16::from(CloseCode::Status),
            Some(Ok(_)) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_refusals_close_with_4401_and_4403() {
    let (url, _api) = serve().await;

    let mut anonymous = connect(&url, &[]).await;
    assert_eq!(close_code(&mut anonymous).await, 4401, "no session");

    let mut operator = connect(&url, &[("x-test-actor", "operator")]).await;
    assert_eq!(close_code(&mut operator).await, 4403, "role too low");

    let mut foreign = connect(
        &url,
        &[("x-test-actor", "admin"), ("origin", "http://evil.example")],
    )
    .await;
    assert_eq!(close_code(&mut foreign).await, 4403, "foreign origin");
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_serves_the_actor_and_closes_4401_when_the_session_ends() {
    let (url, api) = serve().await;
    let host = url
        .trim_start_matches("ws://")
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let origin = format!("http://{host}");
    let mut client = connect(&url, &[("x-test-actor", "admin"), ("origin", &origin)]).await;

    let first = tokio::time::timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap();
    let Some(Ok(Frame::Text(text))) = first else {
        panic!("expected the hello frame, got {first:?}");
    };
    assert!(text.contains("role: Admin"), "{text}");

    api.auth.end_sessions();
    assert_eq!(close_code(&mut client).await, 4401);
}
