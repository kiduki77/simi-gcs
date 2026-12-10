mod support;

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;

use base64::Engine as _;
use fleet_deploy::{
    JobState, NewRollout, RolloutPolicy, Strategy, Target, TransferListenerState, TransferRoute,
    TransferTarget,
};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use simi_identity::PinVerifier;
use simi_wire::signing::DeviceKey;
use support::{Behavior, World, download, sysid};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../simi-wire/vectors/vectors-ai.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn one(world: &World, id: u8, artifacts: Vec<fleet_deploy::Artifact>) -> NewRollout {
    NewRollout {
        kind: "fake".into(),
        policy: RolloutPolicy {
            strategy: Strategy::AllAtOnce,
            max_concurrent: NonZeroU32::new(4).unwrap(),
            max_failures: 0,
            scheduled_at: None,
        },
        targets: vec![Target {
            sysid: sysid(id),
            transfer: TransferTarget::Real,
            payload: json!({}),
            artifacts,
        }],
        created_by: format!("test:{}", world.dir.path().display()),
    }
}

/// A running job's ticket, for asking the listener directly.
async fn hanging_ticket(world: &World, artifacts: Vec<fleet_deploy::Artifact>) -> String {
    world.kind.behave(1, Behavior::Hang);
    let id = world.engine.start(one(world, 1, artifacts)).await.unwrap();
    world
        .until(&id, |view| view.jobs[0].state == JobState::Running)
        .await;
    world.kind.sent.lock().unwrap()[0].ticket.clone().unwrap()
}

#[tokio::test]
async fn engine_vectors() {
    let vectors = vectors();
    let request = &vectors["deploy_request"];
    for (ticket, sha256) in [
        ("ticket_sha256", "ticket"),
        ("ticket_alt_sha256", "ticket_alt"),
    ]
    .map(|(sha, raw)| {
        let raw = if raw == "ticket" {
            request["request"]["source"]["ticket"].as_str().unwrap()
        } else {
            request["ticket_alt"].as_str().unwrap()
        };
        (raw.to_owned(), request[sha].as_str().unwrap().to_owned())
    }) {
        let parsed = simi_wire::ai::Ticket::try_from(ticket).unwrap();
        assert_eq!(fleet_deploy::ticket_stored_form(&parsed), sha256);
    }
    let source = &request["request"]["source"];
    let blob_sha256 = vectors["blob"]["sha256"].as_str().unwrap();
    let bundle = &vectors["release_bundle"];
    let digest = bundle["release_digest"].as_str().unwrap();
    assert_eq!(
        TransferRoute::AiBlob.path(blob_sha256),
        source["blob_path"].as_str().unwrap()
    );
    assert_eq!(
        TransferRoute::AiRelease.path(digest),
        source["release_path"].as_str().unwrap()
    );

    let world = World::new(&[200]).await;
    let blob_bytes = vectors["blob"]["bytes_utf8"]
        .as_str()
        .unwrap()
        .as_bytes()
        .to_vec();
    let bundle_bytes = base64::engine::general_purpose::STANDARD
        .decode(bundle["bundle_base64"].as_str().unwrap())
        .unwrap();
    let blob = world.artifact(TransferRoute::AiBlob, blob_sha256, &blob_bytes);
    let release = world.artifact(TransferRoute::AiRelease, digest, &bundle_bytes);
    assert_eq!(blob.sha256, blob_sha256);
    assert_eq!(release.sha256, bundle["release_sha256"].as_str().unwrap());
    assert_eq!(release.size, bundle["release_size"].as_u64().unwrap());

    let id = world
        .engine
        .start(one(&world, 200, vec![blob, release]))
        .await
        .unwrap();
    let view = world.finished(&id).await;
    assert_eq!(view.jobs[0].state, JobState::Succeeded);
    let downloaded = world.kind.downloaded.lock().unwrap();
    assert_eq!(downloaded[&(200, blob_sha256.to_owned())], blob_bytes);
    assert_eq!(downloaded[&(200, digest.to_owned())], bundle_bytes);
}

#[tokio::test]
async fn the_gate_refuses_wrong_tickets_and_unknown_files_in_the_drone_shape() {
    let world = World::new(&[1]).await;
    let file = world.artifact(TransferRoute::AiBlob, "aa", b"blob");
    let ticket = hanging_ticket(&world, vec![file.clone()]).await;

    let ok = download(&world.pin, &world.base_url, &file.url_path(), &ticket, &[])
        .await
        .unwrap();
    assert_eq!((ok.status, ok.body.as_slice()), (200, b"blob".as_slice()));
    assert_eq!(
        ok.header("etag"),
        Some(format!("\"{}\"", file.sha256).as_str())
    );

    let forged = "A".repeat(43);
    let refused = download(&world.pin, &world.base_url, &file.url_path(), &forged, &[])
        .await
        .unwrap();
    assert_eq!(refused.status, 401);
    let body: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(body, json!({ "detail": { "error": "ticket_rejected" } }));

    let other = TransferRoute::AiBlob.path("bb");
    let not_granted = download(&world.pin, &world.base_url, &other, &ticket, &[])
        .await
        .unwrap();
    assert_eq!(
        not_granted.status, 401,
        "a ticket grants only its job's files"
    );

    let no_suffix = "/api/v1/ai/transfer/releases/aa";
    let unknown = download(&world.pin, &world.base_url, no_suffix, &ticket, &[])
        .await
        .unwrap();
    assert_eq!(unknown.status, 404);
    let body: Value = serde_json::from_slice(&unknown.body).unwrap();
    assert_eq!(body, json!({ "detail": { "error": "blob_not_found" } }));

    std::fs::write(&file.path, b"blub").unwrap();
    let changed = download(&world.pin, &world.base_url, &file.url_path(), &ticket, &[])
        .await
        .unwrap();
    assert_eq!(
        changed.status, 404,
        "a file changed on disk is never served"
    );
}

#[tokio::test]
async fn a_download_resumes_from_an_offset_while_the_file_is_unchanged() {
    let world = World::new(&[1]).await;
    let file = world.artifact(TransferRoute::SoftwareBundle, "cc", b"0123456789");
    let ticket = hanging_ticket(&world, vec![file.clone()]).await;
    let etag = format!("\"{}\"", file.sha256);
    let path = file.url_path();

    let tail = [("Range", "bytes=4-"), ("If-Range", etag.as_str())];
    let partial = download(&world.pin, &world.base_url, &path, &ticket, &tail)
        .await
        .unwrap();
    assert_eq!(partial.status, 206);
    assert_eq!(partial.body, b"456789");
    assert_eq!(partial.header("content-range"), Some("bytes 4-9/10"));

    let stale = [("Range", "bytes=4-"), ("If-Range", "\"old\"")];
    let whole = download(&world.pin, &world.base_url, &path, &ticket, &stale)
        .await
        .unwrap();
    assert_eq!(
        (whole.status, whole.body.as_slice()),
        (200, b"0123456789".as_slice())
    );
}

/// Starts a download and reads none of it, so its slot stays taken.
async fn stalled(
    world: &World,
    path: &str,
    ticket: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let addr: SocketAddr = world
        .base_url
        .strip_prefix("https://")
        .unwrap()
        .parse()
        .unwrap();
    let config = PinVerifier::new(DeviceKey::parse(&world.pin).unwrap()).client_config();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("gcs").unwrap(), tcp)
        .await
        .unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: gcs\r\nAuthorization: Bearer {ticket}\r\n\r\n");
    tls.write_all(request.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    tls
}

#[tokio::test]
async fn a_fifth_download_waits_and_a_dropped_one_frees_its_slot() {
    let world = World::new(&[1]).await;
    let big = vec![7u8; 32 * 1024 * 1024];
    let file = world.artifact(TransferRoute::AiBlob, "dd", &big);
    let ticket = hanging_ticket(&world, vec![file.clone()]).await;
    let path = file.url_path();

    let mut held = Vec::new();
    for _ in 0..fleet_deploy::TRANSFER_CONCURRENCY {
        held.push(stalled(&world, &path, &ticket).await);
    }
    support::wait_for(|| {
        (world.transfer.status().active_downloads as usize == fleet_deploy::TRANSFER_CONCURRENCY)
            .then_some(())
    })
    .await;
    let busy = download(&world.pin, &world.base_url, &path, &ticket, &[])
        .await
        .unwrap();
    assert_eq!(busy.status, 503);
    assert_eq!(busy.header("retry-after"), Some("5"));
    let body: Value = serde_json::from_slice(&busy.body).unwrap();
    assert_eq!(body, json!({ "detail": { "error": "transfer_busy" } }));

    drop(held);
    support::wait_for(|| (world.transfer.status().active_downloads == 0).then_some(())).await;
    let freed = download(&world.pin, &world.base_url, &path, &ticket, &[])
        .await
        .unwrap();
    assert_eq!(freed.status, 200);
    assert_eq!(freed.body.len(), big.len());
}

#[tokio::test]
async fn status_reports_the_bound_loopback_address_and_sim_hosts() {
    let world = World::new(&[]).await;
    let status = world.transfer.status();
    assert_eq!(status.state, TransferListenerState::Ok);
    assert_eq!(status.advertised_host.as_deref(), Some("127.0.0.1"));
    assert!(
        status
            .bound
            .iter()
            .all(|addr| addr.starts_with("127.0.0.1:"))
    );

    world.transfer.note_sim_host("127.0.0.1".parse().unwrap());
    world.transfer.note_sim_host("10.0.0.9".parse().unwrap());
    let sims = world.transfer.status().sim_hosts;
    let sim = |host: &str| sims.iter().find(|sim| sim.host == host).unwrap();
    assert!(
        !sim("127.0.0.1").reachable,
        "a same-PC sim needs a listener its containers reach"
    );
    assert!(sim("10.0.0.9").reachable);
    assert_eq!(
        sim("10.0.0.9").base_url.as_deref(),
        Some(world.base_url.as_str())
    );
}
