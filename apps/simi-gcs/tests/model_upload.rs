//! `/api/fleet/v1/models` over HTTP, with this binary as the inspector.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine as _;
use fleet_models::{Config, FleetModels, Import, ImportState, SandboxInspector, UploadLimits};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use simi_wire::release::TrustedKeys;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const BOUNDARY: &str = "simi-test-boundary";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";

/// `x-test-actor: admin` or `operator` is a logged-in user of that role.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Server {
    router: Router,
    models: FleetModels,
    store: Store,
    dir: TempDir,
}

impl Server {
    fn artifacts(&self) -> PathBuf {
        self.dir.path().join("model-artifacts")
    }

    fn imports(&self) -> Vec<String> {
        entries(&self.artifacts().join("imports"))
    }

    async fn import_rows(&self) -> i64 {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM model_imports",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn config(root: &Path, limits: UploadLimits) -> Config {
    Config {
        artifacts: root.join("model-artifacts"),
        inspector: SandboxInspector::new(env!("CARGO_BIN_EXE_simi-gcs").into()),
        trusted: TrustedKeys::default(),
        limits,
    }
}

/// A registry over `dir` and `store`, as a fresh start of the GCS opens it.
async fn server_on(store: Store, dir: TempDir, limits: UploadLimits) -> Server {
    let models = FleetModels::open(store.clone(), config(dir.path(), limits))
        .await
        .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, models.routes())
        .into_parts();
    Server {
        router,
        models,
        store,
        dir,
    }
}

async fn server(limits: UploadLimits) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_models::MIGRATIONS])
        .await
        .unwrap();
    server_on(store, dir, limits).await
}

fn fixture_input(id: &str) -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/models/registration_checks.json"
    );
    let fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
        .clone();
    base64::engine::general_purpose::STANDARD
        .decode(case["input_b64"].as_str().unwrap())
        .unwrap()
}

fn part_head(filename: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes()
}

fn part_tail() -> Vec<u8> {
    format!("\r\n--{BOUNDARY}--\r\n").into_bytes()
}

fn multipart(filename: &str, data: &[u8]) -> Vec<u8> {
    [part_head(filename), data.to_vec(), part_tail()].concat()
}

struct Reply {
    status: StatusCode,
    body: serde_json::Value,
}

impl Reply {
    fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or_default()
    }

    fn import(&self) -> Import {
        serde_json::from_value(self.body.clone()).unwrap()
    }
}

async fn send(router: &Router, request: Request<Body>) -> Reply {
    let response = tokio::time::timeout(Duration::from_secs(30), router.clone().oneshot(request))
        .await
        .expect("the server answers within 30 s")
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    }
}

fn request(method: Method, path: &str, actor: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "localhost")
        .header("x-test-actor", actor)
}

fn upload_request(actor: &str, body: Vec<u8>) -> Request<Body> {
    request(Method::POST, "/models/imports", actor)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap()
}

/// An upload whose body arrives through the returned sender, with no
/// declared length.
fn streamed_upload(actor: &str) -> (Request<Body>, mpsc::Sender<Result<Bytes, std::io::Error>>) {
    let (sender, receiver) = mpsc::channel(4);
    let stream = tokio_stream::wrappers::ReceiverStream::new(receiver);
    let request = request(Method::POST, "/models/imports", actor)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from_stream(stream))
        .unwrap();
    (request, sender)
}

async fn upload(server: &Server, filename: &str, data: &[u8]) -> Reply {
    send(
        &server.router,
        upload_request(ADMIN, multipart(filename, data)),
    )
    .await
}

async fn settled(models: &FleetModels, id: &str) -> Import {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let import = models.import(id).await.unwrap();
        if import.state != ImportState::Checking {
            return import;
        }
        assert!(Instant::now() < deadline, "import {id} still checking");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_registers_lists_and_audits() {
    let server = server(UploadLimits::default()).await;
    let reply = upload(
        &server,
        "C:\\models\\det.dxmodel",
        &fixture_input("dxmodel_rfdetr_valid"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{:?}", reply.body);
    let import = reply.import();
    assert_eq!(import.filename, "det.dxmodel", "stored without its path");
    let registered = settled(&server.models, &import.id).await;
    assert_eq!(registered.state, ImportState::Registered, "{registered:?}");

    let list = send(
        &server.router,
        request(Method::GET, "/models", OPERATOR)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.body["models"][0]["model_id"], "dx.test-detector");

    let id = import.id.clone();
    let params: String = server
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT params_json FROM audit_events \
                 WHERE kind = 'fleet.models.import.stored' AND target = ?1",
                [format!("/models/imports/{id}")],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    let params: serde_json::Value = serde_json::from_str(&params).unwrap();
    assert_eq!(params["import_id"], import.id.as_str());
    assert_eq!(params["filename"], "det.dxmodel");
    assert_eq!(params["sha256"].as_str().unwrap().len(), 64);
}

#[tokio::test(flavor = "multi_thread")]
async fn operators_read_but_do_not_write() {
    let server = server(UploadLimits::default()).await;
    let package = fixture_input("dxmodel_rfdetr_valid");
    let refused = send(
        &server.router,
        upload_request(OPERATOR, multipart("det.dxmodel", &package)),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    for path in ["/models/imports/x/recheck", "/models/imports/x/confirm"] {
        let reply = send(
            &server.router,
            request(Method::POST, path, OPERATOR)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert!(server.imports().is_empty());
    assert_eq!(server.import_rows().await, 0);
    let read = send(
        &server.router,
        request(Method::GET, "/models", OPERATOR)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_over_the_limit_are_refused_and_leave_nothing() {
    let limits = UploadLimits {
        max_upload_bytes: 4096,
        ..UploadLimits::default()
    };
    let server = server(limits).await;
    let big = vec![0u8; 8192];

    let declared = send(
        &server.router,
        upload_request(ADMIN, multipart("m.onnx", &big)),
    )
    .await;
    assert_eq!(declared.status, StatusCode::PAYLOAD_TOO_LARGE);

    let (request, sender) = streamed_upload(ADMIN);
    let body = multipart("m.onnx", &big);
    tokio::spawn(async move {
        for chunk in body.chunks(1024) {
            if sender
                .send(Ok(Bytes::copy_from_slice(chunk)))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let streamed = send(&server.router, request).await;
    assert_eq!(streamed.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(streamed.code(), "payload_too_large");
    assert!(server.imports().is_empty(), "{:?}", server.imports());
    assert_eq!(server.import_rows().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_upload_leaves_nothing() {
    let server = server(UploadLimits::default()).await;
    let (request, sender) = streamed_upload(ADMIN);
    let reply = tokio::spawn({
        let router = server.router.clone();
        async move { send(&router, request).await }
    });
    sender.send(Ok(part_head("m.onnx").into())).await.unwrap();
    sender.send(Ok(Bytes::from(vec![7u8; 4096]))).await.unwrap();
    let artifacts = server.artifacts();
    wait_until("the upload directory", || {
        !entries(&artifacts.join("imports")).is_empty()
    })
    .await;
    sender
        .send(Err(std::io::Error::other("connection reset")))
        .await
        .unwrap();
    let reply = reply.await.unwrap();
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(server.imports().is_empty(), "{:?}", server.imports());
    assert_eq!(server.import_rows().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_uploads_hold_both_slots() {
    let server = server(UploadLimits::default()).await;
    let mut senders = Vec::new();
    let mut replies = Vec::new();
    for _ in 0..2 {
        let (request, sender) = streamed_upload(ADMIN);
        let router = server.router.clone();
        replies.push(tokio::spawn(async move { send(&router, request).await }));
        sender.send(Ok(part_head("m.onnx").into())).await.unwrap();
        senders.push(sender);
    }
    let artifacts = server.artifacts();
    wait_until("both uploads to start", || {
        entries(&artifacts.join("imports")).len() == 2
    })
    .await;

    let package = fixture_input("dxmodel_rfdetr_valid");
    let busy = upload(&server, "det.dxmodel", &package).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(busy.code(), "import_busy");

    // A client that goes away gives its slot back.
    drop(senders.pop());
    let gone = replies.pop().unwrap().await.unwrap();
    assert_eq!(gone.status, StatusCode::BAD_REQUEST);
    let accepted = upload(&server, "det.dxmodel", &package).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{:?}", accepted.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_upload_times_out_and_frees_its_slot() {
    let limits = UploadLimits {
        idle_timeout: Duration::from_millis(300),
        ..UploadLimits::default()
    };
    let server = server(limits).await;
    let mut held = Vec::new();
    let mut replies = Vec::new();
    for _ in 0..2 {
        let (request, sender) = streamed_upload(ADMIN);
        let router = server.router.clone();
        replies.push(tokio::spawn(async move { send(&router, request).await }));
        sender.send(Ok(part_head("m.onnx").into())).await.unwrap();
        held.push(sender);
    }
    for reply in replies {
        let reply = reply.await.unwrap();
        assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(reply.code(), "upload_stalled");
    }
    assert!(server.imports().is_empty(), "{:?}", server.imports());
    let accepted = upload(
        &server,
        "det.dxmodel",
        &fixture_input("dxmodel_rfdetr_valid"),
    )
    .await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{:?}", accepted.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_failure_settles_the_import() {
    let server = server(UploadLimits::default()).await;
    // A file where the releases directory belongs: placing the release fails.
    std::fs::create_dir_all(server.artifacts()).unwrap();
    std::fs::write(server.artifacts().join("releases"), b"in the way").unwrap();
    let reply = upload(
        &server,
        "det.dxmodel",
        &fixture_input("dxmodel_rfdetr_valid"),
    )
    .await;
    let failed = settled(&server.models, &reply.import().id).await;
    assert_eq!(failed.state, ImportState::Rejected, "{failed:?}");
    let rejection = failed.rejection.unwrap();
    assert_eq!(
        (rejection.stage.as_str(), rejection.reason.as_str()),
        ("storage", "storage_failed")
    );
    assert!(server.imports().is_empty(), "{:?}", server.imports());
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_keep_the_disk_reserve() {
    let limits = UploadLimits {
        disk_reserve_bytes: u64::MAX / 2,
        ..UploadLimits::default()
    };
    let server = server(limits).await;
    let reply = upload(
        &server,
        "det.dxmodel",
        &fixture_input("dxmodel_rfdetr_valid"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(reply.code(), "insufficient_storage");
    assert!(server.imports().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_drafts_are_capped() {
    let limits = UploadLimits {
        max_drafts: 1,
        ..UploadLimits::default()
    };
    let server = server(limits).await;
    let model = fixture_input("draft_yolo");
    let first = upload(&server, "a.onnx", &model).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{:?}", first.body);
    let draft = settled(&server.models, &first.import().id).await;
    assert_eq!(draft.state, ImportState::NeedsSettings, "{draft:?}");

    let second = upload(&server, "b.onnx", &model).await;
    assert_eq!(second.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(second.code(), "model_drafts_full");
    let package = upload(&server, "c.dxmodel", &fixture_input("dxmodel_rfdetr_valid")).await;
    assert_eq!(
        package.status,
        StatusCode::ACCEPTED,
        "packages are not drafts"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_reupload_leaves_the_release_untouched() {
    let server = server(UploadLimits::default()).await;
    let first = upload(
        &server,
        "det.dxmodel",
        &fixture_input("dxmodel_rfdetr_valid"),
    )
    .await;
    let registered = settled(&server.models, &first.import().id).await;
    assert_eq!(registered.state, ImportState::Registered, "{registered:?}");
    let releases = server.artifacts().join("releases");
    let blobs = server.artifacts().join("blobs");
    let before = (snapshot(&releases), snapshot(&blobs));

    // Same name and version with other labels, then the same release with
    // a signature.json added: both refused, neither touches a file.
    for case in ["dxmodel_labels_partial", "dxmodel_signed_trusted"] {
        let again = upload(&server, "det.dxmodel", &fixture_input(case)).await;
        let refused = settled(&server.models, &again.import().id).await;
        assert_eq!(refused.state, ImportState::Rejected, "{case}");
        assert_eq!(
            refused.rejection.unwrap().reason,
            "version_exists",
            "{case}"
        );
        assert_eq!((snapshot(&releases), snapshot(&blobs)), before, "{case}");
    }
    assert!(server.imports().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn open_sweeps_orphans_and_expired_drafts() {
    let first = server(UploadLimits::default()).await;
    let artifacts = first.artifacts();
    let draft = upload(&first, "a.onnx", &fixture_input("draft_yolo")).await;
    let draft = settled(&first.models, &draft.import().id).await;
    assert_eq!(draft.state, ImportState::NeedsSettings);
    for dir in ["imports/feedface", "releases/deadbeef"] {
        std::fs::create_dir_all(artifacts.join(dir)).unwrap();
        std::fs::write(artifacts.join(dir).join("x"), b"left by a crash").unwrap();
    }
    std::fs::create_dir_all(artifacts.join("blobs")).unwrap();
    std::fs::write(artifacts.join("blobs/abc.onnx"), b"no version").unwrap();
    let Server { store, dir, .. } = first;

    // Reopened within the TTL: the draft stays, the orphans go.
    let second = server_on(store, dir, UploadLimits::default()).await;
    assert_eq!(second.imports(), std::slice::from_ref(&draft.id));
    assert!(entries(&artifacts.join("releases")).is_empty());
    assert!(entries(&artifacts.join("blobs")).is_empty());
    let Server { store, dir, .. } = second;

    let id = draft.id.clone();
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "UPDATE model_imports SET updated_at = 1 WHERE id = ?1",
                params![id],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let third = server_on(store, dir, UploadLimits::default()).await;
    assert!(third.imports().is_empty());
    let expired = third.models.import(&draft.id).await.unwrap();
    assert_eq!(expired.state, ImportState::Rejected);
    assert_eq!(expired.rejection.unwrap().reason, "import_expired");
}
