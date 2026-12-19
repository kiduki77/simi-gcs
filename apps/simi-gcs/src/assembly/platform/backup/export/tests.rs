//! G8-02 frozen acceptance tests, rows E1 to E14: `POST /backups/{id}/export` on an in-process
//! router over real G8-01 backups. The vehicles, the removable drives, the writer's KDF cost, the
//! FAT file cap, a write seam and an export step hook are injected, which the real binary cannot
//! take. The guard's clock is fixed, so a fresh sample stays fresh however slow the machine is.
//! Every interleaving goes through a hook or a blocking seam; no assertion depends on how fast
//! the machine is.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, Response, StatusCode, header};
use fleet_models::seams::{FsEvent, FsSeam};
use fleet_models::{Config, FleetModels, Seams};
use http_body_util::BodyExt as _;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, VehicleOrigin,
    VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_identity::GcsIdentity;
use simi_secrets::{Secret, Secrets};
use simi_store::{Durability, MigrationSet, Store, StoreError, rusqlite};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

use super::super::sealed::{Kdf, OpeningReader, SealError};
use super::super::{BackupParts, Backups, Step, routes as backup_routes};
use super::*;
use crate::assembly::platform::removable::{BACKUP_FOLDER, RemovableDrive};
use crate::assembly::platform::retention::DiskSpace;
use crate::assembly::platform::settings::Settings;
use crate::assembly::platform::{first_run, retention, settings};
use crate::assembly::{FLEET_API, PLATFORM_API};

const PASSWORD: &str = "correct horse battery staple";
const EXPORT_AUDIT: &str = "platform.backup.export";
const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};
const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "0b6c1d2e-3f40-4a5b-8c6d-7e8f90a1b2c3";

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

/// The guard reads this clock only. Samples stamped at `now` stay fresh for the whole test.
struct FixedClock(Stamp);

impl Clock for FixedClock {
    fn now(&self) -> Stamp {
        self.0
    }
}

/// The vehicles the guard sees. `now` is the fixed clock's time; `old` is 60 s before it.
struct Vehicles {
    fleet: watch::Sender<FleetSnapshot>,
    now: Stamp,
    old: Stamp,
}

impl Vehicles {
    fn new() -> Vehicles {
        let old = Stamp::now();
        let now = Stamp {
            wall: old.wall + Duration::from_secs(60),
            mono: old.mono + Duration::from_secs(60),
        };
        Vehicles {
            fleet: watch::channel(FleetSnapshot::default()).0,
            now,
            old,
        }
    }

    fn put(&self, id: u8, link_alive: bool, armed: Option<(Armed, Stamp)>) {
        let sysid = Sysid::new(id).unwrap();
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        };
        let link = if link_alive {
            LinkState::Alive {
                route,
                last_heartbeat: self.now,
            }
        } else {
            LinkState::Lost {
                since: self.now,
                last_route: route,
            }
        };
        let unobserved = VehicleSnapshot::unobserved(
            sysid,
            VehicleOrigin::Real,
            link,
            IdentityState::Ok,
            Availabilities::from_fn(|_| Availability::Allowed),
            self.now,
        );
        let vehicle = match armed {
            Some((armed, at)) => VehicleSnapshot {
                armed: Fresh::observed((armed, ArmedBasis::Telemetry), at),
                ..unobserved
            },
            None => unobserved,
        };
        self.fleet.send_modify(|fleet| {
            let mut next: BTreeMap<_, _> = (**fleet).clone();
            next.insert(sysid, Arc::new(vehicle));
            *fleet = Arc::new(next);
        });
    }

    fn armed(&self, id: u8) {
        self.put(id, true, Some((Armed::Armed, self.now)));
    }

    fn unknown(&self, id: u8) {
        self.put(id, true, None);
    }

    fn stale(&self, id: u8) {
        self.put(id, true, Some((Armed::Disarmed, self.old)));
    }

    fn lost(&self, id: u8) {
        self.put(id, false, Some((Armed::Disarmed, self.now)));
    }

    fn disarmed(&self, id: u8) {
        self.put(id, true, Some((Armed::Disarmed, self.now)));
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

type Release = oneshot::Sender<()>;

/// Holds the next pass through an armed step until the test sends or drops the release. Other
/// steps, and a step that is not armed, pass at once.
struct Holds<S> {
    armed: Waiting<S>,
}

/// The armed steps, each with the channel that tells the test the step was reached.
type Waiting<S> = Arc<Mutex<Vec<(S, oneshot::Sender<Release>)>>>;

impl<S> Clone for Holds<S> {
    fn clone(&self) -> Self {
        Holds {
            armed: Arc::clone(&self.armed),
        }
    }
}

impl<S: Copy + PartialEq + Send + Sync + 'static> Holds<S> {
    fn new() -> Holds<S> {
        Holds {
            armed: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn arm(&self, step: S) -> oneshot::Receiver<Release> {
        let (reached, receiver) = oneshot::channel();
        self.armed.lock().unwrap().push((step, reached));
        receiver
    }

    fn hook(&self) -> Arc<dyn Fn(S) -> BoxFuture<'static, ()> + Send + Sync> {
        let holds = self.clone();
        Arc::new(move |step| {
            let reached = {
                let mut armed = holds.armed.lock().unwrap();
                armed
                    .iter()
                    .position(|(at, _)| *at == step)
                    .map(|index| armed.remove(index).1)
            };
            Box::pin(async move {
                if let Some(reached) = reached {
                    let (release, released) = oneshot::channel();
                    if reached.send(release).is_ok() {
                        let _ = released.await;
                    }
                }
            })
        })
    }
}

/// The release of the request held at a step. Panics when the request ends first.
async fn held<T>(reached: oneshot::Receiver<Release>, task: &mut JoinHandle<T>) -> Release {
    tokio::select! {
        biased;
        release = reached => release.expect("the hook holds the export"),
        _ = task => panic!("the request ended before reaching the held step"),
    }
}

/// Blocks a blocking thread until released. Counts nothing; `entered` fires once.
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
    var: PathBuf,
    /// The default removable drive's root.
    usb: PathBuf,
    store: Store,
    vehicles: Arc<Vehicles>,
    backups: Backups,
    models: FleetModels,
    drives: Arc<Mutex<Vec<RemovableDrive>>>,
    /// A write to a drive file at or past this offset fails. `u64::MAX` never.
    write_fails_at: Arc<AtomicU64>,
    export_holds: Holds<ExportStep>,
    backup_holds: Holds<Step>,
    moves: Arc<Blocker>,
    fat_max_file_bytes: u64,
    exports: Exports,
    router: Router,
}

impl World {
    /// A GCS with an identity, a secret and a config, a model store outside `var/`, no vehicle
    /// and one exFAT removable drive with 1 TiB free.
    async fn new() -> World {
        let dir = TempDir::new().unwrap();
        let var = dir.path().join("var");
        fs::create_dir_all(&var).unwrap();
        let usb = dir.path().join("usb");
        fs::create_dir_all(&usb).unwrap();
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
        let vehicles = Arc::new(Vehicles::new());
        let backup_holds = Holds::new();
        let backups = open_backups(&store, &var, &vehicles, &backup_holds).await;
        let moves = Arc::new(Blocker::default());
        let fs: FsSeam = {
            let moves = Arc::clone(&moves);
            Arc::new(move |event: FsEvent<'_>| {
                if let FsEvent::MoveWrite { .. } = event {
                    moves.block();
                }
                Ok(())
            })
        };
        let seams = Seams {
            point: None,
            fs: Some(fs),
        };
        let models = FleetModels::open_with_seams(
            store.clone(),
            Config {
                artifacts: dir.path().join("store"),
                max_upload_bytes: ::fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
            },
            crate::assembly::models::unavailable_ports(),
            seams,
        )
        .await
        .unwrap();
        let drives = Arc::new(Mutex::new(vec![RemovableDrive {
            mount: mount_of(&usb),
            root: usb.clone(),
            file_system: "exFAT".into(),
            free_bytes: 1024 * GIB,
        }]));
        let export_holds = Holds::new();
        let write_fails_at = Arc::new(AtomicU64::new(u64::MAX));
        let (exports, router) = serve(
            &store,
            &vehicles,
            &backups,
            &models,
            &drives,
            &write_fails_at,
            &export_holds,
            FAT_MAX_FILE_BYTES,
        );
        World {
            dir,
            var,
            usb,
            store,
            vehicles,
            backups,
            models,
            drives,
            write_fails_at,
            export_holds,
            backup_holds,
            moves,
            fat_max_file_bytes: FAT_MAX_FILE_BYTES,
            exports,
            router,
        }
    }

    /// New exports and router with `fat_max_file_bytes`, over the same backups and models.
    fn rebuild(&mut self, fat_max_file_bytes: u64) {
        self.fat_max_file_bytes = fat_max_file_bytes;
        (self.exports, self.router) = serve(
            &self.store,
            &self.vehicles,
            &self.backups,
            &self.models,
            &self.drives,
            &self.write_fails_at,
            &self.export_holds,
            fat_max_file_bytes,
        );
    }

    /// The next process's backups, over the same store and files.
    async fn reopen_backups(&mut self) {
        self.backups.stop().await;
        self.backups =
            open_backups(&self.store, &self.var, &self.vehicles, &self.backup_holds).await;
        self.rebuild(self.fat_max_file_bytes);
    }

    fn vehicles(&self) -> &Vehicles {
        &self.vehicles
    }

    fn mount(&self) -> String {
        mount_of(&self.usb)
    }

    fn folder(&self) -> PathBuf {
        self.usb.join(BACKUP_FOLDER)
    }

    fn set_drive(&self, drive: RemovableDrive) {
        *self.drives.lock().unwrap() = vec![drive];
    }

    fn usb_drive(&self, file_system: &str, free_bytes: u64) -> RemovableDrive {
        RemovableDrive {
            mount: self.mount(),
            root: self.usb.clone(),
            file_system: file_system.into(),
            free_bytes,
        }
    }

    fn removable(&self) -> Value {
        json!({ "password": PASSWORD, "destination": "removable", "drive": self.mount() })
    }

    fn removable_with(&self, extra: &Value) -> Value {
        let mut body = self.removable();
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Request<Body> {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "localhost");
        match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap()
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (StatusCode, Value) {
        answer(self.router.clone(), self.request(method, path, body)).await
    }

    fn export_request(&self, id: i64, body: &Value) -> Request<Body> {
        self.request(
            "POST",
            &format!("{PLATFORM_API}/backups/{id}/export"),
            Some(body),
        )
    }

    async fn export(&self, id: i64, body: &Value) -> (StatusCode, Value) {
        answer(self.router.clone(), self.export_request(id, body)).await
    }

    /// An export to the default drive that must be written.
    async fn exported(&self, id: i64) -> Value {
        let (status, body) = self.export(id, &self.removable()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    /// The export on its own task: the client may leave, and the test may hold it.
    fn spawn_export(&self, id: i64, body: &Value) -> JoinHandle<(StatusCode, Value)> {
        let (router, request) = (self.router.clone(), self.export_request(id, body));
        tokio::spawn(answer(router, request))
    }

    /// A download on its own task, read to its end: status, headers, body bytes, clean end.
    fn spawn_download(&self, id: i64, body: &Value) -> JoinHandle<Downloaded> {
        let (router, request) = (self.router.clone(), self.export_request(id, body));
        tokio::spawn(async move {
            let response = router.oneshot(request).await.unwrap();
            download_of(response).await
        })
    }

    /// A person's backup, started and awaited, as `GET /backups` lists it.
    async fn backup(&self, body: Value) -> Value {
        let (status, run) = self
            .call("POST", &format!("{PLATFORM_API}/backups"), Some(&body))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        self.backups.settled().await;
        let run = self.run(run["id"].as_i64().unwrap()).await;
        assert_eq!(run["outcome"], "done", "{run}");
        run
    }

    async fn run(&self, id: i64) -> Value {
        let (status, body) = self
            .call("GET", &format!("{PLATFORM_API}/backups"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == id))
            .cloned()
            .unwrap_or_else(|| panic!("no run {id} in {body}"))
    }

    fn file(&self, run: &Value) -> PathBuf {
        self.var
            .join("backups")
            .join(run["file_name"].as_str().unwrap())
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

    async fn text(&self, sql: &'static str) -> String {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    async fn count(&self, sql: String) -> i64 {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(&sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    /// The export audit rows, oldest first: `(result, params)`.
    async fn audits(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT result, params_json FROM audit_events WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([EXPORT_AUDIT], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(result, params)| (result, serde_json::from_str(&params).unwrap()))
            .collect()
    }

    /// The export audit rows once `rows` exist and every one is closed.
    async fn settled_audits(&self, rows: usize) -> Vec<(String, Value)> {
        loop {
            let audits = self.audits().await;
            if audits.len() >= rows && audits.iter().all(|(result, _)| result != "result_unknown") {
                assert_eq!(audits.len(), rows, "{audits:?}");
                return audits;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn accepted_audits(&self) -> i64 {
        self.count(format!(
            "SELECT COUNT(*) FROM audit_events WHERE kind = '{EXPORT_AUDIT}' AND result = 'accepted'"
        ))
        .await
    }

    /// Uploads a model through the fleet API and answers its sha256. A re-upload succeeds too.
    async fn upload(&self, filename: &str, data: &[u8]) -> String {
        const BOUNDARY: &str = "simi-export-test-boundary";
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
        let (status, model) = answer(self.router.clone(), request).await;
        assert!(status.is_success(), "upload {filename}: {status} {model}");
        model["sha256"].as_str().unwrap().to_owned()
    }

    /// The model store's root as the fleet API reports it.
    async fn store_root(&self) -> PathBuf {
        let (status, body) = self
            .call("GET", &format!("{FLEET_API}/ai-settings"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        PathBuf::from(body["model_store"]["path"].as_str().unwrap())
    }

    /// The stored file of model `sha256`.
    async fn stored(&self, sha256: &str) -> PathBuf {
        find_file(&self.store_root().await, sha256)
            .unwrap_or_else(|| panic!("no stored file for {sha256}"))
    }

    /// A held sortie of `DEVICE`, generation 1, with each `(path, bytes)` on disk and in the
    /// index with its true sha256.
    async fn hold_sortie(&self, files: Vec<(String, Vec<u8>)>) {
        let generation = self
            .var
            .join(ops_records::index::ARCHIVE_DIR)
            .join(DEVICE)
            .join(SORTIE)
            .join("g1");
        for (path, bytes) in &files {
            let file = generation.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid,
                         armed_at_ms, disarmed_at_ms, end_reason, holding, archive_state,
                         indexed_at_ms)
                     VALUES (?1, ?2, 1, 'real', 3, NULL, NULL, 'disarm', 'all', 'ok', 0)",
                    rusqlite::params![DEVICE, SORTIE],
                )?;
                for (path, bytes) in &files {
                    tx.execute(
                        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
                         VALUES (?1, ?2, ?3, 'log', ?4, ?5)",
                        rusqlite::params![DEVICE, SORTIE, path, sha_hex(bytes), bytes.len() as i64],
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }
}

async fn open_backups(
    store: &Store,
    var: &Path,
    vehicles: &Arc<Vehicles>,
    holds: &Holds<Step>,
) -> Backups {
    Backups::open(BackupParts {
        store: store.clone(),
        settings: Settings::new(store.clone()),
        var: var.to_owned(),
        guard: guard_of(vehicles),
        disk_space: Arc::new(|| {
            Ok(DiskSpace {
                free_bytes: 1024 * GIB,
                total_bytes: 4096 * GIB,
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
        step: Some(holds.hook()),
    })
    .await
    .unwrap()
}

fn guard_of(vehicles: &Arc<Vehicles>) -> ArmedGuard {
    ArmedGuard::new(
        Arc::clone(vehicles) as Arc<dyn VehicleStates>,
        Arc::new(FixedClock(vehicles.now)),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the test world's parts, wired once"
)]
fn serve(
    store: &Store,
    vehicles: &Arc<Vehicles>,
    backups: &Backups,
    models: &FleetModels,
    drives: &Arc<Mutex<Vec<RemovableDrive>>>,
    write_fails_at: &Arc<AtomicU64>,
    holds: &Holds<ExportStep>,
    fat_max_file_bytes: u64,
) -> (Exports, Router) {
    let listed = Arc::clone(drives);
    let fails_at = Arc::clone(write_fails_at);
    let exports = Exports::new(ExportParts {
        backups: backups.clone(),
        models: models.clone(),
        guard: guard_of(vehicles),
        drives: Arc::new(move || listed.lock().unwrap().clone()),
        kdf: CHEAP,
        fat_max_file_bytes,
        write: Some(Arc::new(move |done: u64| {
            if done >= fails_at.load(Ordering::SeqCst) {
                Err(std::io::Error::other("the test drive failed"))
            } else {
                Ok(())
            }
        })),
        step: Some(holds.hook()),
    });
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
        .nest(PLATFORM_API, backup_routes(backups.clone()))
        .nest(PLATFORM_API, routes(exports.clone()))
        .nest(FLEET_API, models.routes())
        .into_parts();
    (exports, router)
}

fn mount_of(path: &Path) -> String {
    path.to_str().expect("a UTF-8 test path").to_owned()
}

async fn answer(router: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(format!("{} bytes", bytes.len())))
    };
    (status, body)
}

struct Downloaded {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
    clean_end: bool,
}

async fn download_of(response: Response<Body>) -> Downloaded {
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    let clean_end = loop {
        match body.frame().await {
            None => break true,
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
            Some(Err(_)) => break false,
        }
    };
    Downloaded {
        status,
        headers,
        bytes,
        clean_end,
    }
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    path: String,
    bytes: Vec<u8>,
    mode: u32,
}

fn tar_members(tar: &[u8]) -> Vec<Member> {
    let mut archive = tar::Archive::new(tar);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            let mode = entry.header().mode().unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            Member { path, bytes, mode }
        })
        .collect()
}

/// The members of the kept backup file.
fn backup_members(file: &Path) -> Vec<Member> {
    tar_members(&fs::read(file).unwrap())
}

/// The plaintext of a sealed file, read to the end of its final record. `Err` is the code a
/// reader refuses it with.
fn unseal(sealed: &[u8]) -> Result<Vec<u8>, Option<SealError>> {
    let mut reader = OpeningReader::new(sealed, PASSWORD).map_err(|error| SealError::of(&error))?;
    let mut plain = Vec::new();
    reader
        .read_to_end(&mut plain)
        .map_err(|error| SealError::of(&error))?;
    Ok(plain)
}

#[track_caller]
fn opened(sealed: &[u8]) -> Vec<Member> {
    match unseal(sealed) {
        Ok(plain) => tar_members(&plain),
        Err(error) => panic!("the sealed file does not open: {error:?}"),
    }
}

fn manifest_of(members: &[Member]) -> Value {
    let last = members.last().expect("members");
    assert_eq!(last.path, "manifest.json", "the manifest comes last");
    serde_json::from_slice(&last.bytes).unwrap()
}

/// File names in `folder`, none when it does not exist.
fn names(folder: &Path) -> BTreeSet<String> {
    match fs::read_dir(folder) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => panic!("{} unreadable: {error}", folder.display()),
    }
}

/// Every file under `root`, relative, with forward slashes.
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
                let relative = path.strip_prefix(root).unwrap();
                out.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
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

fn sealed_name(run: &Value) -> String {
    run["file_name"]
        .as_str()
        .unwrap()
        .strip_suffix(".tar")
        .expect("a backup file ends in .tar")
        .to_owned()
        + BACKUP_SUFFIX
}

fn flip_byte(path: &Path, offset: u64) {
    use std::io::{Seek as _, SeekFrom};
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[byte[0] ^ 0x01]).unwrap();
    file.sync_all().unwrap();
}

/// A `.pt` model body of `len` bytes, distinct per `n`.
fn pt_model(n: u32, len: usize) -> Vec<u8> {
    let mut data = b"PK\x03\x04".to_vec();
    data.extend_from_slice(format!("export-model-{n}").as_bytes());
    let mut fill = n.wrapping_mul(2_654_435_761);
    while data.len() < len {
        fill = fill.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push(fill.to_be_bytes()[1]);
    }
    data
}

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

fn blockers(list: &[(u8, &str)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(sysid, reason)| json!({ "sysid": sysid, "reason": reason }))
            .collect(),
    )
}

/// E1. A removable export is a final-named `.dxsbak` in `Simi GCS Backups/` that opens with the
/// password to the backup's own members. The answer and the audit row describe the file; the
/// password is nowhere in the audit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_to_removable_opens_with_the_password() {
    let w = World::new().await;
    w.backup(json!({})).await;
    w.backup(json!({})).await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    assert_eq!(id, 3);

    let body = w.exported(id).await;
    let name = sealed_name(&run);
    assert!(
        name.starts_with("simi-backup-3-") && name.ends_with(".dxsbak"),
        "{name}"
    );
    assert_eq!(body["backup_id"], id, "{body}");
    assert_eq!(body["file_name"], name.as_str(), "{body}");
    assert_eq!(body["includes_sortie_archives"], false, "{body}");
    assert_eq!(body["models"], Value::Null, "no models asked: {body}");
    assert_eq!(
        names(&w.folder()),
        BTreeSet::from([name.clone()]),
        "only the final file, no .partial"
    );
    let sealed = fs::read(w.folder().join(&name)).unwrap();
    assert_eq!(body["bytes"], sealed.len() as u64, "{body}");
    assert_eq!(body["sha256"], sha_hex(&sealed).as_str(), "{body}");
    assert!(sealed.starts_with(b"DXSKYBK1"), "the old format's magic");

    let members = opened(&sealed);
    assert_eq!(
        members,
        backup_members(&w.file(&run)),
        "the export holds the backup's members, byte for byte"
    );
    assert_eq!(manifest_of(&members)["run_id"], id);

    let audits = w.settled_audits(1).await;
    let (result, params) = &audits[0];
    assert_eq!(result, "accepted", "{params}");
    let outcome = &params["outcome"];
    assert_eq!(outcome["backup_id"], id, "{params}");
    assert_eq!(outcome["destination"], "removable", "{params}");
    assert_eq!(outcome["file_name"], name.as_str(), "{params}");
    assert_eq!(outcome["sha256"], sha_hex(&sealed).as_str(), "{params}");
    assert_eq!(
        w.count(format!(
            "SELECT COUNT(*) FROM audit_events
             WHERE instr(params_json, '{PASSWORD}') > 0 OR instr(target, '{PASSWORD}') > 0"
        ))
        .await,
        0,
        "the password is never audited"
    );
}

/// E2. A download streams the same sealed backup as an attachment and writes nothing under
/// `var/`. Its audit row closes when the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_download_streams_a_sealed_backup() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let var_before = tree(&w.var);

    let download = w
        .spawn_download(
            id,
            &json!({ "password": PASSWORD, "destination": "download" }),
        )
        .await
        .unwrap();
    assert_eq!(download.status, StatusCode::OK);
    let header_text = |name: header::HeaderName| {
        download
            .headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    assert_eq!(
        header_text(header::CONTENT_TYPE).as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(
        header_text(header::CONTENT_DISPOSITION),
        Some(format!("attachment; filename=\"{}\"", sealed_name(&run)))
    );
    assert_eq!(
        header_text(header::CACHE_CONTROL).as_deref(),
        Some("no-store")
    );
    assert!(download.clean_end, "the stream ends cleanly");
    assert_eq!(
        opened(&download.bytes),
        backup_members(&w.file(&run)),
        "the body opens to the backup's members"
    );
    assert_eq!(tree(&w.var), var_before, "nothing new under var/");
    assert!(names(&w.folder()).is_empty(), "nothing on the drive");

    let audits = w.settled_audits(1).await;
    let (result, params) = &audits[0];
    assert_eq!(result, "accepted", "{params}");
    assert_eq!(params["outcome"]["end"], "completed", "{params}");
    assert_eq!(params["outcome"]["destination"], "download", "{params}");
}

/// E3. Any vehicle that may be armed refuses an export before anything is written or sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_refused_while_a_vehicle_may_be_armed() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    w.vehicles().lost(5);
    w.vehicles().armed(2);
    w.vehicles().stale(4);
    w.vehicles().unknown(3);
    w.vehicles().disarmed(6);
    let expected = json!({
        "blockers": blockers(&[(2, "armed"), (3, "armed_unknown"), (4, "stale"), (5, "link_lost")]),
    });

    for body in [
        w.removable(),
        json!({ "password": PASSWORD, "destination": "download" }),
    ] {
        let (status, refused) = w.export(id, &body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "maintenance_blocked", "{refused}");
        assert_eq!(
            refused["params"], expected,
            "every blocking vehicle in sysid order"
        );
    }
    assert!(names(&w.folder()).is_empty(), "no file on the drive");
    assert_eq!(w.accepted_audits().await, 0, "no accepted export");
}

/// E4. A vehicle that arms before a member, or after the last member, stops the export: a
/// removable export leaves no file, a download ends before its final record and never opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arming_midway_stops_an_export() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let mut rows = 0;

    for step in [ExportStep::BeforeMember(1), ExportStep::BeforeFinal] {
        let reached = w.export_holds.arm(step);
        let mut task = w.spawn_export(id, &w.removable());
        let release = held(reached, &mut task).await;
        w.vehicles().armed(2);
        let _ = release.send(());
        let (status, refused) = task.await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{step:?}: {refused}");
        assert_eq!(
            refused["code"], "maintenance_blocked",
            "{step:?}: {refused}"
        );
        assert_eq!(
            refused["params"]["blockers"],
            blockers(&[(2, "armed")]),
            "{step:?}"
        );
        assert!(
            names(&w.folder()).is_empty(),
            "{step:?}: no final file and no .partial: {:?}",
            names(&w.folder())
        );
        rows += 1;
        w.vehicles().disarmed(2);

        let reached = w.export_holds.arm(step);
        let mut task = w.spawn_download(
            id,
            &json!({ "password": PASSWORD, "destination": "download" }),
        );
        let release = held(reached, &mut task).await;
        w.vehicles().armed(2);
        let _ = release.send(());
        let download = task.await.unwrap();
        assert_eq!(download.status, StatusCode::OK, "{step:?}");
        assert_eq!(
            unseal(&download.bytes).err(),
            Some(Some(SealError::BundleTampered)),
            "{step:?}: a cut download never opens"
        );
        rows += 1;
        let audits = w.settled_audits(rows).await;
        let (result, params) = audits.last().unwrap();
        assert_eq!(result, "rejected", "{step:?}: {params}");
        assert_eq!(
            params["outcome"]["end"], "cut_blocked",
            "{step:?}: {params}"
        );
        w.vehicles().disarmed(2);
    }
    assert_eq!(w.accepted_audits().await, 0);
}

/// E5. A backup whose database member no longer matches its manifest is never exported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_backup_is_never_exported() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let file = w.file(&run);
    assert_eq!(backup_members(&file)[0].path, "var/gcs.db");
    flip_byte(&file, 512 + 100);

    let (status, refused) = w.export(id, &w.removable()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert_eq!(refused["code"], "backup_corrupt", "{refused}");
    assert!(
        tree(&w.usb).is_empty(),
        "nothing left on the drive: {:?}",
        tree(&w.usb)
    );

    let download = w
        .spawn_download(
            id,
            &json!({ "password": PASSWORD, "destination": "download" }),
        )
        .await
        .unwrap();
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(
        unseal(&download.bytes).err(),
        Some(Some(SealError::BundleTampered)),
        "the download is cut before its final record"
    );
    let audits = w.settled_audits(2).await;
    let (result, params) = &audits[1];
    assert_eq!(result, "rejected", "{params}");
    assert_eq!(params["outcome"]["end"], "cut_corrupt", "{params}");
}

/// E6. A backup with flight originals can be exported without them; the manifest still lists
/// every original with its sha256. A backup without them cannot be exported with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_can_leave_out_sortie_originals() {
    let w = World::new().await;
    w.hold_sortie(vec![
        ("flight.bin".into(), b"original flight log".to_vec()),
        ("media/clip.mp4".into(), vec![7; 3000]),
    ])
    .await;
    let with = w.backup(json!({ "include_sortie_archives": true })).await;
    let with_id = with["id"].as_i64().unwrap();
    let original = backup_members(&w.file(&with));
    let original_manifest = manifest_of(&original);
    assert!(
        original
            .iter()
            .any(|member| member.path.starts_with("var/sorties/")),
        "the backup holds the originals"
    );

    let body = w.exported(with_id).await;
    assert_eq!(
        body["includes_sortie_archives"], true,
        "the default is what the backup holds"
    );
    assert_eq!(
        opened(&fs::read(w.folder().join(sealed_name(&with))).unwrap()),
        original
    );

    let body = w
        .export(
            with_id,
            &w.removable_with(&json!({ "include_sortie_archives": false })),
        )
        .await;
    assert_eq!(body.0, StatusCode::CREATED, "{}", body.1);
    assert_eq!(body.1["includes_sortie_archives"], false, "{}", body.1);
    let members = opened(&fs::read(w.folder().join(sealed_name(&with))).unwrap());
    assert!(
        members
            .iter()
            .all(|member| !member.path.starts_with("var/sorties/")),
        "no originals: {:?}",
        members.iter().map(|m| &m.path).collect::<Vec<_>>()
    );
    let kept: Vec<&Member> = original
        .iter()
        .filter(|member| !member.path.starts_with("var/sorties/") && member.path != "manifest.json")
        .collect();
    assert_eq!(
        members[..members.len() - 1].iter().collect::<Vec<_>>(),
        kept,
        "every other member as it was"
    );
    let manifest = manifest_of(&members);
    assert_eq!(manifest["includes_sortie_archives"], false, "{manifest}");
    let listed: BTreeSet<String> = manifest["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        listed,
        kept.iter().map(|member| member.path.clone()).collect(),
        "the manifest lists exactly the members"
    );
    for entry in manifest["members"].as_array().unwrap() {
        let member = kept
            .iter()
            .find(|member| member.path == entry["path"].as_str().unwrap())
            .unwrap();
        assert_eq!(entry["sha256"], sha_hex(&member.bytes).as_str(), "{entry}");
        assert_eq!(entry["bytes"], member.bytes.len() as u64, "{entry}");
    }
    assert_eq!(
        manifest["sortie_files"], original_manifest["sortie_files"],
        "the originals stay listed with their sha256"
    );
    for key in ["run_id", "gcs_id", "snapshot_at_ms", "format", "version"] {
        assert_eq!(manifest[key], original_manifest[key], "{key}");
    }

    let without = w.backup(json!({ "include_sortie_archives": false })).await;
    let before = tree(&w.usb);
    let (status, refused) = w
        .export(
            without["id"].as_i64().unwrap(),
            &w.removable_with(&json!({ "include_sortie_archives": true })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(
        refused["code"], "sortie_archives_not_in_backup",
        "{refused}"
    );
    assert_eq!(tree(&w.usb), before, "nothing written");
}

/// E7. Only a drive the port lists, however its mount is spelled, is written, and never
/// through a link where `Simi GCS Backups` should be.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_listed_removable_drive_is_written() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);
    let fixed = w.dir.path().join("fixed");
    fs::create_dir_all(&fixed).unwrap();
    let var_before = tree(&w.var);

    for drive in [
        Some(mount_of(&fixed)),
        Some(mount_of(&w.var)),
        Some("E:\\..\\C:\\".to_owned()),
        Some(format!("{}/../fixed", w.mount())),
        None,
    ] {
        let body = match &drive {
            Some(drive) => {
                json!({ "password": PASSWORD, "destination": "removable", "drive": drive })
            }
            None => json!({ "password": PASSWORD, "destination": "removable" }),
        };
        let (status, refused) = w.export(id, &body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{drive:?}: {refused}"
        );
        assert_eq!(
            refused["code"], "drive_not_removable",
            "{drive:?}: {refused}"
        );
    }
    assert!(tree(&fixed).is_empty(), "nothing on a fixed disk");
    assert_eq!(tree(&w.var), var_before, "nothing under var/");
    assert!(tree(&w.usb).is_empty(), "nothing on the listed drive");

    #[cfg(windows)]
    let (listed, spellings) = ("E:", ["e:", "E:\\", "E:/", "E:", " e:\\ "]);
    #[cfg(not(windows))]
    let (listed, spellings) = ("/media/u", ["/media/u", "/media/u/", "/media/u//"]);
    w.set_drive(RemovableDrive {
        mount: listed.into(),
        ..w.usb_drive("exFAT", 1024 * GIB)
    });
    for spelling in spellings {
        fs::remove_dir_all(w.folder()).ok();
        let (status, body) = w
            .export(
                id,
                &json!({ "password": PASSWORD, "destination": "removable", "drive": spelling }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{spelling:?}: {body}");
        assert_eq!(
            names(&w.folder()),
            BTreeSet::from([name.clone()]),
            "{spelling:?} names the listed drive"
        );
    }

    fs::remove_dir_all(w.folder()).unwrap();
    let elsewhere = w.dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    link_dir(&elsewhere, &w.folder());
    let (status, refused) = w
        .export(
            id,
            &json!({ "password": PASSWORD, "destination": "removable", "drive": listed }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "drive_not_removable", "{refused}");
    assert!(
        tree(&elsewhere).is_empty(),
        "nothing written through the link"
    );
}

/// E8. The drive's room and file system are checked before anything is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_checks_the_drive_first() {
    assert_eq!(FAT_MAX_FILE_BYTES, 4 * GIB - 1);
    let mut w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let tar_bytes = fs::metadata(w.file(&run)).unwrap().len();

    w.set_drive(w.usb_drive("exFAT", MIB));
    let (status, refused) = w.export(id, &w.removable()).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{refused}");
    assert_eq!(refused["code"], "insufficient_disk_space", "{refused}");
    assert_eq!(refused["params"]["free_bytes"], MIB, "{refused}");
    let needed = refused["params"]["needed_bytes"].as_u64().unwrap();
    assert!(
        needed >= tar_bytes + MIB,
        "the sealed file and 1 MiB: {needed} for a {tar_bytes}-byte tar"
    );
    assert!(tree(&w.usb).is_empty(), "nothing written");

    w.rebuild(1024);
    for file_system in ["FAT32", "vfat", "msdos"] {
        w.set_drive(w.usb_drive(file_system, 1024 * GIB));
        let (status, refused) = w.export(id, &w.removable()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{file_system}: {refused}"
        );
        assert_eq!(
            refused["code"], "file_too_large_for_drive",
            "{file_system}: {refused}"
        );
        assert_eq!(refused["params"]["max_bytes"], 1024, "{refused}");
        assert!(
            refused["params"]["needed_bytes"].as_u64().unwrap() > tar_bytes,
            "the sealed size: {refused}"
        );
        assert!(tree(&w.usb).is_empty(), "{file_system}: nothing written");
    }

    for file_system in ["NTFS", "exfat", "ext4"] {
        w.set_drive(w.usb_drive(file_system, 1024 * GIB));
        let (status, body) = w.export(id, &w.removable()).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{file_system} has no cap: {body}"
        );
    }
}

/// E9. A write that fails midway keeps the previous export of the same backup byte for byte and
/// leaves no `.partial`; a stale `.partial` is never taken for the export.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_write_keeps_the_previous_export() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);
    w.exported(id).await;
    let older = fs::read(w.folder().join(&name)).unwrap();
    let stale = w.folder().join(format!("{name}.partial"));
    fs::write(&stale, b"left by a crash").unwrap();

    w.write_fails_at.store(8192, Ordering::SeqCst);
    let (status, refused) = w.export(id, &w.removable()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert_eq!(refused["code"], "export_write_failed", "{refused}");
    assert_eq!(
        fs::read(w.folder().join(&name)).unwrap(),
        older,
        "the previous export is untouched"
    );
    assert_eq!(
        names(&w.folder()),
        BTreeSet::from([name.clone()]),
        "no .partial stays"
    );

    fs::write(&stale, b"left by a crash").unwrap();
    w.write_fails_at.store(u64::MAX, Ordering::SeqCst);
    let body = w.exported(id).await;
    let newer = fs::read(w.folder().join(&name)).unwrap();
    assert_ne!(newer, older, "the clean export replaced the older one");
    assert_eq!(body["sha256"], sha_hex(&newer).as_str());
    assert_eq!(opened(&newer), backup_members(&w.file(&run)));
    assert_eq!(
        names(&w.folder()),
        BTreeSet::from([name]),
        "the stale .partial is gone, not renamed"
    );
}

/// E10. One export at a time; a stop while one is held ends it with nothing left on the drive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_export_at_a_time_and_stop_cleans() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);

    let reached = w.export_holds.arm(ExportStep::BeforeMember(1));
    let mut first = w.spawn_export(id, &w.removable());
    let release = held(reached, &mut first).await;
    for body in [
        w.removable(),
        json!({ "password": PASSWORD, "destination": "download" }),
    ] {
        let (status, refused) = w.export(id, &body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "export_in_progress", "{refused}");
    }
    let _ = release.send(());
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    fs::remove_file(w.folder().join(&name)).unwrap();

    let reached = w.export_holds.arm(ExportStep::BeforeMember(1));
    let mut held_export = w.spawn_export(id, &w.removable());
    let release = held(reached, &mut held_export).await;
    let exports = w.exports.clone();
    let mut stopping = Box::pin(async move { exports.stop().await });
    let stopped_at_once = tokio::select! {
        biased;
        () = &mut stopping => true,
        () = std::future::ready(()) => false,
    };
    let _ = release.send(());
    if !stopped_at_once {
        stopping.await;
    }
    assert!(
        names(&w.folder()).is_empty(),
        "a stopped export leaves no .partial and no final file: {:?}",
        names(&w.folder())
    );
    let (status, _) = held_export.await.unwrap();
    assert_ne!(
        status,
        StatusCode::CREATED,
        "a stopped export is not written"
    );
    assert!(names(&w.folder()).is_empty());
}

/// E11. Only a kept `done` backup whose file exists is exported, and one that rotation deletes
/// while the export reads it still exports whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_reads_only_kept_backups() {
    let mut w = World::new().await;
    let unknown = |status: StatusCode, body: &Value, at: &str| {
        assert_eq!(status, StatusCode::NOT_FOUND, "{at}: {body}");
        assert_eq!(body["code"], "unknown_backup", "{at}: {body}");
    };
    let (status, body) = w.export(999, &w.removable()).await;
    unknown(status, &body, "an unknown id");

    let reached = w.backup_holds.arm(Step::AfterCopy);
    let (status, running) = w
        .call("POST", &format!("{PLATFORM_API}/backups"), Some(&json!({})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{running}");
    let release = reached.await.expect("the backup holds after its copy");
    let running_id = running["id"].as_i64().unwrap();
    let (status, body) = w.export(running_id, &w.removable()).await;
    unknown(status, &body, "a running backup");
    w.vehicles().armed(2);
    let _ = release.send(());
    w.backups.settled().await;
    assert_eq!(w.run(running_id).await["outcome"], "failed");
    let (status, body) = w.export(running_id, &w.removable()).await;
    unknown(status, &body, "a failed backup");
    w.vehicles().disarmed(2);

    let pruned = w.backup(json!({})).await;
    let pruned_id = pruned["id"].as_i64().unwrap();
    w.execute(format!(
        "UPDATE backup_runs SET pruned_at_ms = 1 WHERE id = {pruned_id}"
    ))
    .await;
    w.reopen_backups().await;
    let (status, body) = w.export(pruned_id, &w.removable()).await;
    unknown(status, &body, "a pruned backup");

    let gone = w.backup(json!({})).await;
    fs::remove_file(w.file(&gone)).unwrap();
    let (status, body) = w.export(gone["id"].as_i64().unwrap(), &w.removable()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "backup_file_missing", "{body}");
    assert!(tree(&w.usb).is_empty(), "nothing written for a refused id");

    let rotated = w.backup(json!({})).await;
    let rotated_id = rotated["id"].as_i64().unwrap();
    let original = backup_members(&w.file(&rotated));
    let reached = w.export_holds.arm(ExportStep::BeforeMember(0));
    let mut task = w.spawn_export(rotated_id, &w.removable());
    let release = held(reached, &mut task).await;
    fs::remove_file(w.file(&rotated)).unwrap();
    let _ = release.send(());
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        opened(&fs::read(w.folder().join(sealed_name(&rotated))).unwrap()),
        original,
        "the export opened before the delete reads the whole backup"
    );
}

/// E12. A removable export can write the live models' files beside the backup, archived ones
/// included and revoked ones left out. A FAT drive caps each file by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_writes_model_files_beside() {
    let mut w = World::new().await;
    let first = pt_model(1, 3000);
    let second = pt_model(2, 5000);
    let archived = pt_model(3, 7000);
    let revoked = pt_model(4, 9000);
    let first_sha = w.upload("first.pt", &first).await;
    let second_sha = w.upload("second.pt", &second).await;
    let archived_sha = w.upload("archived.pt", &archived).await;
    let revoked_sha = w.upload("revoked.pt", &revoked).await;
    w.execute(format!(
        "UPDATE models SET archived_by = 'user:admin', archived_at = 1 WHERE sha256 = '{archived_sha}';
         UPDATE models SET approval = 'approved', approved_by = 'user:admin', approved_at = 1,
             approval_basis = 'exception', approval_reason = 'test', evidence_digest = 'test',
             counted_studio = 0, counted_person = 0
             WHERE sha256 = '{revoked_sha}';
         INSERT INTO model_revocations (sha256, revoked_by, revoked_at, reason)
             VALUES ('{revoked_sha}', 'user:admin', 1, 'pulled');"
    ))
    .await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);
    let models_name = name.strip_suffix(BACKUP_SUFFIX).unwrap().to_owned() + MODELS_SUFFIX;

    let (status, body) = w
        .export(id, &w.removable_with(&json!({ "include_models": true })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let models = &body["models"];
    assert_eq!(models["outcome"], "written", "{body}");
    assert_eq!(models["count"], 3, "{body}");
    assert_eq!(models["file_name"], models_name.as_str(), "{body}");
    assert_eq!(
        names(&w.folder()),
        BTreeSet::from([name.clone(), models_name.clone()]),
        "both files, no .partial"
    );
    let sealed_models = fs::read(w.folder().join(&models_name)).unwrap();
    assert_eq!(models["bytes"], sealed_models.len() as u64);
    assert_eq!(models["sha256"], sha_hex(&sealed_models).as_str());
    let members = opened(&sealed_models);
    let manifest_member = members.last().unwrap();
    assert_eq!(
        manifest_member.path, "models-manifest.json",
        "the manifest comes last"
    );
    let manifest: Value = serde_json::from_slice(&manifest_member.bytes).unwrap();
    assert_eq!(manifest["format"], "simi-models", "{manifest}");
    assert_eq!(manifest["version"], 1, "{manifest}");
    assert_eq!(
        manifest["store_id"],
        w.text("SELECT store_id FROM model_settings WHERE id = 1")
            .await
            .as_str(),
        "{manifest}"
    );
    let files: BTreeMap<String, Vec<u8>> = members[..members.len() - 1]
        .iter()
        .map(|member| {
            assert_eq!(member.mode, 0o600, "{}", member.path);
            (member.path.clone(), member.bytes.clone())
        })
        .collect();
    let expected: BTreeMap<String, Vec<u8>> = [
        (&first_sha, &first),
        (&second_sha, &second),
        (&archived_sha, &archived),
    ]
    .into_iter()
    .map(|(sha, bytes)| (format!("models/{sha}"), bytes.clone()))
    .collect();
    assert_eq!(
        files, expected,
        "the live models, archived included, no revoked one"
    );
    let listed: BTreeMap<String, (u64, String)> = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap().to_owned(),
                (
                    entry["bytes"].as_u64().unwrap(),
                    entry["sha256"].as_str().unwrap().to_owned(),
                ),
            )
        })
        .collect();
    let truth: BTreeMap<String, (u64, String)> = expected
        .iter()
        .map(|(path, bytes)| (path.clone(), (bytes.len() as u64, sha_hex(bytes))))
        .collect();
    assert_eq!(listed, truth, "the manifest lists every file as it is");

    let (status, refused) = w
        .export(
            id,
            &json!({ "password": PASSWORD, "destination": "download", "include_models": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "models_need_removable", "{refused}");

    let backup_bytes = body["bytes"].as_u64().unwrap();
    let models_bytes = models["bytes"].as_u64().unwrap();
    let cap = backup_bytes.max(models_bytes) + 64;
    assert!(
        backup_bytes + models_bytes > cap,
        "together they pass the cap"
    );
    w.rebuild(cap);
    fs::remove_dir_all(w.folder()).unwrap();
    w.set_drive(w.usb_drive("FAT32", 1024 * GIB));
    let (status, body) = w
        .export(id, &w.removable_with(&json!({ "include_models": true })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["models"]["outcome"], "written",
        "the cap is per file: {body}"
    );
    assert_eq!(
        names(&w.folder()),
        BTreeSet::from([name, models_name]),
        "both written to the FAT drive"
    );
}

/// E13. When the models part fails, the backup export still stands: 201 with a final `.dxsbak`
/// that opens, the models' error, and no `.dxsmodels` or `.partial`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_models_failure_keeps_the_backup_export() {
    let mut w = World::new().await;
    let first = pt_model(1, 3000);
    let second = pt_model(2, 5000);
    let first_sha = w.upload("first.pt", &first).await;
    w.upload("second.pt", &second).await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);
    let members = backup_members(&w.file(&run));
    let with_models = w.removable_with(&json!({ "include_models": true }));

    let check = |status: StatusCode, body: &Value, folder: &Path, error: &str| {
        assert_eq!(status, StatusCode::CREATED, "{error}: {body}");
        assert_eq!(
            body["models"],
            json!({ "outcome": "failed", "error": error }),
            "{error}: {body}"
        );
        assert_eq!(
            names(folder),
            BTreeSet::from([name.clone()]),
            "{error}: the backup only, no .dxsmodels or .partial"
        );
        assert_eq!(
            opened(&fs::read(folder.join(&name)).unwrap()),
            members,
            "{error}: the backup export is final and opens"
        );
    };

    let blob = w.stored(&first_sha).await;
    fs::remove_file(&blob).unwrap();
    let (status, body) = w.export(id, &with_models).await;
    check(status, &body, &w.folder(), "model_file_missing");
    fs::write(&blob, &first).unwrap();
    w.upload("first.pt", &first).await;

    flip_byte(&blob, 100);
    let (status, body) = w.export(id, &with_models).await;
    check(status, &body, &w.folder(), "model_file_corrupt");
    fs::write(&blob, &first).unwrap();
    w.upload("first.pt", &first).await;
    let (status, body) = w.export(id, &with_models).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["models"]["outcome"], "written", "healed: {body}");
    let backup_bytes = body["bytes"].as_u64().unwrap();
    fs::remove_dir_all(w.folder()).unwrap();

    let reached = w.export_holds.arm(ExportStep::BeforeModels);
    let mut task = w.spawn_export(id, &with_models);
    let release = held(reached, &mut task).await;
    w.vehicles().armed(2);
    let _ = release.send(());
    let (status, body) = task.await.unwrap();
    check(status, &body, &w.folder(), "maintenance_blocked");
    w.vehicles().disarmed(2);
    fs::remove_dir_all(w.folder()).unwrap();

    let big = pt_model(9, usize::try_from(backup_bytes + MIB).unwrap());
    w.upload("big.pt", &big).await;
    w.rebuild(backup_bytes + 64);
    w.set_drive(w.usb_drive("FAT32", 1024 * GIB));
    let (status, body) = w.export(id, &with_models).await;
    check(status, &body, &w.folder(), "file_too_large_for_drive");
    w.rebuild(FAT_MAX_FILE_BYTES);
    w.set_drive(w.usb_drive("exFAT", 1024 * GIB));
    fs::remove_dir_all(w.folder()).unwrap();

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
    let (status, body) = w.export(id, &with_models).await;
    check(status, &body, &w.folder(), "model_store_moving");
    w.moves.release();
}

/// E14. A client that leaves while a removable export runs changes nothing: the export runs to
/// its end, its audit row closes with the file's sha256, and the next export is not refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_leaves_does_not_orphan_an_export() {
    let w = World::new().await;
    let run = w.backup(json!({})).await;
    let id = run["id"].as_i64().unwrap();
    let name = sealed_name(&run);

    let reached = w.export_holds.arm(ExportStep::BeforeMember(1));
    let mut client = w.spawn_export(id, &w.removable());
    let release = held(reached, &mut client).await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled(), "the client left");
    let _ = release.send(());
    w.exports.settled().await;

    let sealed = fs::read(w.folder().join(&name)).expect("the export ran to its end");
    assert_eq!(opened(&sealed), backup_members(&w.file(&run)));
    let audits = w.settled_audits(1).await;
    let (result, params) = &audits[0];
    assert_eq!(result, "accepted", "{params}");
    assert_eq!(
        params["outcome"]["sha256"],
        sha_hex(&sealed).as_str(),
        "{params}"
    );

    let (status, body) = w.export(id, &w.removable()).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the next export is not refused: {body}"
    );
}
