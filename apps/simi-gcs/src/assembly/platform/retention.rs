//! Retention policy and runs, file usage per storage area, and the disk-low notice (spec PLT-24).
//!
//! A run deletes rows of the closed class registry only (`flight_events` over `gcs_events` and
//! `message_log`, `audit_events`), through the owner crates' prune functions. It runs only while
//! the newest successful backup is 0 to 24 h old, and deletes a row only when it is past its
//! class cutoff and its id is at or below that backup's watermark for its table. Each batch
//! commits its deletions, its audit row and its count in one transaction, so a crash at any point
//! leaves a record of exactly what went. Sorties and their files are never deleted here; the
//! deletion candidates route of ops-records lists them for a person.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::Stamp;
use ops_records::{FlightIds, GcsEvent, RecordOrigin};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, EventKind, Params, Role,
    RouteSpec, Routes,
};
use simi_store::rusqlite::{self, OptionalExtension, Transaction};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use utoipa::ToSchema;

use super::settings::{
    AUDIT_EVENTS_DAYS, DEFAULT_AUDIT_EVENTS_DAYS, DEFAULT_FLIGHT_EVENTS_DAYS, FLIGHT_EVENTS_DAYS,
    RetentionSettings, SectionSettings, Settings, SettingsSection,
};
use crate::assembly::PLATFORM_API;

/// The `retention_runs` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_retention", ["0003_retention_runs"]);

/// Rows one batch transaction deletes at most.
pub const BATCH_ROWS: usize = 5_000;

/// How often the monitor checks the schedule and the free space.
pub const TICK: Duration = Duration::from_secs(10 * 60);

const BATCH_AUDIT: EventKind = EventKind::setting("platform.retention_batch");
const SYSTEM_NAME: &str = "retention";
const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// The backup must hold every row a run deletes, so it may be at most this old.
const BACKUP_FRESH_MS: i64 = 24 * HOUR_MS;
/// A run is due when no run finished `done` within this long by the wall clock.
const DUE_AFTER_MS: i64 = 24 * HOUR_MS;
/// A failed run is tried again no sooner than this after it started.
const FAILED_RETRY_MS: i64 = HOUR_MS;
/// Within one process, runs are at least this far apart by the monotonic clock, so a wall clock
/// that jumps cannot make the schedule run again and again.
const DONE_SPACING: Duration = Duration::from_secs(20 * 3600);
const FAILED_SPACING: Duration = Duration::from_secs(3600);
/// A request within this long of the last measurement gets that measurement.
const USAGE_FRESH_MS: i64 = 5 * 60_000;
/// The monitor measures again when the last measurement is older than this.
const USAGE_EVERY_MS: i64 = HOUR_MS;
const KEPT_RUNS: i64 = 100;

/// The highest id of each retained table when a backup was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watermarks {
    pub gcs_events: i64,
    pub message_log: i64,
    pub audit_events: i64,
}

/// What the backup feature reports about the newest successful backup by sequence, never by
/// `MAX(stamp)`. G6-10 wires "no backup"; G8-01 replaces the port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupFacts {
    pub last_success_at_ms: Option<i64>,
    pub running: bool,
    pub watermarks: Option<Watermarks>,
}

pub type BackupPort = Arc<dyn Fn() -> BackupFacts + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Free and total space of the volume that holds `var`.
pub type DiskSpacePort = Arc<dyn Fn() -> std::io::Result<DiskSpace> + Send + Sync>;

/// Unix milliseconds. Stamps and cutoffs read it; the schedule's spacing uses
/// `tokio::time::Instant`.
pub type WallClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Awaited after each batch commits, with the number of batches committed so far in the run.
pub type BetweenBatches = Arc<dyn Fn(u32) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct RetentionParts {
    /// `gcs.db` with this module's, `simi_http`'s, `ops_records`' and the settings' migrations.
    pub store: Store,
    /// The policy is the backup section's `retention`.
    pub settings: Settings,
    /// The storage areas live under it.
    pub var: PathBuf,
    /// `storage_low` and `storage_recovered` go to the GCS event log.
    pub recorder: ops_records::Recorder,
    pub backup: BackupPort,
    pub disk_space: DiskSpacePort,
    pub wall_ms: WallClock,
    /// `None` in the product.
    pub between_batches: Option<BetweenBatches>,
}

impl RetentionParts {
    /// What `main` wires: no backup until G8-01, the free space of `var`'s volume, and the system
    /// clock.
    pub fn product(store: Store, var: &Path, recorder: ops_records::Recorder) -> RetentionParts {
        let volume = var.to_owned();
        RetentionParts {
            settings: Settings::new(store.clone()),
            store,
            var: var.to_owned(),
            recorder,
            backup: Arc::new(BackupFacts::default),
            disk_space: Arc::new(move || {
                Ok(DiskSpace {
                    free_bytes: fs4::available_space(&volume)?,
                    total_bytes: fs4::total_space(&volume)?,
                })
            }),
            wall_ms: Arc::new(system_ms),
            between_batches: None,
        }
    }
}

fn system_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// The retention runs and their monitor. Cheap to clone.
#[derive(Clone)]
pub struct Retention {
    inner: Arc<Inner>,
}

struct Inner {
    parts: RetentionParts,
    stop: watch::Sender<bool>,
    monitor: Mutex<Option<JoinHandle<()>>>,
    /// The run task. Held across a start, so two starts never both pass the "none runs" check.
    run: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// The monotonic time before which the schedule starts no run.
    not_before: Mutex<Option<Instant>>,
    /// Whether a disk-low episode is open: `storage_low` was recorded and `storage_recovered`
    /// was not yet.
    disk_low: Mutex<bool>,
    usage: Mutex<Option<StorageUsage>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who started a run, and so who its batch audit rows name.
#[derive(Clone)]
enum Trigger {
    Person(Actor),
    Schedule,
}

impl Trigger {
    fn kind(&self) -> RetentionTrigger {
        match self {
            Trigger::Person(_) => RetentionTrigger::Person,
            Trigger::Schedule => RetentionTrigger::Schedule,
        }
    }

    fn actor(&self) -> Option<String> {
        match self {
            Trigger::Person(actor) => Some(Actor::audit_name(Some(actor))),
            Trigger::Schedule => None,
        }
    }
}

/// A run as it goes: its row id, who started it, and what each class has deleted so far.
struct Run {
    id: i64,
    trigger: Trigger,
    watermarks: Watermarks,
    deleted: Vec<ClassDeletion>,
    started: Instant,
}

enum Ended {
    Done,
    Stopped,
}

/// The watermarks a run may delete up to, or why no run may go now.
fn gate(facts: BackupFacts, now_ms: i64) -> Result<Watermarks, RetentionDeferral> {
    if facts.running {
        return Err(RetentionDeferral::BackupRunning);
    }
    let (Some(at_ms), Some(watermarks)) = (facts.last_success_at_ms, facts.watermarks) else {
        return Err(RetentionDeferral::BackupMissing);
    };
    let age = now_ms.saturating_sub(at_ms);
    if age < 0 {
        Err(RetentionDeferral::BackupInFuture)
    } else if age > BACKUP_FRESH_MS {
        Err(RetentionDeferral::BackupDue)
    } else {
        Ok(watermarks)
    }
}

/// Whether the schedule should start a run, by the wall clock and the run history. A negative
/// age is due; the backup gate then decides.
fn due(
    now_ms: i64,
    last_done_finished_ms: Option<i64>,
    last_failed_started_ms: Option<i64>,
) -> bool {
    let within = |at: i64, span: i64| (0..span).contains(&now_ms.saturating_sub(at));
    if last_failed_started_ms.is_some_and(|started| within(started, FAILED_RETRY_MS)) {
        return false;
    }
    !last_done_finished_ms.is_some_and(|finished| within(finished, DUE_AFTER_MS))
}

/// One row per class: the registry closed over the owner crates' prune functions, then the
/// classes nothing here deletes.
fn class_views(policy: &RetentionSettings) -> Vec<RetentionClassView> {
    let adjustable =
        |class, keep_days, default, range: std::ops::RangeInclusive<u32>| RetentionClassView {
            class,
            keep_days,
            default_days: Some(default),
            min_days: Some(*range.start()),
            max_days: Some(*range.end()),
            adjustable: true,
        };
    let fixed = |class| RetentionClassView {
        class,
        keep_days: None,
        default_days: None,
        min_days: None,
        max_days: None,
        adjustable: false,
    };
    vec![
        adjustable(
            RetentionClass::FlightEvents,
            policy.flight_events_days,
            DEFAULT_FLIGHT_EVENTS_DAYS,
            FLIGHT_EVENTS_DAYS,
        ),
        adjustable(
            RetentionClass::AuditEvents,
            policy.audit_events_days,
            DEFAULT_AUDIT_EVENTS_DAYS,
            AUDIT_EVENTS_DAYS,
        ),
        fixed(RetentionClass::Sorties),
        fixed(RetentionClass::DataLineage),
    ]
}

/// The classes a run deletes from, with the cutoffs it computes once at its start.
fn plan(policy: &RetentionSettings, now_ms: i64) -> Vec<ClassDeletion> {
    let class = |class, keep_days: Option<u32>| ClassDeletion {
        class,
        rows: 0,
        skipped: keep_days.is_none(),
        cutoff_ms: keep_days.map(|days| now_ms - i64::from(days) * DAY_MS),
    };
    vec![
        class(RetentionClass::FlightEvents, policy.flight_events_days),
        class(RetentionClass::AuditEvents, policy.audit_events_days),
    ]
}

impl Retention {
    /// Marks a run the last process left `running` as `interrupted`.
    pub async fn open(parts: RetentionParts) -> Result<Retention, StoreError> {
        parts
            .store
            .write(Durability::Normal, |tx| {
                tx.execute(
                    "UPDATE retention_runs SET outcome = 'interrupted' WHERE outcome = 'running'",
                    [],
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        Ok(Retention {
            inner: Arc::new(Inner {
                parts,
                stop: watch::channel(false).0,
                monitor: Mutex::new(None),
                run: tokio::sync::Mutex::new(None),
                not_before: Mutex::new(None),
                disk_low: Mutex::new(false),
                usage: Mutex::new(None),
            }),
        })
    }

    /// Ticks once at once, then every 10 min, until [`Retention::stop`].
    pub fn spawn_monitor(&self) {
        let inner = Arc::clone(&self.inner);
        let task = tokio::spawn(async move {
            let mut stopped = inner.stop.subscribe();
            loop {
                inner.tick().await;
                tokio::select! {
                    () = tokio::time::sleep(TICK) => {}
                    _ = stopped.wait_for(|stopped| *stopped) => return,
                }
            }
        });
        *lock(&self.inner.monitor) = Some(task);
    }

    /// Stops the monitor and any run. A run ends at its next batch boundary. Resolves once
    /// nothing of the retention writes to the store any more, so the store may close.
    pub async fn stop(&self) {
        self.inner.stop.send_replace(true);
        let monitor = lock(&self.inner.monitor).take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
        let run = self.inner.run.lock().await.take();
        if let Some(run) = run {
            let _ = run.await;
        }
    }
}

impl Inner {
    fn now_ms(&self) -> i64 {
        (self.parts.wall_ms)()
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    async fn policy(&self) -> Result<RetentionSettings, RetentionError> {
        match self.parts.settings.read(SettingsSection::Backup).await {
            Ok(view) => match view.settings {
                SectionSettings::Backup(backup) => Ok(backup.retention),
                _ => unreachable!("the backup section reads as its own document"),
            },
            Err(error) => {
                tracing::error!(?error, "retention policy unreadable");
                Err(RetentionError::StoreUnavailable)
            }
        }
    }

    /// One monitor tick: the disk-low notice, the hourly usage measurement, then the schedule.
    async fn tick(self: &Arc<Self>) {
        let Ok(policy) = self.policy().await else {
            return;
        };
        let threshold = threshold_bytes(&policy);
        let space = (self.parts.disk_space)();
        self.observe_disk(space.as_ref().ok().copied(), threshold);
        let stale = lock(&self.usage).as_ref().is_none_or(|usage| {
            self.now_ms().saturating_sub(usage.measured_at_ms) >= USAGE_EVERY_MS
        });
        if stale {
            self.measure(threshold).await;
        }
        match self.schedule_due().await {
            Ok(true) => match self.start(Trigger::Schedule).await {
                Ok(_) | Err(RetentionError::Running | RetentionError::Deferred(_)) => {}
                Err(RetentionError::StoreUnavailable) => {
                    tracing::warn!("scheduled retention run not started");
                }
            },
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "retention schedule unreadable"),
        }
    }

    async fn schedule_due(&self) -> Result<bool, StoreError> {
        if lock(&self.not_before).is_some_and(|at| Instant::now() < at) {
            return Ok(false);
        }
        let (done, failed) = self
            .parts
            .store
            .read(|conn| {
                let done: Option<Option<i64>> = conn
                    .query_row(
                        "SELECT finished_at_ms FROM retention_runs WHERE outcome = 'done'
                         ORDER BY id DESC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?;
                let last: Option<(String, i64)> = conn
                    .query_row(
                        "SELECT outcome, started_at_ms FROM retention_runs
                         WHERE outcome != 'deferred' ORDER BY id DESC LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let failed = last
                    .filter(|(outcome, _)| outcome == "failed")
                    .map(|(_, started)| started);
                Ok::<_, StoreError>((done.flatten(), failed))
            })
            .await?;
        Ok(due(self.now_ms(), done, failed))
    }

    /// Starts a run, or records why it cannot. A person's refusal writes no row; the schedule's
    /// deferral updates the newest row while it is a deferral, so one episode is one row.
    async fn start(self: &Arc<Self>, trigger: Trigger) -> Result<RetentionRun, RetentionError> {
        let mut current = self.run.lock().await;
        if self.stopping() {
            return Err(RetentionError::StoreUnavailable);
        }
        if current.as_ref().is_some_and(|run| !run.is_finished()) {
            return Err(RetentionError::Running);
        }
        let policy = self.policy().await?;
        let now = self.now_ms();
        let watermarks = match gate((self.parts.backup)(), now) {
            Ok(watermarks) => watermarks,
            Err(reason) => {
                if matches!(trigger, Trigger::Schedule) {
                    self.record_deferral(reason, now).await?;
                }
                return Err(RetentionError::Deferred(reason));
            }
        };
        let deleted = plan(&policy, now);
        let (kind, actor, deleted_json) = (trigger.kind(), trigger.actor(), to_json(&deleted));
        let id = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO retention_runs (trigger, actor, started_at_ms, outcome, deleted_json)
                     VALUES (?1, ?2, ?3, 'running', ?4)",
                    (wire(&kind), &actor, now, &deleted_json),
                )?;
                let id = tx.last_insert_rowid();
                keep_newest_runs(tx)?;
                Ok::<_, StoreError>(id)
            })
            .await
            .map_err(RetentionError::from)?;
        let run = Run {
            id,
            trigger,
            watermarks,
            deleted,
            started: Instant::now(),
        };
        let started = RetentionRun {
            id,
            trigger: run.trigger.kind(),
            actor: run.trigger.actor(),
            started_at_ms: now,
            finished_at_ms: None,
            outcome: RetentionOutcome::Running,
            deferred: None,
            attempts: 1,
            deleted: run.deleted.clone(),
        };
        *current = Some(tokio::spawn(Arc::clone(self).execute(run)));
        Ok(started)
    }

    async fn record_deferral(
        &self,
        reason: RetentionDeferral,
        now: i64,
    ) -> Result<(), RetentionError> {
        self.parts
            .store
            .write(Durability::Normal, move |tx| {
                let newest: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT id, outcome FROM retention_runs ORDER BY id DESC LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                match newest {
                    Some((id, outcome)) if outcome == "deferred" => {
                        tx.execute(
                            "UPDATE retention_runs
                             SET deferred_reason = ?2, finished_at_ms = ?3, attempts = attempts + 1
                             WHERE id = ?1",
                            (id, wire(&reason), now),
                        )?;
                    }
                    _ => {
                        tx.execute(
                            "INSERT INTO retention_runs (trigger, started_at_ms, finished_at_ms,
                                 outcome, deferred_reason, deleted_json)
                             VALUES ('schedule', ?1, ?1, 'deferred', ?2, '[]')",
                            (now, wire(&reason)),
                        )?;
                        keep_newest_runs(tx)?;
                    }
                }
                Ok::<_, StoreError>(())
            })
            .await
            .map_err(RetentionError::from)
    }

    /// The run task: every class in turn, then its outcome. A stopped run stays `running` until
    /// the next start marks it `interrupted`.
    async fn execute(self: Arc<Self>, mut run: Run) {
        let ended = self.prune_all(&mut run).await;
        let (outcome, spacing) = match ended {
            Ok(Ended::Stopped) => return,
            Ok(Ended::Done) => (RetentionOutcome::Done, DONE_SPACING),
            Err(error) => {
                tracing::error!(%error, run = run.id, "retention run failed");
                (RetentionOutcome::Failed, FAILED_SPACING)
            }
        };
        *lock(&self.not_before) = Some(run.started + spacing);
        let (id, now) = (run.id, self.now_ms());
        let finished = self
            .parts
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE retention_runs SET outcome = ?2, finished_at_ms = ?3 WHERE id = ?1",
                    (id, wire(&outcome), now),
                )?;
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = finished {
            tracing::error!(%error, run = id, "retention run outcome not written");
        }
    }

    async fn prune_all(&self, run: &mut Run) -> Result<Ended, StoreError> {
        let mut batches = 0;
        let mut stopped = self.stop.subscribe();
        for index in 0..run.deleted.len() {
            let Some(cutoff_ms) = run.deleted[index].cutoff_ms else {
                continue;
            };
            let mut after = FlightIds::default();
            loop {
                if self.stopping() {
                    return Ok(Ended::Stopped);
                }
                let batch = self.batch(run, index, cutoff_ms, after).await?;
                if batch.deleted > 0 {
                    run.deleted[index].rows += batch.deleted as u64;
                    batches += 1;
                    if let Some(between) = &self.parts.between_batches {
                        tokio::select! {
                            () = between(batches) => {}
                            _ = stopped.wait_for(|stopped| *stopped) => return Ok(Ended::Stopped),
                        }
                    }
                }
                if batch.examined < BATCH_ROWS {
                    break;
                }
                after = batch.after;
            }
        }
        Ok(Ended::Done)
    }

    /// One transaction: up to [`BATCH_ROWS`] rows of one class, the audit row naming them, and
    /// the run's counts.
    async fn batch(
        &self,
        run: &Run,
        index: usize,
        cutoff_ms: i64,
        after: FlightIds,
    ) -> Result<ops_records::FlightPruned, StoreError> {
        let (id, trigger, watermarks) = (run.id, run.trigger.clone(), run.watermarks);
        let mut deleted = run.deleted.clone();
        self.parts
            .store
            .write(Durability::Normal, move |tx| {
                let class = deleted[index].class;
                let pruned = match class {
                    RetentionClass::FlightEvents => ops_records::prune_flight_events_before(
                        tx,
                        cutoff_ms,
                        FlightIds {
                            gcs_events: watermarks.gcs_events,
                            message_log: watermarks.message_log,
                        },
                        after,
                        BATCH_ROWS,
                    )?,
                    RetentionClass::AuditEvents => {
                        let cutoff = audit_stamp(tx, cutoff_ms)?;
                        let rows = simi_http::prune_audit_before(
                            tx,
                            &cutoff,
                            watermarks.audit_events,
                            BATCH_ROWS,
                        )?;
                        ops_records::FlightPruned {
                            deleted: rows,
                            examined: rows,
                            after,
                        }
                    }
                    RetentionClass::Sorties | RetentionClass::DataLineage => {
                        unreachable!("a run plans only the classes it deletes from")
                    }
                };
                if pruned.deleted == 0 {
                    return Ok(pruned);
                }
                let params = serde_json::json!({
                    "run_id": id,
                    "trigger": trigger.kind(),
                    "class": class,
                    "cutoff_ms": cutoff_ms,
                    "rows": pruned.deleted,
                });
                let target = format!("{PLATFORM_API}/retention");
                match &trigger {
                    Trigger::Person(actor) => {
                        simi_http::record_audit(tx, actor, BATCH_AUDIT, &target, &params)?;
                    }
                    Trigger::Schedule => simi_http::record_system_audit(
                        tx,
                        SYSTEM_NAME,
                        BATCH_AUDIT,
                        &target,
                        &params,
                    )?,
                }
                deleted[index].rows += pruned.deleted as u64;
                tx.execute(
                    "UPDATE retention_runs SET deleted_json = ?2 WHERE id = ?1",
                    (id, to_json(&deleted)),
                )?;
                Ok(pruned)
            })
            .await
    }

    /// Opens or closes the disk-low episode from one reading. An unreadable reading changes
    /// nothing, since unknown is neither low nor fine.
    fn observe_disk(&self, space: Option<DiskSpace>, threshold: u64) -> Option<bool> {
        let space = space?;
        let mut low = lock(&self.disk_low);
        let event = if !*low && space.free_bytes < threshold {
            *low = true;
            Some(ops_records::EventKind::StorageLow {
                free_bytes: space.free_bytes,
                threshold_bytes: threshold,
            })
        } else if *low && space.free_bytes > threshold.saturating_add(threshold / 10) {
            *low = false;
            Some(ops_records::EventKind::StorageRecovered {
                free_bytes: space.free_bytes,
            })
        } else {
            None
        };
        if let Some(kind) = event {
            self.parts.recorder.record(GcsEvent {
                at: Stamp::now(),
                sysid: None,
                origin: RecordOrigin::Real,
                kind,
            });
        }
        Some(*low)
    }

    /// Walks the storage areas and reads the free space, and keeps the result.
    async fn measure(&self, threshold: u64) -> StorageUsage {
        let var = self.parts.var.clone();
        let areas = tokio::task::spawn_blocking(move || storage_areas(&var))
            .await
            .unwrap_or_default();
        let space = (self.parts.disk_space)().ok();
        let disk_low = self.observe_disk(space, threshold);
        let usage = StorageUsage {
            measured_at_ms: self.now_ms(),
            areas,
            free_bytes: space.map(|space| space.free_bytes),
            total_bytes: space.map(|space| space.total_bytes),
            disk_low,
            disk_low_below_bytes: threshold,
        };
        *lock(&self.usage) = Some(usage.clone());
        usage
    }

    async fn usage(&self, threshold: u64) -> StorageUsage {
        let now = self.now_ms();
        let kept = lock(&self.usage).clone().filter(|usage| {
            (0..USAGE_FRESH_MS).contains(&now.saturating_sub(usage.measured_at_ms))
                && usage.disk_low_below_bytes == threshold
        });
        match kept {
            Some(usage) => usage,
            None => self.measure(threshold).await,
        }
    }

    async fn status(&self) -> Result<RetentionStatus, RetentionError> {
        let policy = self.policy().await?;
        let (last_run, last_done) = self
            .parts
            .store
            .read(|conn| {
                let last_run = conn
                    .query_row(
                        &format!("{RUN_COLUMNS} ORDER BY id DESC LIMIT 1"),
                        [],
                        run_from_row,
                    )
                    .optional()?;
                let last_done: Option<Option<i64>> = conn
                    .query_row(
                        "SELECT finished_at_ms FROM retention_runs WHERE outcome = 'done'
                         ORDER BY id DESC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok::<_, StoreError>((last_run, last_done.flatten()))
            })
            .await
            .map_err(RetentionError::from)?;
        let blocked = gate((self.parts.backup)(), self.now_ms()).err();
        Ok(RetentionStatus {
            classes: class_views(&policy),
            last_run,
            next_due_at_ms: last_done.map(|finished| finished + DUE_AFTER_MS),
            blocked,
            storage: self.usage(threshold_bytes(&policy)).await,
        })
    }
}

fn threshold_bytes(policy: &RetentionSettings) -> u64 {
    u64::from(policy.disk_low_below_gib) << 30
}

impl From<StoreError> for RetentionError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "retention store failed");
        RetentionError::StoreUnavailable
    }
}

/// The audit table's `at` text for `cutoff_ms`, made the way SQLite makes the column's default,
/// so the two compare as text in time order.
fn audit_stamp(tx: &Transaction<'_>, cutoff_ms: i64) -> rusqlite::Result<String> {
    tx.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch')",
        [cutoff_ms],
        |row| row.get(0),
    )
}

/// Keeps the newest [`KEPT_RUNS`] rows.
fn keep_newest_runs(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM retention_runs WHERE id <= (
             SELECT id FROM retention_runs ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        [KEPT_RUNS],
    )
}

const RUN_COLUMNS: &str = "SELECT id, trigger, actor, started_at_ms, finished_at_ms, outcome,
         deferred_reason, attempts, deleted_json FROM retention_runs";

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionRun> {
    Ok(RetentionRun {
        id: row.get(0)?,
        trigger: from_wire(row.get(1)?)?,
        actor: row.get(2)?,
        started_at_ms: row.get(3)?,
        finished_at_ms: row.get(4)?,
        outcome: from_wire(row.get(5)?)?,
        deferred: row
            .get::<_, Option<String>>(6)?
            .map(from_wire)
            .transpose()?,
        attempts: row.get(7)?,
        deleted: serde_json::from_str(&row.get::<_, String>(8)?).map_err(unreadable)?,
    })
}

/// An enum as its wire value, which is also its text in `retention_runs`.
fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => unreachable!("a retention enum serializes as its name"),
    }
}

fn from_wire<T: DeserializeOwned>(text: String) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(text)).map_err(unreadable)
}

fn to_json(deleted: &[ClassDeletion]) -> String {
    serde_json::to_string(deleted).expect("class deletions serialize")
}

fn unreadable(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
}

/// Bytes and files per storage area under `var`. Links are counted as entries, never followed.
fn storage_areas(var: &Path) -> Vec<StorageArea> {
    let sqlite = |name: &str| {
        ["", "-wal", "-shm"]
            .iter()
            .map(|suffix| var.join(format!("{name}{suffix}")))
            .collect::<Vec<_>>()
    };
    let areas = [
        (
            StorageAreaName::Sorties,
            vec![var.join(ops_records::index::ARCHIVE_DIR)],
        ),
        (
            StorageAreaName::SortieCache,
            sqlite(ops_records::cache::CACHE_FILE),
        ),
        (StorageAreaName::Database, sqlite("gcs.db")),
        (
            StorageAreaName::Models,
            vec![var.join(fleet_models::ARTIFACT_DIR)],
        ),
        (StorageAreaName::Terrain, vec![var.join("terrain")]),
        (
            StorageAreaName::WorldPackages,
            vec![var.join("world-packages")],
        ),
        (
            StorageAreaName::Basemap,
            sqlite(ops_mission::basemap::BASEMAP_FILE),
        ),
    ];
    areas
        .into_iter()
        .map(|(area, paths)| {
            let (bytes, files) = paths
                .iter()
                .map(|path| usage_of(path))
                .fold((0, 0), |(bytes, files), (b, f)| (bytes + b, files + f));
            StorageArea { area, bytes, files }
        })
        .collect()
}

fn usage_of(path: &Path) -> (u64, u64) {
    let mut total = (0, 0);
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                pending.extend(entries.flatten().map(|entry| entry.path()));
            }
        } else {
            total.0 += meta.len();
            total.1 += 1;
        }
    }
    total
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionClass {
    FlightEvents,
    AuditEvents,
    Sorties,
    DataLineage,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionClassView {
    pub class: RetentionClass,
    /// `null` keeps forever.
    pub keep_days: Option<u32>,
    pub default_days: Option<u32>,
    pub min_days: Option<u32>,
    pub max_days: Option<u32>,
    pub adjustable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionTrigger {
    Schedule,
    Person,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOutcome {
    Running,
    Done,
    Deferred,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::enum_variant_names,
    reason = "the wire values say which backup fact defers"
)]
pub enum RetentionDeferral {
    BackupMissing,
    BackupDue,
    BackupInFuture,
    BackupRunning,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ClassDeletion {
    pub class: RetentionClass,
    pub rows: u64,
    pub skipped: bool,
    pub cutoff_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionRun {
    pub id: i64,
    pub trigger: RetentionTrigger,
    pub actor: Option<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub outcome: RetentionOutcome,
    pub deferred: Option<RetentionDeferral>,
    pub attempts: u32,
    pub deleted: Vec<ClassDeletion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StorageAreaName {
    Sorties,
    SortieCache,
    Database,
    Models,
    Terrain,
    WorldPackages,
    Basemap,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StorageArea {
    pub area: StorageAreaName,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct StorageUsage {
    pub measured_at_ms: i64,
    pub areas: Vec<StorageArea>,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub disk_low: Option<bool>,
    pub disk_low_below_bytes: u64,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RetentionStatus {
    pub classes: Vec<RetentionClassView>,
    pub last_run: Option<RetentionRun>,
    pub next_due_at_ms: Option<i64>,
    pub blocked: Option<RetentionDeferral>,
    pub storage: StorageUsage,
}

#[derive(Debug)]
pub enum RetentionError {
    Running,
    Deferred(RetentionDeferral),
    StoreUnavailable,
}

impl DomainError for RetentionError {
    fn code(&self) -> &'static str {
        match self {
            RetentionError::Running => "retention_running",
            RetentionError::Deferred(_) => "retention_deferred",
            RetentionError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RetentionError::Running | RetentionError::Deferred(_) => StatusCode::CONFLICT,
            RetentionError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let RetentionError::Deferred(reason) = self {
            params.insert(
                "reason".into(),
                serde_json::to_value(reason).expect("a deferral serializes"),
            );
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "data_retention_policies_storage_unavailable",
            "data_retention_refusal_retention_in_progress",
            "data_retention_refusal_storage_unavailable",
            "data_retention_update_policies_retention_policy_invalid",
            "data_retention_update_policies_storage_unavailable",
            // Retention waits as `retention_deferred` while a backup or migration holds the store.
            "data_retention_refusal_backup_due",
            "data_retention_refusal_backup_in_progress",
            "data_retention_refusal_backup_state_unknown",
            "data_retention_refusal_migration_in_progress",
            "data_retention_refusal_schema_not_current",
            "data_retention_refusal_schema_state_unknown",
        ]
    }
}

/// `GET /retention` and `POST /retention/run`, to nest under `/api/platform/v1`.
pub fn routes(retention: Retention) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_retention),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(run_retention),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("each batch audits its deletions"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(retention)
}

/// The policy per class, the last run, why runs are blocked, and the storage usage.
#[utoipa::path(get, path = "/retention", responses((status = 200, body = RetentionStatus)))]
async fn get_retention(
    State(retention): State<Retention>,
) -> Result<Json<RetentionStatus>, ApiError> {
    Ok(Json(retention.inner.status().await?))
}

/// Starts a run now.
#[utoipa::path(
    post,
    path = "/retention/run",
    responses(
        (status = 202, body = RetentionRun),
        (status = 409, description = "`retention_running`; `retention_deferred` with `params.reason`"),
        (status = 503, description = "`store_unavailable`"),
    ),
)]
async fn run_retention(
    actor: Actor,
    State(retention): State<Retention>,
) -> Result<(StatusCode, Json<RetentionRun>), ApiError> {
    let run = retention.inner.start(Trigger::Person(actor)).await?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

#[cfg(test)]
#[expect(
    dead_code,
    reason = "the frozen acceptance tests declare `OLD_AUDIT` and never read it"
)]
mod tests;

#[cfg(test)]
mod own_tests;
