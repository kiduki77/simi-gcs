//! G8-01 frozen acceptance tests: design rows B1 to B16, on an in-process router. The wall clock,
//! the free space, the vehicles and a step hook are injected, which the real binary cannot take.
//! The guard's clock is fixed, so a fresh sample stays fresh however slow the machine is. Runs are
//! awaited through `Backups::settled`, and every interleaving goes through the step hook. No
//! assertion depends on how fast the machine is.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use ops_api::{
    Armed, ArmedBasis, Availabilities, Availability, Clock, FleetSnapshot, Fresh, IdentityState,
    LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, VehicleOrigin, VehicleSnapshot,
    VehicleStates,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use simi_http::{Api, ApiContext, Authenticator};
use simi_identity::{GcsIdentity, KeyOrigin};
use simi_secrets::{Secret, Secrets};
use simi_store::{Durability, rusqlite};
use tempfile::TempDir;
use tokio::sync::{oneshot, watch};
use tower::ServiceExt as _;

use super::*;
use crate::assembly::PLATFORM_API;
use crate::assembly::platform::retention::{
    BackupFacts, DiskSpace, Retention, RetentionParts, Watermarks,
};
use crate::assembly::platform::{first_run, retention, settings};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
const GIB: u64 = 1 << 30;
const RUN_AUDIT: &str = "platform.backup.run";
const SECRET_KEY: &str = "backup.test.secret";
const SECRET_VALUE: &str = "s3cret-that-must-come-back";
const CONFIG: &[u8] = b"{\n  \"listen\": \"127.0.0.1:8443\"\n}\n";
const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "0b6c1d2e-3f40-4a5b-8c6d-7e8f90a1b2c3";
const LATE_SORTIE: &str = "9f8e7d6c-5b4a-4392-8170-6f5e4d3c2b1a";
const STANDALONE_MEMBERS: [&str; 5] = [
    "var/gcs.db",
    "var/gcs-identity.key",
    "var/gcs-secrets.json",
    "var/gcs-config.json",
    "manifest.json",
];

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

    /// A live link and no armed sample.
    fn unknown(&self, id: u8) {
        self.put(id, true, None);
    }

    /// A live link and a disarmed sample too old to trust.
    fn stale(&self, id: u8) {
        self.put(id, true, Some((Armed::Disarmed, self.old)));
    }

    /// A fresh disarmed sample and a lost link.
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

/// Holds the next run that reaches `step` until the test sends or drops the release. Other steps,
/// and the step while not armed, pass at once.
#[derive(Clone)]
struct Hold {
    step: Step,
    armed: Arc<Mutex<Option<oneshot::Sender<Release>>>>,
}

impl Hold {
    fn at(step: Step) -> Hold {
        Hold {
            step,
            armed: Arc::new(Mutex::new(None)),
        }
    }

    fn hook(&self) -> StepHook {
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

    /// The next run to reach the step waits there.
    fn arm(&self) -> oneshot::Receiver<Release> {
        let (reached, receiver) = oneshot::channel();
        *self.armed.lock().unwrap() = Some(reached);
        receiver
    }
}

/// The release of the run held at `step`. Panics when the run ends without reaching it.
async fn held_at(backups: &Backups, step: Step, reached: oneshot::Receiver<Release>) -> Release {
    tokio::select! {
        biased;
        release = reached => release.expect("the hook holds the run"),
        () = backups.settled() => panic!("the run ended before reaching {step:?}"),
    }
}

/// Calls `stop` while the run waits in the hook, then lets the hook return. `stop` may end the
/// run there or once the hook returns; it must resolve either way.
async fn stop_while_held(backups: &Backups, release: Release) {
    let backups = backups.clone();
    let mut stopping = Box::pin(async move { backups.stop().await });
    let stopped_at_once = tokio::select! {
        biased;
        () = &mut stopping => true,
        () = std::future::ready(()) => false,
    };
    let _ = release.send(());
    if !stopped_at_once {
        stopping.await;
    }
}

fn real_now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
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
        MIGRATIONS,
    ]
}

/// What the backups are built from. A restart builds new backups from the same parts.
#[derive(Clone)]
struct Env {
    store: Store,
    var: PathBuf,
    wall: Arc<AtomicI64>,
    free: Arc<AtomicU64>,
    vehicles: Arc<Vehicles>,
    hook: Option<StepHook>,
}

impl Env {
    fn disk_space(&self) -> DiskSpacePort {
        let free = Arc::clone(&self.free);
        Arc::new(move || {
            Ok(DiskSpace {
                free_bytes: free.load(Ordering::SeqCst),
                total_bytes: 4096 * GIB,
            })
        })
    }

    fn wall_ms(&self) -> WallClock {
        let wall = Arc::clone(&self.wall);
        Arc::new(move || wall.load(Ordering::SeqCst))
    }

    async fn serve(&self) -> (Backups, Router) {
        let guard = ArmedGuard::new(
            Arc::clone(&self.vehicles) as Arc<dyn VehicleStates>,
            Arc::new(FixedClock(self.vehicles.now)),
        );
        let backups = Backups::open(BackupParts {
            store: self.store.clone(),
            settings: Settings::new(self.store.clone()),
            var: self.var.clone(),
            guard,
            disk_space: self.disk_space(),
            wall_ms: self.wall_ms(),
            step: self.hook.clone(),
        })
        .await
        .unwrap();
        let retention = Retention::open(RetentionParts {
            store: self.store.clone(),
            settings: Settings::new(self.store.clone()),
            var: self.var.clone(),
            recorder: ops_records::Recorder::spawn(self.store.clone()),
            backup: backups.facts_port(),
            disk_space: self.disk_space(),
            wall_ms: self.wall_ms(),
            between_batches: None,
        })
        .await
        .unwrap();
        let (router, _) = Api::new(ApiContext::new(self.store.clone(), Arc::new(Admin)))
            .nest(PLATFORM_API, routes(backups.clone()))
            .nest(
                PLATFORM_API,
                settings::routes(Settings::new(self.store.clone())),
            )
            .nest(PLATFORM_API, retention::routes(retention))
            .into_parts();
        (backups, router)
    }
}

struct World {
    _dir: TempDir,
    env: Env,
    gcs_id: String,
    backups: Backups,
    router: Router,
}

impl World {
    /// A GCS with an account, a registry vehicle, a secret, an identity and a config, plus files
    /// a backup must leave out: the tokens, the sortie cache and a model artifact. No vehicle.
    async fn new(hook: Option<StepHook>) -> World {
        let dir = TempDir::new().unwrap();
        let var = dir.path().join("var");
        fs::create_dir_all(&var).unwrap();
        let store = Store::open(&var.join("gcs.db")).unwrap();
        store.migrate(&product_migrations()).await.unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&var.join("gcs-identity.key")).unwrap();
        {
            let secrets = Secrets::open(var.join("gcs-secrets.json")).unwrap();
            secrets
                .lock()
                .await
                .set(SECRET_KEY, &Secret::new(SECRET_VALUE.into()), 1)
                .unwrap();
        }
        fs::write(var.join("gcs-config.json"), CONFIG).unwrap();
        fs::write(var.join("install-token"), "a".repeat(64)).unwrap();
        fs::write(var.join("metrics-token"), "b".repeat(64)).unwrap();
        fs::write(var.join(ops_records::cache::CACHE_FILE), b"cache").unwrap();
        let models = var.join(::fleet_models::ARTIFACT_DIR);
        fs::create_dir_all(&models).unwrap();
        fs::write(models.join("model.onnx"), b"model").unwrap();
        store
            .write(Durability::Normal, |tx| {
                tx.execute_batch(
                    "INSERT INTO users (username, password_hash, role, must_change)
                         VALUES ('pilot', 'x', 'operator', 0);
                     INSERT INTO registry_vehicles
                         (sysid, name, color, visible, notes, registered_at, updated_at)
                         VALUES (7, 'alpha', 'blue', 1, '', 0, 0);",
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        let env = Env {
            store,
            var,
            wall: Arc::new(AtomicI64::new(real_now_ms())),
            free: Arc::new(AtomicU64::new(1024 * GIB)),
            vehicles: Arc::new(Vehicles::new()),
            hook,
        };
        let (backups, router) = env.serve().await;
        World {
            _dir: dir,
            env,
            gcs_id: identity.gcs_id().to_owned(),
            backups,
            router,
        }
    }

    /// The next process: new backups over the same store and files, after the old ones stopped.
    async fn reopen(&mut self) {
        let (backups, router) = self.env.serve().await;
        self.backups = backups;
        self.router = router;
    }

    async fn restart(&mut self) {
        self.backups.stop().await;
        self.reopen().await;
    }

    fn vehicles(&self) -> &Vehicles {
        &self.env.vehicles
    }

    fn var(&self) -> &Path {
        &self.env.var
    }

    fn dir(&self) -> PathBuf {
        self.env.var.join("backups")
    }

    fn now(&self) -> i64 {
        self.env.wall.load(Ordering::SeqCst)
    }

    fn advance(&self, ms: i64) {
        self.env.wall.fetch_add(ms, Ordering::SeqCst);
    }

    fn set_free(&self, bytes: u64) {
        self.env.free.store(bytes, Ordering::SeqCst);
    }

    fn facts(&self) -> BackupFacts {
        (self.backups.facts_port())()
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PLATFORM_API}{path}"))
            .header(header::HOST, "localhost");
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        answer(self.router.clone(), request.unwrap()).await
    }

    async fn status(&self) -> Value {
        let (status, body) = self.call("GET", "/backups", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn post(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/backups", Some(&body)).await
    }

    /// `POST /backups`, which must start a run.
    async fn start(&self, body: Value) -> Value {
        let (status, run) = self.post(body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        assert_eq!(run["outcome"], "running", "{run}");
        run
    }

    /// The run with `id` as `GET /backups` lists it.
    async fn run(&self, id: &Value) -> Value {
        let status = self.status().await;
        status["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["id"] == *id))
            .cloned()
            .unwrap_or_else(|| panic!("no run {id} in {status}"))
    }

    /// A person's run, started and awaited.
    async fn backup(&self, body: Value) -> Value {
        let started = self.start(body).await;
        self.backups.settled().await;
        self.run(&started["id"]).await
    }

    /// A scheduled tick, awaited.
    async fn tick(&self) {
        self.backups.tick().await;
        self.backups.settled().await;
    }

    async fn newest_run(&self) -> Value {
        let status = self.status().await;
        status["runs"][0].clone()
    }

    fn file(&self, run: &Value) -> PathBuf {
        let name = run["file_name"]
            .as_str()
            .unwrap_or_else(|| panic!("no file_name in {run}"));
        self.dir().join(name)
    }

    /// Names in `var/backups/`, none when it does not exist.
    fn names(&self) -> BTreeSet<String> {
        match fs::read_dir(self.dir()) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(error) => panic!("var/backups unreadable: {error}"),
        }
    }

    /// Partial files and work folders in `var/backups/`.
    fn leftovers(&self) -> BTreeSet<String> {
        self.names()
            .into_iter()
            .filter(|name| name.ends_with(".partial") || name.starts_with(".work-"))
            .collect()
    }

    /// Finished backup files in `var/backups/` that a run wrote.
    fn backup_files(&self) -> BTreeSet<String> {
        self.names()
            .into_iter()
            .filter(|name| name.starts_with("simi-backup-") && name.ends_with(".tar"))
            .collect()
    }

    /// Saves the backup section with the default retention policy and `schedule`.
    async fn set_schedule(&self, enabled: bool, include_sortie_archives: bool) {
        let (status, saved) = self.call("GET", "/settings/backup", None).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let body = json!({
            "base_version": saved["version"],
            "settings": {
                "section": "backup",
                "doc": {
                    "retention": {
                        "flight_events_days": 365,
                        "audit_events_days": 1095,
                        "disk_low_below_gib": 20,
                    },
                    "schedule": {
                        "enabled": enabled,
                        "include_sortie_archives": include_sortie_archives,
                    },
                },
            },
        });
        let (status, saved) = self.call("PUT", "/settings/backup", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
    }

    async fn execute(&self, sql: String) {
        self.env
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(&sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn insert(&self, sql: &'static str, values: Vec<i64>) -> i64 {
        self.env
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(sql, rusqlite::params_from_iter(values))?;
                Ok::<_, StoreError>(tx.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    async fn scalar(&self, sql: String) -> i64 {
        self.env
            .store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(&sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    async fn event(&self, at_ms: i64) -> i64 {
        self.insert(
            "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json)
             VALUES (?1, 0, NULL, 'events_dropped', '{\"count\":1}')",
            vec![at_ms],
        )
        .await
    }

    async fn message(&self, at_ms: i64) -> i64 {
        self.insert(
            "INSERT INTO message_log (sysid, component, severity, text, at_wall, at_mono)
             VALUES (3, 1, 6, 'x', ?1, 0)",
            vec![at_ms],
        )
        .await
    }

    async fn audit(&self, at_ms: i64) -> i64 {
        self.insert(
            "INSERT INTO audit_events (at, actor, kind, target, params_json, result)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch'), 'user:x',
                 'test.old', '/x', '{}', 'accepted')",
            vec![at_ms],
        )
        .await
    }

    async fn exists(&self, table: &str, id: i64) -> bool {
        self.scalar(format!("SELECT COUNT(*) FROM {table} WHERE id = {id}"))
            .await
            == 1
    }

    async fn accepted_run_audits(&self) -> i64 {
        self.scalar(format!(
            "SELECT COUNT(*) FROM audit_events WHERE kind = '{RUN_AUDIT}' AND result = 'accepted'"
        ))
        .await
    }

    /// A held sortie of `DEVICE`, generation 1, with each `(path, bytes on disk, sha256 the index
    /// names)` written under its generation directory and listed in the index.
    async fn hold_sortie(&self, sortie: &str, files: Vec<(String, Vec<u8>, String)>) {
        let generation = self
            .var()
            .join(ops_records::index::ARCHIVE_DIR)
            .join(DEVICE)
            .join(sortie)
            .join("g1");
        for (path, bytes, _) in &files {
            let file = generation.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        let sortie = sortie.to_owned();
        self.env
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid,
                         armed_at_ms, disarmed_at_ms, end_reason, holding, archive_state,
                         indexed_at_ms)
                     VALUES (?1, ?2, 1, 'real', 3, NULL, NULL, 'disarm', 'all', 'ok', 0)",
                    rusqlite::params![DEVICE, sortie],
                )?;
                for (path, bytes, sha256) in &files {
                    tx.execute(
                        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
                         VALUES (?1, ?2, ?3, 'log', ?4, ?5)",
                        rusqlite::params![DEVICE, sortie, path, sha256, bytes.len() as i64],
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    fn sortie_file(&self, sortie: &str, path: &str) -> PathBuf {
        self.var()
            .join(ops_records::index::ARCHIVE_DIR)
            .join(DEVICE)
            .join(sortie)
            .join("g1")
            .join(path)
    }

    /// `POST /retention/run` with the backups' facts, awaited until it is no longer `running`.
    async fn retention_run(&self) -> Value {
        let (status, started) = self.call("POST", "/retention/run", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        loop {
            let (status, body) = self.call("GET", "/retention", None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let last = body["last_run"].clone();
            if last["id"] == started["id"] && last["outcome"] != "running" {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Usernames and registry vehicles of a store, to compare a restored copy with the live one.
    async fn rows(store: &Store) -> Vec<String> {
        store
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

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Member {
    path: String,
    bytes: Vec<u8>,
    mode: u32,
    mtime: u64,
}

/// Every member of a backup file in order, read back by the `tar` crate.
fn members(file: &Path) -> Vec<Member> {
    let mut archive = tar::Archive::new(fs::File::open(file).unwrap());
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            let mode = entry.header().mode().unwrap();
            let mtime = entry.header().mtime().unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            Member {
                path,
                bytes,
                mode,
                mtime,
            }
        })
        .collect()
}

fn paths(members: &[Member]) -> Vec<&str> {
    members.iter().map(|member| member.path.as_str()).collect()
}

fn member<'a>(members: &'a [Member], path: &str) -> Option<&'a Member> {
    members.iter().find(|member| member.path == path)
}

/// The manifest, after checking that it is the last member and agrees with every other member
/// and with `run`, and that every member is 0600 and stamped with the snapshot time.
fn checked_manifest(members: &[Member], run: &Value, gcs_id: &str) -> Value {
    let last = members.last().expect("a backup has members");
    assert_eq!(last.path, "manifest.json", "the manifest comes last");
    let manifest: Value = serde_json::from_slice(&last.bytes).unwrap();
    assert_eq!(manifest["format"], "simi-backup", "{manifest}");
    assert_eq!(manifest["version"], 1, "{manifest}");
    assert_eq!(manifest["run_id"], run["id"], "{manifest}");
    assert_eq!(manifest["gcs_id"], gcs_id, "{manifest}");
    assert_eq!(
        manifest["snapshot_at_ms"], run["snapshot_at_ms"],
        "{manifest}"
    );
    assert_eq!(
        manifest["includes_sortie_archives"], run["includes_sortie_archives"],
        "{manifest}"
    );
    assert!(manifest["software_version"].is_string(), "{manifest}");
    let listed: BTreeMap<String, (u64, String)> = manifest["members"]
        .as_array()
        .unwrap_or_else(|| panic!("no members in {manifest}"))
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
    let actual: BTreeMap<String, (u64, String)> = members[..members.len() - 1]
        .iter()
        .map(|member| {
            (
                member.path.clone(),
                (member.bytes.len() as u64, sha_hex(&member.bytes)),
            )
        })
        .collect();
    assert_eq!(
        listed, actual,
        "every member's size and sha256 equal the manifest"
    );
    let snapshot_s = u64::try_from(run["snapshot_at_ms"].as_i64().unwrap() / 1000).unwrap();
    for member in members {
        assert_eq!(member.mode & 0o777, 0o600, "{} is 0600", member.path);
        assert_eq!(
            member.mtime, snapshot_s,
            "{} has the snapshot mtime",
            member.path
        );
    }
    manifest
}

/// The highest id of each retained table in the backup's own database copy.
fn copy_watermarks(file: &Path) -> Watermarks {
    let members = members(file);
    let db = member(&members, "var/gcs.db").expect("the backup holds var/gcs.db");
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("copy.db");
    fs::write(&path, &db.bytes).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let max = |table: &str| -> i64 {
        conn.query_row(
            &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    let watermarks = Watermarks {
        gcs_events: max("gcs_events"),
        message_log: max("message_log"),
        audit_events: max("audit_events"),
    };
    drop(conn);
    watermarks
}

/// The run's file brings back the whole GCS on its own (the plan's end condition): extracted into
/// a fresh `var/`, the database opens and migrates with the same rows, the identity loads as the
/// same GCS, the secret and the config come back, and nothing else is in it.
async fn assert_standalone(w: &World, run: &Value) {
    assert_eq!(run["outcome"], "done", "{run}");
    let file = w.file(run);
    let name = run["file_name"].as_str().unwrap();
    let stamp = name
        .strip_prefix(&format!("simi-backup-{}-", run["id"]))
        .and_then(|rest| rest.strip_suffix(".tar"))
        .unwrap_or_else(|| panic!("{name} is simi-backup-<id>-<stamp>.tar"));
    let shape = stamp.len() == 16
        && stamp.as_bytes()[8] == b'T'
        && stamp.ends_with('Z')
        && stamp[..8].bytes().all(|b| b.is_ascii_digit())
        && stamp[9..15].bytes().all(|b| b.is_ascii_digit());
    assert!(shape, "{name} is stamped yyyymmddThhmmssZ");
    let bytes = fs::read(&file).unwrap();
    assert_eq!(run["bytes"], bytes.len() as u64, "{run}");
    assert_eq!(run["sha256"], sha_hex(&bytes), "{run}");

    let members = members(&file);
    assert_eq!(
        paths(&members),
        STANDALONE_MEMBERS,
        "the database, the key, the secrets, the config, then the manifest; no tokens, sortie \
         cache or model artifacts"
    );
    let manifest = checked_manifest(&members, run, &w.gcs_id);
    assert_eq!(manifest["absent"], json!([]), "{manifest}");

    let root = TempDir::new().unwrap();
    tar::Archive::new(fs::File::open(&file).unwrap())
        .unpack(root.path())
        .unwrap();
    let var = root.path().join("var");
    let restored = Store::open(&var.join("gcs.db")).unwrap();
    restored.migrate(&product_migrations()).await.unwrap();
    assert_eq!(
        World::rows(&restored).await,
        World::rows(&w.env.store).await,
        "the restored database holds the same rows"
    );
    restored.close().await.unwrap();
    let (identity, origin) = GcsIdentity::load_or_create(&var.join("gcs-identity.key")).unwrap();
    assert_eq!(
        origin,
        KeyOrigin::Loaded,
        "the key comes back, not a new one"
    );
    assert_eq!(identity.gcs_id(), w.gcs_id, "the same GCS");
    {
        let secrets = Secrets::open(var.join("gcs-secrets.json")).unwrap();
        let secret = secrets.lock().await.get(SECRET_KEY);
        assert_eq!(
            secret.as_ref().map(Secret::expose),
            Some(SECRET_VALUE),
            "the secret comes back"
        );
    }
    assert_eq!(fs::read(var.join("gcs-config.json")).unwrap(), CONFIG);
}

fn blockers(list: &[(u8, &str)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(sysid, reason)| json!({ "sysid": sysid, "reason": reason }))
            .collect(),
    )
}

fn ids(runs: &Value) -> Vec<i64> {
    runs.as_array()
        .unwrap_or_else(|| panic!("not a list: {runs}"))
        .iter()
        .map(|run| run["id"].as_i64().unwrap())
        .collect()
}

/// B1 and B2. A due tick while vehicles may be armed starts nothing and shows who blocks it, and
/// a person's run is refused. Once every vehicle is fresh and disarmed, the next tick backs up,
/// and that scheduled file brings back the GCS on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b_site_backup_run() {
    let w = World::new(None).await;
    w.vehicles().armed(2);
    w.vehicles().unknown(3);
    w.vehicles().stale(4);
    w.vehicles().lost(5);
    let blocking = blockers(&[
        (2, "armed"),
        (3, "armed_unknown"),
        (4, "stale"),
        (5, "link_lost"),
    ]);

    let first_blocked_at = w.now();
    w.tick().await;
    let status = w.status().await;
    assert_eq!(
        status["runs"],
        json!([]),
        "a deferred tick writes no run row"
    );
    assert!(w.names().is_empty(), "and no file: {:?}", w.names());
    assert_eq!(status["deferred"]["blockers"], blocking, "{status}");
    assert_eq!(status["deferred"]["since_ms"], first_blocked_at, "{status}");

    let (code, refused) = w.post(json!({})).await;
    assert_eq!(code, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "maintenance_blocked", "{refused}");
    assert_eq!(
        refused["params"],
        json!({ "blockers": blocking }),
        "every blocking vehicle in sysid order"
    );
    assert_eq!(
        w.status().await["runs"],
        json!([]),
        "a refusal writes no row"
    );
    assert!(w.names().is_empty(), "nor a file: {:?}", w.names());
    assert_eq!(
        w.accepted_run_audits().await,
        0,
        "nor an accepted audit row"
    );

    w.advance(10 * 60_000);
    w.tick().await;
    let status = w.status().await;
    assert_eq!(status["runs"], json!([]), "{status}");
    assert_eq!(
        status["deferred"]["since_ms"], first_blocked_at,
        "a later blocked tick keeps when the deferral began"
    );
    assert_eq!(status["deferred"]["blockers"], blocking, "{status}");

    for sysid in 2..=5 {
        w.vehicles().disarmed(sysid);
    }
    w.tick().await;
    let status = w.status().await;
    assert_eq!(status["deferred"], Value::Null, "the deferral clears");
    let run = status["runs"][0].clone();
    assert_eq!(run["trigger"], "schedule", "{run}");
    assert_eq!(status["last_success"]["id"], run["id"], "{status}");
    assert_standalone(&w, &run).await;
}

/// B3. A scheduled run with archives that meets an armed vehicle before an archive file fails
/// `maintenance_blocked`, leaves no partial, and defers with the blocker. The first clear tick
/// backs up at once. A person's run blocked the same way fails and sets no deferral.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arming_midway_stops_the_archive_phase() {
    let hold = Hold::at(Step::BeforeArchiveFile(1));
    let mut w = World::new(Some(hold.hook())).await;
    let older = w.backup(json!({})).await;
    assert_eq!(older["outcome"], "done", "{older}");
    let older_bytes = fs::read(w.file(&older)).unwrap();
    w.restart().await;
    w.advance(25 * HOUR_MS);
    w.hold_sortie(
        SORTIE,
        vec![
            ("logs/a.bin".into(), b"first".to_vec(), sha_hex(b"first")),
            ("logs/b.bin".into(), b"second".to_vec(), sha_hex(b"second")),
        ],
    )
    .await;
    w.set_schedule(true, true).await;

    let reached = hold.arm();
    w.backups.tick().await;
    let release = held_at(&w.backups, Step::BeforeArchiveFile(1), reached).await;
    w.vehicles().armed(2);
    let _ = release.send(());
    w.backups.settled().await;
    let status = w.status().await;
    let failed = status["runs"][0].clone();
    assert_eq!(failed["trigger"], "schedule", "{failed}");
    assert_eq!(failed["outcome"], "failed", "{failed}");
    assert_eq!(failed["error"], "maintenance_blocked", "{failed}");
    assert_eq!(
        status["deferred"]["blockers"],
        blockers(&[(2, "armed")]),
        "the scheduled run defers and names the vehicle: {status}"
    );
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    if let Some(name) = failed["file_name"].as_str() {
        assert!(!w.dir().join(name).exists(), "a failed run leaves no file");
    }

    w.vehicles().disarmed(2);
    w.tick().await;
    let status = w.status().await;
    let done = status["runs"][0].clone();
    assert_ne!(
        done["id"], failed["id"],
        "the first clear tick starts a new run"
    );
    assert_eq!(done["trigger"], "schedule", "{done}");
    assert_eq!(done["outcome"], "done", "{done}");
    assert_eq!(done["includes_sortie_archives"], true, "{done}");
    assert_eq!(status["deferred"], Value::Null, "{status}");
    assert_eq!(
        ids(&status["kept"]),
        [done["id"].as_i64().unwrap(), older["id"].as_i64().unwrap()]
    );
    assert_eq!(
        fs::read(w.file(&older)).unwrap(),
        older_bytes,
        "older backups stay"
    );

    let reached = hold.arm();
    let started = w.start(json!({ "include_sortie_archives": true })).await;
    let release = held_at(&w.backups, Step::BeforeArchiveFile(1), reached).await;
    w.vehicles().armed(2);
    let _ = release.send(());
    w.backups.settled().await;
    let person = w.run(&started["id"]).await;
    assert_eq!(person["trigger"], "person", "{person}");
    assert_eq!(person["outcome"], "failed", "{person}");
    assert_eq!(person["error"], "maintenance_blocked", "{person}");
    assert_eq!(
        w.status().await["deferred"],
        Value::Null,
        "a person's blocked run sets no deferral"
    );
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
}

/// B3b. Archives off: a vehicle that arms during the copy stops the run before the database
/// member is written, with the B3 outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arming_during_the_copy_stops_the_run() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;

    let reached = hold.arm();
    w.backups.tick().await;
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    w.vehicles().armed(2);
    let _ = release.send(());
    w.backups.settled().await;
    let status = w.status().await;
    let failed = status["runs"][0].clone();
    assert_eq!(failed["trigger"], "schedule", "{failed}");
    assert_eq!(failed["outcome"], "failed", "{failed}");
    assert_eq!(failed["error"], "maintenance_blocked", "{failed}");
    assert_eq!(
        status["deferred"]["blockers"],
        blockers(&[(2, "armed")]),
        "{status}"
    );
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    assert!(
        w.backup_files().is_empty(),
        "no backup file: {:?}",
        w.backup_files()
    );

    w.vehicles().disarmed(2);
    w.tick().await;
    let status = w.status().await;
    let done = status["runs"][0].clone();
    assert_ne!(done["id"], failed["id"], "{status}");
    assert_eq!(done["outcome"], "done", "{done}");
    assert_eq!(status["deferred"], Value::Null, "{status}");
}

/// B4. An admin's backup is one file that brings back the database, the identity, the secrets and
/// the config on its own, and leaves out tokens, the sortie cache and model artifacts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_opens_standalone() {
    let w = World::new(None).await;
    let started = w.start(json!({})).await;
    assert_eq!(started["trigger"], "person", "{started}");
    assert_eq!(started["actor"], "user:admin", "{started}");
    assert_eq!(started["includes_sortie_archives"], false, "{started}");
    w.backups.settled().await;
    let status = w.status().await;
    let run = w.run(&started["id"]).await;
    assert_eq!(status["last_success"]["id"], run["id"], "{status}");
    assert_eq!(ids(&status["kept"]), [run["id"].as_i64().unwrap()]);
    assert_standalone(&w, &run).await;
}

/// B5. The watermarks are the highest ids in the copy, not in the live database, so retention
/// given them deletes nothing written after the copy. Empty tables give 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watermarks_come_from_the_copy() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;
    let old = w.now() - 4000 * DAY_MS;
    let copied = (w.event(old).await, w.message(old).await, w.audit(old).await);

    let reached = hold.arm();
    let started = w.start(json!({})).await;
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    let late = (w.event(old).await, w.message(old).await, w.audit(old).await);
    let _ = release.send(());
    w.backups.settled().await;
    let run = w.run(&started["id"]).await;
    assert_eq!(run["outcome"], "done", "{run}");

    let copy = copy_watermarks(&w.file(&run));
    assert_eq!(
        w.facts().watermarks,
        Some(copy),
        "the facts carry the copy's watermarks"
    );
    assert_eq!(copy.gcs_events, copied.0, "{copy:?}");
    assert_eq!(copy.message_log, copied.1, "{copy:?}");
    assert!(
        copied.2 <= copy.audit_events && copy.audit_events < late.2,
        "{copy:?}"
    );

    let retained = w.retention_run().await;
    assert_eq!(retained["outcome"], "done", "{retained}");
    assert!(
        !w.exists("gcs_events", copied.0).await,
        "retention ran up to the watermark"
    );
    assert!(!w.exists("message_log", copied.1).await);
    assert!(!w.exists("audit_events", copied.2).await);
    assert!(
        w.exists("gcs_events", late.0).await,
        "a row written after the copy is not in the backup and stays"
    );
    assert!(w.exists("message_log", late.1).await);
    assert!(w.exists("audit_events", late.2).await);

    let empty = World::new(None).await;
    empty.tick().await;
    let run = empty.newest_run().await;
    assert_eq!(run["outcome"], "done", "{run}");
    let copy = copy_watermarks(&empty.file(&run));
    assert_eq!(copy.gcs_events, 0, "{copy:?}");
    assert_eq!(copy.message_log, 0, "{copy:?}");
    assert_eq!(empty.facts().watermarks, Some(copy), "empty tables give 0");
}

/// B6. While a run goes, retention sees `running` and defers. After it, retention sees the run's
/// snapshot time and the copy's watermarks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_sees_the_backup_facts() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;

    let reached = hold.arm();
    let started = w.start(json!({})).await;
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    assert!(w.facts().running, "the port reports the run");
    let (status, refused) = w.call("POST", "/retention/run", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retention_deferred", "{refused}");
    assert_eq!(
        refused["params"],
        json!({ "reason": "backup_running" }),
        "{refused}"
    );
    let _ = release.send(());
    w.backups.settled().await;

    let run = w.run(&started["id"]).await;
    assert_eq!(run["outcome"], "done", "{run}");
    let facts = w.facts();
    assert!(!facts.running, "{facts:?}");
    assert_eq!(
        facts.last_success_at_ms,
        run["snapshot_at_ms"].as_i64(),
        "{run}"
    );
    assert_eq!(facts.watermarks, Some(copy_watermarks(&w.file(&run))));
}

/// B7. One run at a time: a second request is refused with the running run's id, and a tick
/// starts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_run_at_a_time() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;

    let reached = hold.arm();
    let started = w.start(json!({})).await;
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    let (status, refused) = w.post(json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "backup_in_progress", "{refused}");
    assert_eq!(
        refused["params"],
        json!({ "run_id": started["id"] }),
        "{refused}"
    );
    w.backups.tick().await;
    let _ = release.send(());
    w.backups.settled().await;

    let status = w.status().await;
    assert_eq!(
        ids(&status["runs"]),
        [started["id"].as_i64().unwrap()],
        "{status}"
    );
    assert_eq!(status["runs"][0]["outcome"], "done", "{status}");
}

/// B8. A run the last process left `running` becomes `interrupted` at start, and its partial,
/// work folder and final-named file go. Done backups stay, and the facts come from the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_run_is_cleaned_at_start() {
    let mut w = World::new(None).await;
    let first = w.backup(json!({})).await;
    w.event(w.now()).await;
    w.advance(HOUR_MS);
    let newest = w.backup(json!({})).await;
    assert_eq!(first["outcome"], "done", "{first}");
    assert_eq!(newest["outcome"], "done", "{newest}");
    let kept_before = w.status().await["kept"].clone();
    let files_before: Vec<Vec<u8>> = [&first, &newest]
        .iter()
        .map(|run| fs::read(w.file(run)).unwrap())
        .collect();

    w.backups.stop().await;
    let crashed = w
        .insert(
            "INSERT INTO backup_runs (trigger, started_at_ms, outcome, includes_sortie_archives)
             VALUES ('schedule', ?1, 'running', 0)",
            vec![w.now()],
        )
        .await;
    let name = format!("simi-backup-{crashed}-20261212T000000Z.tar");
    w.execute(format!(
        "UPDATE backup_runs SET file_name = '{name}' WHERE id = {crashed}"
    ))
    .await;
    let partial = w.dir().join(format!("{name}.partial"));
    let work = w.dir().join(format!(".work-{crashed}"));
    fs::write(&partial, b"half a tar").unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("gcs.db"), b"half a copy").unwrap();
    fs::write(w.dir().join(&name), b"a tar no one finished").unwrap();
    w.reopen().await;

    let status = w.status().await;
    let crashed_run = w.run(&json!(crashed)).await;
    assert_eq!(crashed_run["outcome"], "interrupted", "{crashed_run}");
    assert!(!partial.exists(), "the partial is removed");
    assert!(!work.exists(), "the work folder is removed");
    assert!(
        !w.dir().join(&name).exists(),
        "the final-named file is removed"
    );
    assert_eq!(status["kept"], kept_before, "done rows are unchanged");
    for (run, bytes) in [&first, &newest].iter().zip(&files_before) {
        assert_eq!(
            &fs::read(w.file(run)).unwrap(),
            bytes,
            "done files are unchanged"
        );
    }
    let facts = w.facts();
    assert_eq!(facts.last_success_at_ms, newest["snapshot_at_ms"].as_i64());
    assert_eq!(facts.watermarks, Some(copy_watermarks(&w.file(&newest))));
}

/// B9. `stop` during a run returns once the run task ended; the run is `interrupted` and leaves
/// no partial and no work folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_run_leaves_no_partial() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;

    let reached = hold.arm();
    let started = w.start(json!({})).await;
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    stop_while_held(&w.backups, release).await;

    let id = started["id"].as_i64().unwrap();
    let outcome: String = w
        .env
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT outcome FROM backup_runs WHERE id = ?1",
                [id],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(outcome, "interrupted");
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    assert!(
        w.backup_files().is_empty(),
        "no backup file: {:?}",
        w.backup_files()
    );
}

/// B10. Seven `done` backups are kept. The eighth deletes the oldest file, then marks its row
/// pruned. A failed run prunes nothing. A file no row names is never touched or listed. A kept
/// file already gone when rotation reaches it is still marked pruned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_seven_and_never_unknown_files() {
    let w = World::new(None).await;
    fs::create_dir_all(w.dir()).unwrap();
    let unknown = [
        (
            "simi-backup-999-20200101T000000Z.tar",
            b"not ours".as_slice(),
        ),
        ("notes.txt", b"an operator's note".as_slice()),
    ];
    for (name, bytes) in unknown {
        fs::write(w.dir().join(name), bytes).unwrap();
    }

    let mut done = Vec::new();
    for _ in 0..KEEP {
        w.advance(HOUR_MS);
        let run = w.backup(json!({})).await;
        assert_eq!(run["outcome"], "done", "{run}");
        done.push(run);
    }

    let key = w.var().join("gcs-identity.key");
    let away = w.var().join("gcs-identity.key.away");
    fs::rename(&key, &away).unwrap();
    w.advance(HOUR_MS);
    let failed = w.backup(json!({})).await;
    fs::rename(&away, &key).unwrap();
    assert_eq!(failed["outcome"], "failed", "{failed}");
    let newest_first = |runs: &[Value]| -> Vec<i64> {
        runs.iter()
            .rev()
            .map(|run| run["id"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(
        ids(&w.status().await["kept"]),
        newest_first(&done),
        "a failed run prunes nothing"
    );
    for run in &done {
        assert!(w.file(run).exists(), "{run}");
    }

    w.advance(HOUR_MS);
    let eighth = w.backup(json!({})).await;
    assert_eq!(eighth["outcome"], "done", "{eighth}");
    let oldest = w.run(&done[0]["id"]).await;
    assert_eq!(oldest["pruned"], true, "{oldest}");
    assert!(
        !w.file(&done[0]).exists(),
        "the oldest kept file is deleted"
    );
    done.remove(0);
    done.push(eighth);
    assert_eq!(ids(&w.status().await["kept"]), newest_first(&done));

    fs::remove_file(w.file(&done[0])).unwrap();
    w.advance(HOUR_MS);
    let ninth = w.backup(json!({})).await;
    assert_eq!(ninth["outcome"], "done", "{ninth}");
    let gone = w.run(&done[0]["id"]).await;
    assert_eq!(
        gone["pruned"], true,
        "a file already deleted still ends pruned: {gone}"
    );
    done.remove(0);
    done.push(ninth);
    let status = w.status().await;
    assert_eq!(ids(&status["kept"]), newest_first(&done));

    for (name, bytes) in unknown {
        assert_eq!(
            fs::read(w.dir().join(name)).unwrap(),
            bytes,
            "{name} is never touched"
        );
        for run in status["runs"].as_array().unwrap() {
            assert_ne!(run["file_name"], name, "{name} is never listed");
        }
    }
}

/// B11. Too little free space: a person's run is refused 507 with no row, a scheduled run fails
/// `insufficient_disk_space` with no partial, and the kept backup stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insufficient_space_refuses_and_keeps_old() {
    let mut w = World::new(None).await;
    let kept = w.backup(json!({})).await;
    assert_eq!(kept["outcome"], "done", "{kept}");
    let kept_bytes = fs::read(w.file(&kept)).unwrap();

    w.set_free(GIB);
    let (status, refused) = w.post(json!({})).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{refused}");
    assert_eq!(refused["code"], "insufficient_disk_space", "{refused}");
    assert_eq!(refused["params"]["free_bytes"], GIB, "{refused}");
    let needed = refused["params"]["needed_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("needed_bytes in {refused}"));
    assert!(
        needed >= 2 * GIB,
        "the 2 GiB floor is part of the need: {refused}"
    );
    assert_eq!(
        ids(&w.status().await["runs"]),
        [kept["id"].as_i64().unwrap()]
    );

    w.restart().await;
    w.advance(25 * HOUR_MS);
    w.tick().await;
    let failed = w.newest_run().await;
    assert_ne!(failed["id"], kept["id"], "the due tick writes a row");
    assert_eq!(failed["trigger"], "schedule", "{failed}");
    assert_eq!(failed["outcome"], "failed", "{failed}");
    assert_eq!(failed["error"], "insufficient_disk_space", "{failed}");
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    assert_eq!(
        ids(&w.status().await["kept"]),
        [kept["id"].as_i64().unwrap()]
    );
    assert_eq!(
        fs::read(w.file(&kept)).unwrap(),
        kept_bytes,
        "the kept backup is unchanged"
    );
}

/// B12. A missing or unreadable identity key fails the run `identity_unreadable`, and a secrets
/// file unreadable for another reason than its absence fails it `var_file_unreadable`, with no
/// backup file. An absent secrets or config file is listed in `manifest.absent` and the run is
/// done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_key_fails_the_run() {
    let w = World::new(None).await;
    let key = w.var().join("gcs-identity.key");
    let key_away = w.var().join("gcs-identity.key.away");
    let secrets = w.var().join("gcs-secrets.json");
    let secrets_away = w.var().join("gcs-secrets.json.away");
    let config = w.var().join("gcs-config.json");

    let assert_failed = |run: &Value, error: &str| {
        assert_eq!(run["outcome"], "failed", "{run}");
        assert_eq!(run["error"], error, "{run}");
        assert!(
            w.backup_files().is_empty(),
            "no backup file: {:?}",
            w.backup_files()
        );
        assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    };

    fs::rename(&key, &key_away).unwrap();
    let missing_key = w.backup(json!({})).await;
    assert_failed(&missing_key, "identity_unreadable");

    fs::create_dir(&key).unwrap();
    w.advance(HOUR_MS);
    let unreadable_key = w.backup(json!({})).await;
    assert_failed(&unreadable_key, "identity_unreadable");
    fs::remove_dir(&key).unwrap();
    fs::rename(&key_away, &key).unwrap();

    fs::rename(&secrets, &secrets_away).unwrap();
    fs::create_dir(&secrets).unwrap();
    w.advance(HOUR_MS);
    let unreadable_secrets = w.backup(json!({})).await;
    assert_failed(&unreadable_secrets, "var_file_unreadable");
    fs::remove_dir(&secrets).unwrap();

    fs::remove_file(&config).unwrap();
    w.advance(HOUR_MS);
    let absent = w.backup(json!({})).await;
    assert_eq!(absent["outcome"], "done", "{absent}");
    let members = members(&w.file(&absent));
    assert_eq!(
        paths(&members),
        ["var/gcs.db", "var/gcs-identity.key", "manifest.json"]
    );
    let manifest = checked_manifest(&members, &absent, &w.gcs_id);
    let mut listed: Vec<&str> = manifest["absent"]
        .as_array()
        .unwrap_or_else(|| panic!("no absent in {manifest}"))
        .iter()
        .map(|path| path.as_str().unwrap())
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, ["var/gcs-config.json", "var/gcs-secrets.json"]);
}

/// B13. Archives follow the copy's index: a file deleted after the copy is `missing`, a file
/// whose sha256 differs is `mismatch`, present files are members under their sortie path (one over
/// 100 bytes, read back in full), and nothing the copy's index does not name is included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archives_follow_the_copy_index() {
    let hold = Hold::at(Step::AfterCopy);
    let w = World::new(Some(hold.hook())).await;
    let long = format!("photos/{}.jpg", "p".repeat(80));
    let log = b"flight log bytes".repeat(8);
    w.hold_sortie(
        SORTIE,
        vec![
            ("logs/fc.bin".into(), log.clone(), sha_hex(&log)),
            (long.clone(), b"long photo".to_vec(), sha_hex(b"long photo")),
            (
                "channels/position.jsonl".into(),
                b"{}\n".to_vec(),
                sha_hex(b"{}\n"),
            ),
            (
                "photos/2.jpg".into(),
                b"actual".to_vec(),
                sha_hex(b"expected"),
            ),
        ],
    )
    .await;
    fs::write(w.sortie_file(SORTIE, "extra.txt"), b"not indexed").unwrap();

    let reached = hold.arm();
    let started = w.start(json!({ "include_sortie_archives": true })).await;
    assert_eq!(started["includes_sortie_archives"], true, "{started}");
    let release = held_at(&w.backups, Step::AfterCopy, reached).await;
    fs::remove_file(w.sortie_file(SORTIE, "channels/position.jsonl")).unwrap();
    w.hold_sortie(
        LATE_SORTIE,
        vec![("logs/fc.bin".into(), b"late".to_vec(), sha_hex(b"late"))],
    )
    .await;
    let _ = release.send(());
    w.backups.settled().await;

    let run = w.run(&started["id"]).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(run["sortie_files_missing"], 2, "{run}");
    let members = members(&w.file(&run));
    let manifest = checked_manifest(&members, &run, &w.gcs_id);
    let member_path = |path: &str| format!("var/sorties/{DEVICE}/{SORTIE}/g1/{path}");

    assert_eq!(
        member(&members, &member_path("logs/fc.bin")).map(|m| &m.bytes),
        Some(&log)
    );
    let long_path = member_path(&long);
    assert!(long_path.len() > 100, "{long_path}");
    assert_eq!(
        member(&members, &long_path).map(|m| m.bytes.as_slice()),
        Some(b"long photo".as_slice()),
        "the long path reads back in full"
    );
    let allowed: BTreeSet<String> = ["logs/fc.bin", long.as_str(), "photos/2.jpg"]
        .iter()
        .map(|path| member_path(path))
        .collect();
    for member in &members {
        if member.path.starts_with("var/sorties/") {
            assert!(
                allowed.contains(&member.path),
                "{} is not a present file of the copy's index",
                member.path
            );
        }
    }

    let status_of = |path: &str| -> Value {
        manifest["sortie_files"]
            .as_array()
            .unwrap_or_else(|| panic!("no sortie_files in {manifest}"))
            .iter()
            .find(|entry| entry["path"].as_str().is_some_and(|p| p.ends_with(path)))
            .unwrap_or_else(|| panic!("no {path} in {manifest}"))["status"]
            .clone()
    };
    assert_eq!(status_of("channels/position.jsonl"), "missing");
    assert_eq!(status_of("photos/2.jpg"), "mismatch");
    let names_late = manifest["sortie_files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| {
            entry["path"]
                .as_str()
                .is_some_and(|p| p.contains(LATE_SORTIE))
        });
    assert!(
        !names_late,
        "a sortie indexed after the copy is not in the backup"
    );
}

/// B13b. A sortie file that shrinks after its size was read fails the run `file_write_failed`,
/// and no partial remains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shrinking_member_fails_the_run() {
    let hold = Hold::at(Step::BeforeArchiveFile(0));
    let w = World::new(Some(hold.hook())).await;
    let log = vec![7u8; 1000];
    w.hold_sortie(
        SORTIE,
        vec![("logs/fc.bin".into(), log.clone(), sha_hex(&log))],
    )
    .await;

    let reached = hold.arm();
    let started = w.start(json!({ "include_sortie_archives": true })).await;
    let release = held_at(&w.backups, Step::BeforeArchiveFile(0), reached).await;
    fs::OpenOptions::new()
        .write(true)
        .open(w.sortie_file(SORTIE, "logs/fc.bin"))
        .unwrap()
        .set_len(10)
        .unwrap();
    let _ = release.send(());
    w.backups.settled().await;

    let run = w.run(&started["id"]).await;
    assert_eq!(run["outcome"], "failed", "{run}");
    assert_eq!(run["error"], "file_write_failed", "{run}");
    assert!(w.leftovers().is_empty(), "{:?}", w.leftovers());
    assert!(
        w.backup_files().is_empty(),
        "no backup file: {:?}",
        w.backup_files()
    );
}

/// B14. A backup file holds the key and the secrets, so only its owner may read it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let w = World::new(None).await;
    let run = w.backup(json!({})).await;
    assert_eq!(run["outcome"], "done", "{run}");
    let mode = fs::metadata(w.file(&run)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
}

/// B15. A stored backup section without `schedule` reads as the schedule on, archives off. With
/// the schedule off, ticks never run and nothing is due, and a person can still back up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_settings_parse_old_docs_and_disable() {
    let w = World::new(None).await;
    w.execute(
        "INSERT INTO settings (section, version, doc_json) VALUES ('backup', 1,
             '{\"retention\":{\"flight_events_days\":365,\"audit_events_days\":1095,\
             \"disk_low_below_gib\":20}}')"
            .into(),
    )
    .await;
    let (status, saved) = w.call("GET", "/settings/backup", None).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["settings"]["doc"]["schedule"],
        json!({ "enabled": true, "include_sortie_archives": false }),
        "{saved}"
    );
    assert_eq!(
        w.status().await["schedule"],
        json!({ "enabled": true, "include_sortie_archives": false, "interval_hours": 24, "keep": 7 })
    );

    w.set_schedule(false, false).await;
    w.tick().await;
    let status = w.status().await;
    assert_eq!(status["runs"], json!([]), "a disabled schedule never runs");
    assert_eq!(status["next_due_at_ms"], Value::Null, "{status}");
    assert_eq!(status["schedule"]["enabled"], false, "{status}");

    let run = w.backup(json!({})).await;
    assert_eq!(run["trigger"], "person", "{run}");
    assert_eq!(run["outcome"], "done", "{run}");
}

/// B16. A `done` backup whose file is gone is not a source of facts: marked `file_missing` at
/// start, and skipped by the next port call when it goes while the process runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_backup_file_is_not_a_fact() {
    let mut w = World::new(None).await;
    let first = w.backup(json!({})).await;
    w.event(w.now()).await;
    w.advance(HOUR_MS);
    let second = w.backup(json!({})).await;
    assert_eq!(first["outcome"], "done", "{first}");
    assert_eq!(second["outcome"], "done", "{second}");
    let first_marks = copy_watermarks(&w.file(&first));
    assert_ne!(
        first_marks,
        copy_watermarks(&w.file(&second)),
        "the two backups hold different rows"
    );

    w.backups.stop().await;
    fs::remove_file(w.file(&second)).unwrap();
    w.reopen().await;
    let listed = w.run(&second["id"]).await;
    assert_eq!(listed["file_missing"], true, "{listed}");
    let facts = w.facts();
    assert_eq!(facts.last_success_at_ms, first["snapshot_at_ms"].as_i64());
    assert_eq!(facts.watermarks, Some(first_marks));

    w.advance(HOUR_MS);
    let third = w.backup(json!({})).await;
    assert_eq!(third["outcome"], "done", "{third}");
    assert_eq!(
        w.facts().last_success_at_ms,
        third["snapshot_at_ms"].as_i64()
    );
    fs::remove_file(w.file(&third)).unwrap();
    let facts = w.facts();
    assert_eq!(
        facts.last_success_at_ms,
        first["snapshot_at_ms"].as_i64(),
        "the next port call already skips a file deleted while the process runs"
    );
    assert_eq!(facts.watermarks, Some(first_marks));
}
