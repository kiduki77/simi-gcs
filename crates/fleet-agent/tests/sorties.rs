mod support;

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_agent::sorties::{
    Chunk, ChunkError, FlightLogYieldError, ReleaseAnswer, ReleaseReason, SortieListingError,
    SortieReleaseError, fetch_chunk, list_sorties, release_sortie, yield_flight_log,
};
use fleet_agent::{AgentClient, AgentError};
use serde_json::json;
use simi_wire::sortie::{LISTING_PATH, MAX_LISTING_BYTES};
use support::{Keys, Received, Reply, read_request, serve};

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

const SORTIE: &str = "3-20261208T101500Z";

fn release_receipt(id: &str, generation: u64) -> Vec<u8> {
    json!({
        "sortie_id": id,
        "freed_bytes": 10,
        "tombstone": format!("released/{id}.json"),
        "already_released": false,
        "release_reason": "released_by_gcs",
        "released_at_ns": null,
        "generation": generation,
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn release_sends_the_generation_always() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    for (id, generation) in [(SORTIE, 1), ("0192f5a4-1111-7abc-8def-0123456789ab", 12)] {
        let agent = drone(&keys, 200, release_receipt(id, generation)).await;
        let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
        let answer = release_sortie(
            &client,
            &id.parse().unwrap(),
            NonZeroU64::new(generation).unwrap(),
        )
        .await;
        let received = agent.received();
        assert_eq!(received.len(), 1, "one request per release");
        assert_eq!(received[0].method, "DELETE");
        assert_eq!(
            received[0].target,
            format!("/api/v1/sorties/{id}?generation={generation}"),
            "the generation goes even when it is the first one"
        );
        assert!(
            received[0].signed_by(&gcs.identity, &keys.device()),
            "the query is signed with the path"
        );
        assert!(
            matches!(
                &answer,
                Ok(ReleaseAnswer::Released {
                    sortie_id,
                    generation: Some(released),
                    already: false,
                    reason: ReleaseReason::ReleasedByGcs,
                }) if sortie_id == id && released.get() == generation
            ),
            "{answer:?}"
        );
    }

    let other = drone(&keys, 200, release_receipt("4-20261208T101500Z", 1)).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), other.paired(&keys));
    let answer = release_sortie(&client, &SORTIE.parse().unwrap(), NonZeroU64::MIN).await;
    assert!(
        matches!(answer, Err(SortieReleaseError::Invalid)),
        "a receipt for another sortie is no receipt for this one: {answer:?}"
    );
}

/// An agent that takes each request and never answers it, holding the connection open.
async fn silent_drone(keys: &Keys) -> (fleet_agent::PairedAgent, Arc<Mutex<Vec<Received>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(keys.tls()));
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (acceptor, log) = (acceptor.clone(), Arc::clone(&log));
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                if let Some(request) = read_request(&mut stream).await {
                    log.lock().unwrap().push(request);
                    std::future::pending::<()>().await;
                }
            });
        }
    });
    let agent = fleet_agent::PairedAgent {
        address,
        device: keys.device(),
    };
    (agent, received)
}

/// Waits until `done` holds while the runtime runs every task and polls I/O. The waiting task never
/// leaves the runtime idle, so paused time moves only by `advance`.
async fn spin_until(what: &str, done: impl Fn() -> bool) {
    let give_up = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < give_up, "{what} never happened");
        tokio::task::yield_now().await;
    }
}

/// Lets every task that a timer just woke run to its next wait.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

fn timed_out(error: &AgentError) -> bool {
    matches!(error, AgentError::Unreachable(io) if io.kind() == std::io::ErrorKind::TimedOut)
}

#[tokio::test(start_paused = true)]
async fn release_waits_longer_than_the_usual_timeout() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let (agent, received) = silent_drone(&keys).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent);
    let release = tokio::spawn({
        let client = client.clone();
        async move { release_sortie(&client, &SORTIE.parse().unwrap(), NonZeroU64::MIN).await }
    });
    let usual = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .delete(&format!("/api/v1/sorties/{SORTIE}?generation=1"))
                .await
        }
    });
    spin_until("both requests reaching the agent", || {
        received.lock().unwrap().len() == 2 || release.is_finished()
    })
    .await;
    if release.is_finished() {
        let early = release.await.unwrap();
        panic!("the release ended before the agent answered: {early:?}");
    }

    tokio::time::advance(Duration::from_secs(11)).await;
    spin_until("the usual delete giving up", || usual.is_finished()).await;
    assert!(
        matches!(&usual.await.unwrap(), Err(error) if timed_out(error)),
        "a usual delete gives up at the client's 10 s"
    );
    settle().await;
    assert!(!release.is_finished(), "the release still waits at 11 s");

    tokio::time::advance(Duration::from_secs(48)).await;
    settle().await;
    assert!(!release.is_finished(), "the release still waits at 59 s");

    tokio::time::advance(Duration::from_secs(2)).await;
    spin_until("the release giving up", || release.is_finished()).await;
    let answer = release.await.unwrap();
    assert!(
        matches!(&answer, Err(SortieReleaseError::Agent(error)) if timed_out(error)),
        "the release gives up at 60 s without an answer: {answer:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn yield_gives_up_after_its_bound() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let (agent, received) = silent_drone(&keys).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent);
    let asked = tokio::spawn({
        let client = client.clone();
        async move { yield_flight_log(&client).await }
    });
    spin_until("the yield reaching the agent", || {
        !received.lock().unwrap().is_empty() || asked.is_finished()
    })
    .await;
    if asked.is_finished() {
        let early = asked.await.unwrap();
        panic!("the yield ended before the agent answered: {early:?}");
    }
    {
        let received = received.lock().unwrap();
        assert_eq!(received[0].method, "POST");
        assert_eq!(received[0].target, "/api/v1/flight-log/yield");
    }

    tokio::time::advance(Duration::from_millis(2400)).await;
    settle().await;
    assert!(!asked.is_finished(), "the yield still waits at 2.4 s");

    tokio::time::advance(Duration::from_millis(200)).await;
    spin_until("the yield giving up", || asked.is_finished()).await;
    let answer = asked.await.unwrap();
    assert!(
        matches!(&answer, Err(FlightLogYieldError::Agent(error)) if timed_out(error)),
        "the yield gives up at 2.5 s, well before the client's 10 s: {answer:?}"
    );
}
