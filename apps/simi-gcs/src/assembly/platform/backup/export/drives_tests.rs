//! G8-09 frozen acceptance tests, rows D1 to D3: `GET /removable-drives` lists exactly the
//! drives `POST /backups/{id}/export` to `removable` accepts, read from the same port each time.
//! The drives and the FAT file cap are injected. No assertion depends on how fast the machine is.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_models::{Config, FleetModels};
use ops_api::{ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_identity::GcsIdentity;
use simi_secrets::{Secret, Secrets};
use simi_store::{MigrationSet, Store};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt as _;

use super::super::sealed::Kdf;
use super::super::{BackupParts, Backups, routes as backup_routes};
use super::*;
use crate::assembly::PLATFORM_API;
use crate::assembly::platform::removable::{BACKUP_FOLDER, RemovableDrive};
use crate::assembly::platform::retention::DiskSpace;
use crate::assembly::platform::settings::Settings;
use crate::assembly::platform::{first_run, retention, settings};

const PASSWORD: &str = "correct horse battery staple";
const TIB: u64 = 1 << 40;
/// The FAT file cap these tests give the export.
const FAT_CAP: u64 = 1000;
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};

/// One drive spelled two ways, a FAT drive, and drives the port never lists, per OS.
const E: &str = if cfg!(windows) { "E:" } else { "/media/e" };
const E_AGAIN: &str = if cfg!(windows) { "e:\\" } else { "/media/e/" };
const F: &str = if cfg!(windows) { "F:" } else { "/media/f" };
const G: &str = if cfg!(windows) { "G:" } else { "/media/g" };
const H: &str = if cfg!(windows) { "H:" } else { "/media/h" };
const K: &str = if cfg!(windows) { "K:" } else { "/media/k" };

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

/// A GCS that knows no vehicle, so the guard never blocks an export.
struct NoVehicles(watch::Sender<FleetSnapshot>);

impl VehicleStates for NoVehicles {
    fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
        None
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

fn product_migrations() -> Vec<MigrationSet> {
    vec![
        simi_http::MIGRATIONS,
        ::accounts::MIGRATIONS,
        ::assistant::MIGRATIONS,
        ::catalog::MIGRATIONS,
        ::fleet_config::MIGRATIONS,
        ::fleet_deploy::MIGRATIONS,
        ::fleet_models::MIGRATIONS,
        ::fleet_registry::MIGRATIONS,
        ::ops_link::MIGRATIONS,
        ::ops_mission::MIGRATIONS,
        ::ops_records::MIGRATIONS,
        ::ops_vehicle::fence::MIGRATIONS,
        settings::MIGRATIONS,
        first_run::MIGRATIONS,
        retention::MIGRATIONS,
        super::super::MIGRATIONS,
    ]
}

struct World {
    dir: TempDir,
    drives: Arc<Mutex<Vec<RemovableDrive>>>,
    backups: Backups,
    router: Router,
}

impl World {
    /// A GCS with an identity, a secret and a config, no vehicle, and drives the test sets.
    async fn new() -> World {
        let dir = TempDir::new().unwrap();
        let var = dir.path().join("var");
        fs::create_dir_all(&var).unwrap();
        let store = Store::open(&var.join("gcs.db")).unwrap();
        store.migrate(&product_migrations()).await.unwrap();
        GcsIdentity::load_or_create(&var.join("gcs-identity.key")).unwrap();
        {
            let secrets = Secrets::open(var.join("gcs-secrets.json")).unwrap();
            secrets
                .lock()
                .await
                .set("backup.test.secret", &Secret::new("s3cret".into()), 1)
                .unwrap();
        }
        fs::write(var.join("gcs-config.json"), b"{}\n").unwrap();
        let vehicles: Arc<dyn VehicleStates> =
            Arc::new(NoVehicles(watch::channel(FleetSnapshot::default()).0));
        let guard = || ArmedGuard::new(Arc::clone(&vehicles), Arc::new(SystemClock));
        let backups = Backups::open(BackupParts {
            store: store.clone(),
            settings: Settings::new(store.clone()),
            var: var.clone(),
            guard: guard(),
            disk_space: Arc::new(|| {
                Ok(DiskSpace {
                    free_bytes: TIB,
                    total_bytes: 4 * TIB,
                })
            }),
            wall_ms: Arc::new(|| {
                i64::try_from(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                )
                .unwrap()
            }),
            step: None,
        })
        .await
        .unwrap();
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
        let drives: Arc<Mutex<Vec<RemovableDrive>>> = Arc::default();
        let listed = Arc::clone(&drives);
        let exports = Exports::new(ExportParts {
            backups: backups.clone(),
            models,
            guard: guard(),
            drives: Arc::new(move || listed.lock().unwrap().clone()),
            kdf: CHEAP,
            fat_max_file_bytes: FAT_CAP,
            write: None,
            step: None,
        });
        let (router, _) = Api::new(ApiContext::new(store, Arc::new(Admin)))
            .nest(PLATFORM_API, backup_routes(backups.clone()))
            .nest(PLATFORM_API, routes(exports))
            .into_parts();
        World {
            dir,
            drives,
            backups,
            router,
        }
    }

    /// A drive the port lists as `mount`, rooted at a fresh `<temp>/<root>`.
    fn drive(&self, mount: &str, root: &str, file_system: &str, free_bytes: u64) -> RemovableDrive {
        let root = self.dir.path().join(root);
        fs::create_dir_all(&root).unwrap();
        RemovableDrive {
            mount: mount.to_owned(),
            root,
            file_system: file_system.to_owned(),
            free_bytes,
        }
    }

    fn set_drives(&self, drives: Vec<RemovableDrive>) {
        *self.drives.lock().unwrap() = drives;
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

    async fn drives_listed(&self) -> Value {
        let (status, body) = self
            .call("GET", &format!("{PLATFORM_API}/removable-drives"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// A person's backup, run to its end: its id.
    async fn backup(&self) -> i64 {
        let (status, run) = self
            .call("POST", &format!("{PLATFORM_API}/backups"), Some(&json!({})))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        self.backups.settled().await;
        run["id"].as_i64().unwrap()
    }

    async fn export_to(&self, id: i64, mount: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("{PLATFORM_API}/backups/{id}/export"),
            Some(&json!({ "password": PASSWORD, "destination": "removable", "drive": mount })),
        )
        .await
    }
}

fn mounts(listed: &Value) -> Vec<String> {
    listed["drives"]
        .as_array()
        .unwrap_or_else(|| panic!("a drive list: {listed}"))
        .iter()
        .map(|drive| drive["mount"].as_str().unwrap().to_owned())
        .collect()
}

#[track_caller]
fn assert_not_removable(answer: &(StatusCode, Value), at: &str) {
    assert_eq!(
        answer.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{at}: {}",
        answer.1
    );
    assert_eq!(
        answer.1["code"], "drive_not_removable",
        "{at}: {}",
        answer.1
    );
}

fn backup_folder(root: &Path) -> PathBuf {
    root.join(BACKUP_FOLDER)
}

/// D1, D2. The list is `find`'s view of the port, one row per mount with its first spelling,
/// each with the export's own FAT cap, and read again on every call. Every listed mount passes
/// the export's drive check; an unlisted one is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removable_drives_match_export() {
    let w = World::new().await;
    let e = w.drive(E, "e1", "exFAT", TIB);
    let e_again = w.drive(E_AGAIN, "e2", "NTFS", 7);
    let f = w.drive(F, "f", "FAT32", TIB);
    w.set_drives(vec![e.clone(), e_again.clone(), f.clone()]);
    let id = w.backup().await;

    assert_eq!(
        w.drives_listed().await,
        json!({
            "folder": "Simi GCS Backups",
            "drives": [
                { "mount": E, "file_system": "exFAT", "free_bytes": TIB, "max_file_bytes": null },
                { "mount": F, "file_system": "FAT32", "free_bytes": TIB, "max_file_bytes": FAT_CAP },
            ],
        })
    );

    let (status, exported) = w.export_to(id, E).await;
    assert_eq!(status, StatusCode::CREATED, "{exported}");
    let file_name = exported["file_name"].as_str().unwrap();
    assert!(
        backup_folder(&e.root).join(file_name).is_file(),
        "the export wrote to the drive the list showed for {E}"
    );
    assert!(
        !backup_folder(&e_again.root).exists(),
        "the second spelling's drive is not the listed one"
    );
    let (status, refused) = w.export_to(id, F).await;
    assert_eq!(
        (status, &refused["code"]),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!("file_too_large_for_drive")
        ),
        "the listed FAT drive passes the drive check and meets the listed cap: {refused}"
    );
    assert_eq!(refused["params"]["max_bytes"], FAT_CAP);
    assert_not_removable(&w.export_to(id, G).await, "a mount the port never listed");

    w.set_drives(vec![e.clone(), e_again]);
    assert_eq!(mounts(&w.drives_listed().await), [E], "nothing is cached");
    assert_not_removable(&w.export_to(id, F).await, "a drive the port dropped");
}

/// D3. A drive whose `Simi GCS Backups` is a plain file or a link is not listed, because the
/// export refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drive_without_a_plain_backup_folder_is_not_listed() {
    let w = World::new().await;
    let e = w.drive(E, "e1", "exFAT", TIB);
    let h = w.drive(H, "h", "exFAT", TIB);
    fs::write(backup_folder(&h.root), b"a file where the folder should be").unwrap();
    let k = w.drive(K, "k", "exFAT", TIB);
    let elsewhere = w.dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, backup_folder(&k.root)).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(backup_folder(&k.root))
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J: {output:?}");
    }
    w.set_drives(vec![e, h, k]);
    let id = w.backup().await;

    assert_eq!(mounts(&w.drives_listed().await), [E]);
    assert_not_removable(&w.export_to(id, H).await, "a file as the backup folder");
    assert_not_removable(&w.export_to(id, K).await, "a link as the backup folder");
    assert_eq!(
        fs::read_dir(&elsewhere).unwrap().count(),
        0,
        "nothing was written through the link"
    );
}
