//! G4-27 design rows R1, R3 and R18: the rehearsal over the assembly's own pairing and mutual
//! TLS, against a fake Studio listening on loopback with its own certificate. The plan, the
//! vehicle and the routes are `ops-mission`'s test rig; the other frozen rows are in
//! `crates/ops-mission/tests/rehearsal.rs`.

#[path = "../../../../crates/ops-mission/tests/rehearsal_support/mod.rs"]
mod rehearsal_support;
#[path = "../../../../crates/ops-mission/tests/safety_support/mod.rs"]
mod safety_support;
#[path = "../../../../crates/ops-mission/tests/upload_support/mod.rs"]
mod upload_support;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::ws::Message;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use sim_api::rehearsal::REHEARSALS_PATH;

use super::paired_studios;
use crate::assembly::stream::rehearsal_messages;
use crate::assembly::studio_link::tests::{Gcs, Studio, start};
use crate::assembly::studio_link::{Fingerprint, StudioPeer};
use rehearsal_support::{RehearsalRig, body, completed, finished, hop};
use upload_support::{UploadRig, refusal};

/// What a fake Studio's rehearsal listener heard.
#[derive(Default)]
struct Heard {
    /// The client certificate of every request, as the handshake proved it.
    peers: Vec<Fingerprint>,
    starts: Vec<Value>,
}

struct StudioServer {
    addr: SocketAddr,
    heard: Arc<Mutex<Heard>>,
}

async fn started(
    State((heard, _)): State<(Arc<Mutex<Heard>>, Value)>,
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    axum::Json(request): axum::Json<Value>,
) -> (StatusCode, axum::Json<Value>) {
    let mut heard = heard.lock().unwrap();
    heard.peers.push(peer.fingerprint);
    heard.starts.push(request);
    (StatusCode::ACCEPTED, axum::Json(json!({})))
}

async fn progress(
    State((heard, result)): State<(Arc<Mutex<Heard>>, Value)>,
    ConnectInfo(peer): ConnectInfo<StudioPeer>,
    Path(_id): Path<String>,
) -> axum::Json<Value> {
    heard.lock().unwrap().peers.push(peer.fingerprint);
    axum::Json(finished(&result))
}

/// `studio`'s rehearsal listener, finishing every rehearsal with `result`.
async fn studio_server(studio: &Studio, result: Value) -> StudioServer {
    let heard = Arc::new(Mutex::new(Heard::default()));
    let router = Router::new()
        .route(REHEARSALS_PATH, post(started))
        .route(&format!("{REHEARSALS_PATH}/{{id}}"), get(progress))
        .with_state((Arc::clone(&heard), result));
    StudioServer {
        addr: studio.serve(router).await,
        heard,
    }
}

/// The rehearsal routes over a fresh vehicle rig, with `gcs`'s own pairing.
async fn rehearsals_of(gcs: &Gcs) -> RehearsalRig {
    let pairing = paired_studios(gcs.accounts.clone(), Arc::clone(&gcs.identity));
    RehearsalRig::over(UploadRig::ardupilot().await, Some(pairing))
}

/// R1.
#[tokio::test]
async fn rehearsal_result_recorded() {
    let gcs = start().await;
    let studio = Studio::new();
    let server = studio_server(&studio, completed()).await;
    studio
        .pair_announcing(&gcs, gcs.link_addr, "studio-a", Some(server.addr.port()))
        .await;
    let rr = rehearsals_of(&gcs).await;
    let key = rr.up.save(hop()).await;

    let (status, view) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 202, "{view}");
    let id = view["id"].as_str().unwrap().to_owned();
    let mut frames = rehearsal_messages(rr.rehearsals.subscribe());
    let done = rr.settled(&id).await;

    assert_eq!(done["status"]["state"], "passed", "{done}");
    assert_eq!(done["status"]["result"], completed(), "Studio's own values");
    assert_eq!(done["studio"], "studio-a", "{done}");
    assert_eq!(done["sysid"], 1, "{done}");
    assert_eq!(done["library_key"], key.as_str(), "{done}");
    let listed = rr.list(&key, "").await;
    assert_eq!(
        listed,
        std::slice::from_ref(&done),
        "the list shows what the book shows"
    );
    loop {
        let Some(Message::Text(text)) = frames.next().await else {
            panic!("the stream ended before the pass");
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(frame["type"], "ops", "{frame}");
        assert_eq!(frame["data"]["type"], "rehearsal", "{frame}");
        if frame["data"]["data"]["id"] == id.as_str()
            && frame["data"]["data"]["status"]["state"] == "passed"
        {
            assert_eq!(
                frame["data"]["data"], done,
                "the stream sends the same view"
            );
            break;
        }
    }

    {
        let heard = server.heard.lock().unwrap();
        assert_eq!(heard.starts.len(), 1);
        assert_eq!(heard.starts[0]["id"], id.as_str());
        assert!(heard.peers.len() >= 2, "a start and a progress read");
        assert!(
            heard.peers.iter().all(|peer| *peer == gcs.fingerprint),
            "every request came with the GCS identity certificate"
        );
    }
    let audits = rr.up.audits("ops.mission.rehearsal").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["sysid"], 1, "{audits:?}");
    assert_eq!(audits[0]["rehearsal_id"], id.as_str(), "{audits:?}");
}

/// R3. Another machine holds the address the paired Studio announced.
#[tokio::test]
async fn studio_pin_mismatch_refused() {
    let gcs = start().await;
    let studio = Studio::new();
    let impostor = Studio::new();
    let server = studio_server(&impostor, completed()).await;
    studio
        .pair_announcing(&gcs, gcs.link_addr, "studio-a", Some(server.addr.port()))
        .await;
    let rr = rehearsals_of(&gcs).await;
    let key = rr.up.save(hop()).await;

    let (status, view) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 202, "{view}");
    let done = rr.settled(view["id"].as_str().unwrap()).await;

    assert_eq!(done["status"]["state"], "error", "{done}");
    assert_eq!(done["status"]["code"], "studio_pin_mismatch", "{done}");
    let heard = server.heard.lock().unwrap();
    assert!(heard.peers.is_empty(), "the impostor got no request");
    assert!(heard.starts.is_empty(), "nothing was sent");
}

/// R18.
#[tokio::test]
async fn pair_records_studio_address() {
    let gcs = start().await;
    let studio = Studio::new();
    studio
        .pair_announcing(&gcs, gcs.link_addr, "studio-a", Some(47_443))
        .await;
    let paired = gcs.accounts.paired_studio().await.unwrap().expect("paired");
    assert_eq!(paired.name, "studio-a");
    assert_eq!(paired.peer_fingerprint, studio.fingerprint().hex());
    assert_eq!(paired.addr.to_string(), "127.0.0.1:47443");

    let v6 = gcs.link.bind("[::1]:0".parse().unwrap()).await.unwrap();
    let v6_addr = v6.bound_to();
    tokio::spawn(super::super::studio_link::serve(
        gcs.link.router(gcs.ctx.clone(), simi_http::Routes::new()),
        v6,
        std::future::pending(),
    ));
    let second = Studio::new();
    second
        .pair_announcing(&gcs, v6_addr, "studio-b", Some(47_444))
        .await;
    let paired = gcs.accounts.paired_studio().await.unwrap().expect("paired");
    assert_eq!(paired.name, "studio-b", "the newest pairing");
    assert_eq!(paired.addr.to_string(), "[::1]:47444");

    let gcs = start().await;
    let rr = rehearsals_of(&gcs).await;
    let key = rr.up.save(hop()).await;
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refusal(&refused).0, "studio_not_paired");
    assert_eq!(refused["params"]["reason"], "none", "{refused}");

    Studio::new()
        .pair_announcing(&gcs, gcs.link_addr, "studio-c", None)
        .await;
    assert_eq!(
        gcs.accounts.paired_studio().await.unwrap(),
        None,
        "a pairing without a port has no address"
    );
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refusal(&refused).0, "studio_not_paired");
    assert_eq!(refused["params"]["reason"], "no_address", "{refused}");
    assert!(rr.list(&key, "").await.is_empty(), "no row");
}
