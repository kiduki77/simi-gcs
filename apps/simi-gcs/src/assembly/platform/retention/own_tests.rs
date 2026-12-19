//! Implementer-owned G6-10b rows: T12, T13, T16, T17, S1, S2, S3. The wall clock, the backup
//! port and the free space are injected; no assertion depends on how fast the machine is.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use simi_store::Durability;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::assembly::platform::settings::{self, BackupSettings};

const MINUTE_MS: i64 = 60_000;
const GIB: u64 = 1 << 30;

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".into(),
        role: Role::Admin,
    }
}

struct Rig {
    dir: TempDir,
    store: Store,
    wall: Arc<AtomicI64>,
    backup: Arc<Mutex<BackupFacts>>,
    /// `None` reads as an I/O error.
    free: Arc<Mutex<Option<u64>>>,
    recorder: ops_records::Recorder,
}

impl Rig {
    async fn new() -> Rig {
        let dir = TempDir::new().unwrap();
        let var = dir.path().join("var");
        std::fs::create_dir_all(&var).unwrap();
        let store = Store::open(&var.join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                ops_records::MIGRATIONS,
                settings::MIGRATIONS,
                MIGRATIONS,
            ])
            .await
            .unwrap();
        Rig {
            recorder: ops_records::Recorder::spawn(store.clone()),
            dir,
            store,
            wall: Arc::new(AtomicI64::new(system_ms())),
            backup: Arc::new(Mutex::new(BackupFacts::default())),
            free: Arc::new(Mutex::new(Some(100 * GIB))),
        }
    }

    /// A new process on the same database.
    async fn open(&self, between_batches: Option<BetweenBatches>) -> Retention {
        let (wall, backup, free) = (
            Arc::clone(&self.wall),
            Arc::clone(&self.backup),
            Arc::clone(&self.free),
        );
        Retention::open(RetentionParts {
            store: self.store.clone(),
            settings: Settings::new(self.store.clone()),
            var: self.dir.path().join("var"),
            recorder: self.recorder.clone(),
            backup: Arc::new(move || *backup.lock().unwrap()),
            disk_space: Arc::new(move || match *free.lock().unwrap() {
                Some(free_bytes) => Ok(DiskSpace {
                    free_bytes,
                    total_bytes: 500 * GIB,
                }),
                None => Err(std::io::Error::other("test: unreadable")),
            }),
            wall_ms: Arc::new(move || wall.load(Ordering::SeqCst)),
            between_batches,
        })
        .await
        .unwrap()
    }

    fn now(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }

    fn advance(&self, by_ms: i64) {
        self.wall.fetch_add(by_ms, Ordering::SeqCst);
    }

    /// A backup that just succeeded and holds every row written so far.
    async fn backup_now(&self) {
        let watermarks = self
            .store
            .read(|conn| {
                let max = |table: &str| -> Result<i64, StoreError> {
                    Ok(conn.query_row(
                        &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
                        [],
                        |row| row.get(0),
                    )?)
                };
                Ok::<_, StoreError>(Watermarks {
                    gcs_events: max("gcs_events")?,
                    message_log: max("message_log")?,
                    audit_events: max("audit_events")?,
                })
            })
            .await
            .unwrap();
        *self.backup.lock().unwrap() = BackupFacts {
            last_success_at_ms: Some(self.now()),
            running: false,
            watermarks: Some(watermarks),
        };
    }

    async fn audits(&self, at_ms: i64, count: i64) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
                     INSERT INTO audit_events (at, actor, kind, target, params_json, result)
                     SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch'), 'user:x',
                         'test.old', '/x', '{}', 'accepted' FROM n",
                    (at_ms, count),
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn scalar(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    async fn runs(&self) -> Vec<RetentionRun> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(&format!("{RUN_COLUMNS} ORDER BY id"))?;
                let runs = statement
                    .query_map([], run_from_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(runs)
            })
            .await
            .unwrap()
    }

    async fn until_ended(&self, retention: &Retention, id: i64) -> RetentionRun {
        loop {
            let run = self
                .runs()
                .await
                .into_iter()
                .find(|run| run.id == id)
                .unwrap();
            if run.outcome != RetentionOutcome::Running
                && retention
                    .inner
                    .run
                    .lock()
                    .await
                    .as_ref()
                    .is_none_or(JoinHandle::is_finished)
            {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn events(&self, kind: &'static str) -> Vec<serde_json::Value> {
        self.recorder.flush().await;
        self.store
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT params_json FROM gcs_events WHERE kind = ?1 ORDER BY id")?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .iter()
            .map(|params| serde_json::from_str(params).unwrap())
            .collect()
    }
}

/// T12, the rule. Due when no `done` run finished in the last 24 h by the wall clock; a negative
/// age is due; a failed run waits 1 h from its start.
#[test]
fn the_schedule_is_due_daily_by_the_wall_clock() {
    let now = 1_000 * DAY_MS;
    assert!(due(now, None, None), "never ran");
    assert!(!due(now, Some(now - 2 * HOUR_MS), None), "ran 2 h ago");
    assert!(!due(now, Some(now - DAY_MS + 1), None));
    assert!(due(now, Some(now - DAY_MS), None), "ran 24 h ago");
    assert!(
        due(now, Some(now + HOUR_MS), None),
        "a done run in the future is due"
    );
    assert!(
        !due(now, Some(now - 2 * DAY_MS), Some(now - 30 * MINUTE_MS)),
        "failed 30 min ago"
    );
    assert!(
        due(now, Some(now - 2 * DAY_MS), Some(now - HOUR_MS)),
        "failed 1 h ago"
    );
}

/// T12 across restarts. A restart 2 h after a done run does not run again; within one process
/// the monotonic spacing holds even when the wall clock jumps a day.
#[tokio::test]
async fn the_schedule_runs_daily_across_restarts() {
    let rig = Rig::new().await;
    let retention = rig.open(None).await;
    rig.backup_now().await;
    retention.inner.tick().await;
    let first = rig.runs().await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].trigger, RetentionTrigger::Schedule);
    let first = rig.until_ended(&retention, first[0].id).await;
    assert_eq!(first.outcome, RetentionOutcome::Done, "{first:?}");

    rig.advance(25 * HOUR_MS);
    rig.backup_now().await;
    retention.inner.tick().await;
    assert_eq!(rig.runs().await.len(), 1, "20 h apart within one process");

    rig.wall.store(
        first.finished_at_ms.unwrap() + 2 * HOUR_MS,
        Ordering::SeqCst,
    );
    rig.backup_now().await;
    let restarted = rig.open(None).await;
    restarted.inner.tick().await;
    assert_eq!(
        rig.runs().await.len(),
        1,
        "a restart 2 h later does not run again"
    );

    rig.advance(23 * HOUR_MS);
    rig.backup_now().await;
    let next_day = rig.open(None).await;
    next_day.inner.tick().await;
    let runs = rig.runs().await;
    assert_eq!(runs.len(), 2, "a day later it runs: {runs:?}");
    rig.until_ended(&next_day, runs[1].id).await;
}

/// T16. Ticks with no backup update one deferral row; a later run starts a new row.
#[tokio::test]
async fn deferrals_update_one_row_per_episode() {
    let rig = Rig::new().await;
    let retention = rig.open(None).await;
    for _ in 0..12 {
        retention.inner.tick().await;
        rig.advance(10 * MINUTE_MS);
    }
    let runs = rig.runs().await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].outcome, RetentionOutcome::Deferred);
    assert_eq!(runs[0].deferred, Some(RetentionDeferral::BackupMissing));
    assert_eq!(runs[0].attempts, 12);
    assert_eq!(
        runs[0].finished_at_ms,
        Some(rig.now() - 10 * MINUTE_MS),
        "the last tick"
    );

    rig.backup_now().await;
    retention.inner.tick().await;
    let runs = rig.runs().await;
    assert_eq!(runs.len(), 2, "{runs:?}");
    let run = rig.until_ended(&retention, runs[1].id).await;
    assert_eq!(run.outcome, RetentionOutcome::Done);
    assert_eq!(run.attempts, 1);
}

type Held = mpsc::UnboundedReceiver<(u32, oneshot::Sender<()>)>;

fn paced() -> (BetweenBatches, Held) {
    let (calls, held) = mpsc::unbounded_channel();
    let hook: BetweenBatches = Arc::new(move |batches| {
        let (release, released) = oneshot::channel();
        let _ = calls.send((batches, release));
        Box::pin(async move {
            let _ = released.await;
        })
    });
    (hook, held)
}

/// T13 and T17. Batches of 5000, each its own transaction with its own audit row; a write
/// queued during the run completes while the run waits; a policy change mid-run does not move
/// the cutoffs the run started with.
#[tokio::test]
async fn a_large_run_deletes_in_batches_with_the_policy_it_started_with() {
    let (hook, mut held) = paced();
    let rig = Rig::new().await;
    let retention = rig.open(Some(hook)).await;
    let now = rig.now();
    rig.audits(now - 1100 * DAY_MS, 2 * BATCH_ROWS as i64 + 7)
        .await;
    rig.audits(now - 1090 * DAY_MS, 3).await;
    rig.backup_now().await;

    let run = retention
        .inner
        .start(Trigger::Person(admin()))
        .await
        .unwrap();
    let (batches, release) = held.recv().await.unwrap();
    assert_eq!(batches, 1);
    let saved = retention
        .inner
        .parts
        .settings
        .read(SettingsSection::Backup)
        .await
        .unwrap();
    let policy = RetentionSettings {
        audit_events_days: Some(365),
        ..RetentionSettings::default()
    };
    retention
        .inner
        .parts
        .settings
        .write(
            admin(),
            saved.version,
            SectionSettings::Backup(BackupSettings {
                retention: policy,
                ..BackupSettings::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        rig.scalar("SELECT COUNT(*) FROM audit_events WHERE kind = 'platform.settings.put'")
            .await,
        1,
        "a write queued during the run completed"
    );
    release.send(()).unwrap();
    tokio::spawn(async move {
        while let Some((_, release)) = held.recv().await {
            let _ = release.send(());
        }
    });

    let run = rig.until_ended(&retention, run.id).await;
    assert_eq!(run.outcome, RetentionOutcome::Done, "{run:?}");
    let audit = run
        .deleted
        .iter()
        .find(|class| class.class == RetentionClass::AuditEvents)
        .unwrap();
    assert_eq!(
        audit.cutoff_ms,
        Some(now - 1095 * DAY_MS),
        "the cutoff of the start"
    );
    assert_eq!(audit.rows, 2 * BATCH_ROWS as u64 + 7);
    assert_eq!(
        rig.scalar("SELECT COUNT(*) FROM audit_events WHERE kind = 'test.old'")
            .await,
        3
    );
    let rows: Vec<i64> = rig
        .store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT json_extract(params_json, '$.rows') FROM audit_events
                 WHERE kind = 'platform.retention_batch' ORDER BY id",
            )?;
            let rows = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        rows,
        [BATCH_ROWS as i64, BATCH_ROWS as i64, 7],
        "one audit row per batch"
    );
}

/// S1. Bytes and files per storage area; a second read within 5 min is the same measurement.
#[tokio::test]
async fn storage_usage_by_area() {
    let rig = Rig::new().await;
    let retention = rig.open(None).await;
    let var = rig.dir.path().join("var");
    std::fs::create_dir_all(var.join("sorties/dx-1/s/g1")).unwrap();
    std::fs::write(var.join("sorties/dx-1/s/g1/a.bin"), [0u8; 100]).unwrap();
    std::fs::write(var.join("sorties/dx-1/s/g1/b.bin"), [0u8; 50]).unwrap();
    let models = var.join(fleet_models::ARTIFACT_DIR);
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(models.join("m.onnx"), [0u8; 7]).unwrap();

    let usage = retention.inner.status().await.unwrap().storage;
    let names: Vec<StorageAreaName> = usage.areas.iter().map(|area| area.area).collect();
    assert_eq!(
        names,
        [
            StorageAreaName::Sorties,
            StorageAreaName::SortieCache,
            StorageAreaName::Database,
            StorageAreaName::Models,
            StorageAreaName::Terrain,
            StorageAreaName::WorldPackages,
            StorageAreaName::Basemap,
        ]
    );
    let area = |name| usage.areas.iter().find(|area| area.area == name).unwrap();
    assert_eq!(
        (
            area(StorageAreaName::Sorties).bytes,
            area(StorageAreaName::Sorties).files
        ),
        (150, 2)
    );
    assert_eq!(
        (
            area(StorageAreaName::Models).bytes,
            area(StorageAreaName::Models).files
        ),
        (7, 1)
    );
    assert!(area(StorageAreaName::Database).bytes > 0, "gcs.db");
    assert_eq!(usage.free_bytes, Some(100 * GIB));
    assert_eq!(usage.total_bytes, Some(500 * GIB));
    assert_eq!(usage.disk_low, Some(false));
    assert_eq!(usage.disk_low_below_bytes, 20 * GIB);

    std::fs::write(var.join("sorties/dx-1/s/g1/c.bin"), [0u8; 1]).unwrap();
    rig.advance(4 * MINUTE_MS);
    let again = retention.inner.status().await.unwrap().storage;
    assert_eq!(
        again.measured_at_ms, usage.measured_at_ms,
        "the same measurement"
    );
    rig.advance(2 * MINUTE_MS);
    let later = retention.inner.status().await.unwrap().storage;
    assert!(later.measured_at_ms > usage.measured_at_ms);
    assert_eq!(later.areas[0].files, 3);
}

/// S2. One `storage_low` per episode, and one `storage_recovered` once free space is above the
/// threshold plus 10%.
#[tokio::test]
async fn disk_low_raises_one_event_until_it_recovers() {
    let rig = Rig::new().await;
    let retention = rig.open(None).await;
    *rig.free.lock().unwrap() = Some(10 * GIB);
    for _ in 0..3 {
        retention.inner.tick().await;
    }
    assert_eq!(
        rig.events("storage_low").await,
        [serde_json::json!({ "free_bytes": 10 * GIB, "threshold_bytes": 20 * GIB })]
    );
    assert_eq!(
        retention.inner.status().await.unwrap().storage.disk_low,
        Some(true)
    );

    *rig.free.lock().unwrap() = Some(21 * GIB);
    retention.inner.tick().await;
    assert!(
        rig.events("storage_recovered").await.is_empty(),
        "below threshold plus 10%"
    );

    *rig.free.lock().unwrap() = Some(23 * GIB);
    retention.inner.tick().await;
    retention.inner.tick().await;
    assert_eq!(
        rig.events("storage_recovered").await,
        [serde_json::json!({ "free_bytes": 23 * GIB })]
    );
    assert_eq!(rig.events("storage_low").await.len(), 1);
    rig.advance(6 * MINUTE_MS);
    assert_eq!(
        retention.inner.status().await.unwrap().storage.disk_low,
        Some(false)
    );
}

/// S3. Free space that cannot be read is unknown, never fine, and raises no notice.
#[tokio::test]
async fn unreadable_free_space_is_unknown_not_fine() {
    let rig = Rig::new().await;
    let retention = rig.open(None).await;
    *rig.free.lock().unwrap() = None;
    retention.inner.tick().await;
    let usage = retention.inner.status().await.unwrap().storage;
    assert_eq!(usage.free_bytes, None);
    assert_eq!(usage.total_bytes, None);
    assert_eq!(usage.disk_low, None);
    assert!(rig.events("storage_low").await.is_empty());
    assert!(rig.events("storage_recovered").await.is_empty());
}
