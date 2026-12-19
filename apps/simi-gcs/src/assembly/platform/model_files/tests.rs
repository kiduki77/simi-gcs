//! G8-02 frozen acceptance tests, rows M1 to M4: `POST /model-files/restore` on an in-process
//! router. The removable drives, a drive-read seam and a store-move seam are injected. Model
//! files are seen only through `GET /api/fleet/v1/models/{sha256}/file`; the store folder is the
//! test's own. Every interleaving goes through a seam; no assertion depends on how fast the
//! machine is.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_models::seams::{FsEvent, FsSeam};
use fleet_models::{Config, FleetModels, Seams};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::*;
use crate::assembly::platform::backup::sealed::{Kdf, SealParams, SealingWriter};
use crate::assembly::platform::removable::{BACKUP_FOLDER, RemovableDrive};
use crate::assembly::{FLEET_API, PLATFORM_API};

const PASSWORD: &str = "correct horse battery staple";
const FOREIGN_STORE_ID: &str = "0123456789abcdef0123456789abcdef";
const ARCHIVE: &str = "simi-backup-1-20261219T030405Z.dxsmodels";
const MIB: usize = 1 << 20;
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};

struct Admin;

impl Authenticator for Admin {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "admin".into(),
                role: Role::Admin,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Blocks a blocking thread once armed, until released.
#[derive(Default)]
struct Blocker {
    armed: AtomicBool,
    entered: tokio::sync::Notify,
    released: Mutex<bool>,
    wake: Condvar,
}

impl Blocker {
    fn block(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.notify_one();
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

struct World {
    dir: TempDir,
    /// The default model store folder.
    root: PathBuf,
    usb: PathBuf,
    store: Store,
    drives: Arc<Mutex<Vec<RemovableDrive>>>,
    /// A read of the archive at or past this offset fails. `u64::MAX` never.
    read_fails_at: Arc<AtomicU64>,
    moves: Arc<Blocker>,
    models: FleetModels,
    router: Router,
}

impl World {
    /// A model store with no model and one exFAT removable drive.
    async fn new() -> World {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("store");
        let usb = dir.path().join("usb");
        fs::create_dir_all(usb.join(BACKUP_FOLDER)).unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ::fleet_models::MIGRATIONS])
            .await
            .unwrap();
        let drives = Arc::new(Mutex::new(vec![RemovableDrive {
            mount: mount_of(&usb),
            root: usb.clone(),
            file_system: "exFAT".into(),
            free_bytes: 1 << 40,
        }]));
        let read_fails_at = Arc::new(AtomicU64::new(u64::MAX));
        let moves = Arc::new(Blocker::default());
        let (models, router) = serve(&store, &root, &drives, &read_fails_at, &moves).await;
        World {
            dir,
            root,
            usb,
            store,
            drives,
            read_fails_at,
            moves,
            models,
            router,
        }
    }

    /// The next process: a new `FleetModels` over the same database and default store.
    async fn reopen(&mut self) {
        self.models.shutdown();
        (self.models, self.router) = serve(
            &self.store,
            &self.root,
            &self.drives,
            &self.read_fails_at,
            &self.moves,
        )
        .await;
    }

    fn folder(&self) -> PathBuf {
        self.usb.join(BACKUP_FOLDER)
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost");
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = self.router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `POST /model-files/restore` for `file_name` on the default drive.
    async fn restore(&self, file_name: &str, password: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("{PLATFORM_API}/model-files/restore"),
            Some(&json!({
                "password": password,
                "drive": mount_of(&self.usb),
                "file_name": file_name,
            })),
        )
        .await
    }

    async fn upload(&self, filename: &str, data: &[u8]) -> String {
        const BOUNDARY: &str = "simi-restore-test-boundary";
        let mut body = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(data);
        body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
        let request = Request::builder()
            .method("POST")
            .uri(format!("{FLEET_API}/models"))
            .header(header::HOST, "localhost")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let model: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert!(status.is_success(), "upload {filename}: {status} {model}");
        model["sha256"].as_str().unwrap().to_owned()
    }

    /// `GET /models/{sha256}/file`: its status, and its bytes when it answered 200.
    async fn model_file(&self, sha256: &str) -> (StatusCode, Option<Vec<u8>>) {
        let request = Request::builder()
            .method("GET")
            .uri(format!("{FLEET_API}/models/{sha256}/file"))
            .header(header::HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await;
        match (status, bytes) {
            (StatusCode::OK, Ok(bytes)) => (status, Some(bytes.to_vec())),
            (status, _) => (status, None),
        }
    }

    async fn model_files(
        &self,
        models: &[(String, Vec<u8>)],
    ) -> Vec<(StatusCode, Option<Vec<u8>>)> {
        let mut answers = Vec::new();
        for (sha256, _) in models {
            answers.push(self.model_file(sha256).await);
        }
        answers
    }

    /// Every model answers 200 with its own bytes.
    async fn assert_served(&self, models: &[(String, Vec<u8>)], at: &str) {
        for (sha256, bytes) in models {
            let (status, served) = self.model_file(sha256).await;
            assert_eq!(status, StatusCode::OK, "{at}: {sha256}");
            assert!(
                served.as_ref() == Some(bytes),
                "{at}: {sha256} serves its bytes"
            );
        }
    }

    async fn store_view(&self) -> Value {
        let (status, body) = self
            .call("GET", &format!("{FLEET_API}/ai-settings"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["model_store"].clone()
    }

    async fn store_root(&self) -> PathBuf {
        PathBuf::from(self.store_view().await["path"].as_str().unwrap())
    }

    /// Deletes the stored file of each model by hand.
    async fn lose_files(&self, models: &[(String, Vec<u8>)]) {
        let root = self.store_root().await;
        for (sha256, _) in models {
            let path =
                find_file(&root, sha256).unwrap_or_else(|| panic!("no stored file for {sha256}"));
            fs::remove_file(path).unwrap();
        }
    }

    async fn execute(&self, sql: String) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(&sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn store_id(&self) -> String {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT store_id FROM model_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    /// Three uploaded models: two small, one past a 4 MiB chunk.
    async fn three_models(&self) -> Vec<(String, Vec<u8>)> {
        let mut models = Vec::new();
        for (n, len) in [(1, 3000), (2, 6 * MIB), (3, 5000)] {
            let bytes = pt_model(n, len);
            let sha256 = self.upload(&format!("model-{n}.pt"), &bytes).await;
            models.push((sha256, bytes));
        }
        models
    }

    fn put(&self, name: &str, sealed: &[u8]) -> PathBuf {
        let path = self.folder().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, sealed).unwrap();
        path
    }
}

async fn serve(
    store: &Store,
    root: &Path,
    drives: &Arc<Mutex<Vec<RemovableDrive>>>,
    read_fails_at: &Arc<AtomicU64>,
    moves: &Arc<Blocker>,
) -> (FleetModels, Router) {
    let fs: FsSeam = {
        let moves = Arc::clone(moves);
        Arc::new(move |event: FsEvent<'_>| {
            if let FsEvent::MoveWrite { .. } = event {
                moves.block();
            }
            Ok(())
        })
    };
    let models = FleetModels::open_with_seams(
        store.clone(),
        Config {
            artifacts: root.to_owned(),
            max_upload_bytes: ::fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
        },
        crate::assembly::models::unavailable_ports(),
        Seams {
            point: None,
            fs: Some(fs),
        },
    )
    .await
    .unwrap();
    let listed = Arc::clone(drives);
    let fails_at = Arc::clone(read_fails_at);
    let model_files = ModelFiles::new(ModelFilesParts {
        models: models.clone(),
        drives: Arc::new(move || listed.lock().unwrap().clone()),
        read: Some(Arc::new(move |done: u64| {
            if done >= fails_at.load(Ordering::SeqCst) {
                Err(std::io::Error::other("the test drive was pulled"))
            } else {
                Ok(())
            }
        })),
    });
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
        .nest(PLATFORM_API, routes(model_files))
        .nest(FLEET_API, models.routes())
        .into_parts();
    (models, router)
}

fn mount_of(path: &Path) -> String {
    path.to_str().expect("a UTF-8 test path").to_owned()
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A `.pt` model body of `len` bytes, distinct per `n`.
fn pt_model(n: u32, len: usize) -> Vec<u8> {
    let mut data = b"PK\x03\x04".to_vec();
    data.extend_from_slice(format!("restore-model-{n}").as_bytes());
    let mut fill = n.wrapping_mul(2_654_435_761);
    while data.len() < len {
        fill = fill.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push(fill.to_be_bytes()[1]);
    }
    data
}

fn find_file(root: &Path, name: &str) -> Option<PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|file| file == name) {
            return Some(path);
        }
    }
    None
}

/// Every file under `root`, relative.
fn tree(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

/// A tar of `members` in order. Names go into the header as they are, `..` included.
fn tar_of(members: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, bytes) in members {
        let mut header = tar::Header::new_gnu();
        let name = &mut header.as_gnu_mut().unwrap().name;
        name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(1_797_649_445);
        header.set_cksum();
        builder.append(&header, bytes.as_slice()).unwrap();
    }
    builder.into_inner().unwrap()
}

/// The plaintext of a `.dxsmodels`: each model as `models/<sha256>`, then the manifest listing
/// them, then any `extra` members.
fn models_tar(
    store_id: &str,
    models: &[(String, Vec<u8>)],
    extra: &[(String, Vec<u8>)],
) -> Vec<u8> {
    let mut members: Vec<(String, Vec<u8>)> = models
        .iter()
        .map(|(sha256, bytes)| (format!("models/{sha256}"), bytes.clone()))
        .chain(extra.iter().cloned())
        .collect();
    let files: Vec<Value> = members
        .iter()
        .map(
            |(path, bytes)| json!({ "path": path, "bytes": bytes.len(), "sha256": sha_hex(bytes) }),
        )
        .collect();
    let manifest = serde_json::to_vec_pretty(&json!({
        "format": "simi-models",
        "version": 1,
        "store_id": store_id,
        "created_at_ms": 1_797_649_445_000_i64,
        "files": files,
    }))
    .unwrap();
    members.push(("models-manifest.json".into(), manifest));
    tar_of(&members)
}

fn seal(plain: &[u8], password: &str) -> Vec<u8> {
    let params = SealParams {
        kdf: CHEAP,
        salt: [3; 16],
        nonce_prefix: [5; 7],
        created_at: UNIX_EPOCH + Duration::from_secs(1_797_649_445),
    };
    let mut writer = SealingWriter::new(Vec::new(), password, &params).unwrap();
    writer.write_all(plain).unwrap();
    writer.finish().unwrap()
}

fn head_len(sealed: &[u8]) -> usize {
    12 + usize::try_from(u32::from_be_bytes(sealed[8..12].try_into().unwrap())).unwrap()
}

#[track_caller]
fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str, at: &str) {
    assert_eq!(answer.0, status, "{at}: {}", answer.1);
    assert_eq!(answer.1["code"], code, "{at}: {}", answer.1);
}

fn restored_all(count: u32) -> Value {
    json!({
        "restored": count,
        "already_present": 0,
        "unknown_to_database": 0,
        "revoked": 0,
        "corrupt": 0,
    })
}

/// M1. Nothing reaches the model store unless the whole archive opens under the password, every
/// record authenticates through the final one, it belongs to this database and it holds only
/// model files. A decryptor error wins over the tar reader's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_restore_checks_signature() {
    let w = World::new().await;
    let models = w.three_models().await;
    w.lose_files(&models).await;
    let before = w.model_files(&models).await;
    assert!(
        before.iter().all(|(status, _)| *status != StatusCode::OK),
        "the files are lost: {before:?}"
    );
    let store_id = w.store_id().await;
    let good = seal(&models_tar(&store_id, &models, &[]), PASSWORD);
    let head = head_len(&good);
    let record = 5 + 4 * MIB + 16;
    assert!(good.len() > head + record, "the archive spans two records");

    let mut cases: Vec<(&str, Vec<u8>, &str, StatusCode, &str)> = vec![(
        "a wrong password",
        good.clone(),
        "not the backup password",
        StatusCode::UNPROCESSABLE_ENTITY,
        "wrong_password",
    )];
    let mut flipped = good.clone();
    flipped[head + record + 5 + 7] ^= 0x01;
    cases.push((
        "a flipped byte in the final record",
        flipped,
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_tampered",
    ));
    let mut first_flipped = good.clone();
    first_flipped[head + 5 + 7] ^= 0x01;
    cases.push((
        "a flipped byte in the first record",
        first_flipped,
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_tampered",
    ));
    cases.push((
        "the final record cut",
        good[..head + record].to_vec(),
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_tampered",
    ));
    let mut trailing = good.clone();
    trailing.push(0);
    cases.push((
        "bytes after the final record",
        trailing,
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_tampered",
    ));
    let costly = {
        let mut header: Value = serde_json::from_slice(&good[12..head]).unwrap();
        header["kdf"]["n"] = 1_048_576.into();
        let header = serde_json::to_vec(&header).unwrap();
        let mut out = good[..8].to_vec();
        out.extend_from_slice(&u32::try_from(header.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&good[head..]);
        out
    };
    cases.push((
        "a header asking scrypt for 1 GiB",
        costly,
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_invalid",
    ));
    cases.push((
        "a member that leaves models/",
        seal(
            &models_tar(
                &store_id,
                &models,
                &[("models/../../gcs.db".into(), b"not a model".to_vec())],
            ),
            PASSWORD,
        ),
        PASSWORD,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bundle_invalid",
    ));
    cases.push((
        "another database's archive",
        seal(&models_tar(FOREIGN_STORE_ID, &models, &[]), PASSWORD),
        PASSWORD,
        StatusCode::CONFLICT,
        "model_archive_of_another_db",
    ));

    for (case, sealed, password, status, code) in cases {
        w.put(ARCHIVE, &sealed);
        let answer = w.restore(ARCHIVE, password).await;
        assert_refused(&answer, status, code, case);
        assert_eq!(
            w.model_files(&models).await,
            before,
            "{case}: every model file answers as before"
        );
    }

    w.put(ARCHIVE, &good);
    let (status, body) = w.restore(ARCHIVE, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, restored_all(3));
    w.assert_served(&models, "after the good restore").await;
}

/// M2. A database whose model rows lost their files gets them back from the drive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_files_come_back_from_usb() {
    let w = World::new().await;
    let models = w.three_models().await;
    w.lose_files(&models).await;
    let store_id = w.store_id().await;
    w.put(
        ARCHIVE,
        &seal(&models_tar(&store_id, &models, &[]), PASSWORD),
    );

    let (status, body) = w.restore(ARCHIVE, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, restored_all(3));
    w.assert_served(&models, "after the restore").await;

    let (status, body) = w.restore(ARCHIVE, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "restored": 0,
            "already_present": 3,
            "unknown_to_database": 0,
            "revoked": 0,
            "corrupt": 0,
        }),
        "a second restore finds them present"
    );
}

/// M3. A restore needs a usable store and a drive that reads to the end: another database's
/// store, a store folder that is gone and a running move refuse it with nothing staged, and a
/// drive pulled midway fails it without calling the archive tampered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_needs_a_usable_store_and_drive() {
    let mut w = World::new().await;
    let models = w.three_models().await;
    let store_id = w.store_id().await;
    w.put(
        ARCHIVE,
        &seal(&models_tar(&store_id, &models, &[]), PASSWORD),
    );
    let store_files = tree(&w.root);

    w.execute(format!(
        "UPDATE model_settings SET store_id = '{FOREIGN_STORE_ID}' WHERE id = 1"
    ))
    .await;
    w.reopen().await;
    let answer = w.restore(ARCHIVE, PASSWORD).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
        "a store marked by another database",
    );
    assert_eq!(
        answer.1["params"]["path"],
        mount_of(&w.root).as_str(),
        "{}",
        answer.1
    );
    assert_eq!(
        tree(&w.root),
        store_files,
        "nothing staged in another database's store"
    );
    w.execute(format!(
        "UPDATE model_settings SET store_id = '{store_id}' WHERE id = 1"
    ))
    .await;

    let gone = w.dir.path().join("gone");
    w.execute(format!(
        "UPDATE model_settings SET store_path = '{}' WHERE id = 1",
        mount_of(&gone)
    ))
    .await;
    w.reopen().await;
    let answer = w.restore(ARCHIVE, PASSWORD).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_store_unavailable",
        "a store folder that is gone",
    );
    assert_eq!(
        answer.1["params"]["path"],
        mount_of(&gone).as_str(),
        "{}",
        answer.1
    );
    w.execute("UPDATE model_settings SET store_path = NULL WHERE id = 1".into())
        .await;
    w.reopen().await;
    assert_eq!(w.store_view().await["state"]["state"], "available");

    w.moves.armed.store(true, Ordering::SeqCst);
    let target = w.dir.path().join("moved-store");
    let (status, moving) = w
        .call(
            "PUT",
            &format!("{FLEET_API}/ai-settings/model-store"),
            Some(&json!({ "path": mount_of(&target) })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{moving}");
    w.moves.entered.notified().await;
    let answer = w.restore(ARCHIVE, PASSWORD).await;
    assert_refused(
        &answer,
        StatusCode::CONFLICT,
        "model_store_moving",
        "a running move",
    );
    w.moves.release();
    loop {
        let view = w.store_view().await;
        match view["move"]["state"].as_str() {
            Some("copying") => tokio::time::sleep(Duration::from_millis(10)).await,
            Some("done") => break,
            _ => panic!("the move did not end done: {view}"),
        }
    }

    w.lose_files(&models).await;
    let lost = w.model_files(&models).await;
    w.read_fails_at.store(2048, Ordering::SeqCst);
    let answer = w.restore(ARCHIVE, PASSWORD).await;
    assert_refused(
        &answer,
        StatusCode::INTERNAL_SERVER_ERROR,
        "model_restore_failed",
        "a drive pulled midway",
    );
    assert_eq!(w.model_files(&models).await, lost, "nothing placed");

    w.read_fails_at.store(u64::MAX, Ordering::SeqCst);
    let (status, body) = w.restore(ARCHIVE, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, restored_all(3));
    w.assert_served(&models, "after the drive came back").await;
}

/// M4. Only an archive named plainly under the drive's own `Simi GCS Backups/` is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_reads_only_named_archives_on_the_drive() {
    let w = World::new().await;
    let models = w.three_models().await;
    w.lose_files(&models).await;
    let lost = w.model_files(&models).await;
    let good = seal(&models_tar(&w.store_id().await, &models, &[]), PASSWORD);

    let outside = w.usb.join("x.dxsmodels");
    fs::write(&outside, &good).unwrap();
    w.put("x.dxsbak", &good);
    w.put("a/b.dxsmodels", &good);
    let long = format!("{}.dxsmodels", "a".repeat(201));
    w.put(&long, &good);
    let mut names = vec![
        "..\\x.dxsmodels".to_owned(),
        "../x.dxsmodels".to_owned(),
        "x.dxsbak".to_owned(),
        "a/b.dxsmodels".to_owned(),
        "a\\b.dxsmodels".to_owned(),
        long,
        ".dxsmodels".to_owned(),
        "missing.dxsmodels".to_owned(),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, w.folder().join("link.dxsmodels")).unwrap();
        names.push("link.dxsmodels".into());
    }
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&outside, w.folder().join("link.dxsmodels")).is_ok() {
        names.push("link.dxsmodels".into());
    }
    for name in &names {
        let answer = w.restore(name, PASSWORD).await;
        assert_refused(
            &answer,
            StatusCode::NOT_FOUND,
            "model_file_not_found",
            &format!("{name:?}"),
        );
    }
    assert_eq!(w.model_files(&models).await, lost, "no archive was read");

    fs::remove_dir_all(w.folder()).unwrap();
    let elsewhere = w.dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("z.dxsmodels"), &good).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, w.folder()).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(w.folder())
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J: {output:?}");
    }
    let answer = w.restore("z.dxsmodels", PASSWORD).await;
    assert_refused(
        &answer,
        StatusCode::NOT_FOUND,
        "model_file_not_found",
        "a linked Simi GCS Backups",
    );
    assert_eq!(
        w.model_files(&models).await,
        lost,
        "nothing read through the link"
    );

    fs::remove_dir(w.folder())
        .or_else(|_| fs::remove_file(w.folder()))
        .unwrap();
    w.put("z.dxsmodels", &good);
    let (status, body) = w.restore("z.dxsmodels", PASSWORD).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the archive itself was good: {body}"
    );
    assert_eq!(body, restored_all(3));
}
