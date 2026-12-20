//! G8-03 frozen acceptance tests: design rows R1 to R13 and R15 to R17, on an in-process router
//! and on `apply` called the way `serve` calls it. The vehicles, the link start, the free space,
//! the session, whether an admin exists, the peer address and the size bounds are injected. The
//! guard's clock is fixed, so a fresh sample stays fresh however slow the machine is. Every
//! interleaving goes through a hook, and a crash is the apply future dropped inside one. No
//! assertion depends on how fast the machine is.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::to_bytes;
use axum::http::{Request, header};
use futures_util::StreamExt as _;
use ops_api::{
    Armed, ArmedBasis, Availabilities, Availability, Clock, FleetSnapshot, Fresh, IdentityState,
    LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, VehicleOrigin, VehicleSnapshot,
    VehicleStates,
};
use ops_link::{FIRST_HEARTBEAT_TIMEOUT, VehicleLinks};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, Api, ApiContext, Role};
use simi_identity::{GcsIdentity, KeyOrigin};
use simi_mavlink::SigningStream;
use simi_secrets::{Secret, Secrets};
use simi_store::{Durability, rusqlite};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tower::ServiceExt as _;

use super::*;
use crate::assembly::PLATFORM_API;
use crate::assembly::platform::backup::sealed::{Kdf, MAGIC, SealParams, SealingWriter};
use crate::assembly::platform::backup::{self, BackupParts};
use crate::assembly::platform::retention::DiskSpace;
use crate::assembly::platform::settings::Settings;
use crate::assembly::platform::{first_run, inbox, retention, settings};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const ROLE: &str = "x-test-role";
const SETUP_TOKEN: &str = "x-setup-token";
const PASSWORD: &str = "correct horse battery staple";
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};
const SECRET_KEY: &str = "restore.test.secret";
const CONFIG: &[u8] = b"{\n  \"listen\": \"127.0.0.1:8443\"\n}\n";
const LIVE_CONFIG: &[u8] = b"{\n  \"listen\": \"127.0.0.1:9443\"\n}\n";
const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "0b6c1d2e-3f40-4a5b-8c6d-7e8f90a1b2c3";
const NEWER_SORTIE: &str = "9f8e7d6c-5b4a-4392-8170-6f5e4d3c2b1a";
const SAME: &[u8] = b"same bytes in the backup and here";
const OTHER_BACKUP: &[u8] = b"other.bin as the backup holds it";
const OTHER_LIVE: &[u8] = b"other.bin as it is here now";
const ADDED: &[u8] = b"added.bin, only in the backup";
const LATE_BACKUP: &[u8] = b"late.bin as the backup holds it";
const LATE_LIVE: &[u8] = b"late.bin written after the restore staged";
const NEWER: &[u8] = b"a sortie newer than the backup";
const STREAM_S: SigningStream = SigningStream {
    link_id: 1,
    system: 7,
    component: 1,
};
const STREAM_U: SigningStream = SigningStream {
    link_id: 2,
    system: 8,
    component: 1,
};
const T1: u64 = 1_000;
const T2: u64 = 9_000;
const TU: u64 = 4_000;
const B1: u64 = 2_000;
const B2: u64 = 8_000;

/// Bounds small enough for a test bundle to cross them.
const TEST_LIMITS: RestoreLimits = RestoreLimits {
    max_upload_bytes: 256 * MIB,
    free_margin_bytes: MIB,
    space_check_every_bytes: 64 * 1024,
};

/// Every migration set `serve` runs.
const PRODUCT_MIGRATIONS: &[MigrationSet] = &[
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
    simi_store::lineage::MIGRATIONS,
    ::ops_vehicle::fence::MIGRATIONS,
    settings::MIGRATIONS,
    first_run::MIGRATIONS,
    retention::MIGRATIONS,
    backup::MIGRATIONS,
    inbox::MIGRATIONS,
];

fn model_sha() -> String {
    "ab".repeat(32)
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn install_token() -> String {
    "a".repeat(64)
}

fn loopback() -> SocketAddr {
    "127.0.0.1:50000".parse().unwrap()
}

/// The session the `x-test-role` header names: `admin`, `operator`, or none.
struct Sessions;

impl Authenticator for Sessions {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let role = headers
            .get(ROLE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Box::pin(async move {
            Ok(match role.as_deref() {
                Some("admin") => Some(Actor::User {
                    id: 1,
                    username: "admin".into(),
                    role: Role::Admin,
                }),
                Some("operator") => Some(Actor::User {
                    id: 2,
                    username: "pilot".into(),
                    role: Role::Operator,
                }),
                _ => None,
            })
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

/// The volume under `var`. From the second look on, `later` replaces `free` when set. With
/// `staging_uses`, what is under `var/restore/` counts as used.
struct Disk {
    free: AtomicU64,
    later: AtomicU64,
    looks: AtomicU64,
    staging_uses: AtomicBool,
    restore_dir: PathBuf,
}

impl Disk {
    fn new(var: &Path) -> Arc<Disk> {
        Arc::new(Disk {
            free: AtomicU64::new(1024 * GIB),
            later: AtomicU64::new(u64::MAX),
            looks: AtomicU64::new(0),
            staging_uses: AtomicBool::new(false),
            restore_dir: var.join("restore"),
        })
    }

    fn set(&self, free: u64, later: Option<u64>, staging_uses: bool) {
        self.free.store(free, Ordering::SeqCst);
        self.later
            .store(later.unwrap_or(u64::MAX), Ordering::SeqCst);
        self.looks.store(0, Ordering::SeqCst);
        self.staging_uses.store(staging_uses, Ordering::SeqCst);
    }

    fn port(self: &Arc<Disk>) -> DiskSpacePort {
        let disk = Arc::clone(self);
        Arc::new(move || {
            let look = disk.looks.fetch_add(1, Ordering::SeqCst);
            let later = disk.later.load(Ordering::SeqCst);
            let free = if look > 0 && later != u64::MAX {
                later
            } else {
                disk.free.load(Ordering::SeqCst)
            };
            let used = if disk.staging_uses.load(Ordering::SeqCst) {
                tree_bytes(&disk.restore_dir)
            } else {
                0
            };
            Ok(DiskSpace {
                free_bytes: free.saturating_sub(used),
                total_bytes: 4096 * GIB,
            })
        })
    }
}

type Release = oneshot::Sender<()>;

/// Holds the next restore that reaches `step` until the test sends or drops the release.
#[derive(Clone)]
struct Hold {
    step: RestoreStep,
    armed: Arc<Mutex<Option<oneshot::Sender<Release>>>>,
}

impl Hold {
    fn at(step: RestoreStep) -> Hold {
        Hold {
            step,
            armed: Arc::new(Mutex::new(None)),
        }
    }

    fn hook(&self) -> RestoreHook {
        let hold = self.clone();
        Arc::new(move |step| {
            let reached = if step == hold.step {
                hold.armed.lock().unwrap().take()
            } else {
                None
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

    fn arm(&self) -> oneshot::Receiver<Release> {
        let (reached, receiver) = oneshot::channel();
        *self.armed.lock().unwrap() = Some(reached);
        receiver
    }
}

/// What the world's restores are built from; a rebuild keeps everything else.
struct Setup {
    links_settled: bool,
    hold: Option<Hold>,
    limits: RestoreLimits,
}

impl Default for Setup {
    fn default() -> Setup {
        Setup {
            links_settled: true,
            hold: None,
            limits: TEST_LIMITS,
        }
    }
}

/// One GCS on a temporary root: the live store, its backups, and the restore route.
struct World {
    dir: TempDir,
    var: PathBuf,
    store: Store,
    backups: Backups,
    restores: Restores,
    router: Router,
    vehicles: Arc<Vehicles>,
    links: watch::Sender<VehicleLinks>,
    admin: Arc<AtomicBool>,
    disk: Arc<Disk>,
    restart: RestartRequest,
    restart_seen: watch::Receiver<bool>,
    gcs_id: String,
}

/// What `POST /restore` answered, and whether any of its body was read.
struct Sent {
    status: StatusCode,
    body: Value,
    read: bool,
}

const BOUNDARY: &str = "simi-restore-test-boundary";

/// A `POST /restore` as the test sends it.
struct Post {
    parts: Vec<(&'static str, Vec<u8>)>,
    role: Option<&'static str>,
    token: Option<String>,
    peer: SocketAddr,
    /// Sent with no `Content-Length`, in pieces of this many bytes.
    chunked: Option<usize>,
    /// The `Content-Length` to declare instead of the body's.
    declared: Option<u64>,
}

impl Post {
    fn kept(id: i64) -> Post {
        Post {
            parts: vec![("backup_id", id.to_string().into_bytes())],
            role: Some("admin"),
            token: None,
            peer: loopback(),
            chunked: None,
            declared: None,
        }
    }

    fn upload(password: &str, sealed: Vec<u8>) -> Post {
        Post {
            parts: vec![("password", password.as_bytes().to_vec()), ("file", sealed)],
            ..Post::kept(0)
        }
    }

    fn form(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, bytes) in &self.parts {
            write!(
                body,
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\""
            )
            .unwrap();
            if *name == "file" {
                body.extend_from_slice(
                    b"; filename=\"backup.dxsbak\"\r\nContent-Type: application/octet-stream",
                );
            }
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(bytes);
            body.extend_from_slice(b"\r\n");
        }
        write!(body, "--{BOUNDARY}--\r\n").unwrap();
        body
    }

    /// The request, and a flag that turns true once the server reads any of its body.
    fn request(&self) -> (Request<Body>, Arc<AtomicBool>) {
        let form = self.form();
        let read = Arc::new(AtomicBool::new(false));
        let piece = self.chunked.unwrap_or(64 * 1024);
        let pieces: Vec<Vec<u8>> = form.chunks(piece).map(<[u8]>::to_vec).collect();
        let flag = Arc::clone(&read);
        let stream = futures_util::stream::iter(pieces.into_iter().map(Ok::<_, io::Error>))
            .inspect(move |_| flag.store(true, Ordering::SeqCst));
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("{PLATFORM_API}/restore"))
            .header(header::HOST, "localhost")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            );
        if self.chunked.is_none() {
            let length = self.declared.unwrap_or(form.len() as u64);
            builder = builder.header(header::CONTENT_LENGTH, length);
        }
        if let Some(role) = self.role {
            builder = builder.header(ROLE, role);
        }
        if let Some(token) = &self.token {
            builder = builder.header(SETUP_TOKEN, token.as_str());
        }
        let mut request = builder.body(Body::from_stream(stream)).unwrap();
        request.extensions_mut().insert(ConnectInfo(self.peer));
        (request, read)
    }
}

impl World {
    async fn new() -> World {
        World::with(&Setup::default()).await
    }

    /// A GCS with two accounts, a registry vehicle, a secret, an identity, a config, an install
    /// token, a sortie cache and an approved model. No vehicle flies.
    async fn with(setup: &Setup) -> World {
        let dir = TempDir::new().unwrap();
        let var = dir.path().join("var");
        fs::create_dir_all(&var).unwrap();
        let store = Store::open(&var.join("gcs.db")).unwrap();
        store.migrate(PRODUCT_MIGRATIONS).await.unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&var.join("gcs-identity.key")).unwrap();
        set_secret(&var, "s3cret-that-must-come-back").await;
        fs::write(var.join("gcs-config.json"), CONFIG).unwrap();
        fs::write(var.join("install-token"), install_token()).unwrap();
        fs::write(var.join(ops_records::cache::CACHE_FILE), b"cache").unwrap();
        let model = model_sha();
        store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(
                    "INSERT INTO users (username, password_hash, role, must_change)
                         VALUES ('admin', 'x', 'admin', 0);
                     INSERT INTO users (username, password_hash, role, must_change)
                         VALUES ('pilot', 'x', 'operator', 0);
                     INSERT INTO registry_vehicles
                         (sysid, name, color, visible, notes, registered_at, updated_at)
                         VALUES (7, 'alpha', 'blue', 1, '', 0, 0);",
                )?;
                tx.execute(
                    "INSERT INTO models (sha256, format, size, filename, labels, uploaded_by,
                         uploaded_at, approval, approved_by, approved_at, approval_basis,
                         approval_reason, evidence_digest, counted_studio, counted_person)
                     VALUES (?1, 'onnx', 16, 'det.onnx', '[]', 'user:admin', 1, 'approved',
                         'user:admin', 2, 'standard', 'bench passed', ?2, 0, 1)",
                    rusqlite::params![model, "e".repeat(64)],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        let vehicles = Arc::new(Vehicles::new());
        let guard = ArmedGuard::new(
            Arc::clone(&vehicles) as Arc<dyn VehicleStates>,
            Arc::new(FixedClock(vehicles.now)),
        );
        let backup_disk = Disk::new(&var);
        let backups = Backups::open(BackupParts {
            store: store.clone(),
            settings: Settings::new(store.clone()),
            var: var.clone(),
            guard,
            disk_space: backup_disk.port(),
            wall_ms: Arc::new(real_now_ms),
            step: None,
        })
        .await
        .unwrap();
        let (restart, restart_seen) = RestartRequest::new();
        let links = watch::channel(VehicleLinks::default()).0;
        let admin = Arc::new(AtomicBool::new(true));
        let disk = Disk::new(&var);
        let (restores, router) = serve_restores(
            &Wiring {
                store: &store,
                backups: &backups,
                var: &var,
                vehicles: &vehicles,
                links: &links,
                admin: &admin,
                disk: &disk,
                restart: &restart,
            },
            setup,
        );
        World {
            dir,
            var,
            store,
            backups,
            restores,
            router,
            vehicles,
            links,
            admin,
            disk,
            restart,
            restart_seen,
            gcs_id: identity.gcs_id().to_owned(),
        }
    }

    /// New restores and a new router over the same store, files and vehicles.
    fn serve(&mut self, setup: &Setup) {
        let (restores, router) = serve_restores(
            &Wiring {
                store: &self.store,
                backups: &self.backups,
                var: &self.var,
                vehicles: &self.vehicles,
                links: &self.links,
                admin: &self.admin,
                disk: &self.disk,
                restart: &self.restart,
            },
            setup,
        );
        self.restores = restores;
        self.router = router;
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    async fn send(&self, post: &Post) -> Sent {
        let (request, read) = post.request();
        let (status, body) = answer(self.router.clone(), request).await;
        Sent {
            status,
            body,
            read: read.load(Ordering::SeqCst),
        }
    }

    /// `POST /restore` that must be accepted.
    async fn accepted(&self, post: &Post) -> Value {
        let sent = self.send(post).await;
        assert_eq!(sent.status, StatusCode::ACCEPTED, "{}", sent.body);
        sent.body
    }

    /// A person's backup, awaited until it is done.
    async fn backup(&self, include_sortie_archives: bool) -> Value {
        let request = Request::builder()
            .method("POST")
            .uri(format!("{PLATFORM_API}/backups"))
            .header(header::HOST, "localhost")
            .header(ROLE, "admin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "include_sortie_archives": include_sortie_archives }).to_string(),
            ))
            .unwrap();
        let (status, started) = answer(self.router.clone(), request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        self.backups.settled().await;
        let run = self.run(started["id"].as_i64().unwrap()).await;
        assert_eq!(run["outcome"], "done", "{run}");
        run
    }

    async fn backup_list(&self) -> Value {
        let request = Request::builder()
            .method("GET")
            .uri(format!("{PLATFORM_API}/backups"))
            .header(header::HOST, "localhost")
            .header(ROLE, "admin")
            .body(Body::empty())
            .unwrap();
        let (status, body) = answer(self.router.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn run(&self, id: i64) -> Value {
        let status = self.backup_list().await;
        status["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == id))
            .cloned()
            .unwrap_or_else(|| panic!("no run {id} in {status}"))
    }

    fn kept_file(&self, run: &Value) -> PathBuf {
        self.var
            .join("backups")
            .join(run["file_name"].as_str().unwrap())
    }

    fn kept_tar(&self, run: &Value) -> Vec<u8> {
        fs::read(self.kept_file(run)).unwrap()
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

    async fn scalar(&self, sql: String) -> i64 {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(&sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    /// A held sortie of `DEVICE`, generation 1, with each `(path, bytes)` under its generation
    /// directory and listed in the index with its own sha256.
    async fn hold_sortie(&self, sortie: &str, files: &[(&str, &[u8])]) {
        for (path, bytes) in files {
            let file = sortie_file(&self.var, sortie, path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        let sortie = sortie.to_owned();
        let files: Vec<(String, String, i64)> = files
            .iter()
            .map(|(path, bytes)| ((*path).to_owned(), sha_hex(bytes), bytes.len() as i64))
            .collect();
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid,
                         armed_at_ms, disarmed_at_ms, end_reason, holding, archive_state,
                         indexed_at_ms)
                     VALUES (?1, ?2, 1, 'real', 3, NULL, NULL, 'disarm', 'all', 'ok', 0)",
                    rusqlite::params![DEVICE, sortie],
                )?;
                for (path, sha256, bytes) in &files {
                    tx.execute(
                        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
                         VALUES (?1, ?2, ?3, 'log', ?4, ?5)",
                        rusqlite::params![DEVICE, sortie, path, sha256, bytes],
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// Raises (or sets) signing floors and beacon floors in the live DB.
    async fn floors(&self, streams: &[(SigningStream, u64)], beacons: &[(u8, u64)]) {
        let streams = streams.to_vec();
        let beacons = beacons.to_vec();
        self.store
            .write(Durability::Normal, move |tx| {
                for (stream, timestamp) in &streams {
                    tx.execute(
                        "INSERT INTO signing_floors (link_id, system, component, timestamp)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (link_id, system, component)
                         DO UPDATE SET timestamp = excluded.timestamp",
                        rusqlite::params![
                            stream.link_id,
                            stream.system,
                            stream.component,
                            timestamp.cast_signed()
                        ],
                    )?;
                }
                for (sysid, timestamp) in &beacons {
                    tx.execute(
                        "INSERT INTO beacon_floors (sysid, timestamp) VALUES (?1, ?2)
                         ON CONFLICT (sysid) DO UPDATE SET timestamp = excluded.timestamp",
                        rusqlite::params![sysid, timestamp.cast_signed()],
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// Names under `var/restore/`.
    fn restore_names(&self) -> BTreeSet<String> {
        names(&self.var.join("restore"))
    }

    fn staging(&self) -> BTreeSet<String> {
        self.restore_names()
            .into_iter()
            .filter(|name| name.starts_with("staged-"))
            .collect()
    }

    fn pending(&self) -> bool {
        self.var.join("restore/pending.json").exists()
    }

    /// Every file under the root but the live DB set, its lock and `var/restore/`.
    fn live(&self) -> BTreeMap<String, Vec<u8>> {
        tree(self.root())
            .into_iter()
            .filter(|(path, _)| {
                !path.starts_with("var/restore/")
                    && !matches!(
                        path.as_str(),
                        "var/gcs.db"
                            | "var/gcs.db-wal"
                            | "var/gcs.db-shm"
                            | "var/gcs.lock"
                            | "var/gcs.pid"
                    )
            })
            .collect()
    }

    /// The restart was requested since the last look. Each request counts once.
    fn restart_requested(&mut self) -> bool {
        let changed = self.restart_seen.has_changed().unwrap();
        if changed {
            assert!(*self.restart_seen.borrow_and_update());
        }
        changed
    }

    /// A refusal: the status and code, and no staging, no pending, no restart, live untouched.
    fn assert_refused_cleanly(
        &mut self,
        sent: &Sent,
        status: StatusCode,
        code: &str,
        live: &BTreeMap<String, Vec<u8>>,
        case: &str,
    ) {
        assert_eq!(
            (sent.status, sent.body["code"].as_str()),
            (status, Some(code)),
            "{case}: {}",
            sent.body
        );
        assert!(
            self.staging().is_empty(),
            "{case}: staging removed: {:?}",
            self.restore_names()
        );
        assert!(!self.pending(), "{case}: no pending.json");
        assert!(!self.restart_requested(), "{case}: no restart");
        assert!(self.live() == *live, "{case}: the live files are untouched");
    }

    /// The process stops: the restores and backups end and the store closes.
    async fn shut_down(self) -> (TempDir, PathBuf) {
        self.restores.stop().await;
        self.backups.stop().await;
        self.store.close().await.unwrap();
        (self.dir, self.var)
    }
}

/// The release of the restore `task` holds at the hook. Panics when the task ends first.
async fn held(
    reached: oneshot::Receiver<Release>,
    task: &mut tokio::task::JoinHandle<(StatusCode, Value)>,
) -> Release {
    tokio::select! {
        biased;
        release = reached => release.expect("the hook holds the restore"),
        ended = task => panic!("the restore ended before AfterStage: {ended:?}"),
    }
}

/// What a world's restores are wired to.
struct Wiring<'a> {
    store: &'a Store,
    backups: &'a Backups,
    var: &'a Path,
    vehicles: &'a Arc<Vehicles>,
    links: &'a watch::Sender<VehicleLinks>,
    admin: &'a Arc<AtomicBool>,
    disk: &'a Arc<Disk>,
    restart: &'a RestartRequest,
}

/// Restores over `wiring`, and a router with the backup and restore routes.
fn serve_restores(wiring: &Wiring<'_>, setup: &Setup) -> (Restores, Router) {
    let since = if setup.links_settled {
        Instant::now().checked_sub(FIRST_HEARTBEAT_TIMEOUT).unwrap()
    } else {
        Instant::now() + Duration::from_secs(3600)
    };
    let admin = Arc::clone(wiring.admin);
    let restores = Restores::new(RestoreParts {
        store: wiring.store.clone(),
        backups: wiring.backups.clone(),
        var: wiring.var.to_owned(),
        migrations: PRODUCT_MIGRATIONS,
        guard: ArmedGuard::new(
            Arc::clone(wiring.vehicles) as Arc<dyn VehicleStates>,
            Arc::new(FixedClock(wiring.vehicles.now)),
        ),
        links: LinksHeard::new(wiring.links.subscribe(), since),
        restart: wiring.restart.clone(),
        authenticator: Arc::new(Sessions),
        admin_exists: Arc::new(move || {
            let exists = admin.load(Ordering::SeqCst);
            Box::pin(async move { Ok(exists) })
        }),
        disk_space: wiring.disk.port(),
        limits: setup.limits,
        wall_ms: Arc::new(real_now_ms),
        step: setup.hold.as_ref().map(Hold::hook),
    });
    let (router, _) = Api::new(ApiContext::new(wiring.store.clone(), Arc::new(Sessions)))
        .nest(PLATFORM_API, backup::routes(wiring.backups.clone()))
        .nest(PLATFORM_API, routes(restores.clone()))
        .into_parts();
    (restores, router)
}

fn real_now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

async fn set_secret(var: &Path, value: &str) {
    let secrets = Secrets::open(var.join("gcs-secrets.json")).unwrap();
    secrets
        .lock()
        .await
        .set(SECRET_KEY, &Secret::new(value.into()), 1)
        .unwrap();
}

fn sortie_file(var: &Path, sortie: &str, path: &str) -> PathBuf {
    var.join(ops_records::index::ARCHIVE_DIR)
        .join(DEVICE)
        .join(sortie)
        .join("g1")
        .join(path)
}

async fn answer(router: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, body)
}

fn names(dir: &Path) -> BTreeSet<String> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => panic!("{} unreadable: {error}", dir.display()),
    }
}

/// Every file under `dir` by its `/`-separated path relative to `dir`. Empty when `dir` is
/// absent.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let path = format!("{prefix}{name}");
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&entry.path(), &format!("{path}/"), out);
            } else {
                out.insert(path, fs::read(entry.path()).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, "", &mut out);
    out
}

/// Bytes of the files under `dir`; files that go away while it looks count as none.
fn tree_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => tree_bytes(&entry.path()),
            Ok(_) => entry.metadata().map(|meta| meta.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Opens a copy of the DB set in `dir` (`gcs.db` with its `-wal` and `-shm`), so a read never
/// changes the files a test checks. `None` when `dir` holds no `gcs.db`.
fn with_db_copy<T>(dir: &Path, read: impl FnOnce(&rusqlite::Connection) -> T) -> Option<T> {
    if !dir.join("gcs.db").exists() {
        return None;
    }
    let spare = TempDir::new().unwrap();
    for name in ["gcs.db", "gcs.db-wal", "gcs.db-shm"] {
        if dir.join(name).exists() {
            fs::copy(dir.join(name), spare.path().join(name)).unwrap();
        }
    }
    let conn = rusqlite::Connection::open(spare.path().join("gcs.db")).unwrap();
    Some(read(&conn))
}

/// Accounts and registry vehicles of the DB set in `dir`.
fn db_rows(dir: &Path) -> Vec<String> {
    with_db_copy(dir, |conn| {
        let mut rows = Vec::new();
        for sql in [
            "SELECT 'user:' || username FROM users ORDER BY username",
            "SELECT 'vehicle:' || sysid || ':' || name FROM registry_vehicles ORDER BY sysid",
        ] {
            let mut statement = conn.prepare(sql).unwrap();
            let found = statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            rows.extend(found);
        }
        rows
    })
    .unwrap_or_default()
}

fn db_scalar(dir: &Path, sql: &str) -> i64 {
    with_db_copy(dir, |conn| {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    })
    .unwrap_or_else(|| panic!("no gcs.db in {}", dir.display()))
}

fn db_integrity(dir: &Path) -> String {
    with_db_copy(dir, |conn| {
        conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap()
    })
    .unwrap_or_else(|| panic!("no gcs.db in {}", dir.display()))
}

/// Writes `sql` to the closed DB in `var` and leaves it in `gcs.db-wal`, as a process that
/// stopped without a checkpoint does.
fn leave_in_wal(var: &Path, sql: &str) {
    let spare = TempDir::new().unwrap();
    {
        let conn = rusqlite::Connection::open(var.join("gcs.db")).unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(sql).unwrap();
        for name in ["gcs.db", "gcs.db-wal", "gcs.db-shm"] {
            fs::copy(var.join(name), spare.path().join(name)).unwrap();
        }
    }
    for name in ["gcs.db", "gcs.db-wal", "gcs.db-shm"] {
        fs::copy(spare.path().join(name), var.join(name)).unwrap();
    }
    assert!(
        fs::metadata(var.join("gcs.db-wal")).unwrap().len() > 0,
        "the write stays in the WAL"
    );
}

fn seal(plain: &[u8], password: &str) -> Vec<u8> {
    let params = SealParams {
        kdf: CHEAP,
        salt: [7; 16],
        nonce_prefix: [9; 7],
        created_at: UNIX_EPOCH + Duration::from_secs(1_797_649_445),
    };
    let mut writer = SealingWriter::new(Vec::new(), password, &params).unwrap();
    writer.write_all(plain).unwrap();
    writer.finish().unwrap()
}

fn head_len(sealed: &[u8]) -> usize {
    12 + usize::try_from(u32::from_be_bytes(sealed[8..12].try_into().unwrap())).unwrap()
}

/// The sealed file with its header JSON changed by `change`, its length field rewritten.
fn with_header(sealed: &[u8], change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let end = head_len(sealed);
    let mut header: Value = serde_json::from_slice(&sealed[12..end]).unwrap();
    change(&mut header);
    let header = serde_json::to_vec(&header).unwrap();
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&u32::try_from(header.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&sealed[end..]);
    out
}

#[derive(Debug, Clone)]
enum Kind {
    File,
    Symlink(Vec<u8>),
    Hardlink(Vec<u8>),
}

/// One tar member, written with its name bytes exactly as given.
#[derive(Debug, Clone)]
struct Entry {
    name: Vec<u8>,
    kind: Kind,
    data: Vec<u8>,
}

impl Entry {
    fn file(name: &str, data: &[u8]) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            kind: Kind::File,
            data: data.to_vec(),
        }
    }

    fn is(&self, name: &str) -> bool {
        self.name == name.as_bytes()
    }
}

/// The members of a backup tar in order.
fn entries_of(tar: &[u8]) -> Vec<Entry> {
    let mut archive = tar::Archive::new(tar);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let name = entry.path_bytes().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            Entry {
                name,
                kind: Kind::File,
                data,
            }
        })
        .collect()
}

/// A tar of `entries` whose headers carry each name and link byte for byte, unchecked.
fn tar_of(entries: &[Entry]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for entry in entries {
        let mut header = tar::Header::new_ustar();
        let (kind, link, size) = match &entry.kind {
            Kind::File => (tar::EntryType::Regular, None, entry.data.len() as u64),
            Kind::Symlink(link) => (tar::EntryType::Symlink, Some(link), 0),
            Kind::Hardlink(link) => (tar::EntryType::Link, Some(link), 0),
        };
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o600);
        header.set_mtime(0);
        {
            let old = header.as_old_mut();
            old.name = [0; 100];
            old.name[..entry.name.len()].copy_from_slice(&entry.name);
            if let Some(link) = link {
                old.linkname = [0; 100];
                old.linkname[..link.len()].copy_from_slice(link);
            }
        }
        header.set_cksum();
        let data: &[u8] = if size == 0 { &[] } else { &entry.data };
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn manifest_of(entries: &[Entry]) -> Value {
    let manifest = entries
        .iter()
        .find(|entry| entry.is("manifest.json"))
        .expect("a manifest");
    serde_json::from_slice(&manifest.data).unwrap()
}

/// `entries` with the manifest changed by `change`, in its place.
fn with_manifest(mut entries: Vec<Entry>, change: impl FnOnce(&mut Value)) -> Vec<Entry> {
    let mut manifest = manifest_of(&entries);
    change(&mut manifest);
    let slot = entries
        .iter_mut()
        .find(|entry| entry.is("manifest.json"))
        .unwrap();
    slot.data = serde_json::to_vec(&manifest).unwrap();
    entries
}

/// `entries` with the manifest's `members` listing every other regular member as it is.
fn relisted(entries: Vec<Entry>) -> Vec<Entry> {
    let members: Vec<Value> = entries
        .iter()
        .filter(|entry| matches!(entry.kind, Kind::File) && !entry.is("manifest.json"))
        .map(|entry| {
            json!({
                "path": String::from_utf8_lossy(&entry.name),
                "bytes": entry.data.len(),
                "sha256": sha_hex(&entry.data),
            })
        })
        .collect();
    with_manifest(entries, |manifest| {
        manifest["members"] = Value::Array(members);
    })
}

fn replaced(entries: &[Entry], name: &str, data: &[u8]) -> Vec<Entry> {
    let mut entries = entries.to_vec();
    let slot = entries
        .iter_mut()
        .find(|entry| entry.is(name))
        .unwrap_or_else(|| panic!("no member {name}"));
    slot.data = data.to_vec();
    entries
}

fn upload_of(entries: &[Entry]) -> Post {
    Post::upload(PASSWORD, seal(&tar_of(entries), PASSWORD))
}

fn blockers(list: &[(u8, &str)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(sysid, reason)| json!({ "sysid": sysid, "reason": reason }))
            .collect(),
    )
}

/// R1. A restore checks every vehicle before it reads, and again right before it marks the
/// restore for the next start; only then does it restart, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b_site_restore_restart() {
    let hold = Hold::at(RestoreStep::AfterStage);
    let mut w = World::with(&Setup {
        hold: Some(hold.clone()),
        ..Setup::default()
    })
    .await;
    let run = w.backup(false).await;
    let id = run["id"].as_i64().unwrap();
    let live = w.live();

    w.vehicles.armed(2);
    w.vehicles.unknown(3);
    w.vehicles.stale(4);
    w.vehicles.lost(5);
    let sent = w.send(&Post::kept(id)).await;
    assert_eq!(sent.status, StatusCode::CONFLICT, "{}", sent.body);
    assert_eq!(sent.body["code"], "maintenance_blocked", "{}", sent.body);
    assert_eq!(
        sent.body["params"]["blockers"],
        blockers(&[
            (2, "armed"),
            (3, "armed_unknown"),
            (4, "stale"),
            (5, "link_lost"),
        ]),
        "every blocking vehicle in sysid order"
    );
    assert!(!sent.read, "nothing is read while a vehicle may be armed");
    assert!(w.restore_names().is_empty(), "no var/restore/ entry");
    assert!(!w.restart_requested());
    assert!(w.live() == live, "live files untouched");

    for sysid in 2..=5 {
        w.vehicles.disarmed(sysid);
    }
    let reached = hold.arm();
    let router = w.router.clone();
    let post = Post::kept(id);
    let mut restoring = tokio::spawn(async move {
        let (request, _) = post.request();
        answer(router, request).await
    });
    let release = held(reached, &mut restoring).await;
    w.vehicles.armed(2);
    release.send(()).unwrap();
    let (status, body) = restoring.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "maintenance_blocked", "{body}");
    assert_eq!(body["params"]["blockers"], blockers(&[(2, "armed")]));
    assert!(w.staging().is_empty(), "the staging is removed");
    assert!(!w.pending(), "a blocked restore writes no pending.json");
    assert!(!w.restart_requested());
    assert!(w.live() == live, "live files untouched");

    w.vehicles.disarmed(2);
    let accepted = w.accepted(&Post::kept(id)).await;
    assert_eq!(accepted["source"], "kept", "{accepted}");
    assert_eq!(accepted["run_id"], id, "{accepted}");
    assert_eq!(accepted["gcs_id"], w.gcs_id.as_str(), "{accepted}");
    assert!(w.pending(), "pending.json waits for the next start");
    assert!(w.restart_requested(), "the restart is requested");
    assert!(
        w.live() == live,
        "live files untouched until the next start"
    );
    let again = w.send(&Post::kept(id)).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    assert!(
        !w.restart_requested(),
        "the restart is requested exactly once"
    );
}

/// R2. Before the links have run 15 s, the fleet may not hold every flying vehicle yet: the
/// restore is refused before anything is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_waits_for_links_to_settle() {
    let mut w = World::with(&Setup {
        links_settled: false,
        ..Setup::default()
    })
    .await;
    let run = w.backup(false).await;
    let live = w.live();
    let sent = w.send(&Post::kept(run["id"].as_i64().unwrap())).await;
    assert_eq!(sent.status, StatusCode::CONFLICT, "{}", sent.body);
    assert_eq!(sent.body["code"], "links_settling", "{}", sent.body);
    let retry = sent.body["params"]["retry_after_s"].as_u64();
    assert!(
        retry.is_some_and(|seconds| seconds >= 1),
        "retry_after_s in whole seconds: {}",
        sent.body
    );
    assert!(!sent.read, "nothing is read");
    assert!(w.restore_names().is_empty(), "no var/restore/ entry");
    assert!(!w.restart_requested(), "no restart");
    assert!(w.live() == live);
}

/// R3. With an admin, only an admin session restores. With none, only a loopback request with
/// the install token, the way the old GCS allowed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_access_follows_the_admin_rule() {
    let mut w = World::new().await;
    let run = w.backup(false).await;
    let id = run["id"].as_i64().unwrap();
    let live = w.live();

    let operator = w
        .send(&Post {
            role: Some("operator"),
            ..Post::kept(id)
        })
        .await;
    w.assert_refused_cleanly(
        &operator,
        StatusCode::FORBIDDEN,
        "forbidden",
        &live,
        "operator",
    );
    let anonymous = w
        .send(&Post {
            role: None,
            ..Post::kept(id)
        })
        .await;
    w.assert_refused_cleanly(
        &anonymous,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        &live,
        "no session",
    );
    let token_alone = w
        .send(&Post {
            role: None,
            token: Some(install_token()),
            ..Post::kept(id)
        })
        .await;
    w.assert_refused_cleanly(
        &token_alone,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        &live,
        "the install token does not stand in for an admin who exists",
    );

    w.admin.store(false, Ordering::SeqCst);
    let no_admin = |token: Option<String>, peer: &str| Post {
        role: None,
        token,
        peer: peer.parse().unwrap(),
        ..Post::kept(id)
    };
    let remote = w
        .send(&no_admin(Some(install_token()), "192.168.1.20:50000"))
        .await;
    w.assert_refused_cleanly(
        &remote,
        StatusCode::FORBIDDEN,
        "restore_local_only",
        &live,
        "a LAN peer with the token",
    );
    let wrong = w
        .send(&no_admin(Some("b".repeat(64)), "127.0.0.1:50000"))
        .await;
    w.assert_refused_cleanly(
        &wrong,
        StatusCode::FORBIDDEN,
        "install_token_invalid",
        &live,
        "a wrong token",
    );
    let missing = w.send(&no_admin(None, "127.0.0.1:50000")).await;
    w.assert_refused_cleanly(
        &missing,
        StatusCode::FORBIDDEN,
        "install_token_invalid",
        &live,
        "no token",
    );
    fs::write(w.var.join("install-token"), "short-token").unwrap();
    let short_live = w.live();
    let short = w
        .send(&no_admin(Some("short-token".into()), "127.0.0.1:50000"))
        .await;
    w.assert_refused_cleanly(
        &short,
        StatusCode::FORBIDDEN,
        "install_token_invalid",
        &short_live,
        "a token file under 32 characters matches nothing",
    );
    fs::write(w.var.join("install-token"), install_token()).unwrap();

    let accepted = w
        .send(&no_admin(Some(install_token()), "[::ffff:127.0.0.1]:50000"))
        .await;
    assert_eq!(
        accepted.status,
        StatusCode::ACCEPTED,
        "an IPv4-mapped loopback peer with the token: {}",
        accepted.body
    );
    assert!(w.pending());
}

/// R4. A bad upload is refused for what it is, and nothing of it is left or reaches `var/`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_upload_never_reaches_var() {
    let mut w = World::new().await;
    let run = w.backup(false).await;
    let sealed = seal(&w.kept_tar(&run), PASSWORD);
    let live = w.live();
    let head = head_len(&sealed);

    let mut flipped = sealed.clone();
    flipped[head + 5 + 3] ^= 0x01;
    let mut trailing = sealed.clone();
    trailing.push(0);
    let costly = with_header(&sealed, |header| header["kdf"]["n"] = 1_048_576.into());
    let cases = [
        (
            "a wrong password",
            Post::upload("not the password", sealed.clone()),
            "wrong_password",
        ),
        (
            "a flipped chunk",
            Post::upload(PASSWORD, flipped),
            "bundle_tampered",
        ),
        (
            "the final record cut",
            Post::upload(PASSWORD, sealed[..sealed.len() - 1].to_vec()),
            "bundle_tampered",
        ),
        (
            "bytes after the final record",
            Post::upload(PASSWORD, trailing),
            "bundle_tampered",
        ),
        (
            "a KDF over 128 MiB",
            Post::upload(PASSWORD, costly),
            "bundle_invalid",
        ),
        (
            "a password of 1025 characters",
            Post::upload(&"p".repeat(1025), sealed.clone()),
            "password_too_long",
        ),
    ];
    for (case, post, code) in cases {
        let sent = w.send(&post).await;
        w.assert_refused_cleanly(&sent, StatusCode::UNPROCESSABLE_ENTITY, code, &live, case);
    }
}

/// R5. Only members the manifest lists, under the names a backup writes, are staged, each
/// proven against the manifest. Anything else refuses the backup and writes nothing outside
/// the staging folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_listed_backup_members_are_staged() {
    let mut w = World::new().await;
    w.hold_sortie(SORTIE, &[("same.bin", SAME)]).await;
    let run = w.backup(true).await;
    let entries = entries_of(&w.kept_tar(&run));
    let sortie_member = format!("var/sorties/{DEVICE}/{SORTIE}/g1/same.bin");
    assert!(
        entries.iter().any(|entry| entry.is(&sortie_member)),
        "the backup holds the sortie file"
    );
    let outside = w.root().join("outside.txt");
    let absolute = w
        .root()
        .join("abs-escape.txt")
        .to_string_lossy()
        .replace('\\', "/");
    let manifest_at = entries
        .iter()
        .position(|entry| entry.is("manifest.json"))
        .unwrap();
    let before_manifest = |extra: Entry| {
        let mut list = entries.clone();
        list.insert(manifest_at, extra);
        relisted(list)
    };
    let live = w.live();

    let mut duplicate = entries.clone();
    duplicate.insert(
        manifest_at,
        Entry::file("var/gcs-config.json", b"{\"second\": true}"),
    );
    let mut after_manifest = entries.clone();
    let config_at = after_manifest
        .iter()
        .position(|entry| entry.is("var/gcs-config.json"))
        .unwrap();
    let config = after_manifest.remove(config_at);
    after_manifest.push(config);
    let symlinked = relisted(
        entries
            .iter()
            .map(|entry| {
                if entry.is("var/gcs-config.json") {
                    Entry {
                        name: entry.name.clone(),
                        kind: Kind::Symlink(b"../../../outside.txt".to_vec()),
                        data: Vec::new(),
                    }
                } else {
                    entry.clone()
                }
            })
            .collect(),
    );
    let hardlinked = relisted(
        entries
            .iter()
            .map(|entry| {
                if entry.is("var/gcs-secrets.json") {
                    Entry {
                        name: entry.name.clone(),
                        kind: Kind::Hardlink(b"var/install-token".to_vec()),
                        data: Vec::new(),
                    }
                } else {
                    entry.clone()
                }
            })
            .collect(),
    );
    let without_config: Vec<Entry> = entries
        .iter()
        .filter(|entry| !entry.is("var/gcs-config.json"))
        .cloned()
        .collect();
    let other_sortie_bytes = relisted(replaced(
        &entries,
        &sortie_member,
        b"not what the index names",
    ));
    let set_member = |field: &'static str, value: Value| {
        with_manifest(entries.clone(), move |manifest| {
            for member in manifest["members"].as_array_mut().unwrap() {
                if member["path"] == "var/gcs-config.json" {
                    member[field] = value.clone();
                }
            }
        })
    };

    let cases: Vec<(&str, Vec<Entry>)> = vec![
        (
            "a member that climbs out of var",
            before_manifest(Entry::file("var/../../../outside.txt", b"escaped")),
        ),
        (
            "an absolute member",
            before_manifest(Entry::file(&absolute, b"escaped")),
        ),
        (
            "a backslash path",
            before_manifest(Entry::file("var\\..\\outside.txt", b"escaped")),
        ),
        ("a symlink", symlinked),
        ("a hardlink", hardlinked),
        ("a duplicate member", duplicate),
        (
            "the install token",
            before_manifest(Entry::file("var/install-token", b"stolen-token")),
        ),
        (
            "a WAL file",
            before_manifest(Entry::file("var/gcs.db-wal", b"wal")),
        ),
        ("a member after the manifest", after_manifest),
        (
            "a sha256 mismatch",
            set_member("sha256", json!("0".repeat(64))),
        ),
        ("a size mismatch", set_member("bytes", json!(1))),
        ("a listed member missing", without_config),
        (
            "another format",
            with_manifest(entries.clone(), |manifest| {
                manifest["format"] = "other".into();
            }),
        ),
        (
            "another version",
            with_manifest(entries.clone(), |manifest| manifest["version"] = 2.into()),
        ),
        (
            "a manifest gcs_id that is not the key's",
            with_manifest(entries.clone(), |manifest| {
                manifest["gcs_id"] = "gcs-0000000000000000".into();
            }),
        ),
        (
            "a sortie member the index does not name",
            before_manifest(Entry::file(
                &format!("var/sorties/{DEVICE}/{SORTIE}/g1/extra.bin"),
                b"extra",
            )),
        ),
        (
            "a sortie member the index names with another sha256",
            other_sortie_bytes,
        ),
    ];
    for (case, list) in cases {
        let sent = w.send(&upload_of(&list)).await;
        w.assert_refused_cleanly(
            &sent,
            StatusCode::UNPROCESSABLE_ENTITY,
            "backup_invalid",
            &live,
            case,
        );
        assert!(
            sent.body["params"]["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{case}: params.reason names why: {}",
            sent.body
        );
        assert!(!outside.exists(), "{case}: nothing escapes var");
        assert!(
            !Path::new(&absolute).exists(),
            "{case}: nothing is written at an absolute path"
        );
    }
}

/// R6. A staged DB this binary cannot open, a DB from a newer binary, and secrets that do not
/// parse are refused before anything is marked for the next start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_this_binary_cannot_open_is_refused() {
    let mut w = World::new().await;
    let run = w.backup(false).await;
    let entries = entries_of(&w.kept_tar(&run));
    let db = entries
        .iter()
        .find(|entry| entry.is("var/gcs.db"))
        .unwrap()
        .data
        .clone();
    let page = 4096;
    let pages = db.len() / page;
    assert!(pages > 4, "a DB of several pages");
    let mut corrupt = db.clone();
    let middle = (pages / 2) * page;
    corrupt[middle] = 0;
    corrupt[middle + 1..middle + 17].fill(0xff);
    let corrupt_db = relisted(replaced(&entries, "var/gcs.db", &corrupt));
    let bad_secrets = relisted(replaced(&entries, "var/gcs-secrets.json", b"[]"));

    w.execute(
        "INSERT INTO schema_migrations (domain, version, name)
         VALUES ('platform_backup', 9999, '9999_future')"
            .into(),
    )
    .await;
    let ahead = w.backup(false).await;
    w.execute("DELETE FROM schema_migrations WHERE version = 9999".into())
        .await;
    w.execute(
        "INSERT INTO schema_migrations (domain, version, name)
         VALUES ('future_domain', 1, '0001_future')"
            .into(),
    )
    .await;
    let unknown = w.backup(false).await;
    w.execute("DELETE FROM schema_migrations WHERE domain = 'future_domain'".into())
        .await;
    let live = w.live();

    let sent = w.send(&upload_of(&corrupt_db)).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::UNPROCESSABLE_ENTITY,
        "backup_corrupt",
        &live,
        "a DB that fails integrity_check",
    );
    for (case, run, domain, version) in [
        (
            "a known domain one version ahead",
            &ahead,
            "platform_backup",
            9999,
        ),
        ("an unknown domain", &unknown, "future_domain", 1),
    ] {
        let sent = w.send(&Post::kept(run["id"].as_i64().unwrap())).await;
        w.assert_refused_cleanly(
            &sent,
            StatusCode::UNPROCESSABLE_ENTITY,
            "backup_from_newer_version",
            &live,
            case,
        );
        assert_eq!(
            sent.body["params"]["unknown"],
            json!([{ "domain": domain, "version": version }]),
            "{case}"
        );
    }
    let sent = w.send(&upload_of(&bad_secrets)).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::UNPROCESSABLE_ENTITY,
        "backup_corrupt",
        &live,
        "secrets that are not a JSON object",
    );
}

/// R7. Space is checked before anything is read and again while the upload stages, and the
/// upload is bounded with or without a declared length. Nothing of a refused upload is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_checks_space_first_and_while_staging() {
    let mut w = World::new().await;
    let run = w.backup(false).await;
    let tar = w.kept_tar(&run);
    assert!(
        tar.len() as u64 > 4 * TEST_LIMITS.space_check_every_bytes,
        "the bundle spans several space checks"
    );
    let sealed = seal(&tar, PASSWORD);
    let live = w.live();

    w.disk.set(1000, None, false);
    let sent = w.send(&Post::upload(PASSWORD, sealed.clone())).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_disk_space",
        &live,
        "too little space before reading",
    );
    assert_eq!(sent.body["params"]["free_bytes"], 1000, "{}", sent.body);
    assert!(
        sent.body["params"]["needed_bytes"]
            .as_u64()
            .is_some_and(|needed| needed > 1000),
        "{}",
        sent.body
    );
    assert!(!sent.read, "nothing is read");

    w.disk
        .set(1024 * GIB, Some(TEST_LIMITS.free_margin_bytes - 1), false);
    let sent = w.send(&Post::upload(PASSWORD, sealed.clone())).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_disk_space",
        &live,
        "the free space drops under the margin midway",
    );

    let max = sealed.len() as u64 / 2;
    w.serve(&Setup {
        limits: RestoreLimits {
            max_upload_bytes: max,
            ..TEST_LIMITS
        },
        ..Setup::default()
    });
    w.disk.set(1024 * GIB, None, false);
    let sent = w
        .send(&Post {
            declared: Some(4 * sealed.len() as u64),
            ..Post::upload(PASSWORD, sealed.clone())
        })
        .await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::PAYLOAD_TOO_LARGE,
        "bundle_too_large",
        &live,
        "a declared length over the cap",
    );
    assert_eq!(sent.body["params"]["max_bytes"], max, "{}", sent.body);
    assert!(!sent.read, "nothing is read");
    let sent = w
        .send(&Post {
            chunked: Some(16 * 1024),
            ..Post::upload(PASSWORD, sealed.clone())
        })
        .await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::PAYLOAD_TOO_LARGE,
        "bundle_too_large",
        &live,
        "a chunked upload that crosses the cap",
    );
    assert_eq!(sent.body["params"]["max_bytes"], max, "{}", sent.body);

    w.serve(&Setup::default());
    w.disk.set(
        TEST_LIMITS.free_margin_bytes + tar.len() as u64 / 2,
        None,
        true,
    );
    let sent = w
        .send(&Post {
            chunked: Some(16 * 1024),
            ..Post::upload(PASSWORD, sealed)
        })
        .await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_disk_space",
        &live,
        "a chunked upload that crosses the margin",
    );
}

/// R8. One restore at a time, none after one is pending, and a stop or a client that leaves
/// never leaves a half staged restore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_restore_at_a_time_and_stop_cleans() {
    let hold = Hold::at(RestoreStep::AfterStage);
    let setup = || Setup {
        hold: Some(hold.clone()),
        ..Setup::default()
    };

    let mut w = World::with(&setup()).await;
    let id = w.backup(false).await["id"].as_i64().unwrap();
    let reached = hold.arm();
    let router = w.router.clone();
    let mut first = tokio::spawn(async move {
        let (request, _) = Post::kept(id).request();
        answer(router, request).await
    });
    let release = held(reached, &mut first).await;
    let second = w.send(&Post::kept(id)).await;
    assert_eq!(
        (second.status, second.body["code"].as_str()),
        (StatusCode::CONFLICT, Some("restore_in_progress")),
        "{}",
        second.body
    );
    release.send(()).unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(w.restart_requested());
    let third = w.send(&Post::kept(id)).await;
    assert_eq!(
        (third.status, third.body["code"].as_str()),
        (StatusCode::CONFLICT, Some("restart_pending")),
        "{}",
        third.body
    );

    let mut w = World::with(&setup()).await;
    let id = w.backup(false).await["id"].as_i64().unwrap();
    let live = w.live();
    let reached = hold.arm();
    let router = w.router.clone();
    let mut stopped = tokio::spawn(async move {
        let (request, _) = Post::kept(id).request();
        answer(router, request).await
    });
    let release = held(reached, &mut stopped).await;
    let restores = w.restores.clone();
    let mut stopping = Box::pin(async move { restores.stop().await });
    let stopped_at_once = tokio::select! {
        biased;
        () = &mut stopping => true,
        () = std::future::ready(()) => false,
    };
    let _ = release.send(());
    if !stopped_at_once {
        stopping.await;
    }
    assert!(w.staging().is_empty(), "stop removes the staging");
    assert!(!w.pending(), "a stopped restore writes no pending.json");
    assert!(!w.restart_requested(), "and asks no restart");
    assert!(w.live() == live);
    let (status, body) = stopped.await.unwrap();
    assert_ne!(status, StatusCode::ACCEPTED, "{body}");

    let mut w = World::with(&setup()).await;
    let id = w.backup(false).await["id"].as_i64().unwrap();
    let reached = hold.arm();
    let router = w.router.clone();
    let mut leaving = tokio::spawn(async move {
        let (request, _) = Post::kept(id).request();
        answer(router, request).await
    });
    let release = held(reached, &mut leaving).await;
    leaving.abort();
    assert!(leaving.await.is_err(), "the client left");
    let _ = release.send(());
    w.restores.settled().await;
    assert!(w.pending(), "the restore the client left still finishes");
    assert!(w.restart_requested());
    assert_eq!(
        w.scalar(
            "SELECT COUNT(*) FROM audit_events WHERE kind = 'platform.restore.request'".into()
        )
        .await,
        1,
        "its audit row is written"
    );
}

/// Where a staged restore comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Kept,
    Upload,
}

/// The files of one side of a restore.
struct Side {
    key: Vec<u8>,
    secrets: Vec<u8>,
    rows: Vec<String>,
    gcs_id: String,
}

/// A GCS that stopped with a restore pending, as the next start finds it. `template` holds a
/// copy of `var` taken then, so each crash case starts from the same files.
struct Staged {
    _dir: TempDir,
    var: PathBuf,
    template: PathBuf,
    restore_id: String,
    accepted: Value,
    run: Value,
    run_file: Vec<u8>,
    backup: Side,
    live: Side,
    /// Every live file the apply replaces, by name, as it was when the process stopped.
    live_files: BTreeMap<String, Vec<u8>>,
    live_config: Vec<u8>,
    staged: BTreeMap<String, Vec<u8>>,
}

impl Staged {
    /// The backup holds sortie files `same`, `other`, `added` and `late`, an approved model M,
    /// floors S = T1 and beacon 7 = B1. After the backup the live GCS revokes M, raises S to T2
    /// and beacon 7 to B2, learns stream U, rewrites `other`, drops `added` and `late`, holds a
    /// newer sortie and changes a secret. The restore is accepted. Then the process stops,
    /// `late` is written again, the key is replaced, and a vehicle is left in the live WAL.
    async fn new(source: Source) -> Staged {
        let mut w = World::new().await;
        w.floors(&[(STREAM_S, T1)], &[(7, B1)]).await;
        w.hold_sortie(
            SORTIE,
            &[
                ("same.bin", SAME),
                ("other.bin", OTHER_BACKUP),
                ("added.bin", ADDED),
                ("late.bin", LATE_BACKUP),
            ],
        )
        .await;
        let run = w.backup(true).await;
        let run_file = w.kept_tar(&run);
        let backup = Side {
            key: fs::read(w.var.join("gcs-identity.key")).unwrap(),
            secrets: fs::read(w.var.join("gcs-secrets.json")).unwrap(),
            rows: db_rows_live(&w).await,
            gcs_id: w.gcs_id.clone(),
        };

        let model = model_sha();
        w.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO model_revocations (sha256, revoked_by, revoked_at, reason)
                     VALUES (?1, 'user:admin', 5, 'false positives')",
                    [&model],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        w.floors(&[(STREAM_S, T2), (STREAM_U, TU)], &[(7, B2)])
            .await;
        fs::write(sortie_file(&w.var, SORTIE, "other.bin"), OTHER_LIVE).unwrap();
        fs::remove_file(sortie_file(&w.var, SORTIE, "added.bin")).unwrap();
        fs::remove_file(sortie_file(&w.var, SORTIE, "late.bin")).unwrap();
        let newer = sortie_file(&w.var, NEWER_SORTIE, "n.bin");
        fs::create_dir_all(newer.parent().unwrap()).unwrap();
        fs::write(&newer, NEWER).unwrap();
        set_secret(&w.var, "changed after the backup").await;
        fs::write(w.var.join("gcs-config.json"), LIVE_CONFIG).unwrap();

        let post = match source {
            Source::Kept => Post::kept(run["id"].as_i64().unwrap()),
            Source::Upload => Post::upload(PASSWORD, seal(&run_file, PASSWORD)),
        };
        let accepted = w.accepted(&post).await;
        let restore_id = accepted["restore_id"].as_str().unwrap().to_owned();
        assert!(!restore_id.is_empty(), "{accepted}");
        assert!(w.restart_requested());
        let (dir, var) = w.shut_down().await;

        fs::write(sortie_file(&var, SORTIE, "late.bin"), LATE_LIVE).unwrap();
        fs::remove_file(var.join("gcs-identity.key")).unwrap();
        let (fresh, origin) = GcsIdentity::load_or_create(&var.join("gcs-identity.key")).unwrap();
        assert!(matches!(origin, KeyOrigin::Created));
        leave_in_wal(
            &var,
            "INSERT INTO registry_vehicles
                 (sysid, name, color, visible, notes, registered_at, updated_at)
                 VALUES (9, 'late', 'red', 1, '', 0, 0);",
        );
        let live = Side {
            key: fs::read(var.join("gcs-identity.key")).unwrap(),
            secrets: fs::read(var.join("gcs-secrets.json")).unwrap(),
            rows: db_rows(&var),
            gcs_id: fresh.gcs_id().to_owned(),
        };
        assert!(
            live.rows.contains(&"vehicle:9:late".to_owned()),
            "{:?}",
            live.rows
        );
        assert!(!backup.rows.contains(&"vehicle:9:late".to_owned()));
        assert_ne!(live.gcs_id, backup.gcs_id);
        let mut live_files = BTreeMap::new();
        for name in [
            "gcs.db",
            "gcs.db-wal",
            "gcs.db-shm",
            "gcs-identity.key",
            "gcs-secrets.json",
            ops_records::cache::CACHE_FILE,
        ] {
            live_files.insert(name.to_owned(), fs::read(var.join(name)).unwrap());
        }
        let staged = tree(&var.join("restore").join(format!("staged-{restore_id}")));
        assert!(
            !staged.is_empty(),
            "the staged copy waits for the next start"
        );
        let template = dir.path().join("template");
        copy_tree(&var, &template);
        Staged {
            live_config: LIVE_CONFIG.to_vec(),
            _dir: dir,
            var,
            template,
            restore_id,
            accepted,
            run,
            run_file,
            backup,
            live,
            live_files,
            staged,
        }
    }

    /// `var` as the stopped process left it.
    fn reset(&self) {
        fs::remove_dir_all(&self.var).unwrap();
        copy_tree(&self.template, &self.var);
    }

    fn restore_dir(&self) -> PathBuf {
        self.var.join("restore")
    }

    fn previous(&self) -> PathBuf {
        self.restore_dir()
            .join(format!("previous-{}", self.restore_id))
    }

    fn last(&self) -> Value {
        serde_json::from_slice(&fs::read(self.restore_dir().join("last.json")).unwrap()).unwrap()
    }

    fn parts(&self, hook: Option<ApplyHook>, fault: Option<ApplyFault>) -> ApplyParts {
        ApplyParts {
            var: self.var.clone(),
            migrations: PRODUCT_MIGRATIONS,
            hook,
            fault,
        }
    }

    async fn apply(&self, fault: Option<ApplyFault>) -> ApplyOutcome {
        apply(self.parts(None, fault)).await.unwrap()
    }

    fn sortie(&self, sortie: &str, path: &str) -> Option<Vec<u8>> {
        fs::read(sortie_file(&self.var, sortie, path)).ok()
    }

    /// R9's end state.
    fn assert_applied(&self) {
        let restore = self.restore_dir();
        assert!(
            !restore.join("pending.json").exists(),
            "pending.json is gone"
        );
        assert!(
            !restore.join(format!("staged-{}", self.restore_id)).exists(),
            "the staging is gone"
        );
        let last = self.last();
        assert_eq!(last["outcome"], "applied", "{last}");
        assert_eq!(last["restore_id"], self.restore_id.as_str(), "{last}");

        let previous = self.previous();
        for name in [
            "gcs-identity.key",
            "gcs-secrets.json",
            ops_records::cache::CACHE_FILE,
        ] {
            assert_eq!(
                fs::read(previous.join(name)).ok().as_ref(),
                self.live_files.get(name),
                "the live {name} is kept in previous-<id>/"
            );
        }
        assert_eq!(
            db_rows(&previous),
            self.live.rows,
            "the live DB set is kept, its WAL with it"
        );
        assert_eq!(
            fs::read(self.var.join("gcs-identity.key")).unwrap(),
            self.backup.key
        );
        assert_eq!(
            fs::read(self.var.join("gcs-secrets.json")).unwrap(),
            self.backup.secrets
        );
        assert!(
            !self.var.join(ops_records::cache::CACHE_FILE).exists(),
            "the sortie cache is rebuilt from the restored index"
        );
        assert_eq!(
            fs::read(self.var.join("gcs-config.json")).unwrap(),
            self.live_config,
            "this PC's config stays"
        );
        assert_eq!(
            db_rows(&self.var),
            self.backup.rows,
            "the restored DB, and nothing of the live WAL"
        );
        assert_eq!(db_integrity(&self.var), "ok");
        assert_eq!(
            db_scalar(
                &self.var,
                "SELECT COUNT(*) FROM audit_events
                 WHERE kind = 'platform.restore.applied' AND actor = 'user:admin'"
            ),
            1,
            "one applied audit row with the actor"
        );
        assert_eq!(
            db_scalar(
                &self.var,
                &format!(
                    "SELECT COUNT(*) FROM model_revocations WHERE sha256 = '{}'",
                    model_sha()
                )
            ),
            1,
            "a model revoked before the restart stays revoked"
        );
        let (identity, origin) =
            GcsIdentity::load_or_create(&self.var.join("gcs-identity.key")).unwrap();
        assert!(matches!(origin, KeyOrigin::Loaded));
        assert_eq!(identity.gcs_id(), self.backup.gcs_id);

        assert_eq!(self.sortie(SORTIE, "added.bin").as_deref(), Some(ADDED));
        assert_eq!(self.sortie(SORTIE, "same.bin").as_deref(), Some(SAME));
        assert_eq!(
            self.sortie(SORTIE, "other.bin").as_deref(),
            Some(OTHER_LIVE),
            "a conflicting file is left as it is"
        );
        assert_eq!(
            self.sortie(SORTIE, "late.bin").as_deref(),
            Some(LATE_LIVE),
            "a file written after staging is left as it is"
        );
        assert_eq!(self.sortie(NEWER_SORTIE, "n.bin").as_deref(), Some(NEWER));
        assert!(
            self.var
                .join(ops_records::index::ARCHIVE_DIR)
                .join(ops_records::index::RESTORED_MARKER)
                .exists(),
            ".restored is written"
        );
        assert!(
            !self.var.join("gcs.pid").exists(),
            "no pid file of a trial store or of the verify is left in var/"
        );
    }

    /// R11's end state: the previous set is live again and the restore says why.
    fn assert_rolled_back(&self, step: Option<&str>) {
        let restore = self.restore_dir();
        assert!(
            !restore.join("pending.json").exists(),
            "pending.json is gone"
        );
        assert!(
            !restore.join(format!("staged-{}", self.restore_id)).exists(),
            "the staging is gone"
        );
        assert!(
            !restore.join(format!("failed-{}", self.restore_id)).exists(),
            "the failed set is gone"
        );
        let last = self.last();
        assert_eq!(last["outcome"], "rolled_back", "{last}");
        assert_eq!(last["restore_id"], self.restore_id.as_str(), "{last}");
        assert!(
            last["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "{last}"
        );
        match step {
            Some(step) => assert_eq!(last["step"], step, "{last}"),
            None => assert!(
                last["step"].as_str().is_some_and(|step| !step.is_empty()),
                "{last}"
            ),
        }
        for name in [
            "gcs-identity.key",
            "gcs-secrets.json",
            ops_records::cache::CACHE_FILE,
        ] {
            assert_eq!(
                fs::read(self.var.join(name)).ok().as_ref(),
                self.live_files.get(name),
                "the live {name} is back"
            );
        }
        assert_eq!(
            fs::read(self.var.join("gcs-config.json")).unwrap(),
            self.live_config
        );
        assert_eq!(
            db_integrity(&self.var),
            "ok",
            "the previous DB opens with no foreign WAL"
        );
        assert_eq!(
            db_rows(&self.var),
            self.live.rows,
            "the previous DB, its WAL included"
        );
        assert_eq!(
            db_scalar(
                &self.var,
                "SELECT COUNT(*) FROM audit_events WHERE kind = 'platform.restore.rolled_back'"
            ),
            1,
            "one rolled-back audit row"
        );
        assert_eq!(
            db_scalar(
                &self.var,
                "SELECT COUNT(*) FROM audit_events WHERE kind = 'platform.restore.applied'"
            ),
            0
        );
        assert_eq!(
            self.sortie(SORTIE, "added.bin"),
            None,
            "a file the apply added is removed"
        );
        assert_eq!(
            self.sortie(SORTIE, "late.bin").as_deref(),
            Some(LATE_LIVE),
            "a file written after staging survives the rollback"
        );
        assert_eq!(self.sortie(SORTIE, "same.bin").as_deref(), Some(SAME));
        assert_eq!(
            self.sortie(SORTIE, "other.bin").as_deref(),
            Some(OTHER_LIVE)
        );
        assert_eq!(self.sortie(NEWER_SORTIE, "n.bin").as_deref(), Some(NEWER));
        assert!(
            !self
                .var
                .join(ops_records::index::ARCHIVE_DIR)
                .join(ops_records::index::RESTORED_MARKER)
                .exists(),
            ".restored, which the apply added, is removed"
        );
    }

    /// I2 at a crash: every live file is in `var/` or `previous-<id>/`, never neither. With
    /// `staged_too`, every staged file is still staged or already in `var/`.
    fn assert_nothing_lost(&self, case: &str, staged_too: bool) {
        let previous = self.previous();
        let in_either = |name: &str, bytes: &Vec<u8>| {
            fs::read(self.var.join(name)).ok().as_ref() == Some(bytes)
                || fs::read(previous.join(name)).ok().as_ref() == Some(bytes)
        };
        for name in [
            "gcs-identity.key",
            "gcs-secrets.json",
            ops_records::cache::CACHE_FILE,
        ] {
            assert!(
                in_either(name, &self.live_files[name]),
                "{case}: the live {name} is in var/ or previous-<id>/"
            );
        }
        let db_set_files = ["gcs.db", "gcs.db-wal", "gcs.db-shm"]
            .iter()
            .all(|name| in_either(name, &self.live_files[*name]));
        assert!(
            db_set_files
                || db_rows(&previous) == self.live.rows
                || db_rows(&self.var) == self.live.rows,
            "{case}: the live DB set is whole in var/ or previous-<id>/"
        );
        if staged_too {
            let staged_now = tree(
                &self
                    .restore_dir()
                    .join(format!("staged-{}", self.restore_id)),
            );
            let var_now: BTreeSet<String> = tree(&self.var)
                .into_iter()
                .filter(|(path, _)| !path.starts_with("restore/"))
                .map(|(_, bytes)| sha_hex(&bytes))
                .chain(staged_now.values().map(|bytes| sha_hex(bytes)))
                .collect();
            for (path, bytes) in &self.staged {
                assert!(
                    var_now.contains(&sha_hex(bytes)),
                    "{case}: staged {path} is still staged or in var/"
                );
            }
        }
    }
}

async fn db_rows_live(w: &World) -> Vec<String> {
    w.store
        .read(|conn| {
            let mut rows = Vec::new();
            for sql in [
                "SELECT 'user:' || username FROM users ORDER BY username",
                "SELECT 'vehicle:' || sysid || ':' || name FROM registry_vehicles ORDER BY sysid",
            ] {
                let mut statement = conn.prepare(sql)?;
                let found = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.extend(found);
            }
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
}

enum Ran {
    /// The apply was dropped inside the hook, as a process that dies there.
    Crashed,
    Finished(Result<ApplyOutcome, ApplyError>),
}

/// Runs the apply and drops it when it reaches `step`.
async fn apply_until(parts: impl FnOnce(ApplyHook) -> ApplyParts, step: ApplyStep) -> Ran {
    let (reached_tx, reached) = oneshot::channel::<()>();
    let reached_tx = Mutex::new(Some(reached_tx));
    let hook: ApplyHook = Arc::new(move |at| {
        if at == step
            && let Some(reached) = reached_tx.lock().unwrap().take()
        {
            let _ = reached.send(());
            return Box::pin(std::future::pending());
        }
        Box::pin(std::future::ready(()))
    });
    let applying = apply(parts(hook));
    tokio::select! {
        biased;
        Ok(()) = reached => Ran::Crashed,
        outcome = applying => Ran::Finished(outcome),
    }
}

/// Waits until no thread of a dropped apply still holds a store lock: `var/gcs.lock`, or the
/// previous set's while the verify read it. A lock file that does not exist is free.
async fn wait_locks_free(s: &Staged) {
    for lock in [s.var.join("gcs.lock"), s.previous().join("gcs.lock")] {
        loop {
            let file = match fs::OpenOptions::new().write(true).open(&lock) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => panic!("{}: {error}", lock.display()),
            };
            match file.try_lock() {
                Ok(()) => {
                    file.unlock().unwrap();
                    break;
                }
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => panic!("{}: {error}", lock.display()),
            }
            drop(file);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Crashes the apply at `step(n)` for n = 0, 1, ... and applies again each time, until an apply
/// never reaches `step(n)`. Checks `at_crash` at each crash and `converged` after each run.
/// Returns how many crash points there were.
async fn crash_at_every(
    s: &Staged,
    step: fn(u32) -> ApplyStep,
    fault: Option<ApplyFault>,
    at_crash: impl Fn(&Staged, &str),
    converged: impl Fn(&Staged),
) -> u32 {
    let mut n = 0;
    loop {
        s.reset();
        match apply_until(|hook| s.parts(Some(hook), fault), step(n)).await {
            Ran::Finished(outcome) => {
                outcome.unwrap();
                converged(s);
                return n;
            }
            Ran::Crashed => {
                wait_locks_free(s).await;
                at_crash(s, &format!("crash at {:?}", step(n)));
                s.apply(fault).await;
                converged(s);
            }
        }
        n += 1;
        assert!(n < 1000, "the hook's step numbers end");
    }
}

/// R9. The next start swaps the staged set in before anything opens `var/`, keeps the live set,
/// adds only missing sortie files, and carries forward a revocation made after the backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_swaps_before_anything_opens() {
    let s = Staged::new(Source::Kept).await;
    assert_eq!(s.accepted["source"], "kept", "{}", s.accepted);
    assert_eq!(s.accepted["run_id"], s.run["id"], "{}", s.accepted);
    assert_eq!(s.accepted["gcs_id"], s.backup.gcs_id.as_str());
    assert_eq!(s.accepted["includes_sortie_archives"], true);
    assert_eq!(
        s.accepted["sortie_files"],
        json!({ "add": 2, "present": 1, "conflict": 1, "missing": 0 }),
        "added and late are absent at staging, same is equal, other differs"
    );
    let outcome = s.apply(None).await;
    assert_eq!(
        outcome,
        ApplyOutcome::Applied {
            restore_id: s.restore_id.clone()
        }
    );
    s.assert_applied();
}

/// R10. A crash anywhere in the swap or the verify, or another instance taking the lock, ends
/// in the same applied state once a start applies again, and never loses a file meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_converges_after_a_crash() {
    let s = Staged::new(Source::Kept).await;

    let other = Store::open(&s.var.join("gcs.db")).unwrap();
    let pending = fs::read(s.restore_dir().join("pending.json")).unwrap();
    let held = apply(s.parts(None, None)).await;
    assert!(matches!(held, Err(ApplyError::AlreadyRunning)), "{held:?}");
    assert_eq!(
        fs::read(s.restore_dir().join("pending.json")).unwrap(),
        pending,
        "nothing moves while another process holds the lock"
    );
    assert!(!s.previous().exists());
    assert_eq!(
        tree(&s.restore_dir().join(format!("staged-{}", s.restore_id))),
        s.staged
    );
    for name in ["gcs-identity.key", "gcs-secrets.json"] {
        assert_eq!(&fs::read(s.var.join(name)).unwrap(), &s.live_files[name]);
    }
    other.close().await.unwrap();

    s.reset();
    let taken: Arc<Mutex<Option<Store>>> = Arc::new(Mutex::new(None));
    let taker = Arc::clone(&taken);
    let var = s.var.clone();
    let hook: ApplyHook = Arc::new(move |at| {
        if at == ApplyStep::BetweenLocks {
            let mut taken = taker.lock().unwrap();
            if taken.is_none() {
                *taken = Some(Store::open(&var.join("gcs.db")).unwrap());
            }
        }
        Box::pin(std::future::ready(()))
    });
    let raced = apply(s.parts(Some(hook), None)).await;
    assert!(
        matches!(raced, Err(ApplyError::AlreadyRunning)),
        "the apply that loses the lock between its phases stops: {raced:?}"
    );
    let winner = taken
        .lock()
        .unwrap()
        .take()
        .expect("BetweenLocks is reached");
    winner.close().await.unwrap();
    s.apply(None).await;
    s.assert_applied();

    let moves = crash_at_every(
        &s,
        ApplyStep::AfterMove,
        None,
        |s, case| s.assert_nothing_lost(case, true),
        Staged::assert_applied,
    )
    .await;
    assert!(moves > 0, "the swap moves files");
    let verify_steps = crash_at_every(
        &s,
        ApplyStep::AfterVerifyStep,
        None,
        |s, case| s.assert_nothing_lost(case, false),
        Staged::assert_applied,
    )
    .await;
    assert!(verify_steps > 0, "the verify has steps");
}

/// R11. A restored set that fails its verify returns to the previous set, also across a crash
/// in the rollback, and the rollback removes only what the apply added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_apply_returns_to_the_previous_set() {
    let s = Staged::new(Source::Kept).await;
    let fault = Some(ApplyFault::AfterRestoredWrite);

    let outcome = s.apply(fault).await;
    assert_eq!(
        outcome,
        ApplyOutcome::RolledBack {
            restore_id: s.restore_id.clone()
        }
    );
    s.assert_rolled_back(None);

    let rollback_steps = crash_at_every(
        &s,
        ApplyStep::AfterRollbackStep,
        fault,
        |s, case| s.assert_nothing_lost(case, false),
        |s| s.assert_rolled_back(None),
    )
    .await;
    assert!(rollback_steps > 0, "the rollback has steps");

    s.reset();
    fs::remove_dir_all(s.restore_dir().join(format!("staged-{}", s.restore_id))).unwrap();
    let unmoved = |tree: BTreeMap<String, Vec<u8>>| -> BTreeMap<String, Vec<u8>> {
        tree.into_iter()
            .filter(|(path, _)| {
                !path.starts_with("restore/")
                    && !matches!(
                        path.as_str(),
                        "gcs.db" | "gcs.db-wal" | "gcs.db-shm" | "gcs.lock" | "gcs.pid"
                    )
            })
            .collect()
    };
    let before = unmoved(tree(&s.var));
    s.apply(None).await;
    let last = s.last();
    assert_eq!(last["outcome"], "rolled_back", "{last}");
    assert_eq!(last["error"], "staged_missing", "{last}");
    assert!(!s.restore_dir().join("pending.json").exists());
    assert!(
        unmoved(tree(&s.var)) == before,
        "nothing moves when the staging is gone"
    );
    assert_eq!(db_rows(&s.var), s.live.rows, "the live DB stays live");
}

/// R12. A restored DB keeps its own source backup: a kept source stays `done` and on disk; an
/// uploaded export of a run here leaves that run's file alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_db_keeps_its_source_backup() {
    for source in [Source::Kept, Source::Upload] {
        let s = Staged::new(source).await;
        let id = s.run["id"].as_i64().unwrap();
        let file = s
            .var
            .join("backups")
            .join(s.run["file_name"].as_str().unwrap());
        s.apply(None).await;
        let store = Store::open(&s.var.join("gcs.db")).unwrap();
        let vehicles = Arc::new(Vehicles::new());
        let backups = Backups::open(BackupParts {
            store: store.clone(),
            settings: Settings::new(store.clone()),
            var: s.var.clone(),
            guard: ArmedGuard::new(
                Arc::clone(&vehicles) as Arc<dyn VehicleStates>,
                Arc::new(FixedClock(vehicles.now)),
            ),
            disk_space: Disk::new(&s.var).port(),
            wall_ms: Arc::new(real_now_ms),
            step: None,
        })
        .await
        .unwrap();
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Sessions)))
            .nest(PLATFORM_API, backup::routes(backups.clone()))
            .into_parts();
        let request = Request::builder()
            .method("GET")
            .uri(format!("{PLATFORM_API}/backups"))
            .header(header::HOST, "localhost")
            .header(ROLE, "admin")
            .body(Body::empty())
            .unwrap();
        let (status, listed) = answer(router, request).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let row = listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["id"] == id)
            .cloned();
        match source {
            Source::Kept => {
                let row = row.unwrap_or_else(|| panic!("run {id} is listed: {listed}"));
                for field in ["outcome", "file_name", "sha256", "bytes", "snapshot_at_ms"] {
                    assert_eq!(row[field], s.run[field], "{field}: {row}");
                }
                assert_eq!(row["file_missing"], false, "{row}");
                assert!(
                    listed["kept"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|kept| kept["id"] == id),
                    "run {id} is a kept backup: {listed}"
                );
            }
            Source::Upload => {
                assert!(
                    row.is_none(),
                    "an uploaded export brings no run row: {listed}"
                );
            }
        }
        assert_eq!(
            fs::read(&file).unwrap(),
            s.run_file,
            "the source backup's file stays"
        );
        backups.stop().await;
        store.close().await.unwrap();
    }
}

/// R13. A start with no pending restore removes a staging folder left by a stopped process,
/// and moves nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_staging_is_removed_at_start() {
    let dir = TempDir::new().unwrap();
    let var = dir.path().join("var");
    let restore = var.join("restore");
    fs::create_dir_all(restore.join("staged-abc/sorties")).unwrap();
    fs::write(restore.join("staged-abc/gcs.db"), b"half a database").unwrap();
    fs::write(restore.join("staged-abc/sorties/x.bin"), b"x").unwrap();
    fs::create_dir_all(restore.join("previous-old")).unwrap();
    fs::write(restore.join("previous-old/gcs.db"), b"kept").unwrap();
    fs::write(
        restore.join("last.json"),
        br#"{"restore_id":"old","outcome":"applied"}"#,
    )
    .unwrap();
    fs::write(var.join("gcs.db"), b"live").unwrap();
    fs::write(var.join("gcs-identity.key"), b"key").unwrap();
    let before: BTreeMap<String, Vec<u8>> = tree(&var)
        .into_iter()
        .filter(|(path, _)| !path.starts_with("restore/staged-"))
        .collect();

    let outcome = apply_pending(&var, PRODUCT_MIGRATIONS).await.unwrap();
    assert_eq!(outcome, ApplyOutcome::NothingPending);
    assert!(
        !restore.join("staged-abc").exists(),
        "the stale staging is removed"
    );
    let after: BTreeMap<String, Vec<u8>> = tree(&var)
        .into_iter()
        .filter(|(path, _)| path.as_str() != "gcs.lock")
        .collect();
    assert_eq!(after, before, "nothing else moves");
}

/// R15. Staged, kept and failed sets hold key material: their folders are 0700 and their files
/// 0600.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_key_material_stays_private() {
    use std::os::unix::fs::PermissionsExt as _;

    fn assert_private(dir: &Path, case: &str) {
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir), 0o700, "{case}: {}", dir.display());
        for entry in walkdir(dir) {
            let expected = if entry.is_dir() { 0o700 } else { 0o600 };
            assert_eq!(mode(&entry), expected, "{case}: {}", entry.display());
        }
    }

    fn walkdir(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walkdir(&path));
            }
            out.push(path);
        }
        out
    }

    let s = Staged::new(Source::Kept).await;
    assert_private(
        &s.restore_dir().join(format!("staged-{}", s.restore_id)),
        "staged",
    );
    s.apply(None).await;
    assert_private(&s.previous(), "previous");

    s.reset();
    let failed = s.restore_dir().join(format!("failed-{}", s.restore_id));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let checks = Arc::clone(&seen);
    let hook: ApplyHook = Arc::new(move |at| {
        if matches!(at, ApplyStep::AfterRollbackStep(_)) && failed.exists() {
            assert_private(&failed, "failed");
            checks.lock().unwrap().push(at);
        }
        Box::pin(std::future::ready(()))
    });
    apply(s.parts(Some(hook), Some(ApplyFault::AfterRestoredWrite)))
        .await
        .unwrap();
    assert!(
        !seen.lock().unwrap().is_empty(),
        "the failed set existed during the rollback"
    );
}

/// R16. Only a kept backup restores by id: a run that is unknown, still running, failed or
/// pruned is not one, a missing file is said so, and a file that is not the run's is corrupt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_kept_backups_restore() {
    let mut w = World::new().await;
    let gone = w.backup(false).await;
    let altered = w.backup(false).await;
    w.execute(format!(
        "INSERT INTO backup_runs (id, trigger, actor, started_at_ms, outcome,
             includes_sortie_archives)
         VALUES (101, 'person', 'user:admin', 1, 'running', 0);
         INSERT INTO backup_runs (id, trigger, actor, started_at_ms, finished_at_ms, outcome,
             error, includes_sortie_archives)
         VALUES (102, 'person', 'user:admin', 1, 2, 'failed', 'copy_failed', 0);
         INSERT INTO backup_runs (id, trigger, actor, started_at_ms, snapshot_at_ms,
             finished_at_ms, outcome, file_name, bytes, sha256, includes_sortie_archives,
             pruned_at_ms)
         VALUES (103, 'person', 'user:admin', 1, 1, 2, 'done', 'pruned.tar', 10, '{}', 0, 3);",
        "c".repeat(64)
    ))
    .await;
    fs::remove_file(w.kept_file(&gone)).unwrap();
    let mut bytes = w.kept_tar(&altered);
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    fs::write(w.kept_file(&altered), bytes).unwrap();
    let live = w.live();

    for id in [999, 101, 102, 103] {
        let sent = w.send(&Post::kept(id)).await;
        w.assert_refused_cleanly(
            &sent,
            StatusCode::NOT_FOUND,
            "unknown_backup",
            &live,
            &format!("run {id}"),
        );
    }
    let sent = w.send(&Post::kept(gone["id"].as_i64().unwrap())).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::NOT_FOUND,
        "backup_file_missing",
        &live,
        "a kept run whose file is gone",
    );
    let sent = w.send(&Post::kept(altered["id"].as_i64().unwrap())).await;
    w.assert_refused_cleanly(
        &sent,
        StatusCode::UNPROCESSABLE_ENTITY,
        "backup_corrupt",
        &live,
        "a kept file whose sha256 is not the run's",
    );
}

/// R17. A restore never lowers a replay floor (A-16): each restored floor becomes the higher of
/// the two, and a stream only the previous DB knows is kept. Floors that cannot be read roll
/// the restore back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_never_lowers_replay_floors() {
    let s = Staged::new(Source::Kept).await;
    s.apply(None).await;
    s.assert_applied();
    let store = Store::open(&s.var.join("gcs.db")).unwrap();
    let Ok(floors) = ops_link::LinkStore::new(store.clone())
        .load_signing_floors()
        .await
    else {
        panic!("the restored floors are readable");
    };
    store.close().await.unwrap();
    assert_eq!(
        floors.streams.get(&STREAM_S),
        Some(&T2),
        "a frame on S with T1 < t <= T2 stays a replay"
    );
    assert_eq!(
        floors.streams.get(&STREAM_U),
        Some(&TU),
        "a stream only the previous DB knew is kept"
    );
    assert_eq!(
        floors.beacons.get(&Sysid::new(7).unwrap()),
        Some(&B2),
        "the beacon floor is not lowered"
    );

    s.reset();
    let outcome = s.apply(Some(ApplyFault::PreviousFloorsUnreadable)).await;
    assert_eq!(
        outcome,
        ApplyOutcome::RolledBack {
            restore_id: s.restore_id.clone()
        }
    );
    s.assert_rolled_back(Some("carry_floors"));
}
