mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::Message;
use futures_util::{StreamExt, stream};
use simi_http::{
    AssistantClass, Audit, Auth, Role, RouteSpec, Routes, SEND_DEADLINE, Socket, WsUpgrade,
};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// What the flood route saw: when it last handed `Socket::run` a frame, and
/// when `run` returned.
#[derive(Clone)]
struct Flood {
    last_frame: Arc<Mutex<Option<Instant>>>,
    ended: mpsc::UnboundedSender<Instant>,
}

/// Sends one frame naming the actor, then keeps the socket open.
#[utoipa::path(get, path = "/stream")]
async fn stream_route(ws: WsUpgrade) -> axum::response::Response {
    let hello = Message::Text(format!("{:?}", ws.actor()).into());
    ws.on_upgrade(move |socket: Socket| socket.run(stream::iter([hello]).chain(stream::pending())))
}

/// Sends large frames for as long as the client takes them.
#[utoipa::path(get, path = "/flood")]
async fn flood_route(State(flood): State<Flood>, ws: WsUpgrade) -> axum::response::Response {
    ws.on_upgrade(move |socket: Socket| async move {
        let last_frame = Arc::clone(&flood.last_frame);
        let frames = stream::repeat_with(move || {
            *last_frame.lock().unwrap() = Some(Instant::now());
            Message::Binary(vec![0; 256 * 1024].into())
        });
        socket.run(frames).await;
        let _ = flood.ended.send(Instant::now());
    })
}

/// Sends back each text message the client sends.
#[utoipa::path(get, path = "/echo")]
async fn echo_route(ws: WsUpgrade) -> axum::response::Response {
    ws.on_upgrade(move |socket: Socket| async move {
        let (tx, rx) = mpsc::unbounded_channel();
        let frames = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|text| (Message::Text(text), rx))
        });
        socket
            .run_with_inbox(Box::pin(frames), move |text| {
                let _ = tx.send(text);
            })
            .await;
    })
}

struct Served {
    /// `ws://host:port/api/test/v1`
    base: String,
    api: common::TestApi,
    last_frame: Arc<Mutex<Option<Instant>>>,
    ended: mpsc::UnboundedReceiver<Instant>,
}

async fn serve() -> Served {
    let last_frame = Arc::new(Mutex::new(None));
    let (ended_tx, ended) = mpsc::unbounded_channel();
    let flood = Flood {
        last_frame: Arc::clone(&last_frame),
        ended: ended_tx,
    };
    let spec = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Forbidden,
    };
    let api = common::test_api(|_| {
        Routes::new()
            .route(simi_http::handler!(stream_route), spec)
            .route(simi_http::handler!(flood_route), spec)
            .route(simi_http::handler!(echo_route), spec)
            .with_state(flood)
    })
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, api.router.clone()).into_future());
    Served {
        base: format!("ws://{addr}/api/test/v1"),
        api,
        last_frame,
        ended,
    }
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
    let served = serve().await;
    let url = format!("{}/stream", served.base);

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

    let mut broken = connect(&url, &[("x-test-actor", "broken")]).await;
    assert_eq!(
        close_code(&mut broken).await,
        1011,
        "a session store failure is not a missing session"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_send_that_misses_the_deadline_ends_the_socket() {
    let mut served = serve().await;
    let url = format!("{}/flood", served.base);
    let _never_reads = connect(&url, &[("x-test-actor", "admin")]).await;

    let ended = tokio::time::timeout(Duration::from_secs(30), served.ended.recv())
        .await
        .expect("run returned while the client was still connected")
        .unwrap();
    let last_frame = served.last_frame.lock().unwrap().expect("frames were sent");
    let stuck = ended - last_frame;
    assert!(
        stuck >= SEND_DEADLINE && stuck < SEND_DEADLINE * 3,
        "the last frame waited {stuck:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_serves_the_actor_and_closes_4401_when_the_session_ends() {
    let served = serve().await;
    let api = &served.api;
    let url = format!("{}/stream", served.base);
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

#[tokio::test(flavor = "multi_thread")]
async fn ws_inbox_gets_each_text_message_the_client_sends() {
    use futures_util::SinkExt as _;

    let served = serve().await;
    let url = format!("{}/echo", served.base);
    let mut client = connect(&url, &[("x-test-actor", "admin")]).await;
    for text in ["first", "second"] {
        client.send(Frame::text(text)).await.unwrap();
        let echoed = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap();
        assert!(
            matches!(&echoed, Some(Ok(Frame::Text(echoed))) if echoed.as_str() == text),
            "{echoed:?}"
        );
    }
}
