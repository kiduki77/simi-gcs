mod support;

use std::sync::Arc;

use fleet_agent::sorties::{Chunk, ChunkError, SortieListingError, fetch_chunk, list_sorties};
use fleet_agent::{AgentClient, AgentError};
use serde_json::json;
use simi_wire::sortie::{LISTING_PATH, MAX_LISTING_BYTES};
use support::{Keys, Reply, read_request, serve};

const DRONE: u8 = 1;
const GCS: u8 = 3;

/// A drone answering every request with `body` as is, signed by its own key.
async fn drone(keys: &Keys, status: u16, body: Vec<u8>) -> support::FakeAgent {
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    serve(keys.tls(), move |request| {
        let reply = Reply {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.clone(),
        };
        reply.signed(&key, &device_id, request)
    })
    .await
}

/// A listing of one sortie, padded with spaces to exactly `len` bytes.
fn listing_of_len(len: usize) -> Vec<u8> {
    let mut body = json!({
        "schema_version": 2,
        "sorties": [{
            "sortie_id": "3-20261208T101500Z",
            "generation": 1,
            "files": [],
        }],
    })
    .to_string()
    .into_bytes();
    body.resize(len, b' ');
    body
}

#[tokio::test]
async fn listing_cap_enforced() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));

    let at_cap = drone(&keys, 200, listing_of_len(MAX_LISTING_BYTES)).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), at_cap.paired(&keys));
    let listing = list_sorties(&client).await.unwrap();
    assert_eq!(
        listing.sorties.len(),
        1,
        "a signed listing of exactly 16 MiB reads, past the client's usual 4 MiB"
    );
    assert_eq!(at_cap.received()[0].target, LISTING_PATH);

    let over = drone(&keys, 200, listing_of_len(MAX_LISTING_BYTES + 1)).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), over.paired(&keys));
    match list_sorties(&client).await {
        Err(SortieListingError::Agent(AgentError::ResponseTooLarge { limit })) => {
            assert_eq!(limit, MAX_LISTING_BYTES);
        }
        other => panic!("one byte over 16 MiB is refused as too large, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unsigned_listing_is_forged_not_unreadable() {
    let (keys, other, gcs) = (Keys::new(DRONE), Keys::new(2), Keys::new(GCS));
    let key = other.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        Reply::json(200, &json!({"sorties": []})).signed(&key, &device_id, request)
    })
    .await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Agent(
            AgentError::ResponseSignatureInvalid(_)
        ))
    ));
}

#[tokio::test]
async fn a_signed_error_status_and_a_bad_schema_are_told_apart() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let failing = drone(&keys, 503, b"{}".to_vec()).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), failing.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Status(503))
    ));

    let future = drone(
        &keys,
        200,
        json!({"schema_version": 9, "sorties": []})
            .to_string()
            .into_bytes(),
    )
    .await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), future.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Listing(
            simi_wire::sortie::ListingError::SchemaUnsupported(Some(9))
        ))
    ));
}

const FILE: &[u8] = b"0123456789abcdef";
const SHA: &str = "aa00000000000000000000000000000000000000000000000000000000000000";

/// An agent serving `FILE` as the old drone's Starlette `FileResponse` does: `206` for a `Range`,
/// unsigned, with the listed sha256 in `X-DXSky-SHA256`. `lie` bends one part of the answer.
async fn file_agent(keys: &Keys, lie: &'static str) -> support::FakeAgent {
    serve(keys.tls(), move |request| {
        let range = request.header("range").unwrap_or_default().to_owned();
        let (start, end) = range
            .strip_prefix("bytes=")
            .and_then(|range| range.split_once('-'))
            .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
            .unwrap();
        let end = end.min(FILE.len() - 1);
        let total = if lie == "size" {
            FILE.len() + 1
        } else {
            FILE.len()
        };
        let sha = if lie == "sha" {
            SHA.replace('a', "b")
        } else {
            SHA.to_owned()
        };
        let (status, body, mut headers) = if lie == "whole" {
            (200, FILE.to_vec(), Vec::new())
        } else {
            (
                206,
                FILE[start..=end].to_vec(),
                vec![(
                    "Content-Range".to_owned(),
                    format!("bytes {start}-{end}/{total}"),
                )],
            )
        };
        headers.push(("X-DXSky-SHA256".to_owned(), sha));
        Reply {
            status,
            headers,
            body,
        }
    })
    .await
}

fn chunk(offset: u64, len: u64) -> Chunk<'static> {
    Chunk {
        sortie_id: "3-20261208T101500Z",
        path: "logs/fc 1.bin",
        offset,
        len,
        sha256: SHA,
        size: FILE.len() as u64,
    }
}

#[tokio::test]
async fn a_chunk_is_a_ranged_read_checked_against_the_listing() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let agent = file_agent(&keys, "").await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    assert_eq!(fetch_chunk(&client, &chunk(4, 4)).await.unwrap(), b"4567");
    assert_eq!(
        fetch_chunk(&client, &chunk(12, 8)).await.unwrap(),
        b"cdef",
        "the last chunk may be short"
    );
    let received = agent.received();
    assert_eq!(
        received[0].target,
        "/api/v1/sorties/3-20261208T101500Z/files/logs/fc%201.bin"
    );
    assert_eq!(received[0].header("range"), Some("bytes=4-7"));
    assert!(received[0].signed_by(&gcs.identity, &keys.device()));

    for (lie, offset) in [("size", 4), ("sha", 4), ("whole", 4)] {
        let agent = file_agent(&keys, lie).await;
        let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
        let refused = fetch_chunk(&client, &chunk(offset, 4)).await;
        match (lie, refused) {
            ("size", Err(ChunkError::ContentRangeMismatch))
            | ("sha", Err(ChunkError::HashHeaderMismatch))
            | ("whole", Err(ChunkError::RangeNotHonored)) => {}
            (lie, other) => panic!("{lie}: {other:?}"),
        }
    }
    let agent = file_agent(&keys, "whole").await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    assert!(
        matches!(
            fetch_chunk(&client, &chunk(0, 4)).await,
            Err(ChunkError::BadLength)
        ),
        "a whole file longer than the chunk is refused without reading past it"
    );
}

/// A drone whose signed listing sends half its body, then stalls `stall` before the rest.
async fn slow_drone(keys: &Keys, stall: std::time::Duration) -> fleet_agent::PairedAgent {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(keys.tls()));
    let (key, device_id) = (keys.signing.clone(), keys.device().device_id().to_owned());
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (acceptor, key, device_id) = (acceptor.clone(), key.clone(), device_id.clone());
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                let reply = Reply::json(200, &json!({"schema_version": 2, "sorties": []}))
                    .signed(&key, &device_id, &request);
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let (first, rest) = reply.body.split_at(reply.body.len() / 2);
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(first).await;
                let _ = stream.flush().await;
                tokio::time::sleep(stall).await;
                let _ = stream.write_all(rest).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    fleet_agent::PairedAgent {
        address,
        device: keys.device(),
    }
}

#[tokio::test]
async fn the_listing_body_has_its_own_budget_past_the_exchange_timeout() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let stall = fleet_agent::TIMEOUT + std::time::Duration::from_secs(1);
    let client = AgentClient::new(Arc::clone(&gcs.identity), slow_drone(&keys, stall).await);
    let (listing, usual) = tokio::join!(list_sorties(&client), client.get(LISTING_PATH));
    assert!(
        listing.is_ok(),
        "a slow 16 MiB-class read outlives the 10 s exchange timeout: {listing:?}"
    );
    assert!(
        matches!(usual, Err(AgentError::Unreachable(_))),
        "a usual read still gives up at the exchange timeout"
    );
}
