//! G8-09 frozen acceptance tests, rows L1 to L4: `GET /model-files?drive=` lists exactly the
//! archives `POST /model-files/restore` opens on a removable drive. The drives and a drive-read
//! seam are injected. No assertion depends on how fast the machine is.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_models::{Config, FleetModels};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::*;
use crate::assembly::platform::backup::sealed::{Kdf, SealParams, SealingWriter};
use crate::assembly::platform::removable::{BACKUP_FOLDER, RemovableDrive};
use crate::assembly::{FLEET_API, PLATFORM_API};

const PASSWORD: &str = "correct horse battery staple";
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};
const JUNK: &[u8] = b"not a sealed archive at all";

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

struct World {
    dir: TempDir,
    /// The default drive's root.
    usb: PathBuf,
    store: Store,
    drives: Arc<Mutex<Vec<RemovableDrive>>>,
    /// Every read through `ModelFilesParts.read` fails while set.
    reads_fail: Arc<AtomicBool>,
    router: Router,
}

impl World {
    /// A model store with no model and one exFAT removable drive with an empty backup folder.
    async fn new() -> World {
        let dir = TempDir::new().unwrap();
        let usb = dir.path().join("usb");
        fs::create_dir_all(usb.join(BACKUP_FOLDER)).unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ::fleet_models::MIGRATIONS])
            .await
            .unwrap();
        let drives = Arc::new(Mutex::new(vec![drive_at(&usb)]));
        let reads_fail = Arc::new(AtomicBool::new(false));
        let models = FleetModels::open(
            store.clone(),
            Config {
                artifacts: dir.path().join("store"),
                max_upload_bytes: ::fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
            },
            crate::assembly::models::unavailable_ports(),
        )
        .await
        .unwrap();
        let listed = Arc::clone(&drives);
        let fails = Arc::clone(&reads_fail);
        let model_files = ModelFiles::new(ModelFilesParts {
            models: models.clone(),
            drives: Arc::new(move || listed.lock().unwrap().clone()),
            read: Some(Arc::new(move |_: u64| {
                if fails.load(Ordering::SeqCst) {
                    Err(std::io::Error::other("the test drive cannot be read"))
                } else {
                    Ok(())
                }
            })),
        });
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
            .nest(PLATFORM_API, routes(model_files))
            .nest(FLEET_API, models.routes())
            .into_parts();
        World {
            dir,
            usb,
            store,
            drives,
            reads_fail,
            router,
        }
    }

    fn folder(&self) -> PathBuf {
        self.usb.join(BACKUP_FOLDER)
    }

    fn put(&self, name: &str, bytes: &[u8]) {
        fs::write(self.folder().join(name), bytes).unwrap();
    }

    /// Adds a drive at `<temp>/<name>` to the listed ones and answers its root.
    fn add_drive(&self, name: &str) -> PathBuf {
        let root = self.dir.path().join(name);
        fs::create_dir_all(&root).unwrap();
        self.drives.lock().unwrap().push(drive_at(&root));
        root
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

    /// `GET /model-files?drive=` for `mount`.
    async fn list_on(&self, mount: &str) -> (StatusCode, Value) {
        self.call(
            "GET",
            &format!("{PLATFORM_API}/model-files?drive={}", query_escape(mount)),
            None,
        )
        .await
    }

    async fn list(&self) -> (StatusCode, Value) {
        self.list_on(&mount_of(&self.usb)).await
    }

    async fn listed_names(&self) -> Vec<String> {
        let (status, body) = self.list().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        names(&body)
    }

    async fn restore_on(&self, mount: &str, file_name: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("{PLATFORM_API}/model-files/restore"),
            Some(&json!({ "password": PASSWORD, "drive": mount, "file_name": file_name })),
        )
        .await
    }

    async fn restore(&self, file_name: &str) -> (StatusCode, Value) {
        self.restore_on(&mount_of(&self.usb), file_name).await
    }

    /// A sealed `.dxsmodels` of one uploaded model, as an export writes it for this database.
    async fn real_archive(&self) -> Vec<u8> {
        let bytes = pt_model(1, 3000);
        let sha256 = self.upload("model-1.pt", &bytes).await;
        let store_id: String = self
            .store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT store_id FROM model_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        seal(&models_tar(&store_id, &[(sha256, bytes)]), PASSWORD)
    }

    async fn upload(&self, filename: &str, data: &[u8]) -> String {
        const BOUNDARY: &str = "simi-listing-test-boundary";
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
}

fn drive_at(root: &Path) -> RemovableDrive {
    RemovableDrive {
        mount: mount_of(root),
        root: root.to_owned(),
        file_system: "exFAT".into(),
        free_bytes: 1 << 40,
    }
}

fn mount_of(path: &Path) -> String {
    path.to_str().expect("a UTF-8 test path").to_owned()
}

/// A query value with every byte outside the unreserved set percent-encoded.
fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn names(list: &Value) -> Vec<String> {
    list["files"]
        .as_array()
        .unwrap_or_else(|| panic!("a file list: {list}"))
        .iter()
        .map(|file| file["file_name"].as_str().unwrap().to_owned())
        .collect()
}

/// A link at `link` to the folder `target`: a symlink on Unix, a junction on Windows.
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

/// A link at `link` to the file `target`, when this machine lets the test make one.
#[cfg(unix)]
fn link_file(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

/// A link at `link` to the file `target`, when this machine lets the test make one.
#[cfg(windows)]
fn link_file(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn pt_model(n: u32, len: usize) -> Vec<u8> {
    let mut data = b"PK\x03\x04".to_vec();
    data.extend_from_slice(format!("listing-model-{n}").as_bytes());
    let mut fill = n.wrapping_mul(2_654_435_761);
    while data.len() < len {
        fill = fill.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push(fill.to_be_bytes()[1]);
    }
    data
}

/// The plaintext of a `.dxsmodels`: each model as `models/<sha256>`, then the manifest.
fn models_tar(store_id: &str, models: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut members: Vec<(String, Vec<u8>)> = models
        .iter()
        .map(|(sha256, bytes)| (format!("models/{sha256}"), bytes.clone()))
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
    let mut builder = tar::Builder::new(Vec::new());
    for (path, bytes) in &members {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(1_797_649_445);
        header.set_cksum();
        builder.append(&header, bytes.as_slice()).unwrap();
    }
    builder.into_inner().unwrap()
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

#[track_caller]
fn assert_not_found(answer: &(StatusCode, Value), at: &str) {
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{at}: {}", answer.1);
    assert_eq!(
        answer.1["code"], "model_file_not_found",
        "{at}: {}",
        answer.1
    );
}

/// L1. The list holds exactly the plain archive files a restore opens, name descending, without
/// opening any. Every listed name opens; every other entry of the folder is not found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_files_listed_before_restore() {
    let w = World::new().await;
    let sealed = w.real_archive().await;
    w.put("a.dxsmodels", &sealed);
    w.put("b.dxsmodels", JUNK);
    w.put("x.dxsbak", &sealed);
    fs::create_dir(w.folder().join("d.dxsmodels")).unwrap();
    w.put("가.dxsmodels", &sealed);
    let long = format!("{}.dxsmodels", "a".repeat(201));
    w.put(&long, &sealed);
    let mut unlisted = vec![
        "x.dxsbak".to_owned(),
        "d.dxsmodels".to_owned(),
        "가.dxsmodels".to_owned(),
        long,
    ];
    let outside = w.dir.path().join("outside.dxsmodels");
    fs::write(&outside, &sealed).unwrap();
    if link_file(&outside, &w.folder().join("l.dxsmodels")) {
        unlisted.push("l.dxsmodels".to_owned());
    }

    let (status, list) = w.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(names(&list), ["b.dxsmodels", "a.dxsmodels"], "{list}");
    assert_eq!(list["truncated"], false);
    let files = list["files"].as_array().unwrap();
    assert_eq!(files[0]["size_bytes"], JUNK.len());
    assert_eq!(files[1]["size_bytes"], sealed.len());
    for file in files {
        assert!(file["modified_at_ms"].is_i64(), "{file}");
    }

    let (status, restored) = w.restore("a.dxsmodels").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the listed archive opens: {restored}"
    );
    let (status, refused) = w.restore("b.dxsmodels").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused["code"].as_str().unwrap().starts_with("bundle_"),
        "the listed junk file is opened and refused as a bundle: {refused}"
    );
    for name in &unlisted {
        assert_not_found(&w.restore(name).await, name);
    }
}

/// L2. The list needs a drive `find` knows. A drive with no backup folder, or a link where the
/// folder should be, lists nothing, and nothing under the link is read. A failed drive read
/// answers 500.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_files_list_needs_a_listed_drive() {
    let w = World::new().await;
    w.put("a.dxsmodels", JUNK);

    let unlisted = if cfg!(windows) { "Q:" } else { "/media/none" };
    let (status, refused) = w.list_on(unlisted).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "drive_not_removable");

    let bare = w.add_drive("bare");
    let (status, list) = w.list_on(&mount_of(&bare)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list, json!({ "files": [], "truncated": false }));

    let linked = w.add_drive("linked");
    let elsewhere = w.dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("z.dxsmodels"), JUNK).unwrap();
    link_dir(&elsewhere, &linked.join(BACKUP_FOLDER));
    let (status, list) = w.list_on(&mount_of(&linked)).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list,
        json!({ "files": [], "truncated": false }),
        "nothing under a linked folder is listed"
    );
    assert_not_found(
        &w.restore_on(&mount_of(&linked), "z.dxsmodels").await,
        "a linked Simi GCS Backups",
    );

    w.reads_fail.store(true, Ordering::SeqCst);
    let (status, failed) = w.list().await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{failed}");
    assert_eq!(failed["code"], "model_files_unreadable");
    w.reads_fail.store(false, Ordering::SeqCst);
    assert_eq!(w.listed_names().await, ["a.dxsmodels"]);
}

/// L3. A folder with more archives than the cap lists the 500 greatest names and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_files_list_is_capped() {
    let w = World::new().await;
    for n in 0..=500 {
        w.put(&format!("m{n:03}.dxsmodels"), b"");
    }

    let (status, list) = w.list().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["truncated"], true);
    let expected: Vec<String> = (1..=500)
        .rev()
        .map(|n| format!("m{n:03}.dxsmodels"))
        .collect();
    assert_eq!(names(&list), expected, "the 500 greatest names, descending");
}

/// L4. A restore opens only a name the list shows, byte for byte, on every OS: a case-folding
/// volume never opens an archive under another spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_opens_only_a_listed_name() {
    let w = World::new().await;
    w.put("X.DXSMODELS", JUNK);
    w.put("y.dxsmodels", JUNK);

    assert_eq!(w.listed_names().await, ["y.dxsmodels"]);
    for name in ["X.DXSMODELS", "X.dxsmodels", "x.dxsmodels", "Y.dxsmodels"] {
        assert_not_found(&w.restore(name).await, name);
    }
    let (status, opened) = w.restore("y.dxsmodels").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{opened}");
    assert!(
        opened["code"].as_str().unwrap().starts_with("bundle_"),
        "the listed name opens: {opened}"
    );
}
