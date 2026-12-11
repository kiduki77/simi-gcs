//! Sortie archive request checks the design leaves to the implementer (G6-11): batch bounds, the
//! upload's length header, the download name, and the camera list's basis.

mod support;

use std::io::Cursor;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use ops_records::index::{ArchiveState, Holding, IndexedSortie, SortieFile, SortieIndexRow};
use record_api::archive;
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt as _;

async fn send(gcs: &Gcs, request: Request<Body>) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let disposition = response
        .headers()
        .get("content-disposition")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, disposition, body.to_vec())
}

fn export_request(keys: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"keys": keys, "media": {"photos": true, "video": true}}).to_string(),
        ))
        .unwrap()
}

fn code(body: &[u8]) -> Value {
    serde_json::from_slice::<Value>(body).unwrap()["code"].clone()
}

async fn hold_one(gcs: &Gcs) {
    let bytes = b"{\"t_ms\":1}\n";
    gcs.write_files(&key(S1), 1, &[("events.jsonl", bytes)]);
    gcs.put_row(
        IndexedSortie {
            row: SortieIndexRow {
                key: key(S1),
                generation: generation(1),
                origin: ops_records::RecordOrigin::Real,
                sysid: ops_api::Sysid::new(3),
                armed_at_ms: Some(ARMED_AT),
                disarmed_at_ms: Some(DISARMED_AT),
                end: ops_records::index::EndReason::Disarm,
                holding: Holding::All,
                archive: ArchiveState::Ok,
            },
            files: vec![SortieFile {
                path: "events.jsonl".to_owned(),
                role: "events".to_owned(),
                sha256: sha_hex(bytes),
                bytes: bytes.len() as u64,
            }],
        },
        now_ms(),
    )
    .await;
}

#[tokio::test]
async fn an_export_names_between_one_and_two_hundred_sorties() {
    let gcs = gcs().await;
    let (status, _, body) = send(&gcs, export_request(&json!([]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "no_sorties_chosen");

    let keys: Vec<Value> = (0..=200)
        .map(|at| json!({"device_id": DEVICE, "sortie_id": format!("3-20261208T{at:06}Z")}))
        .collect();
    let (status, _, body) = send(&gcs, export_request(&json!(keys))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "too_many_sorties");
}

#[tokio::test]
async fn an_export_is_a_named_download_listing_the_mounted_cameras() {
    let gcs = gcs().await;
    hold_one(&gcs).await;
    let (status, disposition, body) = send(
        &gcs,
        export_request(&json!([{"device_id": DEVICE, "sortie_id": S1}])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disposition = disposition.expect("a content-disposition header");
    assert!(
        disposition.starts_with("attachment; filename=\"sorties-")
            && disposition.ends_with(".simisortie\""),
        "{disposition}"
    );
    let mut opened = archive::open(Cursor::new(body)).unwrap();
    let sortie = &opened.sorties[0];
    assert_eq!(
        sortie.context.cameras.status,
        archive::ContextStatus::Included
    );
    assert_eq!(
        sortie.context.flown_plan.status,
        archive::ContextStatus::Unavailable,
        "the test fleet knows no flown plan"
    );
    let name = format!("{}{}", sortie.prefix(), archive::CAMERAS);
    let mut cameras = Vec::new();
    opened.extract(&name, &mut cameras).unwrap();
    let cameras: Value = serde_json::from_slice(&cameras).unwrap();
    assert_eq!(cameras["basis"], "mounted_at_export");
}

fn import_request(length: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/import"))
        .header("host", "localhost")
        .header("content-type", "application/octet-stream");
    if let Some(length) = length {
        request = request.header("content-length", length);
    }
    request.body(Body::from(vec![0u8; 4])).unwrap()
}

#[tokio::test]
async fn an_import_needs_a_length_under_the_cap() {
    let gcs = gcs().await;
    let (status, _, body) = send(&gcs, import_request(None)).await;
    assert_eq!(status, StatusCode::LENGTH_REQUIRED);
    assert_eq!(code(&body), "length_required");

    let (status, _, body) = send(&gcs, import_request(Some("999999999999999"))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(code(&body), "archive_too_large");

    let (status, _, body) = send(&gcs, import_request(Some("4"))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "archive_invalid");
    assert_eq!(tree(&gcs.staging), Vec::<String>::new(), "staging removed");
}
