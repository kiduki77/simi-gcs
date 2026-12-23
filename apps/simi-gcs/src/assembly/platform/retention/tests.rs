//! G6-10b retention runs on an in-process router: rows T3, T5-T11, T15 with P4, T18 and T19.
//! The wall clock, the backup port and the pace between batches are injected, which the real
//! binary cannot take. No assertion depends on how fast the machine is: runs are awaited by
//! polling their state, and interleavings go through the `between_batches` hook.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use ops_api::{ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use ops_records::delete::{DeletionParts, Deletions};
use ops_records::index::{ARCHIVE_DIR, Archive, DeviceId, SortieId};
use ops_records::listing::{CompanionListing, CompanionSortiesPort};
use ops_records::release::{CompanionReleasePort, ReleaseAnswer, ReleaseCallError};
use ops_records::retrieval::{
    CHUNK_BYTES, ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext, Authenticator};
use simi_store::Durability;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot, watch};
use tower::ServiceExt as _;

use super::*;
use crate::assembly::platform::settings;
use crate::assembly::{OPS_API, PLATFORM_API};

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
const BATCH_AUDIT: &str = "platform.retention_batch";
const OLD_AUDIT: &str = "test.old";
const DEVICE: &str = "dx-0123456789ABCDEF";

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

type Release = oneshot::Sender<()>;

/// The other end of `between_batches`: each committed batch waits here until the test releases it.
#[derive(Clone)]
struct Pace(Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<(u32, Release)>>>);

fn pace() -> (BetweenBatches, Pace) {
    let (calls, received) = mpsc::unbounded_channel();
    let hook: BetweenBatches = Arc::new(move |batches| {
        let (release, released) = oneshot::channel();
        let _ = calls.send((batches, release));
        Box::pin(async move {
            let _ = released.await;
        })
    });
    (hook, Pace(Arc::new(tokio::sync::Mutex::new(received))))
}

impl Pace {
    /// The next batch that committed, held until its release is sent or dropped.
    async fn next(&self) -> (u32, Release) {
        self.0
            .lock()
            .await
            .recv()
            .await
            .expect("the retention holds the hook")
    }

    /// Lets every batch from now on go on at once.
    fn release_all(&self) {
        let calls = Arc::clone(&self.0);
        tokio::spawn(async move {
            let mut calls = calls.lock().await;
            while let Some((_, release)) = calls.recv().await {
                let _ = release.send(());
            }
        });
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

async fn open_store(dir: &TempDir) -> Store {
    let store = Store::open(&dir.path().join("var").join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            ops_records::MIGRATIONS,
            settings::MIGRATIONS,
            MIGRATIONS,
        ])
        .await
        .unwrap();
    store
}

struct World {
    dir: TempDir,
    store: Store,
    wall: Arc<AtomicI64>,
    backup: Arc<Mutex<BackupFacts>>,
    retention: Retention,
    router: Router,
    pace: Option<Pace>,
}

impl World {
    async fn new() -> World {
        World::build(false).await
    }

    async fn paced() -> World {
        World::build(true).await
    }

    async fn build(paced: bool) -> World {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("var")).unwrap();
        let store = open_store(&dir).await;
        let wall = Arc::new(AtomicI64::new(real_now_ms()));
        let backup = Arc::new(Mutex::new(BackupFacts::default()));
        let (hook, pace) = if paced {
            let (hook, pace) = pace();
            (Some(hook), Some(pace))
        } else {
            (None, None)
        };
        let (retention, router) = World::serve(&dir, &store, &wall, &backup, hook).await;
        World {
            dir,
            store,
            wall,
            backup,
            retention,
            router,
            pace,
        }
    }

    async fn serve(
        dir: &TempDir,
        store: &Store,
        wall: &Arc<AtomicI64>,
        backup: &Arc<Mutex<BackupFacts>>,
        between_batches: Option<BetweenBatches>,
    ) -> (Retention, Router) {
        let settings = Settings::new(store.clone());
        let wall = Arc::clone(wall);
        let facts = Arc::clone(backup);
        let retention = Retention::open(RetentionParts {
            store: store.clone(),
            settings: settings.clone(),
            var: dir.path().join("var"),
            recorder: ops_records::Recorder::spawn(store.clone()),
            backup: Arc::new(move || *facts.lock().unwrap()),
            disk_space: Arc::new(|| {
                Ok(DiskSpace {
                    free_bytes: 100 << 30,
                    total_bytes: 500 << 30,
                })
            }),
            wall_ms: Arc::new(move || wall.load(Ordering::SeqCst)),
            between_batches,
        })
        .await
        .unwrap();
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Admin)))
            .nest(PLATFORM_API, routes(retention.clone()))
            .nest(PLATFORM_API, settings::routes(settings))
            .into_parts();
        (retention, router)
    }

    /// The process ended after [`Retention::stop`]: the store closes, then both start again,
    /// without a pace.
    async fn reopen_after_stop(&mut self) {
        self.store.clone().close().await.unwrap();
        self.store = open_store(&self.dir).await;
        self.pace = None;
        let (retention, router) =
            World::serve(&self.dir, &self.store, &self.wall, &self.backup, None).await;
        self.retention = retention;
        self.router = router;
    }

    fn pace(&self) -> &Pace {
        self.pace.as_ref().expect("a paced world")
    }

    fn now(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }

    fn set_now(&self, at_ms: i64) {
        self.wall.store(at_ms, Ordering::SeqCst);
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
        let (status, body) = self.call("GET", "/retention", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `POST /retention/run`, which must start a run.
    async fn run_now(&self) -> Value {
        let (status, run) = self.call("POST", "/retention/run", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        run
    }

    /// `POST /retention/run`, which must answer 409 `retention_deferred` for `reason`.
    async fn assert_deferred(&self, reason: &str) {
        let (status, refused) = self.call("POST", "/retention/run", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "retention_deferred", "{refused}");
        assert_eq!(refused["params"], json!({ "reason": reason }), "{refused}");
    }

    /// The run `started` once it is no longer `running`.
    async fn until_ended(&self, started: &Value) -> Value {
        loop {
            let last = self.status().await["last_run"].clone();
            if last["id"] == started["id"] && last["outcome"] != "running" {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Saves the backup section's retention policy.
    async fn set_policy(&self, flight_events_days: Value, audit_events_days: Value) {
        let (status, saved) = self.call("GET", "/settings/backup", None).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let body = json!({
            "base_version": saved["version"],
            "settings": {
                "section": "backup",
                "doc": { "retention": {
                    "flight_events_days": flight_events_days,
                    "audit_events_days": audit_events_days,
                    "disk_low_below_gib": 20,
                } },
            },
        });
        let (status, saved) = self.call("PUT", "/settings/backup", Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
    }

    /// A backup that succeeded at `at_ms` and holds every row written so far.
    async fn backup_at(&self, at_ms: i64) {
        let watermarks = Watermarks {
            gcs_events: self.max_id("gcs_events").await,
            message_log: self.max_id("message_log").await,
            audit_events: self.max_id("audit_events").await,
        };
        *self.backup.lock().unwrap() = BackupFacts {
            last_success_at_ms: Some(at_ms),
            running: false,
            watermarks: Some(watermarks),
        };
    }

    fn edit_backup(&self, edit: impl FnOnce(&mut BackupFacts)) {
        edit(&mut self.backup.lock().unwrap());
    }

    async fn write(&self, sql: String) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(&sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn insert(&self, sql: &'static str, values: Vec<Option<i64>>) -> i64 {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(sql, simi_store::rusqlite::params_from_iter(values))?;
                Ok::<_, StoreError>(tx.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    async fn event(&self, at_ms: i64, sysid: Option<i64>) -> i64 {
        self.insert(
            "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json)
             VALUES (?1, 0, ?2, 'events_dropped', '{\"count\":1}')",
            vec![Some(at_ms), sysid],
        )
        .await
    }

    async fn event_with_id(&self, id: i64, at_ms: i64) {
        self.insert(
            "INSERT INTO gcs_events (id, at_wall, at_mono, sysid, kind, params_json)
             VALUES (?1, ?2, 0, NULL, 'events_dropped', '{\"count\":1}')",
            vec![Some(id), Some(at_ms)],
        )
        .await;
    }

    async fn message(&self, at_ms: i64, sysid: i64) -> i64 {
        self.insert(
            "INSERT INTO message_log (sysid, component, severity, text, at_wall, at_mono)
             VALUES (?2, 1, 6, 'x', ?1, 0)",
            vec![Some(at_ms), Some(sysid)],
        )
        .await
    }

    async fn message_with_id(&self, id: i64, at_ms: i64) {
        self.insert(
            "INSERT INTO message_log (id, sysid, component, severity, text, at_wall, at_mono)
             VALUES (?1, 3, 1, 6, 'x', ?2, 0)",
            vec![Some(id), Some(at_ms)],
        )
        .await;
    }

    /// An audit row stamped `at_ms` in the table's ISO text.
    async fn audit(&self, at_ms: i64) -> i64 {
        self.insert(
            "INSERT INTO audit_events (at, actor, kind, target, params_json, result)
             VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch'), 'user:x',
                 'test.old', '/x', '{}', 'accepted')",
            vec![Some(at_ms)],
        )
        .await
    }

    async fn audit_with_id(&self, id: i64, at_ms: i64) {
        self.insert(
            "INSERT INTO audit_events (id, at, actor, kind, target, params_json, result)
             VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', ?2 / 1000.0, 'unixepoch'), 'user:x',
                 'test.old', '/x', '{}', 'accepted')",
            vec![Some(id), Some(at_ms)],
        )
        .await;
    }

    async fn audits(&self, at_ms: i64, count: i64) {
        self.insert(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO audit_events (at, actor, kind, target, params_json, result)
             SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch'), 'user:x',
                 'test.old', '/x', '{}', 'accepted' FROM n",
            vec![Some(at_ms), Some(count)],
        )
        .await;
    }

    async fn scalar(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    async fn max_id(&self, table: &'static str) -> i64 {
        let sql = match table {
            "gcs_events" => "SELECT COALESCE(MAX(id), 0) FROM gcs_events",
            "message_log" => "SELECT COALESCE(MAX(id), 0) FROM message_log",
            "audit_events" => "SELECT COALESCE(MAX(id), 0) FROM audit_events",
            _ => unreachable!("a retained table"),
        };
        self.scalar(sql).await
    }

    async fn ids(&self, sql: &'static str) -> Vec<i64> {
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(sql)?;
                let ids = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok::<_, StoreError>(ids)
            })
            .await
            .unwrap()
    }

    async fn old_audits_left(&self) -> i64 {
        self.scalar("SELECT COUNT(*) FROM audit_events WHERE kind = 'test.old'")
            .await
    }

    /// `(actor, params)` of every `platform.retention_batch` audit row, oldest first.
    async fn batch_audits(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT actor, params_json FROM audit_events WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([BATCH_AUDIT], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(actor, params)| (actor, serde_json::from_str(&params).unwrap()))
            .collect()
    }

    /// A held sortie of `DEVICE` with three file rows of 100 bytes.
    async fn hold(
        &self,
        sortie: &str,
        sysid: Option<i64>,
        armed_at_ms: Option<i64>,
        disarmed_at_ms: Option<i64>,
        indexed_at_ms: i64,
    ) {
        let sortie = sortie.to_owned();
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid,
                         armed_at_ms, disarmed_at_ms, end_reason, holding, archive_state,
                         indexed_at_ms)
                     VALUES (?1, ?2, 1, 'real', ?3, ?4, ?5, 'disarm', 'all', 'ok', ?6)",
                    simi_store::rusqlite::params![
                        DEVICE,
                        sortie,
                        sysid,
                        armed_at_ms,
                        disarmed_at_ms,
                        indexed_at_ms
                    ],
                )?;
                for (i, path) in ["logs/fc.bin", "channels/position.jsonl", "photos/1.jpg"]
                    .iter()
                    .enumerate()
                {
                    tx.execute(
                        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
                         VALUES (?1, ?2, ?3, 'log', ?4, 100)",
                        simi_store::rusqlite::params![
                            DEVICE,
                            sortie,
                            path,
                            format!("{i}").repeat(64)
                        ],
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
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

/// The run's `deleted` entry for `class`.
fn class<'a>(run: &'a Value, class: &str) -> &'a Value {
    run["deleted"]
        .as_array()
        .and_then(|deleted| deleted.iter().find(|entry| entry["class"] == class))
        .unwrap_or_else(|| panic!("no {class} in {run}"))
}

/// Calls `stop` while the run waits at a batch boundary, then lets the batch's hook return.
/// `stop` may end the run there or once the hook returns; it must resolve either way.
async fn stop_at_the_boundary(retention: &Retention, release: Release) {
    let retention = retention.clone();
    let mut stopping = Box::pin(async move { retention.stop().await });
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

/// T3. Only rows past their class cutoff go, and each batch audits itself with its counts.
#[tokio::test]
async fn a_run_deletes_only_rows_past_their_policy() {
    let w = World::new().await;
    let now = w.now();
    w.event(now - 400 * DAY_MS, Some(3)).await;
    w.event(now - 400 * DAY_MS, None).await;
    let new_event = w.event(now - 300 * DAY_MS, Some(3)).await;
    w.message(now - 400 * DAY_MS, 3).await;
    let new_message = w.message(now - 300 * DAY_MS, 3).await;
    let old_audit = w.audit(now - 1100 * DAY_MS).await;
    let new_audit = w.audit(now - 1000 * DAY_MS).await;
    w.backup_at(now - HOUR_MS).await;

    let started = w.run_now().await;
    assert_eq!(started["trigger"], "person", "{started}");
    assert_eq!(started["actor"], "user:admin", "{started}");
    let run = w.until_ended(&started).await;
    assert_eq!(run["outcome"], "done", "{run}");

    assert_eq!(
        w.ids("SELECT id FROM gcs_events ORDER BY id").await,
        [new_event],
        "events past 365 days went, the newer one stayed"
    );
    assert_eq!(
        w.ids("SELECT id FROM message_log ORDER BY id").await,
        [new_message]
    );
    let audits = w.ids("SELECT id FROM audit_events ORDER BY id").await;
    assert!(
        !audits.contains(&old_audit),
        "the audit row past 1095 days went"
    );
    assert!(audits.contains(&new_audit), "the newer audit row stayed");

    let flight = class(&run, "flight_events");
    assert_eq!(flight["rows"], 3, "{run}");
    assert_eq!(flight["skipped"], false, "{run}");
    assert_eq!(flight["cutoff_ms"], now - 365 * DAY_MS, "{run}");
    let audit = class(&run, "audit_events");
    assert_eq!(audit["rows"], 1, "{run}");
    assert_eq!(audit["cutoff_ms"], now - 1095 * DAY_MS, "{run}");

    let batches = w.batch_audits().await;
    let mut rows: BTreeMap<String, u64> = BTreeMap::new();
    for (actor, params) in &batches {
        assert_eq!(actor, "user:admin", "{params}");
        assert_eq!(params["run_id"], run["id"], "{params}");
        assert_eq!(params["trigger"], "person", "{params}");
        let name = params["class"].as_str().unwrap().to_owned();
        assert_eq!(
            params["cutoff_ms"],
            class(&run, &name)["cutoff_ms"],
            "{params}"
        );
        *rows.entry(name).or_default() += params["rows"].as_u64().unwrap();
    }
    assert_eq!(
        rows,
        BTreeMap::from([
            ("audit_events".to_owned(), 1),
            ("flight_events".to_owned(), 3)
        ]),
        "the batch audit rows count every deleted row: {batches:?}"
    );
}

/// T5. A backup older than 24 h defers the run.
#[tokio::test]
async fn a_stale_backup_defers_the_run() {
    let w = World::new().await;
    let now = w.now();
    w.event(now - 400 * DAY_MS, None).await;
    w.audit(now - 1100 * DAY_MS).await;
    w.backup_at(now - 25 * HOUR_MS).await;

    w.assert_deferred("backup_due").await;
    assert_eq!(w.scalar("SELECT COUNT(*) FROM gcs_events").await, 1);
    assert_eq!(w.old_audits_left().await, 1);
}

/// T6. A backup in progress defers the run.
#[tokio::test]
async fn a_running_backup_defers_the_run() {
    let w = World::new().await;
    let now = w.now();
    w.event(now - 400 * DAY_MS, None).await;
    w.backup_at(now - HOUR_MS).await;
    w.edit_backup(|facts| facts.running = true);

    w.assert_deferred("backup_running").await;
    assert_eq!(w.scalar("SELECT COUNT(*) FROM gcs_events").await, 1);
}

/// T7. The clock moved back below the backup's stamp: the backup is in the future, and the run
/// defers.
#[tokio::test]
async fn a_clock_moved_back_defers_the_run() {
    let w = World::new().await;
    let now = w.now();
    w.event(now - 400 * DAY_MS, None).await;
    w.audit(now - 1100 * DAY_MS).await;
    w.backup_at(now + HOUR_MS).await;

    w.assert_deferred("backup_in_future").await;
    assert_eq!(w.scalar("SELECT COUNT(*) FROM gcs_events").await, 1);
    assert_eq!(w.old_audits_left().await, 1);
}

/// T7b. After a step back, a newer backup taken under the stepped clock lets the run go on, with
/// cutoffs from the stepped clock.
#[tokio::test]
async fn a_backup_under_the_new_clock_lets_the_run_proceed() {
    let w = World::new().await;
    let real = w.now();
    let stepped = real - 30 * DAY_MS;
    w.set_now(stepped);
    w.event(stepped - 400 * DAY_MS, None).await;
    let kept = w.event(stepped - 300 * DAY_MS, None).await;
    let ahead = w.event(real - DAY_MS, None).await;
    let old_audit = w.audit(stepped - 1200 * DAY_MS).await;
    let kept_audit = w.audit(stepped - 1000 * DAY_MS).await;
    w.backup_at(real - HOUR_MS).await;
    w.assert_deferred("backup_in_future").await;

    w.backup_at(stepped - HOUR_MS).await;
    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(
        class(&run, "flight_events")["cutoff_ms"],
        stepped - 365 * DAY_MS
    );
    assert_eq!(
        w.ids("SELECT id FROM gcs_events ORDER BY id").await,
        [kept, ahead],
        "nothing newer than the stepped cutoff goes"
    );
    let audits = w.ids("SELECT id FROM audit_events ORDER BY id").await;
    assert!(!audits.contains(&old_audit));
    assert!(audits.contains(&kept_audit));
}

/// T8. The clock moved forward far past the backup: the backup is stale, and nothing goes.
#[tokio::test]
async fn a_clock_moved_forward_defers_the_run() {
    let w = World::new().await;
    let real = w.now();
    w.event(real - 100 * DAY_MS, None).await;
    w.audit(real - 400 * DAY_MS).await;
    w.backup_at(real - HOUR_MS).await;
    w.set_now(real + 730 * DAY_MS);

    w.assert_deferred("backup_due").await;
    assert_eq!(w.scalar("SELECT COUNT(*) FROM gcs_events").await, 1);
    assert_eq!(w.old_audits_left().await, 1);
}

/// T9. A class kept forever is skipped; the other class still runs.
#[tokio::test]
async fn a_class_kept_forever_is_skipped() {
    let w = World::new().await;
    let now = w.now();
    w.set_policy(Value::Null, json!(1095)).await;
    let event = w.event(now - 4000 * DAY_MS, None).await;
    let message = w.message(now - 4000 * DAY_MS, 3).await;
    w.audit(now - 1100 * DAY_MS).await;
    w.backup_at(now - HOUR_MS).await;

    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    let flight = class(&run, "flight_events");
    assert_eq!(flight["rows"], 0, "{run}");
    assert_eq!(flight["skipped"], true, "{run}");
    assert_eq!(w.ids("SELECT id FROM gcs_events").await, [event]);
    assert_eq!(w.ids("SELECT id FROM message_log").await, [message]);
    assert_eq!(w.old_audits_left().await, 0, "the audit class still ran");
}

/// T10. The third batch's transaction fails: the run is `failed`, and the two committed batches
/// stay deleted, audited and counted.
#[tokio::test]
async fn a_failed_run_keeps_what_its_batches_committed() {
    let w = World::new().await;
    let now = w.now();
    w.audits(now - 1100 * DAY_MS, 3 * BATCH_ROWS as i64).await;
    w.write(format!(
        "CREATE TRIGGER third_batch_fails BEFORE INSERT ON audit_events
         WHEN NEW.kind = '{BATCH_AUDIT}'
             AND (SELECT COUNT(*) FROM audit_events WHERE kind = '{BATCH_AUDIT}') >= 2
         BEGIN SELECT RAISE(ABORT, 'test: third batch fails'); END;"
    ))
    .await;
    w.backup_at(now - HOUR_MS).await;

    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "failed", "{run}");
    assert_eq!(class(&run, "audit_events")["rows"], 2 * BATCH_ROWS, "{run}");
    assert_eq!(w.old_audits_left().await, BATCH_ROWS as i64);
    let batches = w.batch_audits().await;
    assert_eq!(batches.len(), 2, "{batches:?}");
    for (_, params) in &batches {
        assert_eq!(params["rows"], BATCH_ROWS, "{params}");
        assert_eq!(params["run_id"], run["id"], "{params}");
    }
}

/// T10b. The process stops between batches 2 and 3. At the next start the run is `interrupted`
/// with both batches counted and audited, and the next run deletes the rest.
#[tokio::test]
async fn an_interrupted_run_is_recorded_and_the_next_continues() {
    let mut w = World::paced().await;
    let now = w.now();
    w.audits(now - 1100 * DAY_MS, 3 * BATCH_ROWS as i64).await;
    w.backup_at(now - HOUR_MS).await;

    let started = w.run_now().await;
    let release = loop {
        let (_, release) = w.pace().next().await;
        if w.old_audits_left().await == BATCH_ROWS as i64 {
            break release;
        }
        let _ = release.send(());
    };
    stop_at_the_boundary(&w.retention, release).await;
    assert_eq!(
        w.old_audits_left().await,
        BATCH_ROWS as i64,
        "no batch after the stop"
    );

    w.reopen_after_stop().await;
    let last = w.status().await["last_run"].clone();
    assert_eq!(last["id"], started["id"], "{last}");
    assert_eq!(last["outcome"], "interrupted", "{last}");
    assert_eq!(
        class(&last, "audit_events")["rows"],
        2 * BATCH_ROWS,
        "{last}"
    );
    assert_eq!(w.batch_audits().await.len(), 2);
    assert_eq!(
        w.old_audits_left().await,
        BATCH_ROWS as i64,
        "the committed batches stay deleted"
    );

    w.backup_at(now - HOUR_MS).await;
    let next = w.until_ended(&w.run_now().await).await;
    assert_eq!(next["outcome"], "done", "{next}");
    assert_eq!(class(&next, "audit_events")["rows"], BATCH_ROWS, "{next}");
    assert_eq!(w.old_audits_left().await, 0);
}

/// T11. A second run while one runs is refused.
#[tokio::test]
async fn one_retention_run_at_a_time() {
    let w = World::paced().await;
    let now = w.now();
    w.audits(now - 1100 * DAY_MS, BATCH_ROWS as i64 + 1).await;
    w.backup_at(now - HOUR_MS).await;

    let started = w.run_now().await;
    let (_, release) = w.pace().next().await;
    let (status, refused) = w.call("POST", "/retention/run", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retention_running", "{refused}");

    w.pace().release_all();
    let _ = release.send(());
    let run = w.until_ended(&started).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(w.old_audits_left().await, 0);
}

/// No vehicle on any link.
struct NoVehicles(watch::Sender<FleetSnapshot>);

impl VehicleStates for NoVehicles {
    fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
        None
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

/// No companion is paired.
struct NoCompanion;

impl CompanionSortiesPort for NoCompanion {
    fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
        Box::pin(async { CompanionListing::NotPaired })
    }
}

impl CompanionFilesPort for NoCompanion {
    fn fetch(&self, _: Sysid, _: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async { Err(ChunkError::Unreachable) })
    }
}

impl CompanionReleasePort for NoCompanion {
    fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
        None
    }

    fn release(
        &self,
        _: Sysid,
        _: &DeviceId,
        _: &SortieId,
        _: std::num::NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        Box::pin(async { Err(ReleaseCallError::NotPaired) })
    }
}

const SORTIE_TABLES: [&str; 5] = [
    "SELECT COUNT(*) FROM retrieval_jobs",
    "SELECT COUNT(*) FROM sortie_releases",
    "SELECT COUNT(*) FROM sortie_deletions",
    "SELECT COUNT(*) FROM sorties",
    "SELECT COUNT(*) FROM sortie_files",
];

/// T15 and P4. With every policy at its minimum and every row past it, a run deletes no job,
/// sortie, file, release or tombstone row, and the deletion candidates are unchanged.
#[tokio::test]
async fn retention_respects_unretrieved() {
    const A: &str = "3-20251208T101500Z";
    const B: &str = "3-20251208T111500Z";
    const D: &str = "3-20251208T121500Z";
    let w = World::new().await;
    let now = w.now();
    let aged = now - 400 * DAY_MS;
    w.hold(A, Some(3), Some(aged - HOUR_MS), Some(aged), aged)
        .await;
    w.hold(B, Some(3), Some(aged - HOUR_MS), Some(aged), aged)
        .await;
    w.hold(D, Some(3), None, None, now - 500 * DAY_MS).await;
    w.write(format!(
        "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin, end_reason,
             holding, files_json, total_bytes, state, reason, created_at_ms, updated_at_ms)
         VALUES
             ('{DEVICE}', '{B}', 3, 1, 'real', 'disarm', 'all', '[]', 300, 'interrupted',
                 'companion_unreachable', {old}, {old}),
             ('{DEVICE}', '{A}', 3, 1, 'real', 'disarm', 'all', '[]', 300, 'verified', NULL,
                 {old}, {old});
         INSERT INTO sortie_releases (device_id, sortie_id, generation, sysid, state, reason,
             file_count, total_bytes, attempt, requested_by, requested_at_ms, answered_at_ms)
         VALUES ('{DEVICE}', '{A}', 1, 3, 'refused', 'vehicle_still_lists', 3, 300, 1,
             'user:admin', {old}, {old});
         INSERT INTO sortie_deletions (device_id, sortie_id, generation, sysid, origin, file_count,
             bytes, reason, deleted_by, deleted_at_ms)
         VALUES ('{DEVICE}', '3-20241208T101500Z', 1, 3, 'real', 3, 300, '시험 비행',
             'user:admin', {old});",
        old = now - 3000 * DAY_MS,
    ))
    .await;
    w.event(now - 3000 * DAY_MS, Some(4)).await;
    w.message(now - 3000 * DAY_MS, 4).await;
    w.event(now, None).await;
    w.message(now, 4).await;
    w.audit(now - 3000 * DAY_MS).await;

    let fleet = Arc::new(NoVehicles(watch::channel(Arc::new(BTreeMap::new())).0));
    let retrievals = Retrievals::open(RetrievalParts {
        store: w.store.clone(),
        archive: Archive::new(w.dir.path().join("var").join(ARCHIVE_DIR)),
        guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
        vehicles: fleet,
        listings: Arc::new(NoCompanion),
        files: Arc::new(NoCompanion),
        releases: Arc::new(NoCompanion),
        on_indexed: Arc::new(|| {}),
        on_deleted: Arc::new(|| {}),
        chunk_bytes: CHUNK_BYTES,
    })
    .await
    .unwrap();
    let deletions = Deletions::new(DeletionParts {
        retrievals: retrievals.clone(),
        release_readers: None,
        after_commit: None,
    });
    let (records, _) = Api::new(ApiContext::new(w.store.clone(), Arc::new(Admin)))
        .nest(OPS_API, ops_records::deletion_routes(deletions))
        .into_parts();
    let candidates = || async {
        let request = Request::get(format!(
            "{OPS_API}/sorties/deletion-candidates?older_than_days=365"
        ))
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
        let (status, page) = answer(records.clone(), request).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| candidate["sortie_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(candidates().await, [D, A], "B is open");
    let mut before = Vec::new();
    for sql in SORTIE_TABLES {
        before.push(w.scalar(sql).await);
    }

    w.set_policy(json!(90), json!(365)).await;
    w.backup_at(now - HOUR_MS).await;
    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(
        class(&run, "flight_events")["rows"],
        2,
        "the run deleted: {run}"
    );
    assert_eq!(w.old_audits_left().await, 0, "the run deleted audit rows");

    for (sql, rows) in SORTIE_TABLES.into_iter().zip(before) {
        assert_eq!(w.scalar(sql).await, rows, "{sql}");
    }
    assert_eq!(
        candidates().await,
        [D, A],
        "still the oldest held, B still open"
    );
    retrievals.stop().await;
}

/// T18. Flight events and vehicle messages inside a held sortie's armed window of their own
/// sysid stay; the rest past the cutoff go. A sortie with no arm time protects nothing.
#[tokio::test]
async fn events_inside_a_held_sortie_are_kept() {
    let w = World::new().await;
    let now = w.now();
    let armed = now - 500 * DAY_MS;
    let disarmed = armed + HOUR_MS;
    w.hold(
        "3-20250801T101500Z",
        Some(3),
        Some(armed),
        Some(disarmed),
        disarmed,
    )
    .await;
    w.hold("5-20250801T101500Z", Some(5), None, Some(armed), armed)
        .await;
    let inside = armed + HOUR_MS / 2;
    let kept_event = w.event(inside, Some(3)).await;
    w.event(disarmed + HOUR_MS, Some(3)).await;
    w.event(inside, Some(4)).await;
    w.event(inside, None).await;
    w.event(armed, Some(5)).await;
    let kept_message = w.message(inside, 3).await;
    w.message(disarmed + HOUR_MS, 3).await;
    w.message(inside, 4).await;
    let newest_event = w.event(now, None).await;
    let newest_message = w.message(now, 3).await;
    w.backup_at(now - HOUR_MS).await;

    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(
        w.ids("SELECT id FROM gcs_events ORDER BY id").await,
        [kept_event, newest_event],
        "only sysid 3's event inside its own window and the table's newest row stay"
    );
    assert_eq!(
        w.ids("SELECT id FROM message_log ORDER BY id").await,
        [kept_message, newest_message],
        "only sysid 3's message inside its own window and the table's newest row stay"
    );
    assert_eq!(class(&run, "flight_events")["rows"], 6, "{run}");
}

/// T19. A row goes only when its id is at or below the backup's watermark for its table, and a
/// backup without watermarks counts as no backup.
#[tokio::test]
async fn retention_deletes_only_rows_the_backup_holds() {
    let w = World::new().await;
    let now = w.now();
    for id in 90..=110 {
        w.event_with_id(id, now - 400 * DAY_MS).await;
        w.message_with_id(id, now - 400 * DAY_MS).await;
        w.audit_with_id(id, now - 1100 * DAY_MS).await;
    }
    w.edit_backup(|facts| {
        *facts = BackupFacts {
            last_success_at_ms: Some(now - HOUR_MS),
            running: false,
            watermarks: None,
        };
    });
    w.assert_deferred("backup_missing").await;
    assert_eq!(w.scalar("SELECT COUNT(*) FROM gcs_events").await, 21);

    w.edit_backup(|facts| {
        facts.watermarks = Some(Watermarks {
            gcs_events: 100,
            message_log: 100,
            audit_events: 100,
        });
    });
    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    let after: Vec<i64> = (101..=110).collect();
    assert_eq!(w.ids("SELECT id FROM gcs_events ORDER BY id").await, after);
    assert_eq!(w.ids("SELECT id FROM message_log ORDER BY id").await, after);
    assert_eq!(
        w.ids("SELECT id FROM audit_events WHERE kind = 'test.old' ORDER BY id")
            .await,
        after
    );
    assert_eq!(class(&run, "flight_events")["rows"], 22, "{run}");
    assert_eq!(class(&run, "audit_events")["rows"], 11, "{run}");
}

/// T20. When every flight row is past the cutoff and inside the backup, the newest row of
/// `gcs_events` and of `message_log` still stays, so SQLite cannot hand a deleted id to the next
/// row below the backup's watermark.
#[tokio::test]
async fn the_newest_row_of_each_flight_table_stays() {
    let w = World::new().await;
    let now = w.now();
    for _ in 0..3 {
        w.event(now - 400 * DAY_MS, Some(3)).await;
        w.message(now - 400 * DAY_MS, 3).await;
    }
    let newest_event = w.event(now - 400 * DAY_MS, None).await;
    let newest_message = w.message(now - 400 * DAY_MS, 3).await;
    w.backup_at(now - HOUR_MS).await;

    let run = w.until_ended(&w.run_now().await).await;
    assert_eq!(run["outcome"], "done", "{run}");
    assert_eq!(
        w.ids("SELECT id FROM gcs_events ORDER BY id").await,
        [newest_event],
        "every event but the newest went"
    );
    assert_eq!(
        w.ids("SELECT id FROM message_log ORDER BY id").await,
        [newest_message],
        "every message but the newest went"
    );
    assert_eq!(class(&run, "flight_events")["rows"], 6, "{run}");
    assert!(
        w.event(now, None).await > newest_event,
        "the next event's id is above the backup's watermark"
    );
    assert!(
        w.message(now, 3).await > newest_message,
        "the next message's id is above the backup's watermark"
    );
}
