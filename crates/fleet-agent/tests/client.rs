mod support;

use std::sync::{Arc, Mutex};

use fleet_agent::{AgentClient, AgentError, PairedAgent};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::json;
use simi_wire::signing::ResponseRejected;
use support::{Keys, Received, Reply, closed_port, serve};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const DRONE: u8 = 1;
const OTHER: u8 = 2;
const GCS: u8 = 3;

/// A drone answering every request with `body`, signed by `signer` for its own device id.
async fn drone(
    keys: &Keys,
    signer: &Keys,
    status: u16,
    body: serde_json::Value,
) -> support::FakeAgent {
    let key = signer.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    serve(keys.tls(), move |request| {
        Reply::json(status, &body).signed(&key, &device_id, request)
    })
    .await
}

#[tokio::test]
async fn signed_get_carries_the_gcs_signature_and_returns_the_verified_body() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let agent = drone(&keys, &keys, 200, json!({"status": "ok"})).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));

    let body = client
        .get("/api/v1/sorties?since=2026-12-08T00%3A00%3A00Z&limit=5")
        .await
        .unwrap();
    assert_eq!(body.status(), 200);
    assert_eq!(
        body.json::<serde_json::Value>().unwrap(),
        json!({"status": "ok"})
    );

    let received = agent.received();
    assert_eq!(received.len(), 1);
    assert_eq!(
        received[0].target, "/api/v1/sorties?since=2026-12-08T00%3A00%3A00Z&limit=5",
        "the target goes on the wire as signed"
    );
    assert!(received[0].signed_by(&gcs.identity, &keys.device()));
}

#[tokio::test]
async fn post_json_signs_its_body_and_content_type() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let agent = drone(&keys, &keys, 200, json!({})).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    client
        .post_json("/api/v1/config", br#"{"sysid":1}"#.to_vec())
        .await
        .unwrap();
    let received = &agent.received()[0];
    assert_eq!(received.method, "POST");
    assert_eq!(received.header("content-type"), Some("application/json"));
    assert_eq!(received.body, br#"{"sysid":1}"#);
    assert!(received.signed_by(&gcs.identity, &keys.device()));
}

#[tokio::test]
async fn a_signed_error_status_is_a_verified_answer() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let agent = drone(&keys, &keys, 409, json!({"detail": {"code": "busy"}})).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    assert_eq!(client.get("/api/v1/health").await.unwrap().status(), 409);
}

#[tokio::test]
async fn a_response_not_signed_by_the_paired_key_is_refused() {
    let (keys, other, gcs) = (Keys::new(DRONE), Keys::new(OTHER), Keys::new(GCS));
    let forged = drone(&keys, &other, 200, json!({"status": "ok"})).await;
    let unsigned = serve(keys.tls(), |_| Reply::json(200, &json!({"status": "ok"}))).await;
    for (agent, rejected) in [
        (forged, ResponseRejected::BadSignature),
        (unsigned, ResponseRejected::Unsigned),
    ] {
        let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
        match client.get("/api/v1/health").await {
            Err(AgentError::ResponseSignatureInvalid(reason)) => assert_eq!(reason, rejected),
            other => panic!("expected ResponseSignatureInvalid({rejected:?}), got {other:?}"),
        }
    }
}

#[tokio::test]
async fn another_key_at_the_address_gets_no_request() {
    let (keys, other, gcs) = (Keys::new(DRONE), Keys::new(OTHER), Keys::new(GCS));
    let impostor = drone(&other, &other, 200, json!({})).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), impostor.paired(&keys));
    let error = client.get("/api/v1/health").await.unwrap_err();
    assert!(matches!(error, AgentError::TlsPinMismatch(_)), "{error}");
    assert!(
        impostor.received().is_empty(),
        "a request reached the impostor"
    );
}

#[tokio::test]
async fn nothing_listening_is_unreachable() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let client = AgentClient::new(
        Arc::clone(&gcs.identity),
        PairedAgent {
            address: closed_port().await,
            device: keys.device(),
        },
    );
    let error = client.get("/api/v1/health").await.unwrap_err();
    assert!(matches!(error, AgentError::Unreachable(_)), "{error}");
}

#[tokio::test]
async fn websocket_upgrade_is_signed_and_pinned() {
    let (keys, other, gcs) = (Keys::new(DRONE), Keys::new(OTHER), Keys::new(GCS));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(keys.tls()));
    let upgrade = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&upgrade);
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let stream = acceptor.accept(socket).await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
                *seen.lock().unwrap() = Some(Received {
                    method: request.method().to_string(),
                    target: request.uri().to_string(),
                    headers: request
                        .headers()
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
                        .collect(),
                    body: Vec::new(),
                });
                Ok(response)
            })
            .await
            .unwrap();
        socket.send(Message::text("detection")).await.unwrap();
    });

    let client = AgentClient::new(
        Arc::clone(&gcs.identity),
        PairedAgent {
            address,
            device: keys.device(),
        },
    );
    let mut socket = client
        .websocket("/api/v1/ai/detections/stream")
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap(),
        Message::text("detection")
    );
    let upgrade = upgrade.lock().unwrap().clone().unwrap();
    assert_eq!(upgrade.target, "/api/v1/ai/detections/stream");
    assert!(upgrade.signed_by(&gcs.identity, &keys.device()));

    let impostor = drone(&other, &other, 200, json!({})).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), impostor.paired(&keys));
    let error = client
        .websocket("/api/v1/ai/detections/stream")
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::TlsPinMismatch(_)), "{error}");
}
