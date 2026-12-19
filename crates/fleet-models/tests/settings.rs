//! AI thresholds, the model store view and availability, adoption, the pending-name table, and
//! uploads at a server stop (G5-23 section 2 tables C and D, rows F11 and F12).

mod support;

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::http::{Method, Request, StatusCode, header};
use fleet_models::seams::{FsEvent, Point};
use fleet_models::{GateError, ModelAiThresholds, Seams, Target};
use http_body_util::Full;
use serde_json::{Value, json};
use simi_store::rusqlite::OptionalExtension as _;
use simi_store::{Durability, StoreError};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

use support::g523::{
    Blocker, Points, error_body, fs_seam, large_model, seams, server_at, server_with,
};
use support::{ADMIN, OPERATOR, Server, onnx_model, request, sha256_hex};

const THRESHOLDS: &str = "fleet.ai_settings.thresholds";
const ADOPT: &str = "fleet.ai_settings.model_store_adopt";
const UPLOAD: &str = "fleet.models.upload";
const MARKER: &str = "simi-model-store.json";
const FOREIGN_STORE_ID: &str = "0123456789abcdef0123456789abcdef";
const BOUNDARY: &str = "simi-settings-boundary";

// ---------------------------------------------------------------------------------------------
// Helpers

fn thresholds(latency_ms: u32, fps_ratio: f64, drop_pct: f64) -> ModelAiThresholds {
    ModelAiThresholds {
        latency_ms,
        fps_ratio,
        drop_pct,
    }
}

fn defaults() -> ModelAiThresholds {
    thresholds(80, 0.8, 5.0)
}

fn as_json(values: ModelAiThresholds) -> Value {
    serde_json::to_value(values).unwrap()
}

fn put_request(body: &Value) -> Request<Body> {
    request(Method::PUT, "/ai-settings/thresholds", ADMIN)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn put_thresholds(server: &Server, actor: &str, body: &Value) -> (StatusCode, Value) {
    server
        .put_json("/ai-settings/thresholds", actor, body)
        .await
}

async fn stored_thresholds(server: &Server) -> ModelAiThresholds {
    server
        .store
        .read(|conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT latency_ms, fps_ratio, drop_pct FROM model_settings WHERE id = 1",
                [],
                |row| {
                    Ok(ModelAiThresholds {
                        latency_ms: row.get(0)?,
                        fps_ratio: row.get(1)?,
                        drop_pct: row.get(2)?,
                    })
                },
            )?)
        })
        .await
        .unwrap()
}

fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

async fn text(server: &Server, sql: &str) -> Option<String> {
    let sql = sql.to_owned();
    server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(
                conn.query_row(&sql, [], |row| row.get::<_, Option<String>>(0))
                    .optional()?
                    .flatten(),
            )
        })
        .await
        .unwrap()
}

async fn store_id(server: &Server) -> String {
    text(server, "SELECT store_id FROM model_settings WHERE id = 1")
        .await
        .expect("a store id")
}

async fn set_store_path(server: &Server, path: &Path) {
    let path = path_text(path);
    server
        .store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "UPDATE model_settings SET store_path = ?1 WHERE id = 1",
                [path],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// A pending name as a delete or a stopped upload leaves it (section 4.3).
async fn add_pending(server: &Server, sha256: &str, reason: &str) {
    let values = [sha256.to_owned(), reason.to_owned()];
    server
        .store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO model_blob_pending (sha256, reason, recorded_at) VALUES (?1, ?2, 0)",
                values,
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

async fn pending_rows(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM model_blob_pending WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn pending_reason(server: &Server, sha256: &str) -> Option<String> {
    text(
        server,
        &format!("SELECT reason FROM model_blob_pending WHERE sha256 = '{sha256}'"),
    )
    .await
}

async fn model_rows(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM models WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn store_view(server: &Server) -> Value {
    server.ai_settings().await["model_store"].clone()
}

fn available() -> Value {
    json!({ "state": "available" })
}

fn unavailable(reason: &str) -> Value {
    json!({ "state": "unavailable", "reason": reason })
}

fn path_text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn blob(root: &Path, sha256: &str) -> PathBuf {
    root.join("blobs").join(sha256)
}

/// Entry names in `dir`, sorted; empty when `dir` is absent.
fn names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn write_marker(root: &Path, store_id: &str) {
    std::fs::write(
        root.join(MARKER),
        json!({ "store_id": store_id }).to_string(),
    )
    .unwrap();
}

fn marker_of(root: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(root.join(MARKER)).expect("a marker file")).unwrap()
}

/// A store folder of the GCS whose store id is `store_id`, as a finished move leaves it.
fn mark(root: &Path, store_id: &str) {
    std::fs::create_dir_all(root.join("blobs")).unwrap();
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    write_marker(root, store_id);
}

fn copy_blob(from: &Path, to: &Path, sha256: &str) {
    std::fs::create_dir_all(to.join("blobs")).unwrap();
    std::fs::copy(blob(from, sha256), blob(to, sha256)).unwrap();
}

/// Writes a file named by the sha256 of `bytes` into `root/blobs` and answers the name.
fn plant(root: &Path, bytes: &[u8]) -> String {
    let sha256 = sha256_hex(bytes);
    std::fs::create_dir_all(root.join("blobs")).unwrap();
    std::fs::write(blob(root, &sha256), bytes).unwrap();
    sha256
}

/// Every file and folder under `root` with its bytes, links not followed.
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let key = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                out.insert(format!("{key}/"), Vec::new());
                walk(&path, root, out);
            } else {
                out.insert(key, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// `link` becomes a symlink (unix) or a junction (Windows, no privilege needed) to the folder
/// `target`.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J: {output:?}");
    }
}

async fn restart(server: Server) -> Server {
    server.restart_with(Seams::default()).await
}

async fn adopt(server: &Server) -> (StatusCode, Value) {
    server.post("/ai-settings/model-store/adopt", ADMIN).await
}

async fn move_to(server: &Server, path: &Path, discard_missing: bool) -> (StatusCode, Value) {
    server
        .put_json(
            "/ai-settings/model-store",
            ADMIN,
            &json!({ "path": path_text(path), "discard_missing": discard_missing }),
        )
        .await
}

/// Polls the view until the move is no longer copying and answers its `move` object.
async fn wait_move(server: &Server) -> Value {
    loop {
        let view = store_view(server).await;
        if view["move"]["state"] != "copying" {
            return view["move"].clone();
        }
        tokio::task::yield_now().await;
    }
}

async fn assert_upload_unavailable(server: &Server, n: u32, path: &Path) {
    let answer = server
        .upload_raw(&format!("det-{n}.onnx"), &onnx_model(n))
        .await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(
        answer.1["params"],
        json!({ "path": path_text(path) }),
        "{}",
        answer.1
    );
}

async fn archived(server: &Server, n: u32) -> String {
    let (sha256, _) = server.onnx(n).await;
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    sha256
}

/// An approved model revoked, archived and deleted: only its tombstone stays. Its bytes are
/// `onnx_model(n)`.
async fn tombstoned(server: &Server, n: u32) -> String {
    let (sha256, _) = server.approved(n).await;
    let (status, body) = server.revoke(&sha256, "field failure").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "delete: {body}");
    sha256
}

fn spawn_send(server: &Server, request: Request<Body>) -> JoinHandle<(StatusCode, Value)> {
    let router = server.router.clone();
    tokio::spawn(async move {
        let response = router.oneshot(request).await.unwrap();
        error_body(response).await
    })
}

fn get_request(path: &str, actor: &str) -> Request<Body> {
    request(Method::GET, path, actor)
        .body(Body::empty())
        .unwrap()
}

fn adopt_request() -> Request<Body> {
    request(Method::POST, "/ai-settings/model-store/adopt", ADMIN)
        .body(Body::empty())
        .unwrap()
}

fn form_head(filename: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes()
}

fn form_tail() -> Vec<u8> {
    format!("\r\n--{BOUNDARY}--\r\n").into_bytes()
}

fn upload_request(body: Body) -> Request<Body> {
    request(Method::POST, "/models", ADMIN)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(body)
        .unwrap()
}

fn whole_upload(filename: &str, data: &[u8]) -> Request<Body> {
    upload_request(Body::from(
        [form_head(filename), data.to_vec(), form_tail()].concat(),
    ))
}

/// Awaits `future` without letting the runtime idle, so paused tokio time does not jump while
/// it waits.
async fn bounded<F: Future>(_what: &str, future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(output) =
            std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
        {
            return output;
        }
        tokio::task::yield_now().await;
    }
}

async fn wait_until(_what: &str, mut done: impl FnMut() -> bool) {
    while !done() {
        tokio::task::yield_now().await;
    }
}

/// Lets other tasks run before the paused clock moves, so a real blocking step that is not held
/// (a store read, a file write) can finish before the next 1 ms step.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// Paused time only: moves the clock in 1 ms steps until `handle` ends. For a task that waits on
/// a blocking thread a `Blocker` holds, where tokio never advances the clock by itself. The
/// paused clock, not real time, fails a task that never ends.
async fn finish<T>(what: &str, handle: JoinHandle<T>) -> T {
    let started = tokio::time::Instant::now();
    while !handle.is_finished() {
        assert!(
            started.elapsed() < Duration::from_secs(3600),
            "{what} never ended on the paused clock"
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    handle.await.unwrap()
}

/// Paused time only: moves the clock in 1 ms steps until the task, which waits on a held
/// blocking thread, ends; it must end by `bound` plus 100 ms of paused time.
async fn after_bound<T>(what: &str, handle: JoinHandle<T>, bound: Duration) -> T {
    let started = tokio::time::Instant::now();
    while !handle.is_finished() {
        assert!(
            started.elapsed() <= bound + Duration::from_millis(100),
            "{what}: still waiting after {bound:?} of paused time"
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    handle.await.unwrap()
}

/// Releases a `Blocker` when dropped, so a failing test does not leave a thread held.
struct Release(Arc<Blocker>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

trait FrameOf {
    type Frame;
}

impl<F, E> FrameOf for Option<Result<F, E>> {
    type Frame = F;
}

/// The data frame type of `http_body`, which this crate cannot name directly.
type DataFrame = <<http_body_util::combinators::Frame<'static, Full<Bytes>> as Future>::Output as FrameOf>::Frame;

/// A request body fed through a channel: the test sends chunks, or an error frame.
struct Streamed {
    chunks: mpsc::Receiver<io::Result<Bytes>>,
    current: Option<Full<Bytes>>,
}

impl HttpBody for Streamed {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<DataFrame, io::Error>>> {
        loop {
            if let Some(current) = self.current.as_mut() {
                if let Poll::Ready(Some(Ok(frame))) = Pin::new(current).poll_frame(cx) {
                    return Poll::Ready(Some(Ok(frame)));
                }
                self.current = None;
            }
            match self.chunks.poll_recv(cx) {
                Poll::Ready(Some(Ok(bytes))) => self.current = Some(Full::new(bytes)),
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

fn streamed() -> (mpsc::Sender<io::Result<Bytes>>, Body) {
    let (sender, chunks) = mpsc::channel(4);
    (
        sender,
        Body::new(Streamed {
            chunks,
            current: None,
        }),
    )
}

fn counting_marker_checks(checks: &Arc<AtomicUsize>) -> Seams {
    let checks = Arc::clone(checks);
    Seams {
        point: None,
        fs: Some(fs_seam(move |event| {
            if matches!(event, FsEvent::MarkerCheck { .. }) {
                checks.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        })),
    }
}

/// Marker checks block on `blocker` while `armed` is set.
fn blocking_marker_checks(blocker: &Arc<Blocker>, armed: &Arc<AtomicBool>) -> Seams {
    let blocker = Arc::clone(blocker);
    let armed = Arc::clone(armed);
    Seams {
        point: None,
        fs: Some(fs_seam(move |event| {
            if matches!(event, FsEvent::MarkerCheck { .. }) && armed.load(Ordering::SeqCst) {
                blocker.block();
            }
            Ok(())
        })),
    }
}

/// A server whose current store is the configured folder `root`, marked with this GCS's store
/// id and holding a copy of the blob of model `n`. Answers the server and that model's sha256.
async fn configured_store(root: &Path, n: u32) -> (Server, String) {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(n).await;
    mark(root, &store_id(&server).await);
    copy_blob(&server.artifacts(), root, &sha256);
    set_store_path(&server, root).await;
    let server = restart(server).await;
    assert_eq!(store_view(&server).await["state"], available());
    (server, sha256)
}

// ---------------------------------------------------------------------------------------------
// C. AI thresholds

#[tokio::test]
async fn defaults_match_the_old_gcs() {
    let server = server_with(Seams::default()).await;

    let settings = server.ai_settings().await;

    assert_eq!(
        settings["thresholds"],
        json!({ "latency_ms": 80, "fps_ratio": 0.8, "drop_pct": 5.0 }),
        "{settings}"
    );
    assert_eq!(server.models.thresholds(), defaults());
}

#[tokio::test]
async fn thresholds_apply_without_restart() {
    let server = server_with(Seams::default()).await;
    let new = json!({ "latency_ms": 120, "fps_ratio": 0.9, "drop_pct": 2.5 });

    let (status, body) = put_thresholds(&server, ADMIN, &new).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, new, "the answer carries the saved values");
    assert_eq!(
        server.models.thresholds(),
        thresholds(120, 0.9, 2.5),
        "the next consumer call reads the new values, with no restart"
    );
    assert_eq!(server.ai_settings().await["thresholds"], new);
    assert_eq!(stored_thresholds(&server).await, thresholds(120, 0.9, 2.5));
    assert_eq!(
        server.audit(THRESHOLDS).await,
        vec![("accepted".to_owned(), new)],
        "one audit row whose outcome is the new values"
    );
}

#[tokio::test]
async fn threshold_boundaries() {
    let server = server_with(Seams::default()).await;

    for values in [
        thresholds(1, 1.0, 0.0),
        thresholds(10_000, 0.000_001, 100.0),
    ] {
        let (status, body) = put_thresholds(&server, ADMIN, &as_json(values)).await;

        assert_eq!(status, StatusCode::OK, "{values:?} is in range: {body}");
        assert_eq!(body, as_json(values));
        assert_eq!(server.models.thresholds(), values);
        assert_eq!(stored_thresholds(&server).await, values);
    }
}

#[tokio::test]
async fn threshold_input_is_checked() {
    let server = server_with(Seams::default()).await;
    let out_of_range = [
        (
            json!({ "latency_ms": 0, "fps_ratio": 0.8, "drop_pct": 5.0 }),
            "latency_ms",
        ),
        (
            json!({ "latency_ms": 10_001, "fps_ratio": 0.8, "drop_pct": 5.0 }),
            "latency_ms",
        ),
        (
            json!({ "latency_ms": 80, "fps_ratio": 0.0, "drop_pct": 5.0 }),
            "fps_ratio",
        ),
        (
            json!({ "latency_ms": 80, "fps_ratio": -0.5, "drop_pct": 5.0 }),
            "fps_ratio",
        ),
        (
            json!({ "latency_ms": 80, "fps_ratio": 1.000_1, "drop_pct": 5.0 }),
            "fps_ratio",
        ),
        (
            json!({ "latency_ms": 80, "fps_ratio": 0.8, "drop_pct": -0.1 }),
            "drop_pct",
        ),
        (
            json!({ "latency_ms": 80, "fps_ratio": 0.8, "drop_pct": 100.1 }),
            "drop_pct",
        ),
    ];
    for (body, field) in out_of_range {
        let answer = put_thresholds(&server, ADMIN, &body).await;

        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_ai_thresholds",
        );
        assert_eq!(answer.1["params"], json!({ "field": field }), "{body}");
    }
    let unparsable = [
        json!({ "latency_ms": 80.5, "fps_ratio": 0.8, "drop_pct": 5.0 }),
        json!({ "latency_ms": "80", "fps_ratio": 0.8, "drop_pct": 5.0 }),
        json!({ "latency_ms": -1, "fps_ratio": 0.8, "drop_pct": 5.0 }),
        json!({ "latency_ms": 80, "fps_ratio": 0.8, "drop_pct": 5.0, "jitter_ms": 3 }),
        json!({ "latency_ms": 80, "fps_ratio": 0.8 }),
    ];
    for body in unparsable {
        let answer = put_thresholds(&server, ADMIN, &body).await;

        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
        );
    }

    assert_eq!(server.models.thresholds(), defaults(), "nothing was saved");
    assert_eq!(stored_thresholds(&server).await, defaults());
    assert_eq!(
        server.ai_settings().await["thresholds"],
        as_json(defaults())
    );
}

#[tokio::test]
async fn operators_read_thresholds_but_do_not_change_them() {
    let server = server_with(Seams::default()).await;

    let (status, settings) = server.get("/ai-settings", OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["thresholds"], as_json(defaults()));

    let answer = put_thresholds(&server, OPERATOR, &as_json(thresholds(100, 0.5, 1.0))).await;

    assert_refused(&answer, StatusCode::FORBIDDEN, "forbidden");
    assert_eq!(server.models.thresholds(), defaults());
    assert_eq!(stored_thresholds(&server).await, defaults());
}

#[tokio::test]
async fn putting_thresholds_twice_is_harmless() {
    let server = server_with(Seams::default()).await;
    let values = as_json(thresholds(90, 0.75, 3.0));

    for attempt in ["first", "second"] {
        let (status, body) = put_thresholds(&server, ADMIN, &values).await;
        assert_eq!(status, StatusCode::OK, "{attempt} put: {body}");
        assert_eq!(body, values, "{attempt} put");
    }

    assert_eq!(server.models.thresholds(), thresholds(90, 0.75, 3.0));
    assert_eq!(stored_thresholds(&server).await, thresholds(90, 0.75, 3.0));
    assert_eq!(
        server.audit(THRESHOLDS).await,
        vec![
            ("accepted".to_owned(), values.clone()),
            ("accepted".to_owned(), values),
        ],
        "each put is audited"
    );
}

#[tokio::test]
async fn concurrent_threshold_puts_both_land() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let older = as_json(thresholds(150, 0.6, 7.0));
    let newer = as_json(thresholds(60, 0.95, 1.5));
    let first_publish = points.hold(|point| matches!(point, Point::ThresholdsCommitted { .. }));

    let first = spawn_send(&server, put_request(&older));
    bounded("the first put commits", first_publish.entered.notified()).await;
    let (status, body) = bounded(
        "the second put does not wait for the first publish",
        put_thresholds(&server, ADMIN, &newer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "second put: {body}");
    assert_eq!(body, newer);
    assert_eq!(server.models.thresholds(), thresholds(60, 0.95, 1.5));

    first_publish.release.notify_one();
    let (status, body) = bounded("the first put answers", first).await.unwrap();

    assert_eq!(status, StatusCode::OK, "first put: {body}");
    assert_eq!(body, older);
    assert_eq!(
        stored_thresholds(&server).await,
        thresholds(60, 0.95, 1.5),
        "the later commit wins"
    );
    assert_eq!(
        server.models.thresholds(),
        stored_thresholds(&server).await,
        "the late publish of the older commit is dropped"
    );
    let mut outcomes: Vec<Value> = server
        .audit(THRESHOLDS)
        .await
        .into_iter()
        .map(|(result, outcome)| {
            assert_eq!(result, "accepted", "{outcome}");
            outcome
        })
        .collect();
    outcomes.sort_by_key(|outcome| outcome["latency_ms"].as_u64());
    assert_eq!(outcomes, vec![newer, older], "both puts are audited");
}

#[tokio::test]
async fn thresholds_survive_restart() {
    let server = server_with(Seams::default()).await;
    let values = as_json(thresholds(200, 0.7, 10.0));
    let (status, body) = put_thresholds(&server, ADMIN, &values).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let server = restart(server).await;

    assert_eq!(server.ai_settings().await["thresholds"], values);
    assert_eq!(server.models.thresholds(), thresholds(200, 0.7, 10.0));
}

#[tokio::test]
async fn a_threshold_put_whose_client_left_is_still_published() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let values = thresholds(40, 0.85, 4.0);
    let committed = points.hold(|point| matches!(point, Point::ThresholdsCommitted { .. }));

    let put = spawn_send(&server, put_request(&as_json(values)));
    bounded("the write commits", committed.entered.notified()).await;
    put.abort();
    assert!(
        bounded("the request ends", put)
            .await
            .unwrap_err()
            .is_cancelled(),
        "the client left after the commit"
    );
    committed.release.notify_one();

    let models = server.models.clone();
    wait_until("the publish runs although the handler is gone", || {
        models.thresholds() == values
    })
    .await;
    assert_eq!(stored_thresholds(&server).await, values);
    assert_eq!(server.models.thresholds(), stored_thresholds(&server).await);
}

// ---------------------------------------------------------------------------------------------
// D. Store view and availability

#[tokio::test]
async fn the_store_view_shows_path_usage_and_space() {
    const FREE: u64 = 123_456_789_012;
    let server = server_with(Seams {
        point: None,
        fs: Some(fs_seam(|event| {
            if let FsEvent::FreeSpace { free, .. } = event {
                **free = Some(FREE);
            }
            Ok(())
        })),
    })
    .await;
    let (_, first) = server.onnx(1).await;
    let (_, second) = server.onnx(2).await;

    let view = store_view(&server).await;

    assert_eq!(
        view,
        json!({
            "path": path_text(&server.artifacts()),
            "default": true,
            "state": { "state": "available" },
            "used_bytes": first + second,
            "free_bytes": FREE,
            "move": null,
            "previous_path": null,
        })
    );

    let plain = server_with(Seams::default()).await;
    let free = store_view(&plain).await["free_bytes"].clone();
    assert!(
        free.as_u64().is_some_and(|bytes| bytes > 0),
        "the volume's own free space: {free}"
    );
}

#[tokio::test]
async fn the_default_store_gets_its_marker() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let id = store_id(&server).await;
    assert_eq!(
        marker_of(&root),
        json!({ "store_id": id }),
        "a new default store is marked at its first open"
    );
    let (kept, _) = server.onnx(1).await;
    let tombstone = tombstoned(&server, 2).await;
    let deferred: &[u8] = b"bytes of a delete whose file remove was deferred";
    let deferred_sha = sha256_hex(deferred);
    add_pending(&server, &deferred_sha, "delete").await;
    plant(&root, &onnx_model(2));
    plant(&root, deferred);
    std::fs::remove_file(root.join(MARKER)).unwrap();

    let server = restart(server).await;

    assert_eq!(
        marker_of(&root),
        json!({ "store_id": id }),
        "a store whose entries are all known gets the marker"
    );
    assert_eq!(store_view(&server).await["state"], available());
    assert_eq!(
        names(&root.join("blobs")),
        vec![kept.clone()],
        "the recorded-names sweep removed the pending name and the tombstoned name {tombstone}"
    );
    assert_eq!(pending_rows(&server, &deferred_sha).await, 0);

    let orphan = plant(
        &root,
        b"left by a delete that stopped before its file remove",
    );
    let server = restart(server).await;

    assert!(
        !blob(&root, &orphan).exists(),
        "later opens of the marked store run the open sweep"
    );
    assert_eq!(names(&root.join("blobs")), vec![kept]);
    assert_eq!(store_view(&server).await["state"], available());
}

#[tokio::test]
async fn a_markerless_default_store_with_unknown_blobs_is_not_marked() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    server.onnx(1).await;
    plant(
        &root,
        b"a blob no gcs.db row names: the database was recreated",
    );
    std::fs::write(root.join("tmp").join("left-by-an-upload"), b"partial").unwrap();
    std::fs::remove_file(root.join(MARKER)).unwrap();
    let before = snapshot(&root);

    let server = restart(server).await;

    assert!(!root.join(MARKER).exists(), "no marker is written");
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    assert_eq!(snapshot(&root), before, "nothing in the store is touched");
    assert_upload_unavailable(&server, 2, &root).await;
    assert_eq!(snapshot(&root), before);
}

#[tokio::test]
async fn a_missing_store_is_unavailable_and_untouched() {
    let server = server_with(Seams::default()).await;
    let (approvable, size) = server.onnx(1).await;
    let (other, other_size) = server.approved(2).await;
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("unplugged").join("models");
    set_store_path(&server, &configured).await;

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await,
        json!({
            "path": path_text(&configured),
            "default": false,
            "state": { "state": "unavailable", "reason": "missing" },
            "used_bytes": size + other_size,
            "free_bytes": null,
            "move": null,
            "previous_path": null,
        })
    );
    assert!(
        !configured.parent().unwrap().exists(),
        "the folder is not created"
    );
    assert_upload_unavailable(&server, 3, &configured).await;
    let (status, body) = error_body(server.download(&approvable, OPERATOR).await).await;
    assert_refused(
        &(status, body),
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(
        server.models.gate(&approvable, Target::Sim).await.err(),
        Some(GateError::StoreUnavailable)
    );

    let (status, body) = server.get("/models", OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "list: {body}");
    let (status, body) = server.get(&format!("/models/{approvable}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "model: {body}");
    let (status, body) = server.bench(&approvable, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "evidence: {body}");
    let token = server.token(&approvable).await;
    let (status, body) = server.approve(&approvable, &token, "bench passed").await;
    assert_eq!(status, StatusCode::OK, "approve: {body}");
    let (status, body) = server.revoke(&other, "field failure").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");
    let (status, body) = server.archive(&other).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    assert!(!configured.parent().unwrap().exists(), "still not created");
}

#[tokio::test]
async fn a_foreign_folder_is_never_touched() {
    let server = server_with(Seams::default()).await;
    let (known, _) = server.onnx(1).await;
    let drive = TempDir::new().unwrap();
    let foreign = drive.path().join("other-gcs-store");
    mark(&foreign, FOREIGN_STORE_ID);
    copy_blob(&server.artifacts(), &foreign, &known);
    plant(&foreign, b"a model of another GCS");
    std::fs::write(foreign.join("tmp").join("upload-in-progress"), b"partial").unwrap();
    let before = snapshot(&foreign);
    set_store_path(&server, &foreign).await;

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    assert_upload_unavailable(&server, 2, &foreign).await;
    assert_eq!(
        snapshot(&foreign),
        before,
        "another GCS's store is untouched"
    );

    let plain = drive.path().join("plain-folder");
    plant(&plain, b"somebody's file");
    std::fs::create_dir_all(plain.join("tmp")).unwrap();
    std::fs::write(plain.join("tmp").join("notes"), b"text").unwrap();
    let before = snapshot(&plain);
    set_store_path(&server, &plain).await;

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    assert_upload_unavailable(&server, 3, &plain).await;
    assert_eq!(
        snapshot(&plain),
        before,
        "a configured folder without a marker gets none"
    );
}

#[tokio::test]
async fn a_default_store_with_a_foreign_marker_is_unavailable() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    server.onnx(1).await;
    plant(&root, b"a blob of the GCS that wrote the marker");
    write_marker(&root, FOREIGN_STORE_ID);
    let before = snapshot(&root);

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    assert_eq!(snapshot(&root), before, "nothing is read, written or swept");
    assert_upload_unavailable(&server, 2, &root).await;
    assert_eq!(snapshot(&root), before);
}

#[tokio::test]
async fn an_unreadable_marker_is_unavailable() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    server.onnx(1).await;
    plant(
        &root,
        b"an orphan the sweep would remove from an available store",
    );
    std::fs::write(root.join(MARKER), b"{ not json").unwrap();
    let before = snapshot(&root);

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await["state"],
        unavailable("unreadable"),
        "a marker that does not parse"
    );
    assert_eq!(snapshot(&root), before);

    std::fs::remove_file(root.join(MARKER)).unwrap();
    std::fs::create_dir(root.join(MARKER)).unwrap();
    let before = snapshot(&root);

    let server = restart(server).await;

    assert_eq!(
        store_view(&server).await["state"],
        unavailable("unreadable"),
        "a marker that cannot be opened"
    );
    assert_eq!(snapshot(&root), before);
}

#[tokio::test(start_paused = true)]
async fn a_store_that_returns_is_used_again() {
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    let (server, model) = configured_store(&configured, 1).await;
    let checks = Arc::new(AtomicUsize::new(0));
    let server = server.restart_with(counting_marker_checks(&checks)).await;
    assert_eq!(store_view(&server).await["state"], available());

    let away = drive.path().join("models-unplugged");
    std::fs::rename(&configured, &away).unwrap();
    assert_upload_unavailable(&server, 2, &configured).await;
    assert_eq!(store_view(&server).await["state"], unavailable("missing"));
    let orphan = plant(&away, b"copied onto the drive by hand while it was away");
    std::fs::rename(&away, &configured).unwrap();

    let before = checks.load(Ordering::SeqCst);
    assert_eq!(
        server.models.gate(&model, Target::Sim).await.err(),
        Some(GateError::StoreUnavailable),
        "within 5 s of the failed check the answer comes without I/O"
    );
    assert_eq!(checks.load(Ordering::SeqCst), before, "no marker read");

    tokio::time::advance(Duration::from_secs(5)).await;
    let deployable = server
        .models
        .gate(&model, Target::Sim)
        .await
        .expect("after 5 s the next operation re-reads the marker and uses the store");

    assert_eq!(deployable.path, blob(&configured, &model));
    assert_eq!(checks.load(Ordering::SeqCst), before + 1, "one re-check");
    assert_eq!(store_view(&server).await["state"], available());
    wait_until("the sweep spawned on return removes the orphan", || {
        !blob(&configured, &orphan).exists()
    })
    .await;
    assert!(
        blob(&configured, &model).exists(),
        "a blob with a row stays"
    );
    server.onnx(2).await;
}

#[tokio::test(start_paused = true)]
async fn a_stale_recheck_never_lands_on_a_new_location() {
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    let old_name = server.artifacts().file_name().unwrap().to_owned();
    let points = Points::default();
    let server = server
        .restart_with(seams(
            &points,
            fs_seam(move |event| {
                if let FsEvent::MarkerCheck { root } = event
                    && root.file_name() == Some(old_name.as_os_str())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the share refuses the marker read",
                    ));
                }
                Ok(())
            }),
        ))
        .await;
    assert_eq!(store_view(&server).await["state"]["state"], "unavailable");

    tokio::time::advance(Duration::from_secs(5)).await;
    let stale = points.hold(|point| matches!(point, Point::RecheckChecked { .. }));
    let models = server.models.clone();
    let checking = tokio::spawn(async move { models.gate(&model, Target::Sim).await });
    bounded(
        "a re-check of the old location returns",
        stale.entered.notified(),
    )
    .await;

    let drive = TempDir::new().unwrap();
    let target = drive.path().join("new-store");
    let (status, body) = move_to(&server, &target, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(wait_move(&server).await["state"], "done");
    let view = store_view(&server).await;
    assert_eq!(view["path"], path_text(&target), "{view}");
    assert_eq!(view["state"], available(), "{view}");

    stale.release.notify_one();
    let _ = bounded("the held operation ends", checking).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], path_text(&target), "{view}");
    assert_eq!(
        view["state"],
        available(),
        "the old location's failed re-check is dropped, not written onto the new one"
    );
}

/// A server whose free-space reads block on `blocker` once `armed` is set, then report `free`.
async fn hung_free_space(blocker: &Arc<Blocker>, armed: &Arc<AtomicBool>, free: u64) -> Server {
    let blocker = Arc::clone(blocker);
    let armed = Arc::clone(armed);
    server_with(Seams {
        point: None,
        fs: Some(fs_seam(move |event| {
            if let FsEvent::FreeSpace { free: reported, .. } = event {
                if armed.load(Ordering::SeqCst) {
                    blocker.block();
                }
                **reported = Some(free);
            }
            Ok(())
        })),
    })
    .await
}

/// Starts a view while the free-space read hangs and answers it once 2 s have passed.
async fn view_past_a_hung_read(server: &Server, blocker: &Arc<Blocker>) -> Value {
    let started = tokio::time::Instant::now();
    let viewing = spawn_send(server, get_request("/ai-settings", OPERATOR));
    let blocked = Arc::clone(blocker);
    wait_until("the free-space read starts", || blocked.entered() == 1).await;
    let (status, body) = after_bound(
        "the view answers once 2 s have passed",
        viewing,
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        started.elapsed() < Duration::from_millis(2_100),
        "the view waits at most 2 s for free space"
    );
    body["model_store"].clone()
}

#[tokio::test(start_paused = true)]
async fn unknown_free_space_is_null() {
    let refused = server_with(Seams {
        point: None,
        fs: Some(fs_seam(|event| {
            if matches!(event, FsEvent::FreeSpace { .. }) {
                return Err(io::Error::other("the volume refuses a free-space query"));
            }
            Ok(())
        })),
    })
    .await;

    let view = store_view(&refused).await;

    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(view["free_bytes"], Value::Null, "never a guessed number");

    let blocker = Blocker::new();
    let _release = Release(Arc::clone(&blocker));
    let armed = Arc::new(AtomicBool::new(false));
    let hung = hung_free_space(&blocker, &armed, 1).await;
    armed.store(true, Ordering::SeqCst);

    let view = view_past_a_hung_read(&hung, &blocker).await;

    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(
        view["free_bytes"],
        Value::Null,
        "a read slower than 2 s shows null"
    );
}

#[tokio::test(start_paused = true)]
async fn polling_the_view_on_a_hung_share_uses_one_thread() {
    const FREE: u64 = 987_654_321;
    let blocker = Blocker::new();
    let _release = Release(Arc::clone(&blocker));
    let armed = Arc::new(AtomicBool::new(false));
    let server = hung_free_space(&blocker, &armed, FREE).await;
    armed.store(true, Ordering::SeqCst);

    let view = view_past_a_hung_read(&server, &blocker).await;
    assert_eq!(view["free_bytes"], Value::Null, "{view}");

    for poll in 1..=5 {
        let (status, body) = finish(
            "a poll of the view",
            spawn_send(&server, get_request("/ai-settings", OPERATOR)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "poll {poll}: {body}");
        assert_eq!(
            body["model_store"]["free_bytes"],
            Value::Null,
            "poll {poll}"
        );
        assert_eq!(
            blocker.entered(),
            1,
            "poll {poll} starts no second free-space thread"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
    }

    blocker.release();
    let (status, body) = bounded(
        "the view after the share answers",
        spawn_send(&server, get_request("/ai-settings", OPERATOR)),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["model_store"]["free_bytes"], FREE, "{body}");
}

#[tokio::test]
async fn delete_with_an_unavailable_store_defers_files() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let vanished = archived(&server, 1).await;
    let foreign = archived(&server, 2).await;

    let away = root.with_file_name("model-artifacts-unplugged");
    std::fs::rename(&root, &away).unwrap();
    let (status, body) = server.delete_model(&vanished).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["files_deferred"], true,
        "a NotFound under a vanished root never counts as done: {body}"
    );
    assert_eq!(model_rows(&server, &vanished).await, 0, "the row is gone");
    assert_eq!(
        pending_reason(&server, &vanished).await.as_deref(),
        Some("delete")
    );
    std::fs::rename(&away, &root).unwrap();
    assert!(blob(&root, &vanished).exists());

    let server = restart(server).await;

    assert!(
        !blob(&root, &vanished).exists(),
        "the deferred blob is swept at the next open"
    );
    assert_eq!(
        pending_rows(&server, &vanished).await,
        0,
        "with its pending row"
    );

    write_marker(&root, FOREIGN_STORE_ID);
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    let (status, body) = server.delete_model(&foreign).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files_deferred"], true, "{body}");
    assert_eq!(model_rows(&server, &foreign).await, 0);
    assert_eq!(
        pending_reason(&server, &foreign).await.as_deref(),
        Some("delete")
    );
    assert!(
        blob(&root, &foreign).exists(),
        "an unavailable store's files are not touched"
    );

    let (status, body) = adopt(&server).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !blob(&root, &foreign).exists(),
        "the deferred blob is swept after an adoption"
    );
    assert_eq!(pending_rows(&server, &foreign).await, 0);
}

#[tokio::test]
async fn store_paths_compare_as_the_os_does() {
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("Models");
    let (server, _) = configured_store(&configured, 1).await;

    #[cfg(windows)]
    {
        let mut server = server;
        for shown in [drive.path().join("MODELS"), drive.path().join("models.")] {
            set_store_path(&server, &shown).await;
            server = restart(server).await;
            let view = store_view(&server).await;
            assert_eq!(view["path"], path_text(&shown), "shown as given: {view}");
            assert_eq!(view["state"], available(), "the same folder: {view}");

            let (status, body) = move_to(&server, &configured, false).await;

            assert_eq!(
                status,
                StatusCode::OK,
                "{} names the current store: {body}",
                configured.display()
            );
            assert_eq!(body["path"], path_text(&shown), "{body}");
            let view = store_view(&server).await;
            assert_eq!(view["path"], path_text(&shown), "{view}");
            assert_eq!(view["previous_path"], Value::Null, "nothing moved: {view}");
        }
    }
    #[cfg(unix)]
    {
        let other_case = drive.path().join("MODELS");

        let (status, body) = move_to(&server, &other_case, false).await;

        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "on Linux a case-only difference is another folder: {body}"
        );
        assert_eq!(wait_move(&server).await["state"], "done");
        assert_eq!(store_view(&server).await["path"], path_text(&other_case));
    }
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_store_does_not_delay_open() {
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    let root = server.artifacts();
    let blocker = Blocker::new();
    let _release = Release(Arc::clone(&blocker));
    let armed = Arc::new(AtomicBool::new(true));

    let started = tokio::time::Instant::now();
    let opening = tokio::spawn(server.restart_with(blocking_marker_checks(&blocker, &armed)));
    let blocked = Arc::clone(&blocker);
    wait_until("the marker check starts", || blocked.entered() == 1).await;
    let server = after_bound(
        "open returns once the 2 s marker bound passes",
        opening,
        Duration::from_secs(2),
    )
    .await;

    assert!(
        started.elapsed() < Duration::from_millis(2_100),
        "open waits at most 2 s on the share"
    );
    let view = finish(
        "the view",
        spawn_send(&server, get_request("/ai-settings", ADMIN)),
    )
    .await;
    assert_eq!(
        view.1["model_store"]["path"],
        path_text(&root),
        "{}",
        view.1
    );
    assert_eq!(
        view.1["model_store"]["state"],
        unavailable("unreachable"),
        "{}",
        view.1
    );
    let models = server.models.clone();
    let answer = finish(
        "the gate",
        tokio::spawn(async move { models.gate(&model, Target::Sim).await }),
    )
    .await;
    assert_eq!(answer.err(), Some(GateError::StoreUnavailable));
}

#[tokio::test(start_paused = true)]
async fn a_hung_share_holds_at_most_one_marker_thread() {
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    let blocker = Blocker::new();
    let _release = Release(Arc::clone(&blocker));
    let armed = Arc::new(AtomicBool::new(true));
    let opening = tokio::spawn(server.restart_with(blocking_marker_checks(&blocker, &armed)));
    let blocked = Arc::clone(&blocker);
    wait_until("the marker check starts", || blocked.entered() == 1).await;
    let server = after_bound("open returns", opening, Duration::from_secs(2)).await;

    for round in 1..=3 {
        tokio::time::advance(Duration::from_secs(5)).await;
        let models = server.models.clone();
        let sha256 = model.clone();
        let answer = finish(
            "a re-check while the first thread hangs",
            tokio::spawn(async move { models.gate(&sha256, Target::Sim).await }),
        )
        .await;
        assert_eq!(
            answer.err(),
            Some(GateError::StoreUnavailable),
            "round {round}"
        );
        assert_eq!(
            blocker.entered(),
            1,
            "round {round} starts no second marker thread"
        );
    }
    let view = finish(
        "the view",
        spawn_send(&server, get_request("/ai-settings", ADMIN)),
    )
    .await;
    assert_eq!(
        view.1["model_store"]["state"],
        unavailable("unreachable"),
        "{}",
        view.1
    );
    assert_eq!(blocker.entered(), 1);

    blocker.release();
    tokio::time::advance(Duration::from_secs(5)).await;
    let models = server.models.clone();
    let deployable = bounded(
        "the gate after the share answers",
        tokio::spawn(async move { models.gate(&model, Target::Sim).await }),
    )
    .await
    .unwrap();
    assert!(
        deployable.is_ok(),
        "the store is used again: {deployable:?}"
    );
}

#[tokio::test]
async fn an_unwritable_default_store_does_not_stop_the_gcs() {
    let drive = TempDir::new().unwrap();
    let in_the_way = drive.path().join("a-file-where-the-folder-goes");
    std::fs::write(&in_the_way, b"not a folder").unwrap();
    let artifacts = in_the_way.join("model-store");

    let server = server_at(artifacts.clone(), Seams::default()).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], path_text(&artifacts), "{view}");
    assert_eq!(view["state"], unavailable("unwritable"), "{view}");
    assert_upload_unavailable(&server, 1, &artifacts).await;
    let (status, body) = server.get("/models", OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "the GCS serves: {body}");
}

#[tokio::test]
async fn a_store_whose_marker_was_lost_can_be_adopted() {
    let server = server_with(Seams::default()).await;
    let id = store_id(&server).await;
    let (first, first_size) = server.onnx(1).await;
    let (second, second_size) = server.onnx(2).await;
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    copy_blob(&server.artifacts(), &configured, &first);
    copy_blob(&server.artifacts(), &configured, &second);
    std::fs::create_dir(configured.join("tmp")).unwrap();
    let partial = configured
        .join("blobs")
        .join(format!("{}.partial", sha256_hex(b"half a copy")));
    std::fs::write(&partial, b"half").unwrap();
    set_store_path(&server, &configured).await;
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );

    let (status, view) = adopt(&server).await;

    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["path"], path_text(&configured), "{view}");
    assert_eq!(view["default"], false, "{view}");
    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(view["used_bytes"], first_size + second_size, "{view}");
    assert_eq!(marker_of(&configured), json!({ "store_id": id }));
    assert!(
        partial.exists(),
        "a .partial file is ignored and left alone"
    );
    let (result, outcome) = server.audit(ADOPT).await.pop().expect("an adopt audit row");
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(outcome["path"], path_text(&configured), "{outcome}");
    assert_eq!(outcome["blobs"], 2, "{outcome}");
    assert_eq!(outcome["replaced_store_id"], Value::Null, "{outcome}");
    let (third, _) = server.onnx(3).await;
    assert!(
        blob(&configured, &third).exists(),
        "uploads use the adopted store"
    );
    assert_eq!(
        server
            .models
            .gate(&first, Target::Sim)
            .await
            .map(|model| model.path),
        Ok(blob(&configured, &first))
    );

    write_marker(&configured, FOREIGN_STORE_ID);
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    let (status, view) = adopt(&server).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(marker_of(&configured), json!({ "store_id": id }));
    let (_, outcome) = server.audit(ADOPT).await.pop().unwrap();
    assert_eq!(
        outcome["replaced_store_id"], FOREIGN_STORE_ID,
        "the foreign marker's id is on record: {outcome}"
    );
    assert_eq!(outcome["blobs"], 3, "{outcome}");

    std::fs::write(configured.join(MARKER), b"{ not json").unwrap();
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("unreadable")
    );
    let (status, view) = adopt(&server).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(marker_of(&configured), json!({ "store_id": id }));
    let (_, outcome) = server.audit(ADOPT).await.pop().unwrap();
    assert_eq!(outcome["replaced_store_id"], Value::Null, "{outcome}");
}

#[tokio::test]
async fn adoption_accepts_deferred_deletes_and_tombstones() {
    let server = server_with(Seams::default()).await;
    let id = store_id(&server).await;
    let (live, _) = server.onnx(1).await;
    let tombstone = tombstoned(&server, 2).await;
    let deferred: &[u8] = b"a blob whose delete deferred its file remove";
    let deferred_sha = sha256_hex(deferred);
    add_pending(&server, &deferred_sha, "delete").await;
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    copy_blob(&server.artifacts(), &configured, &live);
    plant(&configured, &onnx_model(2));
    plant(&configured, deferred);
    set_store_path(&server, &configured).await;
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );

    let (status, view) = adopt(&server).await;

    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(marker_of(&configured), json!({ "store_id": id }));
    assert_eq!(
        names(&configured.join("blobs")),
        vec![live],
        "the pending name and the tombstoned name {tombstone} are swept"
    );
    assert_eq!(pending_rows(&server, &deferred_sha).await, 0);
}

#[tokio::test]
async fn adoption_sweeps_only_the_names_it_listed() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (live, _) = server.onnx(1).await;
    let deferred: &[u8] = b"a deferred delete";
    let deferred_sha = sha256_hex(deferred);
    add_pending(&server, &deferred_sha, "delete").await;
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    copy_blob(&server.artifacts(), &configured, &live);
    plant(&configured, deferred);
    set_store_path(&server, &configured).await;
    let server = server.restart_with(points.seams()).await;
    let listed = points.hold(|point| matches!(point, Point::AdoptListed));

    let adopting = spawn_send(&server, adopt_request());
    bounded("adopt lists blobs/", listed.entered.notified()).await;
    let late = plant(&configured, b"copied in by a person after the listing");
    listed.release.notify_one();
    let (status, view) = bounded("adopt answers", adopting).await.unwrap();

    assert_eq!(status, StatusCode::OK, "{view}");
    assert!(
        blob(&configured, &late).exists(),
        "a file that landed after the listing is never touched"
    );
    assert!(
        !blob(&configured, &deferred_sha).exists(),
        "the listed pending name is swept"
    );
    assert!(blob(&configured, &live).exists());
}

#[tokio::test(start_paused = true)]
async fn a_recheck_racing_adoption_is_dropped() {
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    let root = server.artifacts();
    write_marker(&root, FOREIGN_STORE_ID);
    let points = Points::default();
    let server = server.restart_with(points.seams()).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );

    tokio::time::advance(Duration::from_secs(5)).await;
    let stale = points.hold(|point| matches!(point, Point::RecheckChecked { .. }));
    let models = server.models.clone();
    let checking = tokio::spawn(async move { models.gate(&model, Target::Sim).await });
    bounded(
        "a re-check reads the foreign marker",
        stale.entered.notified(),
    )
    .await;

    let (status, view) = adopt(&server).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], available(), "{view}");

    stale.release.notify_one();
    let _ = bounded("the held operation ends", checking).await;

    assert_eq!(
        store_view(&server).await["state"],
        available(),
        "the re-check that read the old marker is dropped"
    );
}

#[tokio::test]
async fn an_upload_into_a_vanished_store_is_503() {
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    let (server, _) = configured_store(&configured, 1).await;

    std::fs::rename(&configured, drive.path().join("models-unplugged")).unwrap();

    assert_upload_unavailable(&server, 2, &configured).await;
    assert_eq!(store_view(&server).await["state"], unavailable("missing"));
}

#[tokio::test]
async fn a_linked_store_root_is_unavailable() {
    let drive = TempDir::new().unwrap();
    let real = drive.path().join("real-store");
    let link = drive.path().join("linked-store");
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    mark(&real, &store_id(&server).await);
    copy_blob(&server.artifacts(), &real, &model);
    plant(&real, b"an orphan the sweep would remove");
    link_dir(&real, &link);
    let before = snapshot(&real);
    set_store_path(&server, &link).await;

    let server = restart(server).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], path_text(&link), "{view}");
    assert_eq!(view["state"], unavailable("linked"), "{view}");
    assert_upload_unavailable(&server, 2, &link).await;
    assert_eq!(
        snapshot(&real),
        before,
        "nothing behind the link is touched"
    );
}

#[tokio::test]
async fn a_linked_blobs_folder_is_unavailable() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let (model, _) = server.onnx(1).await;
    let elsewhere = TempDir::new().unwrap();
    let real_blobs = elsewhere.path().join("blobs-elsewhere");
    std::fs::create_dir(&real_blobs).unwrap();
    std::fs::copy(blob(&root, &model), real_blobs.join(&model)).unwrap();
    std::fs::write(real_blobs.join(sha256_hex(b"orphan")), b"orphan").unwrap();
    std::fs::remove_dir_all(root.join("blobs")).unwrap();
    link_dir(&real_blobs, &root.join("blobs"));
    let before = snapshot(&real_blobs);

    let server = restart(server).await;

    assert_eq!(store_view(&server).await["state"], unavailable("linked"));
    assert_upload_unavailable(&server, 2, &root).await;
    assert_eq!(
        snapshot(&real_blobs),
        before,
        "nothing behind the link is touched"
    );
}

/// Every name an adopt refusal lists, from either list.
fn refused_names(params: &Value) -> Vec<String> {
    let mut names: Vec<String> = params["unknown_files"]["names"]
        .as_array()
        .into_iter()
        .chain(params["size_mismatches"].as_array())
        .flatten()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

/// A server whose current store is the configured folder `root` with no marker, holding a copy
/// of model 1's blob. Answers the server and that model's sha256.
async fn markerless_store(root: &Path) -> (Server, String) {
    let server = server_with(Seams::default()).await;
    let (model, _) = server.onnx(1).await;
    copy_blob(&server.artifacts(), root, &model);
    set_store_path(&server, root).await;
    (server, model)
}

#[tokio::test]
async fn a_folder_with_unknown_blobs_cannot_be_adopted() {
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    let (server, _) = markerless_store(&configured).await;
    let (truncated, _) = server.onnx(2).await;
    let bytes = onnx_model(2);
    std::fs::write(blob(&configured, &truncated), &bytes[..bytes.len() - 1]).unwrap();
    let unknown: Vec<String> = (0..40)
        .map(|n| plant(&configured, format!("foreign file {n}").as_bytes()))
        .collect();
    let server = restart(server).await;
    let before = snapshot(&configured);

    let answer = adopt(&server).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_store_not_adoptable");
    let params = &answer.1["params"];
    assert_eq!(params["unknown_files"]["count"], 40, "{params}");
    let listed = params["unknown_files"]["names"].as_array().unwrap();
    assert_eq!(listed.len(), 32, "at most 32 names: {params}");
    assert!(
        listed
            .iter()
            .all(|name| unknown.contains(&name.as_str().unwrap().to_owned())),
        "{params}"
    );
    assert_eq!(params["size_mismatches"], json!([truncated]), "{params}");
    assert_eq!(snapshot(&configured), before, "nothing is written");
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
}

#[tokio::test]
async fn a_linked_entry_blocks_adoption() {
    let drive = TempDir::new().unwrap();
    let configured = drive.path().join("models");
    let (server, _) = markerless_store(&configured).await;
    let (other, _) = server.onnx(2).await;
    let server = restart(server).await;
    let entry = blob(&configured, &other);

    #[cfg(unix)]
    std::os::unix::fs::symlink(blob(&server.artifacts(), &other), &entry).unwrap();
    #[cfg(windows)]
    {
        let target = drive.path().join("junction-target");
        std::fs::create_dir(&target).unwrap();
        link_dir(&target, &entry);
    }
    let answer = adopt(&server).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_store_not_adoptable");
    assert_eq!(
        refused_names(&answer.1["params"]),
        vec![other.clone()],
        "a link"
    );
    assert!(!configured.join(MARKER).exists(), "nothing is written");

    #[cfg(unix)]
    std::fs::remove_file(&entry).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&entry).unwrap();
    std::fs::create_dir(&entry).unwrap();
    let answer = adopt(&server).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_store_not_adoptable");
    assert_eq!(
        refused_names(&answer.1["params"]),
        vec![other.clone()],
        "a folder"
    );
    assert!(!configured.join(MARKER).exists());
    std::fs::remove_dir(&entry).unwrap();

    #[cfg(windows)]
    {
        std::fs::copy(blob(&server.artifacts(), &other), &entry).unwrap();
        let output = std::process::Command::new("attrib")
            .arg("+O")
            .arg(&entry)
            .output()
            .unwrap();
        assert!(output.status.success(), "attrib +O: {output:?}");
        let answer = adopt(&server).await;
        assert_refused(&answer, StatusCode::CONFLICT, "model_store_not_adoptable");
        assert_eq!(
            refused_names(&answer.1["params"]),
            vec![other.clone()],
            "a placeholder"
        );
        assert!(!configured.join(MARKER).exists());
        std::fs::remove_file(&entry).unwrap();
    }

    let (status, view) = adopt(&server).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "with the entry gone the folder is adopted: {view}"
    );
}

#[tokio::test(start_paused = true)]
async fn adopt_answers_for_every_store_state() {
    // available
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let marker = std::fs::read(root.join(MARKER)).unwrap();
    let (status, view) = adopt(&server).await;
    assert_eq!(status, StatusCode::OK, "available: {view}");
    assert_eq!(view["state"], available(), "{view}");
    assert_eq!(
        std::fs::read(root.join(MARKER)).unwrap(),
        marker,
        "nothing written"
    );
    let (result, outcome) = server.audit(ADOPT).await.pop().unwrap();
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(outcome["changed"], false, "{outcome}");

    // missing
    let drive = TempDir::new().unwrap();
    let missing = drive.path().join("unplugged");
    set_store_path(&server, &missing).await;
    let server = restart(server).await;
    let answer = adopt(&server).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert!(!missing.exists(), "missing: nothing created");

    // linked
    let real = drive.path().join("real");
    mark(&real, &store_id(&server).await);
    let link = drive.path().join("link");
    link_dir(&real, &link);
    let before = snapshot(&real);
    set_store_path(&server, &link).await;
    let server = restart(server).await;
    let answer = adopt(&server).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(snapshot(&real), before, "linked: nothing written");

    // unreadable because the marker cannot be opened
    let closed = drive.path().join("closed");
    std::fs::create_dir_all(closed.join(MARKER)).unwrap();
    let before = snapshot(&closed);
    set_store_path(&server, &closed).await;
    let server = restart(server).await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("unreadable")
    );
    let answer = adopt(&server).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(snapshot(&closed), before, "unreadable: nothing written");

    // unwritable
    let in_the_way = drive.path().join("file");
    std::fs::write(&in_the_way, b"x").unwrap();
    let unwritable = server_at(in_the_way.join("store"), Seams::default()).await;
    let answer = adopt(&unwritable).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );

    // unreachable
    set_store_path(&server, &real).await;
    let blocker = Blocker::new();
    let _release = Release(Arc::clone(&blocker));
    let armed = Arc::new(AtomicBool::new(true));
    let opening = tokio::spawn(server.restart_with(blocking_marker_checks(&blocker, &armed)));
    let blocked = Arc::clone(&blocker);
    wait_until("the marker check starts", || blocked.entered() == 1).await;
    let server = after_bound("open returns", opening, Duration::from_secs(2)).await;
    let answer = finish(
        "adopt on a hung share",
        spawn_send(&server, adopt_request()),
    )
    .await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(
        marker_of(&real)["store_id"],
        store_id(&server).await,
        "unreachable: unchanged"
    );
    blocker.release();
    drop(server);

    // a move running
    let copying = Blocker::new();
    let _release_copy = Release(Arc::clone(&copying));
    let copy_blocker = Arc::clone(&copying);
    let server = server_with(Seams {
        point: None,
        fs: Some(fs_seam(move |event| {
            if matches!(event, FsEvent::MoveWrite { .. }) {
                copy_blocker.block();
            }
            Ok(())
        })),
    })
    .await;
    server.onnx(1).await;
    let target = drive.path().join("move-target");
    let (status, body) = move_to(&server, &target, false).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let held = Arc::clone(&copying);
    wait_until("the copy starts", || held.entered() >= 1).await;
    let answer = finish("adopt during a move", spawn_send(&server, adopt_request())).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_store_moving");
    copying.release();
    assert_eq!(wait_move(&server).await["state"], "done");

    // the listing outlasts adopt's 10 s bound
    let listing = Blocker::new();
    let _release_listing = Release(Arc::clone(&listing));
    let armed = Arc::new(AtomicBool::new(false));
    let slow = drive.path().join("slow-share");
    let (server, _) = markerless_store(&slow).await;
    let server = server
        .restart_with(blocking_marker_checks(&listing, &armed))
        .await;
    assert_eq!(
        store_view(&server).await["state"],
        unavailable("not_this_store")
    );
    armed.store(true, Ordering::SeqCst);
    let adopting = spawn_send(&server, adopt_request());
    let listing_entered = Arc::clone(&listing);
    wait_until("adopt starts listing", || listing_entered.entered() == 1).await;
    let answer = after_bound(
        "adopt gives up after 10 s",
        adopting,
        Duration::from_secs(10),
    )
    .await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert!(
        !slow.join(MARKER).exists(),
        "a timed-out adopt writes nothing"
    );
}

#[tokio::test]
async fn an_upload_stopped_before_its_row_leaves_a_pending_name() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let root = server.artifacts();
    let data = onnx_model(1);
    let sha256 = sha256_hex(&data);
    let expected = sha256.clone();
    let placed = points
        .hold(move |point| matches!(point, Point::UploadPlaced { sha256 } if *sha256 == expected));

    let upload = spawn_send(&server, whole_upload("det-1.onnx", &data));
    bounded("the upload places its blob", placed.entered.notified()).await;

    assert!(blob(&root, &sha256).exists(), "the blob is placed");
    assert_eq!(
        pending_reason(&server, &sha256).await.as_deref(),
        Some("upload"),
        "the pending name is written before placement"
    );
    assert_eq!(model_rows(&server, &sha256).await, 0);

    upload.abort();
    let _ = bounded("the upload stops", upload).await;
    write_marker(&root, FOREIGN_STORE_ID);
    let server = restart(server).await;
    assert!(
        blob(&root, &sha256).exists(),
        "a foreign-marked store is not swept"
    );

    let (status, view) = adopt(&server).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "adoption accepts the pending name: {view}"
    );
    assert!(
        !blob(&root, &sha256).exists(),
        "the sweep removes the stopped upload's blob"
    );
    assert_eq!(pending_rows(&server, &sha256).await, 0);
    assert_eq!(model_rows(&server, &sha256).await, 0);
}

#[tokio::test]
async fn a_reupload_over_a_pending_name_succeeds() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let deferred = onnx_model(1);
    let deferred_sha = sha256_hex(&deferred);
    add_pending(&server, &deferred_sha, "delete").await;
    plant(&root, &deferred);
    let stopped = onnx_model(2);
    let stopped_sha = sha256_hex(&stopped);
    add_pending(&server, &stopped_sha, "upload").await;

    for (filename, data, sha256) in [
        ("det-1.onnx", &deferred, &deferred_sha),
        ("det-2.onnx", &stopped, &stopped_sha),
    ] {
        let (status, body) = server.upload_raw(filename, data).await;

        assert_eq!(status, StatusCode::CREATED, "{filename}: {body}");
        assert_eq!(body["sha256"], sha256.as_str(), "{body}");
        assert_eq!(model_rows(&server, sha256).await, 1);
        assert_eq!(
            pending_rows(&server, sha256).await,
            0,
            "{filename}: the row replaces the pending name"
        );
        assert_eq!(std::fs::read(blob(&root, sha256)).unwrap(), *data);
    }
}

#[tokio::test]
async fn a_revoked_upload_leaves_no_pending_row() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();
    let sha256 = tombstoned(&server, 1).await;

    let answer = server.upload_raw("det-1.onnx", &onnx_model(1)).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_revoked");
    assert_eq!(pending_rows(&server, &sha256).await, 0);
    assert_eq!(model_rows(&server, &sha256).await, 0);
    assert!(
        !blob(&root, &sha256).exists(),
        "{:?}",
        names(&root.join("blobs"))
    );
    assert!(
        names(&root.join("tmp")).is_empty(),
        "{:?}",
        names(&root.join("tmp"))
    );
}

#[tokio::test]
async fn a_pending_row_without_a_file_is_removed_by_the_sweep() {
    let server = server_with(Seams::default()).await;
    let root = server.artifacts();

    let at_open = sha256_hex(b"removed by its delete; the cleanup write was lost");
    add_pending(&server, &at_open, "delete").await;
    let server = restart(server).await;
    assert_eq!(pending_rows(&server, &at_open).await, 0, "the open sweep");

    let at_marking = sha256_hex(b"removed in the upload's revoked branch");
    add_pending(&server, &at_marking, "upload").await;
    std::fs::remove_file(root.join(MARKER)).unwrap();
    let server = restart(server).await;
    assert!(root.join(MARKER).exists());
    assert_eq!(
        pending_rows(&server, &at_marking).await,
        0,
        "the first marking's sweep"
    );

    let at_adopt = sha256_hex(b"pending while the store was foreign");
    add_pending(&server, &at_adopt, "delete").await;
    write_marker(&root, FOREIGN_STORE_ID);
    let server = restart(server).await;
    assert_eq!(
        pending_rows(&server, &at_adopt).await,
        1,
        "no sweep runs on a foreign store"
    );
    let (status, view) = adopt(&server).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        pending_rows(&server, &at_adopt).await,
        0,
        "the adoption's sweep"
    );
}

// ---------------------------------------------------------------------------------------------
// F11, F12. Uploads at a server stop

#[tokio::test]
async fn an_upload_in_progress_at_stop_completes() {
    let server = server_with(Seams::default()).await;
    let tmp = server.artifacts().join("tmp");
    let data = large_model(1, 512 * 1024);
    let sha256 = sha256_hex(&data);
    let (head, rest) = data.split_at(data.len() / 2);
    let (sender, body) = streamed();

    let upload = spawn_send(&server, upload_request(body));
    sender
        .send(Ok(Bytes::from(
            [form_head("big-1.pt"), head.to_vec()].concat(),
        )))
        .await
        .unwrap();
    let streaming = tmp.clone();
    wait_until("the upload streams into a temp file", || {
        !names(&streaming).is_empty()
    })
    .await;
    server.models.shutdown();
    sender.send(Ok(Bytes::copy_from_slice(rest))).await.unwrap();
    sender.send(Ok(Bytes::from(form_tail()))).await.unwrap();
    drop(sender);
    let (status, body) = bounded("the upload answers", upload).await.unwrap();

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sha256"], sha256.as_str(), "{body}");
    assert_eq!(model_rows(&server, &sha256).await, 1);
    assert_eq!(
        std::fs::read(blob(&server.artifacts(), &sha256)).unwrap(),
        data
    );
    let audit = server.audit(UPLOAD).await;
    assert_eq!(
        audit.last().map(|(result, _)| result.as_str()),
        Some("accepted"),
        "{audit:?}"
    );
}

#[tokio::test]
async fn an_upload_that_stalls_at_stop_ends_by_its_own_error_path() {
    let server = server_with(Seams::default()).await;
    let tmp = server.artifacts().join("tmp");
    let data = large_model(1, 512 * 1024);
    let (head, _) = data.split_at(data.len() / 2);
    let (sender, body) = streamed();

    let upload = spawn_send(&server, upload_request(body));
    sender
        .send(Ok(Bytes::from(
            [form_head("big-1.pt"), head.to_vec()].concat(),
        )))
        .await
        .unwrap();
    let streaming = tmp.clone();
    wait_until("the upload streams into a temp file", || {
        !names(&streaming).is_empty()
    })
    .await;
    server.models.shutdown();
    sender
        .send(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "no frame for 10 s after the stop",
        )))
        .await
        .unwrap();
    let answer = bounded("the upload answers", upload).await.unwrap();

    assert_refused(&answer, StatusCode::BAD_REQUEST, "bad_request");
    assert!(
        names(&tmp).is_empty(),
        "the temp file is removed: {:?}",
        names(&tmp)
    );
    assert_eq!(
        server.count("SELECT count(*) FROM models").await,
        0,
        "no row"
    );
    let audit = server.audit(UPLOAD).await;
    assert_eq!(
        audit.last().map(|(result, _)| result.as_str()),
        Some("rejected"),
        "{audit:?}"
    );
}
