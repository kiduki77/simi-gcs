//! The live model store move over HTTP (G5-23 section 2 table E, and A33).

mod support;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::http::{Method, Request, StatusCode, header};
use fleet_models::seams::{FsEvent, FsSeam, Point};
use fleet_models::{FleetModels, Seams, Target};
use serde_json::{Value, json};
use support::g523::{Points, error_body, fs_seam, large_model, overwrite, receive, server_with};
use support::{ADMIN, OPERATOR, Server, onnx_model, request, sha256_hex};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

const STORE_ROUTE: &str = "/ai-settings/model-store";
const MOVE_AUDIT: &str = "fleet.ai_settings.model_store";
const MARKER: &str = "simi-model-store.json";
const FOREIGN_STORE_ID: &str = "0123456789abcdef0123456789abcdef";
const MIB: usize = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 test path").to_owned()
}

async fn put_move(server: &Server, body: Value) -> (StatusCode, Value) {
    server.put_json(STORE_ROUTE, ADMIN, &body).await
}

async fn move_to(server: &Server, target: &Path) -> (StatusCode, Value) {
    put_move(server, json!({ "path": text(target) })).await
}

async fn move_text(server: &Server, path: &str) -> (StatusCode, Value) {
    put_move(server, json!({ "path": path })).await
}

async fn move_discarding(server: &Server, target: &Path) -> (StatusCode, Value) {
    put_move(
        server,
        json!({ "path": text(target), "discard_missing": true }),
    )
    .await
}

fn put_request(target: &Path) -> Request<Body> {
    request(Method::PUT, STORE_ROUTE, ADMIN)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "path": text(target) }).to_string()))
        .unwrap()
}

/// Runs `request` on its own task; the answer is its status and JSON body.
fn spawn_request(server: &Server, request: Request<Body>) -> JoinHandle<(StatusCode, Value)> {
    let router = server.router.clone();
    tokio::spawn(async move { error_body(router.oneshot(request).await.unwrap()).await })
}

fn assert_started(answer: &(StatusCode, Value), target: &Path) {
    assert_eq!(answer.0, StatusCode::ACCEPTED, "{}", answer.1);
    assert_eq!(answer.1["move"]["state"], "copying", "{}", answer.1);
    assert_eq!(answer.1["move"]["target"], text(target), "{}", answer.1);
}

fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

fn assert_bad_path(answer: &(StatusCode, Value), reason: &str) {
    assert_refused(
        answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_model_store_path",
    );
    assert_eq!(answer.1["params"]["reason"], reason, "{}", answer.1);
}

async fn store_view(server: &Server) -> Value {
    server.ai_settings().await["model_store"].clone()
}

/// Polls the view until the move leaves `copying`; answers the ended `move`.
async fn move_end(server: &Server) -> Value {
    loop {
        let view = store_view(server).await;
        match view["move"]["state"].as_str() {
            Some("copying") => {}
            Some("done" | "failed") => return view["move"].clone(),
            _ => panic!("the view shows no move: {view}"),
        }
        tokio::task::yield_now().await;
    }
}

async fn move_done(server: &Server) -> Value {
    let ended = move_end(server).await;
    assert_eq!(ended["state"], "done", "{ended}");
    ended
}

async fn move_failed(server: &Server, reason: &str) -> Value {
    let ended = move_end(server).await;
    assert_eq!(ended["state"], "failed", "{ended}");
    assert_eq!(ended["reason"], reason, "{ended}");
    ended
}

/// The store move's audit rows once none is open, oldest first. There must be `rows` of them.
async fn settled_audit(server: &Server, rows: usize) -> Vec<(String, Value)> {
    loop {
        let audit = server.audit(MOVE_AUDIT).await;
        if audit.len() >= rows && audit.iter().all(|(result, _)| result != "result_unknown") {
            assert_eq!(audit.len(), rows, "{audit:?}");
            return audit;
        }
        tokio::task::yield_now().await;
    }
}

fn assert_rejected(row: &(String, Value), reason: &str) {
    assert_eq!(row.0, "rejected", "{}", row.1);
    assert_eq!(row.1["reason"], reason, "{}", row.1);
}

fn blob(store: &Path, sha256: &str) -> PathBuf {
    store.join("blobs").join(sha256)
}

fn assert_blob(store: &Path, sha256: &str) {
    let path = blob(store, sha256);
    let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(
        sha256_hex(&bytes),
        sha256,
        "{} holds its model",
        path.display()
    );
}

/// Entry names of `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// What a store root holds.
fn store_entries() -> Vec<String> {
    vec!["blobs".to_owned(), MARKER.to_owned(), "tmp".to_owned()]
}

fn sorted(shas: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut shas: Vec<String> = shas.into_iter().collect();
    shas.sort();
    shas
}

fn foreign_marker() -> String {
    json!({ "store_id": FOREIGN_STORE_ID }).to_string()
}

/// Two uploaded pending models: `(sha256, bytes)`.
async fn two_models(server: &Server) -> Vec<(String, Vec<u8>)> {
    let mut models = Vec::new();
    for n in 1..=2 {
        let bytes = onnx_model(n);
        let (sha256, _) = server.upload(&format!("det-{n}.onnx"), &bytes).await;
        models.push((sha256, bytes));
    }
    models
}

fn used(models: &[(String, Vec<u8>)]) -> u64 {
    models.iter().map(|(_, bytes)| bytes.len() as u64).sum()
}

async fn assert_downloads(server: &Server, sha256: &str, bytes: &[u8]) {
    let response = server.download(sha256, OPERATOR).await;
    let status = response.status();
    let received = receive(response.into_body()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "download {sha256}: {}",
        String::from_utf8_lossy(&received.bytes)
    );
    assert_eq!(received.end, Ok(()), "download {sha256} ends cleanly");
    assert!(
        received.bytes == bytes,
        "download {sha256} returns the uploaded bytes"
    );
}

async fn download_refusal(server: &Server, sha256: &str) -> (StatusCode, Value) {
    error_body(server.download(sha256, OPERATOR).await).await
}

/// Whether `path` lies under `dir`, also when the seam is handed a canonical form of the path
/// (`\\?\C:\...`). `dir` must end in a name no other test path carries.
fn lies_under(path: &Path, dir: &Path) -> bool {
    let name = dir.file_name().expect("a named folder");
    path.components().any(|part| part.as_os_str() == name)
}

/// `link` as a directory junction (Windows, no privilege needed) or a symlink (unix) to `target`.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// Holds blocking threads until released. Counts the threads that entered.
#[derive(Default)]
struct Hold {
    entered: AtomicUsize,
    released: Mutex<bool>,
    wake: Condvar,
}

impl Hold {
    fn new() -> Arc<Hold> {
        Arc::new(Hold::default())
    }

    fn block(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    async fn wait_entered(&self, threads: usize) {
        while self.entered() < threads {
            tokio::task::yield_now().await;
        }
    }
}

/// Releases its hold when the test ends, also when it fails.
struct Released(Arc<Hold>);

impl Drop for Released {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn fs_only(fs: FsSeam) -> Seams {
    Seams {
        point: None,
        fs: Some(fs),
    }
}

/// Every buffer write of the move waits on `hold`.
fn copy_held(hold: &Arc<Hold>) -> Seams {
    let hold = Arc::clone(hold);
    fs_only(fs_seam(move |event| {
        if matches!(event, FsEvent::MoveWrite { .. }) {
            hold.block();
        }
        Ok(())
    }))
}

/// Records the sha256 of every buffer the move writes.
fn copy_log() -> (Arc<Mutex<Vec<String>>>, FsSeam) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seam = {
        let log = Arc::clone(&log);
        fs_seam(move |event| {
            if let FsEvent::MoveWrite { sha256, .. } = event {
                log.lock().unwrap().push(sha256.to_string());
            }
            Ok(())
        })
    };
    (log, seam)
}

fn written(log: &Mutex<Vec<String>>) -> BTreeSet<String> {
    log.lock().unwrap().iter().cloned().collect()
}

async fn wait_for(_what: &str, mut ready: impl FnMut() -> bool) {
    while !ready() {
        tokio::task::yield_now().await;
    }
}

/// Answers once `task` has finished with the paused clock moved `limit` on and no further.
///
/// The clock moves in one step, so a server bound past `limit` never fires and the task never
/// answers. What the server does after its bound (audit rows, store reads) runs on real threads
/// and is waited for in real time, at most 30 s, so a slow runner cannot use up `limit`.
async fn answer_within<T>(task: &JoinHandle<T>, limit: Duration) {
    tokio::time::advance(limit).await;
    let real = std::time::Instant::now();
    while !task.is_finished() {
        assert!(
            real.elapsed() < Duration::from_secs(30),
            "no answer within {limit:?} on the clock"
        );
        tokio::task::yield_now().await;
    }
}

type NextFrame =
    <http_body_util::combinators::Frame<'static, http_body_util::Full<Bytes>> as Future>::Output;

/// A request body that carries what the test sends and ends when the sender drops.
struct HeldBody(mpsc::UnboundedReceiver<Bytes>);

impl HttpBody for HeldBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<NextFrame> {
        match self.0.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => {
                Pin::new(&mut http_body_util::Full::new(bytes)).poll_frame(cx)
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

const BOUNDARY: &str = "store-move-boundary";

fn upload_tail() -> Vec<u8> {
    format!("\r\n--{BOUNDARY}--\r\n").into_bytes()
}

/// An upload whose body stays open: send more with the sender, end the body by dropping it.
fn held_upload(
    server: &Server,
    filename: &str,
) -> (
    mpsc::UnboundedSender<Bytes>,
    JoinHandle<(StatusCode, Value)>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let head = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    );
    sender.send(Bytes::from(head)).unwrap();
    let request = request(Method::POST, "/models", ADMIN)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::new(HeldBody(receiver)))
        .unwrap();
    (sender, spawn_request(server, request))
}

/// Whether an upload has written bytes to a temp file of the store at `store`. The size comes
/// from the file itself: on Windows a directory listing shows a stale size for an open file.
fn temp_written(store: &Path) -> bool {
    std::fs::read_dir(store.join("tmp")).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        })
    })
}

/// Moves to an absent folder and checks the move fails with `reason` (naming `sha256` when
/// given), is undone, leaves the setting unchanged, and closes its audit row rejected with the
/// same reason as the `rows`-th store move row.
async fn assert_move_fails_on(server: &Server, sha256: Option<&str>, reason: &str, rows: usize) {
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(server, &target).await, &target);
    let ended = move_failed(server, reason).await;
    if let Some(sha256) = sha256 {
        assert_eq!(ended["sha256"], sha256, "{ended}");
    }
    assert!(
        !target.exists(),
        "the undo removed every folder the move created"
    );
    assert!(
        spare.path().is_dir(),
        "the folder that existed before stays"
    );
    let view = store_view(server).await;
    assert_eq!(view["path"], text(&server.default_store()), "{view}");
    assert_eq!(view["previous_path"], Value::Null, "{view}");
    let audit = settled_audit(server, rows).await;
    assert_rejected(audit.last().unwrap(), reason);
}

#[tokio::test]
async fn a_move_copies_verifies_and_switches() {
    let server = server_with(Seams::default()).await;
    let approved = onnx_model(1);
    let (approved_sha, _) = server.approved(1).await;
    let pending = onnx_model(2);
    let (pending_sha, _) = server.upload("det-2.onnx", &pending).await;
    let old = server.default_store();
    let volume = TempDir::new().unwrap();
    let target = volume.path().join("models").join("store");

    let answer = move_to(&server, &target).await;
    assert_started(&answer, &target);
    assert_eq!(
        answer.1["path"],
        text(&old),
        "the 202 view still shows the current store"
    );
    let ended = move_done(&server).await;
    assert_eq!(ended["discarded"], json!([]), "{ended}");

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&target), "{view}");
    assert_eq!(view["previous_path"], text(&old), "{view}");
    assert_eq!(view["default"], false, "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    for sha256 in [&approved_sha, &pending_sha] {
        assert_blob(&target, sha256);
        assert_blob(&old, sha256);
    }
    let audit = settled_audit(&server, 1).await;
    let (result, outcome) = &audit[0];
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(outcome["from"], text(&old), "{outcome}");
    assert_eq!(outcome["to"], text(&target), "{outcome}");
    assert_eq!(
        outcome["copied_bytes"],
        (approved.len() + pending.len()) as u64,
        "{outcome}"
    );
    assert_eq!(outcome["blobs"], 2, "{outcome}");
    assert_eq!(outcome["discarded"], json!([]), "{outcome}");

    for sha256 in [&approved_sha, &pending_sha] {
        std::fs::remove_file(blob(&old, sha256)).unwrap();
    }
    assert_downloads(&server, &approved_sha, &approved).await;
    assert_downloads(&server, &pending_sha, &pending).await;
    for (sha256, gate_target) in [(&approved_sha, Target::Real), (&pending_sha, Target::Sim)] {
        let deployable = server.models.gate(sha256, gate_target).await.unwrap();
        assert!(
            deployable.path.starts_with(&target),
            "the gate hands out the target's blob: {}",
            deployable.path.display()
        );
        assert_eq!(
            sha256_hex(&std::fs::read(&deployable.path).unwrap()),
            *sha256
        );
    }
}

#[tokio::test]
async fn moving_to_the_current_store_changes_nothing() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    let store = server.default_store();
    let current = text(&store);
    #[allow(unused_mut)]
    let mut spellings = vec![
        current.clone(),
        format!("{current}{}", std::path::MAIN_SEPARATOR),
    ];
    #[cfg(windows)]
    spellings.push(current.to_uppercase());

    for spelling in &spellings {
        let (status, body) = move_text(&server, spelling).await;
        assert_eq!(status, StatusCode::OK, "{spelling}: {body}");
        assert_eq!(body["path"], current, "{spelling}: {body}");
        assert_eq!(body["move"], Value::Null, "{spelling}: {body}");
    }

    assert_eq!(names(&store.join("blobs")), vec![sha256]);
    let view = store_view(&server).await;
    assert_eq!(view["path"], current, "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    assert_eq!(view["previous_path"], Value::Null, "{view}");
    let audit = settled_audit(&server, spellings.len()).await;
    for (spelling, (result, outcome)) in spellings.iter().zip(&audit) {
        assert_eq!(result, "accepted", "{spelling}: {outcome}");
        assert_eq!(outcome["changed"], false, "{spelling}: {outcome}");
    }
}

#[tokio::test]
async fn an_alias_of_the_current_store_changes_nothing() {
    let server = server_with(Seams::default()).await;
    let (sha256, _) = server.onnx(1).await;
    let store = server.default_store();
    let links = TempDir::new().unwrap();
    let alias = links.path().join("alias");
    link_dir(server.dir.path(), &alias);
    let target = alias.join(store.file_name().unwrap());

    let (status, body) = move_to(&server, &target).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["path"], text(&store), "{body}");
    assert_eq!(body["move"], Value::Null, "{body}");
    assert_eq!(names(&store.join("blobs")), vec![sha256]);
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&store), "{view}");
    let audit = settled_audit(&server, 1).await;
    assert_eq!(audit[0].0, "accepted", "{}", audit[0].1);
    assert_eq!(audit[0].1["changed"], false, "{}", audit[0].1);
}

#[tokio::test]
async fn store_paths_are_an_allowlist() {
    let server = server_with(Seams::default()).await;
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    let mut cases: Vec<(String, &str)> = vec![
        (String::new(), "empty"),
        (format!("{root}{}", "a".repeat(1100)), "too_long"),
        ("models".to_owned(), "not_absolute"),
        (format!("{root}models\u{1}store"), "bad_component"),
    ];
    #[cfg(windows)]
    cases.extend(
        [
            ("C:models", "not_absolute"),
            ("\\models", "not_absolute"),
            ("\\\\?\\C:\\models", "unsupported_prefix"),
            ("\\\\?\\UNC\\server\\share\\models", "unsupported_prefix"),
            ("\\\\.\\C:\\models", "unsupported_prefix"),
            ("C:\\models\\..\\store", "dot_segments"),
            ("C:\\models\\.\\store", "dot_segments"),
            ("C:/models/../store", "dot_segments"),
            ("C:\\models.\\store", "bad_component"),
            ("C:\\models \\store", "bad_component"),
            ("C:\\models\\a:b", "bad_component"),
            ("C:\\CON", "reserved_name"),
            ("C:\\com1", "reserved_name"),
            ("C:\\models\\nul.txt", "reserved_name"),
            ("C:\\models\\LPT9\\store", "reserved_name"),
        ]
        .map(|(path, reason)| (path.to_owned(), reason)),
    );
    #[cfg(unix)]
    cases.extend(
        [
            ("models/store", "not_absolute"),
            ("/models/../store", "dot_segments"),
            ("/models/./store", "dot_segments"),
        ]
        .map(|(path, reason)| (path.to_owned(), reason)),
    );

    for (path, reason) in &cases {
        let answer = move_text(&server, path).await;
        assert_eq!(
            answer.1["params"]["reason"], *reason,
            "{path:?}: {}",
            answer.1
        );
        assert_bad_path(&answer, reason);
    }

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&server.default_store()), "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    let audit = settled_audit(&server, cases.len()).await;
    for ((path, reason), row) in cases.iter().zip(&audit) {
        assert_eq!(row.0, "rejected", "{path:?}: {}", row.1);
        assert_eq!(row.1["reason"], *reason, "{path:?}: {}", row.1);
    }
}

#[tokio::test]
async fn nested_stores_are_refused() {
    let server = server_with(Seams::default()).await;
    server.onnx(1).await;
    let store = server.default_store();
    let targets = [
        store.join("inside"),
        store.join("blobs"),
        server.dir.path().to_path_buf(),
    ];

    for target in &targets {
        let answer = move_to(&server, target).await;
        assert_eq!(
            answer.1["params"]["reason"],
            "nested",
            "{}: {}",
            target.display(),
            answer.1
        );
        assert_bad_path(&answer, "nested");
    }

    assert_eq!(
        names(&store),
        store_entries(),
        "nothing was created in the store"
    );
    let audit = settled_audit(&server, targets.len()).await;
    for row in &audit {
        assert_rejected(row, "nested");
    }
}

#[tokio::test]
async fn a_link_into_the_current_store_is_nested() {
    let server = server_with(Seams::default()).await;
    server.onnx(1).await;
    let store = server.default_store();
    let links = TempDir::new().unwrap();
    let link = links.path().join("into-store");
    link_dir(&store, &link);

    assert_bad_path(&move_to(&server, &link.join("new")).await, "nested");

    assert_eq!(
        names(&store),
        store_entries(),
        "nothing was created in the store"
    );
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "nested");
}

#[tokio::test]
async fn a_file_is_not_a_store() {
    let server = server_with(Seams::default()).await;
    let spare = TempDir::new().unwrap();
    let file = spare.path().join("models.bin");
    std::fs::write(&file, b"not a folder").unwrap();

    assert_bad_path(&move_to(&server, &file).await, "not_a_directory");

    assert_eq!(std::fs::read(&file).unwrap(), b"not a folder");
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "not_a_directory");
}

#[tokio::test]
async fn a_folder_with_other_content_is_refused() {
    let server = server_with(Seams::default()).await;
    server.onnx(1).await;
    let spare = TempDir::new().unwrap();
    let notes = spare.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("readme.txt"), b"keep me").unwrap();
    let mixed = spare.path().join("mixed");
    std::fs::create_dir_all(mixed.join("blobs")).unwrap();
    std::fs::write(mixed.join("photo.jpg"), b"keep me too").unwrap();

    for target in [&notes, &mixed] {
        let before = names(target);
        assert_bad_path(&move_to(&server, target).await, "not_empty");
        assert_eq!(
            names(target),
            before,
            "nothing was written into {}",
            target.display()
        );
    }
    assert_eq!(names(&mixed.join("blobs")), Vec::<String>::new());
    let audit = settled_audit(&server, 2).await;
    for row in &audit {
        assert_rejected(row, "not_empty");
    }
}

#[tokio::test]
async fn another_gcs_store_is_refused() {
    let server = server_with(Seams::default()).await;
    server.onnx(1).await;
    let spare = TempDir::new().unwrap();
    let other = spare.path().join("other");
    std::fs::create_dir_all(other.join("blobs")).unwrap();
    std::fs::write(other.join(MARKER), foreign_marker()).unwrap();

    assert_bad_path(&move_to(&server, &other).await, "other_store");

    assert_eq!(
        std::fs::read_to_string(other.join(MARKER)).unwrap(),
        foreign_marker()
    );
    assert_eq!(names(&other.join("blobs")), Vec::<String>::new());
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "other_store");
}

#[tokio::test]
async fn an_unwritable_target_is_refused_and_cleaned() {
    let spare = TempDir::new().unwrap();
    let kept = spare.path().join("kept");
    std::fs::create_dir(&kept).unwrap();
    let target = kept.join("new").join("store");
    let refused = spare.path().to_path_buf();
    let server = server_with(fs_only(fs_seam(move |event| {
        if let FsEvent::Probe { path } = event
            && lies_under(path, &refused)
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    })))
    .await;
    server.onnx(1).await;

    assert_bad_path(&move_to(&server, &target).await, "unwritable");

    assert!(kept.is_dir(), "a folder that existed before stays");
    assert_eq!(
        names(&kept),
        Vec::<String>::new(),
        "every folder the request created is gone"
    );
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&server.default_store()), "{view}");
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "unwritable");
}

#[tokio::test]
async fn a_target_without_room_is_refused() {
    let spare = TempDir::new().unwrap();
    let short = spare.path().join("room-short");
    let unknown = spare.path().join("room-unknown");
    let exact = spare.path().join("room-exact");
    for folder in [&short, &unknown, &exact] {
        std::fs::create_dir(folder).unwrap();
    }
    let used_bytes = Arc::new(AtomicU64::new(0));
    let seam = {
        let (short, unknown, exact) = (short.clone(), unknown.clone(), exact.clone());
        let used_bytes = Arc::clone(&used_bytes);
        fs_seam(move |event| {
            if let FsEvent::FreeSpace { path, free } = event {
                let used = used_bytes.load(Ordering::SeqCst);
                if lies_under(path, &short) {
                    **free = Some(used + GIB - 1);
                } else if lies_under(path, &exact) {
                    **free = Some(used + GIB);
                } else if lies_under(path, &unknown) {
                    return Err(io::Error::other("free space unreadable"));
                }
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let used = used(&models);
    used_bytes.store(used, Ordering::SeqCst);

    let answer = move_to(&server, &short).await;
    assert_refused(
        &answer,
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_storage",
    );
    assert_eq!(
        answer.1["params"],
        json!({ "needed_bytes": used + GIB, "free_bytes": used + GIB - 1 }),
        "{}",
        answer.1
    );
    assert_bad_path(&move_to(&server, &unknown).await, "space_unknown");
    assert_eq!(names(&short), Vec::<String>::new());
    assert_eq!(names(&unknown), Vec::<String>::new());

    assert_started(&move_to(&server, &exact).await, &exact);
    move_done(&server).await;
    let audit = settled_audit(&server, 3).await;
    assert_eq!(audit[0].0, "rejected", "{}", audit[0].1);
    assert_rejected(&audit[1], "space_unknown");
    assert_eq!(audit[2].0, "accepted", "{}", audit[2].1);
}

#[tokio::test]
async fn a_move_waits_for_uploads() {
    let points = Points::default();
    let deleting = points.hold(|point| matches!(point, Point::DeleteCommitted { .. }));
    let server = server_with(points.seams()).await;
    let (archived_sha, _) = server.onnx(1).await;
    let (status, body) = server.archive(&archived_sha).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let store = server.default_store();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    let model = large_model(7, 512 * 1024);
    let (sender, upload) = held_upload(&server, "held.pt");
    sender
        .send(Bytes::copy_from_slice(&model[..256 * 1024]))
        .unwrap();
    wait_for("the upload writes its temp file", || temp_written(&store)).await;
    assert_refused(
        &move_to(&server, &target).await,
        StatusCode::CONFLICT,
        "model_store_busy",
    );
    assert!(!target.exists(), "a refused move creates nothing");
    let mut rest = model[256 * 1024..].to_vec();
    rest.extend(upload_tail());
    sender.send(Bytes::from(rest)).unwrap();
    drop(sender);
    let (status, body) = upload.await.unwrap();
    assert!(
        status.is_success(),
        "the held upload completes: {status} {body}"
    );

    let delete = spawn_request(
        &server,
        request(Method::DELETE, &format!("/models/{archived_sha}"), ADMIN)
            .body(Body::empty())
            .unwrap(),
    );
    deleting.entered.notified().await;
    assert_refused(
        &move_to(&server, &target).await,
        StatusCode::CONFLICT,
        "model_store_busy",
    );
    assert!(!target.exists(), "a refused move creates nothing");
    deleting.release.notify_one();
    let (status, body) = delete.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&store), "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    let audit = settled_audit(&server, 2).await;
    for (result, outcome) in &audit {
        assert_eq!(result, "rejected", "{outcome}");
    }
    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;
    assert_blob(&target, &sha256_hex(&model));
}

#[tokio::test]
async fn uploads_and_deletes_wait_for_a_move() {
    let hold = Hold::new();
    let _released = Released(Arc::clone(&hold));
    let server = server_with(copy_held(&hold)).await;
    let (approve_sha, _) = server.onnx(1).await;
    let (archive_sha, _) = server.onnx(2).await;
    let (revoke_sha, _) = server.approved(3).await;
    let (delete_sha, _) = server.onnx(4).await;
    let (status, body) = server.archive(&delete_sha).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(&server, &target).await, &target);
    hold.wait_entered(1).await;

    assert_refused(
        &server.upload_raw("det-5.onnx", &onnx_model(5)).await,
        StatusCode::CONFLICT,
        "model_store_moving",
    );
    assert_refused(
        &server.delete_model(&delete_sha).await,
        StatusCode::CONFLICT,
        "model_store_moving",
    );
    let (status, body) = server.bench(&approve_sha, true, "bench pass").await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "evidence during a move: {body}"
    );
    let token = server.token(&approve_sha).await;
    let (status, body) = server.approve(&approve_sha, &token, "bench passed").await;
    assert_eq!(status, StatusCode::OK, "approve during a move: {body}");
    let (status, body) = server.archive(&archive_sha).await;
    assert_eq!(status, StatusCode::OK, "archive during a move: {body}");
    let (status, body) = server.revoke(&revoke_sha, "recalled").await;
    assert_eq!(status, StatusCode::OK, "revoke during a move: {body}");
    assert_downloads(&server, &approve_sha, &onnx_model(1)).await;

    hold.release();
    move_done(&server).await;
    let rows = |sha256: &str| format!("SELECT count(*) FROM models WHERE sha256 = '{sha256}'");
    assert_eq!(
        server.count(&rows(&delete_sha)).await,
        1,
        "the refused delete changed nothing"
    );
    assert_eq!(
        server.count(&rows(&sha256_hex(&onnx_model(5)))).await,
        0,
        "the refused upload stored nothing"
    );
}

#[tokio::test]
async fn one_move_at_a_time() {
    let hold = Hold::new();
    let _released = Released(Arc::clone(&hold));
    let server = server_with(copy_held(&hold)).await;
    server.onnx(1).await;
    let spare = TempDir::new().unwrap();
    let first = spare.path().join("first");
    let second = spare.path().join("second");
    assert_started(&move_to(&server, &first).await, &first);
    hold.wait_entered(1).await;

    assert_refused(
        &move_to(&server, &second).await,
        StatusCode::CONFLICT,
        "model_store_moving",
    );
    assert!(!second.exists(), "the refused move creates nothing");

    hold.release();
    move_done(&server).await;
    assert_eq!(store_view(&server).await["path"], text(&first));
    let audit = settled_audit(&server, 2).await;
    assert_eq!(audit[0].0, "accepted", "{}", audit[0].1);
    assert_eq!(audit[1].0, "rejected", "{}", audit[1].1);
}

#[tokio::test]
async fn a_corrupt_source_blob_fails_the_move_and_names_it() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let store = server.default_store();
    let (bad_sha, bad_bytes) = &models[0];
    overwrite(&blob(&store, bad_sha), 3, &[!bad_bytes[3]]);

    assert_move_fails_on(&server, Some(bad_sha), "source_corrupt", 1).await;

    assert_blob(&store, &models[1].0);
    let (status, body) = download_refusal(&server, bad_sha).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "model_file_corrupt", "{body}");
    assert_eq!(body["params"]["reason"], "digest_mismatch", "{body}");
    let (status, body) = server.upload_raw("det-1.onnx", bad_bytes).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a re-upload restores the blob: {body}"
    );
    assert_downloads(&server, bad_sha, bad_bytes).await;

    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let folder = blob(&server.default_store(), &models[1].0);
    std::fs::remove_file(&folder).unwrap();
    std::fs::create_dir(&folder).unwrap();
    assert_move_fails_on(&server, Some(&models[1].0), "source_corrupt", 1).await;
    assert!(folder.is_dir(), "the source is untouched");

    #[cfg(unix)]
    {
        let server = server_with(Seams::default()).await;
        let models = two_models(&server).await;
        let (sha256, bytes) = &models[0];
        let elsewhere = server.dir.path().join("elsewhere.onnx");
        std::fs::write(&elsewhere, bytes).unwrap();
        let link = blob(&server.default_store(), sha256);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert_move_fails_on(&server, Some(sha256), "source_corrupt", 1).await;
    }
}

#[tokio::test]
async fn a_missing_source_blob_fails_the_move() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let store = server.default_store();
    std::fs::remove_file(blob(&store, &models[0].0)).unwrap();

    assert_move_fails_on(&server, Some(&models[0].0), "source_missing", 1).await;

    assert_blob(&store, &models[1].0);
}

#[tokio::test]
async fn discard_missing_skips_absent_blobs() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let (missing_sha, missing_bytes) = &models[0];
    let (kept_sha, kept_bytes) = &models[1];
    std::fs::remove_file(blob(&server.default_store(), missing_sha)).unwrap();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    assert_started(&move_discarding(&server, &target).await, &target);
    let ended = move_done(&server).await;

    assert_eq!(ended["discarded"], json!([missing_sha]), "{ended}");
    assert_eq!(store_view(&server).await["path"], text(&target));
    assert_blob(&target, kept_sha);
    assert!(!blob(&target, missing_sha).exists());
    let audit = settled_audit(&server, 1).await;
    assert_eq!(audit[0].0, "accepted", "{}", audit[0].1);
    assert_eq!(
        audit[0].1["discarded"],
        json!([missing_sha]),
        "{}",
        audit[0].1
    );
    let (status, body) = download_refusal(&server, missing_sha).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "model_file_missing", "{body}");
    assert_downloads(&server, kept_sha, kept_bytes).await;

    let (status, body) = server.upload_raw("det-1.onnx", missing_bytes).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a re-upload restores the blob: {body}"
    );
    assert_blob(&target, missing_sha);
    assert_downloads(&server, missing_sha, missing_bytes).await;
}

#[tokio::test]
async fn a_lost_store_can_be_left_behind_on_purpose() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let store = server.default_store();
    std::fs::write(store.join(MARKER), foreign_marker()).unwrap();
    let server = server.restart_with(Seams::default()).await;
    let view = store_view(&server).await;
    assert_eq!(
        view["state"],
        json!({ "state": "unavailable", "reason": "not_this_store" }),
        "{view}"
    );
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("rescue");

    let answer = move_to(&server, &target).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
    );
    assert_eq!(answer.1["params"]["path"], text(&store), "{}", answer.1);
    assert!(!target.exists(), "the refused move creates nothing");

    assert_started(&move_discarding(&server, &target).await, &target);
    let ended = move_done(&server).await;
    let all = sorted(models.iter().map(|(sha256, _)| sha256.clone()));
    let discarded = |list: &Value| {
        sorted(
            list.as_array()
                .unwrap_or_else(|| panic!("a discarded list, got {list}"))
                .iter()
                .map(|sha256| sha256.as_str().unwrap().to_owned()),
        )
    };
    assert_eq!(discarded(&ended["discarded"]), all, "{ended}");
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&target), "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    assert!(target.join(MARKER).is_file(), "the target got a marker");
    assert_eq!(
        names(&target.join("blobs")),
        Vec::<String>::new(),
        "nothing was copied"
    );
    for (sha256, _) in &models {
        assert_blob(&store, sha256);
    }
    assert_eq!(
        std::fs::read_to_string(store.join(MARKER)).unwrap(),
        foreign_marker(),
        "the lost store is left untouched"
    );
    let audit = settled_audit(&server, 2).await;
    assert_eq!(audit[0].0, "rejected", "{}", audit[0].1);
    assert_eq!(audit[1].0, "accepted", "{}", audit[1].1);
    assert_eq!(discarded(&audit[1].1["discarded"]), all, "{}", audit[1].1);
    assert_eq!(audit[1].1["copied_bytes"], 0, "{}", audit[1].1);
}

#[tokio::test]
async fn a_full_disk_during_a_move_is_undone() {
    let server = server_with(fs_only(fs_seam(|event| {
        if matches!(event, FsEvent::MoveWrite { .. }) {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        Ok(())
    })))
    .await;
    let models = two_models(&server).await;

    assert_move_fails_on(&server, None, "insufficient_storage", 1).await;

    for (sha256, _) in &models {
        assert_blob(&server.default_store(), sha256);
    }
}

#[tokio::test]
async fn a_write_error_during_a_move_is_undone() {
    let server = server_with(fs_only(fs_seam(|event| {
        if matches!(event, FsEvent::MoveWrite { .. }) {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        Ok(())
    })))
    .await;
    let models = two_models(&server).await;

    assert_move_fails_on(&server, None, "io", 1).await;

    for (sha256, _) in &models {
        assert_blob(&server.default_store(), sha256);
    }
}

/// A move of two blobs stopped while the second one copies: the first blob is in the target,
/// the old copy thread still waits on `hold`, and the server has restarted with `seams`.
struct HalfCopied {
    server: Server,
    models: Vec<(String, Vec<u8>)>,
    target: PathBuf,
    first: String,
    second: String,
    _spare: TempDir,
    _released: Released,
}

async fn half_copied(seams_after_restart: Seams) -> HalfCopied {
    let hold = Hold::new();
    let released = Released(Arc::clone(&hold));
    let first = Arc::new(Mutex::new(None::<String>));
    let seam = {
        let hold = Arc::clone(&hold);
        let first = Arc::clone(&first);
        fs_seam(move |event| {
            if let FsEvent::MoveWrite { sha256, .. } = event {
                let mut seen = first.lock().unwrap();
                let second_blob = seen.as_deref().is_some_and(|first| first != *sha256);
                if seen.is_none() {
                    *seen = Some(sha256.to_string());
                }
                drop(seen);
                if second_blob {
                    hold.block();
                }
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(&server, &target).await, &target);
    hold.wait_entered(1).await;
    let first = first.lock().unwrap().clone().unwrap();
    let second = models
        .iter()
        .map(|(sha256, _)| sha256.clone())
        .find(|sha256| *sha256 != first)
        .unwrap();
    let server = server.restart_with(seams_after_restart).await;
    HalfCopied {
        server,
        models,
        target,
        first,
        second,
        _spare: spare,
        _released: released,
    }
}

#[tokio::test]
async fn a_move_stopped_midway_leaves_the_old_store_in_use() {
    let half = half_copied(Seams::default()).await;
    let server = &half.server;
    let old = server.default_store();

    assert!(
        half.target.join(MARKER).is_file(),
        "the target holds a marker"
    );
    assert_blob(&half.target, &half.first);
    assert!(
        !blob(&half.target, &half.second).exists(),
        "the second blob never completed"
    );
    let view = store_view(server).await;
    assert_eq!(view["path"], text(&old), "{view}");
    assert_eq!(view["previous_path"], Value::Null, "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    for (sha256, bytes) in &half.models {
        assert_blob(&old, sha256);
        assert_downloads(server, sha256, bytes).await;
    }
    let audit = server.audit(MOVE_AUDIT).await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "result_unknown", "{}", audit[0].1);
}

#[tokio::test]
async fn a_move_to_a_half_copied_target_resumes() {
    let (log, seam) = copy_log();
    let half = half_copied(fs_only(seam)).await;
    let server = &half.server;
    let stale = half
        .target
        .join("blobs")
        .join(format!("{}.partial", "f".repeat(64)));
    std::fs::write(&stale, b"left by a stopped move").unwrap();

    assert_started(&move_to(server, &half.target).await, &half.target);
    move_done(server).await;

    assert_eq!(store_view(server).await["path"], text(&half.target));
    assert_eq!(
        names(&half.target.join("blobs")),
        sorted([half.first.clone(), half.second.clone()]),
        "the .partial files are gone and both blobs are in place"
    );
    assert_blob(&half.target, &half.first);
    assert_blob(&half.target, &half.second);
    assert_eq!(
        written(&log),
        BTreeSet::from([half.second.clone()]),
        "the verified blob was kept, not copied again"
    );
}

#[tokio::test]
async fn a_move_stopped_after_its_switch_uses_the_new_store() {
    let points = Points::default();
    let switch = points.hold(|point| matches!(point, Point::MoveSwitchWritten));
    let server = server_with(points.seams()).await;
    let models = two_models(&server).await;
    let old = server.default_store();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(&server, &target).await, &target);
    switch.entered.notified().await;

    let server = server.restart_with(Seams::default()).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&target), "{view}");
    assert_eq!(view["previous_path"], text(&old), "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    for (sha256, bytes) in &models {
        assert_blob(&target, sha256);
        assert_downloads(&server, sha256, bytes).await;
    }
}

#[tokio::test]
async fn a_stop_inside_a_large_blob_takes_effect_within_one_buffer() {
    let models_cell = Arc::new(OnceLock::<FleetModels>::new());
    let buffers = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(AtomicBool::new(false));
    let after_stop = Arc::new(AtomicUsize::new(0));
    let seam = {
        let (models_cell, buffers, stopped, after_stop) = (
            Arc::clone(&models_cell),
            Arc::clone(&buffers),
            Arc::clone(&stopped),
            Arc::clone(&after_stop),
        );
        fs_seam(move |event| {
            if matches!(event, FsEvent::MoveWrite { .. }) {
                if stopped.load(Ordering::SeqCst) {
                    after_stop.fetch_add(1, Ordering::SeqCst);
                } else if buffers.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                    models_cell.get().unwrap().shutdown();
                    stopped.store(true, Ordering::SeqCst);
                }
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    assert!(models_cell.set(server.models.clone()).is_ok());
    let bytes = large_model(1, 8 * MIB);
    let (sha256, _) = server.upload("large.pt", &bytes).await;
    let old = server.default_store();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    assert_started(&move_to(&server, &target).await, &target);
    move_failed(&server, "stopped").await;

    assert!(
        stopped.load(Ordering::SeqCst),
        "the stop came inside the blob"
    );
    assert_eq!(
        after_stop.load(Ordering::SeqCst),
        0,
        "no buffer starts after the stop"
    );
    assert!(target.join(MARKER).is_file(), "no undo ran at the stop");
    assert!(!blob(&target, &sha256).exists());
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&old), "{view}");

    let server = server.restart_with(Seams::default()).await;
    assert_eq!(store_view(&server).await["path"], text(&old));
    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;
    assert_blob(&target, &sha256);
}

#[tokio::test]
async fn a_path_handed_out_before_a_switch_keeps_working() {
    let server = server_with(Seams::default()).await;
    let bytes = onnx_model(1);
    let (sha256, _) = server.approved(1).await;
    let handed = server.models.gate(&sha256, Target::Real).await.unwrap();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;

    assert_eq!(
        std::fs::read(&handed.path).unwrap(),
        bytes,
        "the path handed out before the switch still reads the model"
    );
    assert_downloads(&server, &sha256, &bytes).await;
    let after = server.models.gate(&sha256, Target::Real).await.unwrap();
    assert!(after.path.starts_with(&target), "{}", after.path.display());
    assert_eq!(std::fs::read(&after.path).unwrap(), bytes);
}

#[tokio::test]
async fn moving_back_reuses_verified_blobs() {
    let (log, seam) = copy_log();
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let (kept_sha, kept_bytes) = &models[0];
    let (deleted_sha, _) = &models[1];
    let first = server.default_store();
    let spare = TempDir::new().unwrap();
    let second = spare.path().join("store");
    assert_started(&move_to(&server, &second).await, &second);
    move_done(&server).await;
    let third = onnx_model(3);
    let (third_sha, _) = server.upload("det-3.onnx", &third).await;
    let (status, body) = server.archive(deleted_sha).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = server.delete_model(deleted_sha).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    log.lock().unwrap().clear();

    assert_started(&move_to(&server, &first).await, &first);
    move_done(&server).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&first), "{view}");
    assert_eq!(view["previous_path"], text(&second), "{view}");
    assert_eq!(
        names(&first.join("blobs")),
        sorted([kept_sha.clone(), third_sha.clone()]),
        "the blob without a row was swept after the switch"
    );
    assert_blob(&first, kept_sha);
    assert_blob(&first, &third_sha);
    assert_eq!(
        written(&log),
        BTreeSet::from([third_sha.clone()]),
        "only the missing blob was copied"
    );
    assert_downloads(&server, kept_sha, kept_bytes).await;
    assert_downloads(&server, &third_sha, &third).await;
    let audit = settled_audit(&server, 2).await;
    for (result, outcome) in &audit {
        assert_eq!(result, "accepted", "{outcome}");
    }
}

#[tokio::test]
async fn operators_cannot_move_the_store() {
    let server = server_with(Seams::default()).await;
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    let (status, body) = server
        .put_json(STORE_ROUTE, OPERATOR, &json!({ "path": text(&target) }))
        .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!target.exists());
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&server.default_store()), "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
}

#[tokio::test]
async fn a_move_reports_progress() {
    const HELD_AFTER: u64 = 65 * MIB as u64;
    const STEP: u64 = 64 * MIB as u64;
    let hold = Hold::new();
    let _released = Released(Arc::clone(&hold));
    let copied = Arc::new(AtomicU64::new(0));
    let held_at = Arc::new(AtomicU64::new(0));
    let seam = {
        let (hold, copied, held_at) =
            (Arc::clone(&hold), Arc::clone(&copied), Arc::clone(&held_at));
        fs_seam(move |event| {
            if let FsEvent::MoveWrite { len, .. } = event {
                let before = copied.fetch_add(*len as u64, Ordering::SeqCst);
                if before >= HELD_AFTER
                    && held_at
                        .compare_exchange(0, before, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    hold.block();
                }
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let bytes = large_model(1, 66 * MIB);
    let (_, size) = server.upload("big.pt", &bytes).await;
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    let answer = move_to(&server, &target).await;
    assert_started(&answer, &target);
    let started = &answer.1["move"];
    assert_eq!(started["copied_bytes"], 0, "{started}");
    assert_eq!(started["total_bytes"], size, "{started}");
    assert_eq!(started["started_by"], "user:admin", "{started}");
    assert!(started["started_at_ms"].as_i64().unwrap() > 0, "{started}");
    hold.wait_entered(1).await;

    let view = store_view(&server).await;
    let progress = &view["move"];
    assert_eq!(progress["state"], "copying", "{view}");
    assert_eq!(progress["target"], text(&target), "{view}");
    assert_eq!(progress["total_bytes"], size, "{view}");
    assert_eq!(progress["started_by"], "user:admin", "{view}");
    let reported = progress["copied_bytes"].as_u64().unwrap();
    let done_bytes = held_at.load(Ordering::SeqCst);
    assert!(
        reported <= done_bytes && reported + STEP >= done_bytes,
        "after {done_bytes} bytes copied the view shows {reported}, which lags by more than 64 MiB"
    );

    hold.release();
    move_done(&server).await;
}

#[tokio::test]
async fn a_finished_move_survives_restart() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let old = server.default_store();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;

    let server = server.restart_with(Seams::default()).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&target), "{view}");
    assert_eq!(view["previous_path"], text(&old), "{view}");
    assert_eq!(view["move"], Value::Null, "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    for (sha256, bytes) in &models {
        assert_downloads(&server, sha256, bytes).await;
    }
}

#[derive(Debug)]
enum Synced {
    File(PathBuf),
    Dir(PathBuf),
    Switch,
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[tokio::test]
async fn a_move_syncs_every_blob_and_folder_before_switching() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seam = {
        let events = Arc::clone(&events);
        fs_seam(move |event| {
            let synced = match event {
                FsEvent::MoveSyncFile { path } => Synced::File(path.to_path_buf()),
                FsEvent::MoveSyncDir { path } => Synced::Dir(path.to_path_buf()),
                FsEvent::MoveSwitch => Synced::Switch,
                _ => return Ok(()),
            };
            events.lock().unwrap().push(synced);
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let spare = TempDir::new().unwrap();
    let outer = spare.path().join("a");
    let inner = outer.join("b");
    let target = inner.join("store");

    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;

    let events = std::mem::take(&mut *events.lock().unwrap());
    let switch = events
        .iter()
        .position(|event| matches!(event, Synced::Switch))
        .unwrap_or_else(|| panic!("the switch write ran: {events:?}"));
    let before = &events[..switch];
    let blobs = target.join("blobs");
    for (sha256, _) in &models {
        let partial = format!("{sha256}.partial");
        assert!(
            before.iter().any(|event| matches!(event, Synced::File(path)
                if path.file_name().is_some_and(|name| name == partial.as_str())
                    && same_folder(path.parent().unwrap(), &blobs))),
            "{partial} was synced before the switch: {events:?}"
        );
    }
    assert!(
        before.iter().any(|event| matches!(event, Synced::File(path)
            if [target.clone(), target.join("tmp")]
                .iter()
                .any(|folder| same_folder(path.parent().unwrap(), folder)))),
        "the marker temp was synced before the switch: {events:?}"
    );
    let flushed: Vec<&PathBuf> = before
        .iter()
        .filter_map(|event| match event {
            Synced::Dir(path) => Some(path),
            _ => None,
        })
        .collect();
    let order = [
        blobs.clone(),
        target.clone(),
        inner.clone(),
        outer.clone(),
        spare.path().to_path_buf(),
    ];
    let mut next = 0;
    for path in &flushed {
        if next < order.len() && same_folder(path, &order[next]) {
            next += 1;
        }
    }
    assert_eq!(
        next,
        order.len(),
        "blobs/, the root, each created folder's parent outward and the deepest folder that \
         existed were flushed in that order before the switch: {events:?}"
    );
}

#[tokio::test]
async fn a_failed_move_never_removes_what_existed_before() {
    let links = TempDir::new().unwrap();
    let alias = links.path().join("alias");
    let decoy = links.path().join("decoy");
    let seam = {
        let (alias, decoy, links_dir) = (alias.clone(), decoy.clone(), links.path().to_path_buf());
        fs_seam(move |event| {
            match event {
                FsEvent::Canonicalize { path, canonical } if path.starts_with(&alias) => {
                    **canonical = Some(decoy.join(path.strip_prefix(&alias).unwrap()));
                }
                FsEvent::Probe { path } if !lies_under(path, &links_dir) => {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                _ => {}
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let store = server.default_store();
    link_dir(server.dir.path(), &alias);
    let target = alias.join(store.file_name().unwrap());
    let (missing_sha, _) = &models[0];
    let (kept_sha, _) = &models[1];
    std::fs::remove_file(blob(&store, missing_sha)).unwrap();

    assert_started(&move_to(&server, &target).await, &target);
    let ended = move_failed(&server, "source_missing").await;

    assert_eq!(ended["sha256"], *missing_sha, "{ended}");
    assert_eq!(
        names(&store),
        store_entries(),
        "the marker and folders that existed stay"
    );
    assert_eq!(names(&store.join("blobs")), vec![kept_sha.clone()]);
    assert_blob(&store, kept_sha);
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&store), "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "source_missing");
}

#[tokio::test]
async fn a_panicking_move_releases_the_store() {
    let server = server_with(fs_only(fs_seam(|event| {
        if matches!(event, FsEvent::MoveWrite { .. }) {
            panic!("the copy seam panics the move");
        }
        Ok(())
    })))
    .await;
    two_models(&server).await;
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");

    assert_started(&move_to(&server, &target).await, &target);
    move_failed(&server, "io").await;

    let (status, body) = server.upload_raw("det-9.onnx", &onnx_model(9)).await;
    assert!(
        status.is_success(),
        "an upload after the panic is accepted: {status} {body}"
    );
    let audit = server.audit(MOVE_AUDIT).await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "result_unknown", "{}", audit[0].1);
}

#[tokio::test]
async fn a_store_hidden_by_a_later_mount_reads_unavailable() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("mnt");
    assert_started(&move_to(&server, &target).await, &target);
    move_done(&server).await;
    std::fs::rename(&target, spare.path().join("hidden")).unwrap();
    std::fs::create_dir(&target).unwrap();

    let server = server.restart_with(Seams::default()).await;

    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&target), "{view}");
    assert_eq!(
        view["state"],
        json!({ "state": "unavailable", "reason": "not_this_store" }),
        "{view}"
    );
    let (status, body) = download_refusal(&server, &models[0].0).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "model_store_unavailable", "{body}");
    assert_eq!(
        names(&target),
        Vec::<String>::new(),
        "the hiding folder is never touched"
    );
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_target_is_refused_within_2_s() {
    let hold = Hold::new();
    let _released = Released(Arc::clone(&hold));
    let seam = {
        let hold = Arc::clone(&hold);
        fs_seam(move |event| {
            if matches!(event, FsEvent::TargetInspect { .. }) {
                hold.block();
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let share = TempDir::new().unwrap();
    let target = share.path().join("store");

    let first = spawn_request(&server, put_request(&target));
    hold.wait_entered(1).await;
    answer_within(&first, Duration::from_millis(2_500)).await;
    assert_bad_path(&first.await.unwrap(), "unreachable");

    let second = spawn_request(&server, put_request(&target));
    answer_within(&second, Duration::from_millis(2_500)).await;
    assert_bad_path(&second.await.unwrap(), "unreachable");

    assert_eq!(
        hold.entered(),
        1,
        "one inspection thread, however long the share hangs"
    );
    let audit = settled_audit(&server, 2).await;
    for row in &audit {
        assert_rejected(row, "unreachable");
    }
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
async fn a_placeholder_source_fails_the_move_as_unreadable() {
    let server = server_with(Seams::default()).await;
    let models = two_models(&server).await;
    let (sha256, bytes) = &models[0];
    let placeholder = blob(&server.default_store(), sha256);
    attrib("+O", &placeholder);

    assert_move_fails_on(&server, Some(sha256), "source_unreadable", 1).await;

    attrib("-O", &placeholder);
    assert_downloads(&server, sha256, bytes).await;
}

#[tokio::test]
async fn a_target_aliasing_into_the_current_store_is_nested() {
    let links = TempDir::new().unwrap();
    let alias = links.path().join("into-blobs");
    let seam = {
        let alias = alias.clone();
        fs_seam(move |event| {
            if let FsEvent::Canonicalize { path, canonical } = event
                && path.starts_with(&alias)
            {
                **canonical = Some(path.to_path_buf());
            }
            Ok(())
        })
    };
    let server = server_with(fs_only(seam)).await;
    let models = two_models(&server).await;
    let store = server.default_store();
    link_dir(&store.join("blobs"), &alias);
    let blobs_before = names(&store.join("blobs"));

    assert_bad_path(
        &move_to(&server, &alias.join("new").join("store")).await,
        "nested",
    );

    assert_eq!(
        names(&store.join("blobs")),
        blobs_before,
        "the folders created inside the current store are removed"
    );
    assert!(alias.is_dir(), "the alias that existed before stays");
    for (sha256, _) in &models {
        assert_blob(&store, sha256);
    }
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&store), "{view}");
    assert_eq!(view["state"], json!({ "state": "available" }), "{view}");
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "nested");
}

#[tokio::test]
async fn a_target_that_is_a_link_is_refused() {
    let server = server_with(Seams::default()).await;
    server.onnx(1).await;
    let spare = TempDir::new().unwrap();
    let other = spare.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let link = spare.path().join("link");
    link_dir(&other, &link);

    assert_bad_path(&move_to(&server, &link).await, "linked");

    assert_eq!(names(&other), Vec::<String>::new(), "nothing was created");
    let view = store_view(&server).await;
    assert_eq!(view["path"], text(&server.default_store()), "{view}");
    let audit = settled_audit(&server, 1).await;
    assert_rejected(&audit[0], "linked");
}

#[tokio::test]
async fn downloads_continue_during_a_move() {
    let hold = Hold::new();
    let _released = Released(Arc::clone(&hold));
    let server = server_with(copy_held(&hold)).await;
    let models = two_models(&server).await;
    let old = server.default_store();
    let spare = TempDir::new().unwrap();
    let target = spare.path().join("store");
    assert_started(&move_to(&server, &target).await, &target);
    hold.wait_entered(1).await;

    for (sha256, bytes) in &models {
        assert_downloads(&server, sha256, bytes).await;
    }

    hold.release();
    move_done(&server).await;
    for (sha256, bytes) in &models {
        assert_downloads(&server, sha256, bytes).await;
        assert_blob(&old, sha256);
    }
}
