//! Model file download over HTTP (G5-23 section 2 table A).

mod support;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode, header};
use fleet_models::Seams;
use fleet_models::seams::{FsEvent, Point};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use support::g523::{
    Points, Received, error_body, fs_seam, header_text, large_model, next_chunk, overwrite,
    receive, seams, server_with,
};
use support::{ADMIN, OPERATOR, Server, request, sha256_hex};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

/// The producer's read size.
const CHUNK: usize = 256 * 1024;
const UPLOAD: &str = "fleet.models.upload";
const FOREIGN_STORE_ID: &str = "0123456789abcdef0123456789abcdef";
const MARKER: &str = "simi-model-store.json";

fn file_path(sha256: &str) -> String {
    format!("/models/{sha256}/file")
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let padded = [
            group[0],
            group.get(1).copied().unwrap_or(0),
            group.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(padded[0]) << 16) | (u32::from(padded[1]) << 8) | u32::from(padded[2]);
        for at in 0..4 {
            if at <= group.len() {
                out.push(TABLE[(n >> (18 - 6 * at)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn repr_digest(data: &[u8]) -> String {
    let digest: Vec<u8> = Sha256::digest(data).iter().copied().collect();
    format!("sha-256=:{}:", base64(&digest))
}

/// The A1 headers. `filename` must hold only RFC 8187 attr-chars, so both forms read the same.
fn assert_file_headers(headers: &HeaderMap, data: &[u8], filename: &str) {
    let sha256 = sha256_hex(data);
    let expect = [
        ("content-type", "application/octet-stream".to_owned()),
        ("content-length", data.len().to_string()),
        (
            "content-disposition",
            format!("attachment; filename=\"{filename}\"; filename*=UTF-8''{filename}"),
        ),
        ("etag", format!("\"{sha256}\"")),
        ("repr-digest", repr_digest(data)),
        ("cache-control", "no-store".to_owned()),
        ("x-content-type-options", "nosniff".to_owned()),
        ("accept-ranges", "none".to_owned()),
    ];
    for (name, value) in expect {
        assert_eq!(
            header_text(headers, name),
            Some(value),
            "header {name}: {headers:?}"
        );
    }
    assert_eq!(
        header_text(headers, "transfer-encoding"),
        None,
        "an explicit Content-Length and no Transfer-Encoding"
    );
}

fn assert_bytes(got: &[u8], want: &[u8], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: body length");
    assert!(got == want, "{what}: body bytes equal the uploaded bytes");
}

/// A 200 whose body ends cleanly with exactly `data`.
async fn assert_full(response: Response<Body>, data: &[u8], what: &str) {
    assert_eq!(response.status(), StatusCode::OK, "{what}");
    let received = receive(response.into_body()).await;
    assert_eq!(received.end, Ok(()), "{what}: the body ends cleanly");
    assert_bytes(&received.bytes, data, what);
}

/// A 200 whose body ends with an error frame short of `len` bytes.
async fn assert_cut(response: Response<Body>, len: usize, what: &str) -> Received {
    assert_eq!(response.status(), StatusCode::OK, "{what}");
    let received = receive(response.into_body()).await;
    assert_cut_body(&received, len, what);
    received
}

fn assert_cut_body(received: &Received, len: usize, what: &str) {
    assert!(
        received.end.is_err(),
        "{what}: the body ends with an error frame, never a clean end"
    );
    assert!(
        received.bytes.len() < len,
        "{what}: {} of {len} bytes arrived; the last chunk never does",
        received.bytes.len()
    );
}

async fn assert_refused(response: Response<Body>, status: StatusCode, code: &str) -> Value {
    let (got, body) = error_body(response).await;
    assert_eq!(got, status, "{body}");
    assert_eq!(body["code"], code, "{body}");
    body
}

async fn assert_corrupt(response: Response<Body>, reason: &str) {
    let body = assert_refused(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "model_file_corrupt",
    )
    .await;
    assert_eq!(body["params"], json!({ "reason": reason }), "{body}");
}

async fn assert_revoked(server: &Server, response: Response<Body>, sha256: &str) {
    let body = assert_refused(response, StatusCode::CONFLICT, "model_revoked").await;
    assert_eq!(
        body["params"],
        json!({ "revoked_at_ms": revoked_at(server, sha256).await }),
        "{body}"
    );
}

async fn assert_store_unavailable(server: &Server, response: Response<Body>) {
    let body = assert_refused(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    )
    .await;
    assert_eq!(
        body["params"],
        json!({ "path": server.default_store().display().to_string() }),
        "{body}"
    );
}

async fn revoked_at(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT revoked_at FROM model_revocations WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn store_state(server: &Server) -> Value {
    server.ai_settings().await["model_store"]["state"].clone()
}

/// A `.pt` model of `chunks` full chunks and a short tail, distinct per `n`.
fn big_data(n: u32, chunks: usize) -> Vec<u8> {
    large_model(n, chunks * CHUNK + 1000 + n as usize)
}

async fn upload_big(server: &Server, n: u32, chunks: usize) -> (String, Vec<u8>) {
    let data = big_data(n, chunks);
    let (sha256, _) = server.upload(&format!("big-{n}.pt"), &data).await;
    (sha256, data)
}

async fn approve(server: &Server, sha256: &str) {
    let (status, body) = server.bench(sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = server.token(sha256).await;
    let (status, body) = server.approve(sha256, &token, "bench passed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn revoke(server: &Server, sha256: &str) {
    let (status, body) = server.revoke(sha256, "field failure").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");
}

async fn archive(server: &Server, sha256: &str) {
    let (status, body) = server.archive(sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
}

async fn delete(server: &Server, sha256: &str) {
    let (status, body) = server.delete_model(sha256).await;
    assert_eq!(status, StatusCode::OK, "delete: {body}");
}

/// Re-uploads `data` as an existing model and checks the upload restored its file.
async fn reupload_restores(server: &Server, filename: &str, data: &[u8], sha256: &str) {
    let (status, body) = server.upload_raw(filename, data).await;
    assert_eq!(status, StatusCode::OK, "the existing model answers: {body}");
    assert_eq!(body["sha256"], sha256, "{body}");
    let audit = server.audit(UPLOAD).await;
    let (result, outcome) = audit.last().expect("the re-upload is audited");
    assert_eq!(result, "accepted");
    assert_eq!(outcome["file_restored"], true, "{outcome}");
}

fn spawn_request(server: &Server, request: Request<Body>) -> JoinHandle<Response<Body>> {
    let router = server.router.clone();
    tokio::spawn(async move { router.oneshot(request).await.unwrap() })
}

fn get_request(sha256: &str, actor: &str) -> Request<Body> {
    request(Method::GET, &file_path(sha256), actor)
        .body(Body::empty())
        .unwrap()
}

fn spawn_download(server: &Server, sha256: &str) -> JoinHandle<Response<Body>> {
    spawn_request(server, get_request(sha256, OPERATOR))
}

fn checked(sha256: &str) -> impl Fn(&Point) -> bool + Send + Sync + 'static {
    let sha256 = sha256.to_owned();
    move |point| matches!(point, Point::DownloadChecked { sha256: at } if *at == sha256)
}

/// Four downloads of `sha256` that hold the four slots: the producer of a file of several
/// chunks cannot finish while nobody reads.
async fn hold_slots(server: &Server, sha256: &str) -> Vec<Response<Body>> {
    let mut held = Vec::new();
    for at in 0..4 {
        let response = server.download(sha256, OPERATOR).await;
        assert_eq!(response.status(), StatusCode::OK, "download {at} streams");
        held.push(response);
    }
    held
}

async fn assert_busy(response: Response<Body>) {
    let retry_after = header_text(response.headers(), "retry-after");
    let body = assert_refused(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_downloads_busy",
    )
    .await;
    assert_eq!(body["params"], json!({ "limit": 4 }), "{body}");
    assert_eq!(retry_after.as_deref(), Some("5"), "Retry-After: 5");
}

/// Flips the byte at `offset`, keeping the file's length.
fn flip_byte(path: &Path, offset: u64) {
    let current = std::fs::read(path).unwrap()[offset as usize];
    overwrite(path, offset, &[!current]);
}

fn set_mtime(path: &Path, secs: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn set_len(path: &Path, len: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(len).unwrap();
}

#[tokio::test]
async fn a_pending_model_downloads_as_uploaded() {
    let server = server_with(Seams::default()).await;
    let data = big_data(1, 3);
    let (sha256, _) = server.upload("det-1.pt", &data).await;

    let response = server.download(&sha256, OPERATOR).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_file_headers(response.headers(), &data, "det-1.pt");
    assert_full(response, &data, "a pending model").await;
}

#[tokio::test]
async fn approved_and_archived_models_download() {
    let server = server_with(Seams::default()).await;
    let (approved, _) = server.approved(1).await;
    let (approved_archived, _) = server.approved(2).await;
    archive(&server, &approved_archived).await;
    let (pending_archived, _) = server.onnx(3).await;
    archive(&server, &pending_archived).await;

    for (sha256, n, what) in [
        (&approved, 1, "approved"),
        (&approved_archived, 2, "approved and archived"),
        (&pending_archived, 3, "pending and archived"),
    ] {
        let response = server.download(sha256, OPERATOR).await;
        assert_full(response, &support::onnx_model(n), what).await;
    }
}

#[tokio::test]
async fn operators_and_admins_download() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 2).await;

    for actor in [OPERATOR, ADMIN] {
        let response = server.download(&sha256, actor).await;
        assert_full(response, &data, actor).await;
    }
}

#[tokio::test]
async fn a_revoked_model_is_not_downloaded() {
    let server = server_with(Seams::default()).await;
    let (live, _) = server.approved(1).await;
    revoke(&server, &live).await;
    let (archived, _) = server.approved(2).await;
    revoke(&server, &archived).await;
    archive(&server, &archived).await;
    let (deleted, _) = server.approved(3).await;
    revoke(&server, &deleted).await;
    archive(&server, &deleted).await;
    delete(&server, &deleted).await;
    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM models WHERE sha256 = '{deleted}'"
            ))
            .await,
        0,
        "only the tombstone is left"
    );

    for sha256 in [&live, &archived, &deleted] {
        let response = server.download(sha256, OPERATOR).await;
        assert_revoked(&server, response, sha256).await;
    }
}

#[tokio::test]
async fn only_lowercase_sha256_names_a_model() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    let unknown = sha256_hex(b"never uploaded");

    for name in [
        unknown,
        sha256.to_uppercase(),
        sha256[..63].to_owned(),
        format!("{sha256}0"),
    ] {
        let response = server.download(&name, OPERATOR).await;
        assert_refused(response, StatusCode::NOT_FOUND, "unknown_model").await;
    }
    let response = server.download(&sha256, OPERATOR).await;
    assert_full(response, &support::onnx_model(1), "the lowercase name").await;
}

#[tokio::test]
async fn path_parameters_never_reach_the_filesystem() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    std::fs::write(server.dir.path().join("planted"), b"PLANTED").unwrap();
    std::fs::write(
        server.dir.path().join("gcs-secrets.json"),
        b"{\"secret\":1}",
    )
    .unwrap();

    let names = [
        "..%2F..%2Fgcs.db".to_owned(),
        "..%2Fgcs.db".to_owned(),
        "..%5Cgcs-secrets.json".to_owned(),
        "..%5C..%5Cgcs-secrets.json".to_owned(),
        "%2e%2e".to_owned(),
        "%2e%2e%2fplanted".to_owned(),
        "..%2Fplanted".to_owned(),
        "..%2F..%2Fplanted".to_owned(),
        "CON".to_owned(),
        "aux.onnx".to_owned(),
        format!("{sha256}:stream"),
        format!("{sha256}%00"),
    ];
    for name in &names {
        let response = server.download(name, OPERATOR).await;
        let (status, body) = error_body(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {body}");
        assert_eq!(body["code"], "unknown_model", "{name}: {body}");
    }
}

#[tokio::test]
async fn a_missing_file_is_404() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    std::fs::remove_file(server.blob(&sha256)).unwrap();

    for attempt in ["first", "second"] {
        let response = server.download(&sha256, OPERATOR).await;
        let (status, body) = error_body(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{attempt}: {body}");
        assert_eq!(body["code"], "model_file_missing", "{attempt}: {body}");
    }
    assert_eq!(
        store_state(&server).await,
        json!({ "state": "available" }),
        "a missing blob under a healthy store leaves the store available"
    );
}

#[tokio::test]
async fn a_truncated_file_is_refused_before_any_byte() {
    let server = server_with(Seams::default()).await;
    let (shorter, short_data) = upload_big(&server, 1, 2).await;
    let (longer, long_data) = upload_big(&server, 2, 2).await;
    set_len(&server.blob(&shorter), short_data.len() as u64 - 1);
    set_len(&server.blob(&longer), long_data.len() as u64 + 1);

    for sha256 in [&shorter, &longer] {
        let response = server.download(sha256, OPERATOR).await;
        assert_corrupt(response, "size_mismatch").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_blob_is_refused() {
    let server = server_with(Seams::default()).await;
    let (same_size, data) = upload_big(&server, 1, 2).await;
    let (anywhere, _) = upload_big(&server, 2, 2).await;
    let copy = server.dir.path().join("copy-of-the-blob");
    std::fs::write(&copy, &data).unwrap();
    std::fs::remove_file(server.blob(&same_size)).unwrap();
    std::os::unix::fs::symlink(&copy, server.blob(&same_size)).unwrap();
    std::fs::remove_file(server.blob(&anywhere)).unwrap();
    std::os::unix::fs::symlink(server.dir.path().join("gcs.db"), server.blob(&anywhere)).unwrap();

    for sha256 in [&same_size, &anywhere] {
        let response = server.download(sha256, OPERATOR).await;
        assert_corrupt(response, "not_a_regular_file").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_fifo_blob_is_refused_without_blocking() {
    let server = server_with(Seams::default()).await;
    let (fifo, _) = upload_big(&server, 1, 2).await;
    let (other, other_data) = upload_big(&server, 2, 2).await;
    std::fs::remove_file(server.blob(&fifo)).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(server.blob(&fifo))
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo");

    for _attempt in ["first", "second"] {
        let response = server.download(&fifo, OPERATOR).await;
        assert_corrupt(response, "not_a_regular_file").await;
    }
    let response = server.download(&other, OPERATOR).await;
    assert_full(response, &other_data, "another model after the FIFO").await;
}

#[tokio::test]
async fn a_changed_byte_never_completes_a_download() {
    let server = server_with(Seams::default()).await;
    let (large, large_data) = upload_big(&server, 1, 3).await;
    let small_data = large_model(2, 1000);
    let (small, _) = server.upload("small-2.pt", &small_data).await;
    flip_byte(&server.blob(&large), CHUNK as u64 + 10);
    flip_byte(&server.blob(&small), 500);
    let changed = std::fs::read(server.blob(&large)).unwrap();

    let response = server.download(&large, OPERATOR).await;
    assert_eq!(
        header_text(response.headers(), "content-length"),
        Some(large_data.len().to_string())
    );
    let received = assert_cut(response, large_data.len(), "a changed byte").await;
    assert!(
        received.bytes == changed[..received.bytes.len()],
        "the bytes before the cut are the file's"
    );

    let response = server.download(&small, OPERATOR).await;
    let received = assert_cut(response, small_data.len(), "a changed byte, one chunk").await;
    assert!(
        received.bytes.is_empty(),
        "a file of one chunk sends zero body bytes, got {}",
        received.bytes.len()
    );

    for sha256 in [&large, &small] {
        let response = server.download(sha256, OPERATOR).await;
        assert_corrupt(response, "digest_mismatch").await;
    }
}

#[tokio::test]
async fn a_known_corrupt_file_is_refused_until_it_changes() {
    let server = server_with(Seams::default()).await;
    let data = large_model(1, 4096);
    let (sha256, _) = server.upload("det-1.pt", &data).await;
    let blob = server.blob(&sha256);
    flip_byte(&blob, 100);
    set_mtime(&blob, 1_500_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_cut(
        response,
        data.len(),
        "the first download of the changed file",
    )
    .await;

    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    std::fs::write(&blob, &data).unwrap();
    set_mtime(&blob, 1_500_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    set_mtime(&blob, 1_600_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_full(
        response,
        &data,
        "a file whose modified time changed is checked again",
    )
    .await;

    flip_byte(&blob, 100);
    set_mtime(&blob, 1_700_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_cut(response, data.len(), "the file changed again").await;
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    append(&blob, b"x");
    set_mtime(&blob, 1_700_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "size_mismatch").await;
}

#[tokio::test]
async fn a_restore_landing_mid_stream_is_not_marked_with_the_old_stamp() {
    let server = server_with(Seams::default()).await;
    let data = big_data(1, 6);
    let (sha256, _) = server.upload("big-1.pt", &data).await;
    let blob = server.blob(&sha256);
    flip_byte(&blob, 10);
    set_mtime(&blob, 1_000_000_000);

    let first = server.download(&sha256, OPERATOR).await;
    let second = server.download(&sha256, OPERATOR).await;
    assert_cut(first, data.len(), "the first download marks the file").await;
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;
    reupload_restores(&server, "big-1.pt", &data, &sha256).await;
    assert_cut(second, data.len(), "the second download read the old file").await;

    let response = server.download(&sha256, OPERATOR).await;
    assert_full(
        response,
        &data,
        "the restored file is not marked with the old file's stamp",
    )
    .await;
}

#[tokio::test]
async fn a_reupload_restores_a_bad_file() {
    let server = server_with(Seams::default()).await;
    let (missing, missing_data) = upload_big(&server, 1, 2).await;
    let (wrong_length, wrong_length_data) = upload_big(&server, 2, 2).await;
    let (marked, marked_data) = upload_big(&server, 3, 2).await;

    std::fs::remove_file(server.blob(&missing)).unwrap();
    let response = server.download(&missing, OPERATOR).await;
    assert_refused(response, StatusCode::NOT_FOUND, "model_file_missing").await;

    set_len(&server.blob(&wrong_length), 10);
    let response = server.download(&wrong_length, OPERATOR).await;
    assert_corrupt(response, "size_mismatch").await;

    flip_byte(&server.blob(&marked), 10);
    let response = server.download(&marked, OPERATOR).await;
    assert_cut(response, marked_data.len(), "the mark").await;
    let response = server.download(&marked, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    for (sha256, n, data) in [
        (&missing, 1, &missing_data),
        (&wrong_length, 2, &wrong_length_data),
        (&marked, 3, &marked_data),
    ] {
        reupload_restores(&server, &format!("big-{n}.pt"), data, sha256).await;
        let response = server.download(sha256, OPERATOR).await;
        assert_full(response, data, &format!("model {n} after its re-upload")).await;
    }

    #[cfg(unix)]
    {
        let (linked, linked_data) = upload_big(&server, 4, 2).await;
        let copy = server.dir.path().join("copy-of-the-blob");
        std::fs::write(&copy, &linked_data).unwrap();
        std::fs::remove_file(server.blob(&linked)).unwrap();
        std::os::unix::fs::symlink(&copy, server.blob(&linked)).unwrap();
        let response = server.download(&linked, OPERATOR).await;
        assert_corrupt(response, "not_a_regular_file").await;

        reupload_restores(&server, "big-4.pt", &linked_data, &linked).await;
        assert!(
            std::fs::symlink_metadata(server.blob(&linked))
                .unwrap()
                .is_file(),
            "the link is replaced by a regular file"
        );
        let response = server.download(&linked, OPERATOR).await;
        assert_full(
            response,
            &linked_data,
            "the linked blob after its re-upload",
        )
        .await;
    }
}

#[tokio::test]
async fn a_reupload_clears_a_mark_even_with_the_same_stamp() {
    let server = server_with(Seams::default()).await;
    let data = large_model(1, 4096);
    let (sha256, _) = server.upload("det-1.pt", &data).await;
    let blob = server.blob(&sha256);
    flip_byte(&blob, 100);
    set_mtime(&blob, 1_500_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_cut(response, data.len(), "the mark").await;
    std::fs::write(&blob, &data).unwrap();
    set_mtime(&blob, 1_500_000_000);
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    reupload_restores(&server, "det-1.pt", &data, &sha256).await;
    set_mtime(&blob, 1_500_000_000);

    let response = server.download(&sha256, OPERATOR).await;
    assert_full(
        response,
        &data,
        "the re-upload cleared the mark although the stamp is the marked one",
    )
    .await;
}

#[tokio::test]
async fn a_revoke_cuts_a_download_in_flight() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (streaming, data) = upload_big(&server, 1, 8).await;
    approve(&server, &streaming).await;
    let (subscribed, _) = upload_big(&server, 2, 2).await;
    approve(&server, &subscribed).await;

    let response = server.download(&streaming, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = next_chunk(&mut body).await.expect("a first chunk");
    revoke(&server, &streaming).await;
    let rest = receive(body).await;
    let total = first.len() + rest.bytes.len();
    assert!(
        rest.end.is_err(),
        "the revoke cuts the body with an error frame"
    );
    assert!(
        total < data.len(),
        "{total} of {} bytes arrived after the revoke",
        data.len()
    );

    let pause = points.hold({
        let sha256 = subscribed.clone();
        move |point| matches!(point, Point::DownloadSubscribed { sha256: at } if *at == sha256)
    });
    let download = spawn_download(&server, &subscribed);
    pause.entered.notified().await;
    revoke(&server, &subscribed).await;
    pause.release.notify_one();
    let response = download.await.unwrap();
    assert_revoked(&server, response, &subscribed).await;
}

#[tokio::test]
async fn a_revoke_between_check_and_stream_is_caught() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (sha256, data) = upload_big(&server, 1, 4).await;
    approve(&server, &sha256).await;

    let pause = points.hold(checked(&sha256));
    let download = spawn_download(&server, &sha256);
    pause.entered.notified().await;
    revoke(&server, &sha256).await;
    pause.release.notify_one();

    let response = download.await.unwrap();
    assert_cut(response, data.len(), "a revoke after the lifecycle read").await;
}

#[tokio::test]
async fn archive_does_not_cut_a_download() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 8).await;

    let response = server.download(&sha256, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = next_chunk(&mut body).await.expect("a first chunk");
    archive(&server, &sha256).await;
    let rest = receive(body).await;

    assert_eq!(rest.end, Ok(()), "the download completes");
    assert_bytes(
        &[first.to_vec(), rest.bytes].concat(),
        &data,
        "archived mid-stream",
    );
}

#[tokio::test]
async fn a_delete_does_not_corrupt_a_download_in_flight() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 8).await;
    archive(&server, &sha256).await;

    let response = server.download(&sha256, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = next_chunk(&mut body).await.expect("a first chunk");
    delete(&server, &sha256).await;
    let rest = receive(body).await;

    assert_eq!(rest.end, Ok(()), "the open handle keeps the file");
    assert_bytes(
        &[first.to_vec(), rest.bytes].concat(),
        &data,
        "deleted mid-stream",
    );
    let response = server.download(&sha256, OPERATOR).await;
    assert_refused(response, StatusCode::NOT_FOUND, "unknown_model").await;
}

#[tokio::test]
async fn a_delete_between_check_and_open_is_404() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (sha256, _) = upload_big(&server, 1, 2).await;
    archive(&server, &sha256).await;

    let pause = points.hold(checked(&sha256));
    let download = spawn_download(&server, &sha256);
    pause.entered.notified().await;
    delete(&server, &sha256).await;
    pause.release.notify_one();

    let response = download.await.unwrap();
    assert_refused(response, StatusCode::NOT_FOUND, "unknown_model").await;
}

#[tokio::test]
async fn a_revoked_delete_between_check_and_open_is_409() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (sha256, _) = upload_big(&server, 1, 2).await;
    approve(&server, &sha256).await;

    let pause = points.hold(checked(&sha256));
    let download = spawn_download(&server, &sha256);
    pause.entered.notified().await;
    revoke(&server, &sha256).await;
    archive(&server, &sha256).await;
    delete(&server, &sha256).await;
    pause.release.notify_one();

    let response = download.await.unwrap();
    assert_revoked(&server, response, &sha256).await;
}

#[tokio::test]
async fn a_cancelled_download_frees_its_slot() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 8).await;
    let mut bodies: Vec<Body> = hold_slots(&server, &sha256)
        .await
        .into_iter()
        .map(Response::into_body)
        .collect();
    for body in &mut bodies {
        next_chunk(body).await.expect("a first chunk");
    }
    assert_busy(server.download(&sha256, OPERATOR).await).await;

    drop(bodies);

    let accepted = loop {
        let response = server.download(&sha256, OPERATOR).await;
        if response.status() == StatusCode::OK {
            break response;
        }
        assert_busy(response).await;
        tokio::task::yield_now().await;
    };
    assert_full(accepted, &data, "the download after the cancels").await;
}

#[tokio::test]
async fn downloads_are_capped() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 8).await;
    let held = hold_slots(&server, &sha256).await;

    assert_busy(server.download(&sha256, OPERATOR).await).await;

    for (at, response) in held.into_iter().enumerate() {
        assert_full(response, &data, &format!("held download {at}")).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_reader_is_cut_after_60_s() {
    // The clock moves only once every held producer waits on its client: a producer still
    // reading the file when the clock jumps would start its 60 s after the jump (#179).
    let (waiting_tx, mut waiting) = tokio::sync::watch::channel(0usize);
    let server = server_with(Seams {
        point: Some(Arc::new(move |point| {
            if matches!(point, Point::DownloadWaiting { .. }) {
                waiting_tx.send_modify(|count| *count += 1);
            }
            Box::pin(async {})
        })),
        ..Seams::default()
    })
    .await;
    let (sha256, data) = upload_big(&server, 1, 8).await;
    let held = hold_slots(&server, &sha256).await;
    assert_busy(server.download(&sha256, OPERATOR).await).await;
    waiting.wait_for(|count| *count >= 4).await.unwrap();

    tokio::time::advance(Duration::from_secs(59)).await;
    assert_busy(server.download(&sha256, OPERATOR).await).await;

    tokio::time::advance(Duration::from_secs(2)).await;
    for (at, response) in held.into_iter().enumerate() {
        let received = receive(response.into_body()).await;
        assert_cut_body(&received, data.len(), &format!("stalled download {at}"));
    }
    let mut accepted = None;
    for _ in 0..100 {
        let response = server.download(&sha256, OPERATOR).await;
        if response.status() == StatusCode::OK {
            accepted = Some(response);
            break;
        }
        assert_busy(response).await;
        tokio::task::yield_now().await;
    }
    let accepted = accepted.expect("the stalled downloads freed their slots");
    let received = receive(accepted.into_body()).await;
    assert_eq!(received.end, Ok(()), "a reading client completes");
    assert_bytes(&received.bytes, &data, "after the stall cut");
}

#[tokio::test]
async fn two_downloads_of_one_model_both_complete() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 6).await;

    let first = server.download(&sha256, OPERATOR).await;
    let second = server.download(&sha256, OPERATOR).await;

    assert_full(first, &data, "the first download").await;
    assert_full(second, &data, "the second download").await;
}

#[tokio::test]
async fn range_requests_get_the_whole_file() {
    let server = server_with(Seams::default()).await;
    let data = big_data(1, 2);
    let (sha256, _) = server.upload("big-1.pt", &data).await;

    for if_range in [None, Some(format!("\"{sha256}\""))] {
        let mut builder =
            request(Method::GET, &file_path(&sha256), OPERATOR).header(header::RANGE, "bytes=10-");
        if let Some(tag) = &if_range {
            builder = builder.header(header::IF_RANGE, tag);
        }
        let response = server.respond(builder.body(Body::empty()).unwrap()).await;
        let what = format!("Range with If-Range {if_range:?}");
        assert_eq!(response.status(), StatusCode::OK, "{what}");
        assert_eq!(
            header_text(response.headers(), "content-range"),
            None,
            "{what}"
        );
        assert_file_headers(response.headers(), &data, "big-1.pt");
        assert_full(response, &data, &what).await;
    }
}

#[tokio::test]
async fn head_answers_headers_only_and_takes_no_slot() {
    let server = server_with(Seams::default()).await;
    let (busy, _) = upload_big(&server, 1, 8).await;
    let data = big_data(2, 3);
    let (sha256, _) = server.upload("big-2.pt", &data).await;
    let _held = hold_slots(&server, &busy).await;

    for at in 0..2 {
        let response = server
            .respond(
                request(Method::HEAD, &file_path(&sha256), OPERATOR)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK, "HEAD {at}");
        assert_file_headers(response.headers(), &data, "big-2.pt");
        let received = receive(response.into_body()).await;
        assert_eq!(received.end, Ok(()));
        assert!(received.bytes.is_empty(), "HEAD carries no body");
    }
    assert_busy(server.download(&sha256, OPERATOR).await).await;
}

#[tokio::test]
async fn an_empty_model_downloads() {
    let server = server_with(Seams::default()).await;
    let (empty, _) = server.upload("empty.engine", &[]).await;
    let (busy, _) = upload_big(&server, 1, 8).await;
    let _held = hold_slots(&server, &busy).await;

    let response = server.download(&empty, OPERATOR).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_file_headers(response.headers(), &[], "empty.engine");
    assert_eq!(
        header_text(response.headers(), "repr-digest").as_deref(),
        Some("sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:"),
        "the digest of the empty input"
    );
    assert_full(response, &[], "an empty model, with every slot taken").await;
}

#[tokio::test]
async fn an_empty_revoked_model_is_409() {
    let server = server_with(Seams::default()).await;
    let (revoked, _) = server.upload("empty.engine", &[]).await;
    approve(&server, &revoked).await;
    revoke(&server, &revoked).await;
    let response = server.download(&revoked, OPERATOR).await;
    assert_revoked(&server, response, &revoked).await;

    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (late, _) = server.upload("empty.engine", &[]).await;
    approve(&server, &late).await;
    let pause = points.hold(checked(&late));
    let download = spawn_download(&server, &late);
    pause.entered.notified().await;
    revoke(&server, &late).await;
    pause.release.notify_one();
    let response = download.await.unwrap();
    assert_revoked(&server, response, &late).await;
}

#[tokio::test]
async fn a_large_model_streams_in_bounded_chunks() {
    let requested = Arc::new(AtomicUsize::new(0));
    let taken = Arc::new(AtomicUsize::new(0));
    let most_ahead = Arc::new(AtomicUsize::new(0));
    let seam = fs_seam({
        let (requested, taken, most_ahead) = (
            Arc::clone(&requested),
            Arc::clone(&taken),
            Arc::clone(&most_ahead),
        );
        move |event| {
            if let FsEvent::BlobRead { len, .. } = event {
                let total = requested.fetch_add(*len, Ordering::SeqCst) + *len;
                let ahead = total.saturating_sub(taken.load(Ordering::SeqCst));
                most_ahead.fetch_max(ahead, Ordering::SeqCst);
            }
            Ok(())
        }
    });
    let server = server_with(seams(&Points::default(), seam)).await;
    let data = large_model(1, 64 * 1024 * 1024);
    let (sha256, _) = server.upload("large-1.pt", &data).await;
    drop(data);

    let response = server.download(&sha256, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut hasher = Sha256::new();
    let mut total = 0usize;
    while let Some(chunk) = next_chunk(&mut body).await {
        total += chunk.len();
        taken.store(total, Ordering::SeqCst);
        hasher.update(&chunk);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    assert_eq!(total, 64 * 1024 * 1024, "the whole body arrived");
    assert_eq!(
        digest, sha256,
        "the client's sha256 of the body is the model's"
    );
    assert!(
        requested.load(Ordering::SeqCst) >= total,
        "the producer read the blob through its read seam"
    );
    let most_ahead = most_ahead.load(Ordering::SeqCst);
    assert!(
        most_ahead <= 4 * CHUNK,
        "the producer ran {most_ahead} bytes ahead of the body; at most two chunks held \
         (one queued, one held back), one being read and one taken but not yet counted"
    );
}

#[tokio::test]
async fn downloads_wait_for_an_available_store() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    std::fs::write(
        server.default_store().join(MARKER),
        json!({ "store_id": FOREIGN_STORE_ID }).to_string(),
    )
    .unwrap();
    let server = server.restart_with(Seams::default()).await;
    assert_eq!(
        store_state(&server).await,
        json!({ "state": "unavailable", "reason": "not_this_store" })
    );

    let response = server.download(&sha256, OPERATOR).await;

    assert_store_unavailable(&server, response).await;
}

#[tokio::test]
async fn a_store_failure_is_not_a_pass() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (sha256, data) = upload_big(&server, 1, 3).await;

    let pause = points.hold({
        let sha256 = sha256.clone();
        move |point| matches!(point, Point::DownloadFinalCheck { sha256: at } if *at == sha256)
    });
    let response = server.download(&sha256, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let reader = tokio::spawn(receive(response.into_body()));
    pause.entered.notified().await;
    server.store.clone().close().await.unwrap();
    pause.release.notify_one();
    let received = reader.await.unwrap();
    assert_cut_body(&received, data.len(), "a failed final revocation read");

    let response = server.download(&sha256, OPERATOR).await;
    assert_refused(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
    )
    .await;
}

#[tokio::test]
async fn a_file_that_changes_length_while_streaming_is_cut() {
    let server = server_with(Seams::default()).await;
    let (grows, grows_data) = upload_big(&server, 1, 16).await;
    let (shrinks, shrinks_data) = upload_big(&server, 2, 16).await;

    for (sha256, data, change) in [
        (&grows, &grows_data, "grows"),
        (&shrinks, &shrinks_data, "shrinks"),
    ] {
        let response = server.download(sha256, OPERATOR).await;
        assert_eq!(response.status(), StatusCode::OK, "{change}");
        let mut body = response.into_body();
        let first = next_chunk(&mut body).await.expect("a first chunk");
        let blob = server.blob(sha256);
        if change == "grows" {
            append(&blob, b"bytes after the recorded size");
        } else {
            set_len(&blob, 5 * CHUNK as u64);
        }
        let rest = receive(body).await;
        assert!(
            rest.end.is_err(),
            "a file that {change} while streaming is cut with an error frame"
        );
        let total = first.len() + rest.bytes.len();
        assert!(
            total < data.len(),
            "{change}: {total} of {} bytes arrived",
            data.len()
        );
    }
}

#[tokio::test]
async fn a_revoke_whose_client_left_still_cuts_the_download() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (sha256, data) = upload_big(&server, 1, 8).await;
    approve(&server, &sha256).await;
    let committed = points.hold({
        let sha256 = sha256.clone();
        move |point| matches!(point, Point::RevokeCommitted { sha256: at } if *at == sha256)
    });

    let response = server.download(&sha256, OPERATOR).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = next_chunk(&mut body).await.expect("a first chunk");
    let revoke_request = request(Method::POST, &format!("/models/{sha256}/revoke"), ADMIN)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "reason": "field failure" }).to_string()))
        .unwrap();
    let revoke_task = spawn_request(&server, revoke_request);
    committed.entered.notified().await;
    revoke_task.abort();
    assert!(
        revoke_task.await.unwrap_err().is_cancelled(),
        "the revoke's client left before its handler resumed"
    );
    committed.release.notify_one();

    let rest = receive(body).await;
    assert!(rest.end.is_err(), "the download never completes");
    let total = first.len() + rest.bytes.len();
    assert!(
        total < data.len(),
        "{total} of {} bytes arrived",
        data.len()
    );
    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM model_revocations WHERE sha256 = '{sha256}'"
            ))
            .await,
        1,
        "the revoke committed"
    );
}

#[tokio::test]
async fn a_restore_that_cannot_replace_an_open_blob_fails_cleanly() {
    let renames = Arc::new(AtomicUsize::new(0));
    let seam = fs_seam({
        let renames = Arc::clone(&renames);
        move |event| match event {
            FsEvent::RestoreRename { .. } => {
                renames.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
            _ => Ok(()),
        }
    });
    let server = server_with(seams(&Points::default(), seam)).await;
    let (sha256, data) = upload_big(&server, 1, 6).await;
    let blob = server.blob(&sha256);
    flip_byte(&blob, 10);
    let bad = std::fs::read(&blob).unwrap();

    let first = server.download(&sha256, OPERATOR).await;
    let streaming = server.download(&sha256, OPERATOR).await;
    assert_cut(first, data.len(), "the first download marks the file").await;
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;

    let (status, body) = server.upload_raw("big-1.pt", &data).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "internal_error", "{body}");
    assert!(
        renames.load(Ordering::SeqCst) >= 1,
        "the restore tried its rename"
    );

    assert_cut(
        streaming,
        data.len(),
        "the open download is still cut by its digest",
    )
    .await;
    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM models WHERE sha256 = '{sha256}'"
            ))
            .await,
        1,
        "the row stays"
    );
    assert!(std::fs::read(&blob).unwrap() == bad, "the old blob stays");
    let response = server.download(&sha256, OPERATOR).await;
    assert_corrupt(response, "digest_mismatch").await;
}

#[tokio::test]
async fn a_store_that_vanishes_answers_503_not_404() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    assert_eq!(store_state(&server).await, json!({ "state": "available" }));
    std::fs::remove_dir_all(server.default_store()).unwrap();

    let response = server.download(&sha256, OPERATOR).await;

    assert_store_unavailable(&server, response).await;
    assert_eq!(
        store_state(&server).await,
        json!({ "state": "unavailable", "reason": "missing" })
    );
    assert!(
        !server.default_store().exists(),
        "the vanished store is not created again"
    );
}

#[cfg(windows)]
fn attrib(flag: &str, path: &Path) {
    let output = std::process::Command::new("attrib")
        .arg(flag)
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "attrib {flag}: {output:?}");
}

#[cfg(windows)]
#[tokio::test]
async fn a_placeholder_blob_is_refused_as_unreadable() {
    let server = server_with(Seams::default()).await;
    let (sha256, data) = upload_big(&server, 1, 2).await;
    let blob = server.blob(&sha256);

    attrib("+O", &blob);
    let response = server.download(&sha256, OPERATOR).await;
    let body = assert_refused(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "model_file_unreadable",
    )
    .await;
    assert_eq!(body["params"], json!({ "reason": "placeholder" }), "{body}");

    attrib("-O", &blob);
    let response = server.download(&sha256, OPERATOR).await;
    assert_full(
        response,
        &data,
        "the refused placeholder was not marked corrupt",
    )
    .await;

    attrib("+O", &blob);
    let response = server.download(&sha256, OPERATOR).await;
    assert_refused(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "model_file_unreadable",
    )
    .await;
    reupload_restores(&server, "big-1.pt", &data, &sha256).await;
    let response = server.download(&sha256, OPERATOR).await;
    assert_full(response, &data, "the re-upload restored a real file").await;
}

#[cfg(unix)]
fn link_folder(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn link_folder(link: &Path, target: &Path) {
    let output = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink /J: {output:?}");
}

#[tokio::test]
async fn a_linked_blobs_folder_makes_the_store_unavailable() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    let blobs = server.default_store().join("blobs");
    let real_blobs = server.dir.path().join("real-blobs");
    std::fs::rename(&blobs, &real_blobs).unwrap();
    link_folder(&blobs, &real_blobs);
    let server = server.restart_with(Seams::default()).await;
    assert_eq!(
        store_state(&server).await,
        json!({ "state": "unavailable", "reason": "linked" }),
        "a linked blobs folder"
    );
    let response = server.download(&sha256, OPERATOR).await;
    assert_store_unavailable(&server, response).await;

    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    let root = server.default_store();
    let real_root = server.dir.path().join("real-store");
    std::fs::rename(&root, &real_root).unwrap();
    link_folder(&root, &real_root);
    let server = server.restart_with(Seams::default()).await;
    assert_eq!(
        store_state(&server).await,
        json!({ "state": "unavailable", "reason": "linked" }),
        "a linked store root"
    );
    let response = server.download(&sha256, OPERATOR).await;
    assert_store_unavailable(&server, response).await;
}
