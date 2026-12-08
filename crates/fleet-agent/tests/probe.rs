mod support;

use fleet_agent::probe::{AgentIdentity, IDENTITY_SCHEMA_VERSION, ProbeError, probe};
use serde_json::json;
use support::{Keys, Reply, closed_port, serve};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const DRONE: u8 = 1;
const OTHER: u8 = 2;

/// Every way an address can fail to be a drone agent this GCS talks to, and the one way it can.
#[tokio::test]
async fn probe_error_kinds() {
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));

    let document = keys.identity_document();
    let agent = serve(keys.tls(), move |_| Reply::json(200, &document)).await;
    assert_eq!(
        probe(agent.address).await,
        Ok(AgentIdentity {
            device_id: keys.device().device_id().to_owned(),
            public_key: keys.device().public_key(),
            paired: false,
            pairing_open: true,
            agent_version: Some("0.9.0".to_owned()),
        })
    );
    let received = agent.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].target, "/api/v1/identity");
    assert_eq!(
        received[0].header("x-dxsky-signature"),
        None,
        "first contact signs nothing"
    );

    assert_eq!(
        probe(closed_port().await).await,
        Err(ProbeError::Unreachable)
    );

    let relayed = other.identity_document();
    let relay = serve(keys.tls(), move |_| Reply::json(200, &relayed)).await;
    assert_eq!(probe(relay.address).await, Err(ProbeError::TlsPinMismatch));

    let missing = serve(keys.tls(), |_| {
        Reply::json(404, &json!({"detail": "Not Found"}))
    })
    .await;
    assert_eq!(probe(missing.address).await, Err(ProbeError::NotAnAgent));

    let mut document = keys.identity_document();
    document["schema_version"] = json!(IDENTITY_SCHEMA_VERSION + 1);
    let newer = serve(keys.tls(), move |_| Reply::json(200, &document)).await;
    assert_eq!(
        probe(newer.address).await,
        Err(ProbeError::ContractIncompatible {
            agent: IDENTITY_SCHEMA_VERSION + 1,
            gcs: IDENTITY_SCHEMA_VERSION,
        })
    );

    let plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = plain.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = plain.accept().await.unwrap();
        let _ = socket
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        // Held open, so the client fails on the bytes rather than on a reset.
        let _ = socket.read_to_end(&mut Vec::new()).await;
    });
    assert_eq!(
        probe(address).await,
        Err(ProbeError::NotAnAgent),
        "plain HTTP"
    );
}
