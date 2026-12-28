//! Scheduled and immediate backups (spec PLT-20, appendix B `BackupRun`).
//!
//! A backup is one private tar under `var/backups/`: a `VACUUM INTO` copy of `gcs.db`, the GCS
//! identity key, `gcs-secrets.json`, `gcs-config.json`, on request the held sortie archive files,
//! and `manifest.json` last. Extracting it into an empty `var/` gives a GCS with the same data
//! and the same identity. No step runs while a vehicle may be armed: a scheduled backup defers, a
//! person's is refused. Retention reads the newest kept backup's facts through
//! [`Backups::facts_port`].

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite};
use ops_records::index::{self, ARCHIVE_DIR, IndexedSortie, SortieFile};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, EventKind, Params, Role,
    RouteSpec, Routes,
};
use simi_identity::{GcsIdentity, KeyOrigin};
use simi_store::rusqlite::{self, OpenFlags, OptionalExtension, Transaction};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use utoipa::ToSchema;
use zeroize::Zeroizing;

use tarball::{ManifestMember, Tarball};

use super::first_run::blockers_param;
use super::health::HoldBlocker;
use super::retention::{BackupFacts, BackupPort, DiskSpace, DiskSpacePort, WallClock, Watermarks};
use super::settings::{BackupSchedule, SectionSettings, Settings, SettingsSection};

pub mod export;
pub mod sealed;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod own_tests;

/// The `backup_runs` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_backup", ["0004_backup_runs"]);

/// How often the monitor checks whether a backup is due. The first check comes one tick after
/// start.
pub const TICK: Duration = Duration::from_secs(300);

/// Kept `done` backups, shared by scheduled and person runs.
pub const KEEP: usize = 7;

const HOUR_MS: i64 = 3_600_000;
const INTERVAL_HOURS: u32 = 24;
/// A backup is due when no kept backup was taken within this long by the wall clock.
const DUE_AFTER_MS: i64 = INTERVAL_HOURS as i64 * HOUR_MS;
/// A failed run is tried again no sooner than this after it started.
const FAILED_RETRY_MS: i64 = HOUR_MS;
const STALE_AFTER_MS: i64 = 48 * HOUR_MS;
/// Within one process, runs are at least this far apart by the monotonic clock, so a wall clock
/// that jumps cannot make the schedule run again and again.
const DONE_SPACING: Duration = Duration::from_secs(20 * 3600);
const FAILED_SPACING: Duration = Duration::from_secs(3600);
/// A long member re-checks the vehicles after this many bytes.
const GUARD_EVERY_BYTES: u64 = 1 << 30;
/// Run rows kept beside every kept backup's row.
const KEPT_RUNS: i64 = 100;
const LISTED_RUNS: i64 = 20;

const BACKUP_DIR: &str = "backups";
const DB_FILE: &str = "gcs.db";
const KEY_FILE: &str = "gcs-identity.key";
const SECRETS_FILE: &str = "gcs-secrets.json";
const CONFIG_FILE: &str = "gcs-config.json";
const MANIFEST: &str = "manifest.json";
const MANIFEST_FORMAT: &str = "simi-backup";
const MANIFEST_VERSION: u32 = 1;

/// Where a run waits on the test hook. Each hook is awaited before the guard check of its step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `VACUUM INTO` returned. The guard check after the copy comes next.
    AfterCopy,
    /// Before the `n`-th archive file the copy's index names, counted from 0 in member order.
    /// Its size is already read; its bytes are read after the hook and the guard check.
    BeforeArchiveFile(u32),
}

/// Awaited at each [`Step`]. `None` in the product.
pub type StepHook = Arc<dyn Fn(Step) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct BackupParts {
    /// `gcs.db` with every product migration set and this module's.
    pub store: Store,
    /// The schedule is the backup section's `schedule`.
    pub settings: Settings,
    /// Holds `gcs.db`, the key, the secrets, the config and the sortie archive. Backups go to
    /// `var/backups/`.
    pub var: PathBuf,
    /// Checked for `BackupRun` over every vehicle the GCS knows.
    pub guard: ArmedGuard,
    /// Free and total space of the volume that holds `var`.
    pub disk_space: DiskSpacePort,
    pub wall_ms: WallClock,
    pub step: Option<StepHook>,
}

impl BackupParts {
    /// What `main` wires: `var`'s volume, the system clock, and no hook.
    pub fn product(store: Store, var: &Path, guard: ArmedGuard) -> BackupParts {
        let volume = var.to_owned();
        BackupParts {
            settings: Settings::new(store.clone()),
            store,
            var: var.to_owned(),
            guard,
            disk_space: Arc::new(move || {
                Ok(DiskSpace {
                    free_bytes: fs4::available_space(&volume)?,
                    total_bytes: fs4::total_space(&volume)?,
                })
            }),
            wall_ms: Arc::new(system_ms),
            step: None,
        }
    }
}

fn system_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// The backup runs and their monitor. Cheap to clone.
#[derive(Clone)]
pub struct Backups {
    inner: Arc<Inner>,
}

struct Inner {
    parts: BackupParts,
    stop: watch::Sender<bool>,
    monitor: Mutex<Option<JoinHandle<()>>>,
    /// The run task. Held across a start, so two starts never both pass the "none goes" check.
    task: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// The id of the run that goes. Set before the run's task spawns, cleared once it wrote its
    /// outcome and the kept backups.
    going: watch::Sender<Option<i64>>,
    /// The `done` backups that may be facts, newest first: not pruned, not found missing.
    kept: Mutex<Vec<KeptBackup>>,
    deferred: Mutex<Option<BackupDeferral>>,
    /// The monotonic time before which the schedule starts no run.
    not_before: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone)]
struct KeptBackup {
    file: PathBuf,
    snapshot_at_ms: i64,
    watermarks: Watermarks,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who started a run.
enum Trigger {
    Person(Actor),
    Schedule,
}

impl Trigger {
    fn kind(&self) -> BackupTrigger {
        match self {
            Trigger::Person(_) => BackupTrigger::Person,
            Trigger::Schedule => BackupTrigger::Schedule,
        }
    }

    fn actor(&self) -> Option<String> {
        match self {
            Trigger::Person(actor) => Some(Actor::audit_name(Some(actor))),
            Trigger::Schedule => None,
        }
    }
}

/// What a tick learned the schedule waits on.
enum Waits {
    /// Not on a vehicle: the schedule is off, not due, spaced after a run, or found no room.
    OnNothing,
    OnVehicles(Vec<Blocker>),
    /// Not learned, or a run goes. A started scheduled run cleared `deferred` before its task
    /// could defer, and a run that goes owns `deferred` until it ends.
    Unchanged,
}

/// A run whose `running` row is committed.
struct Plan {
    id: i64,
    trigger: Trigger,
    file_name: String,
    archives: bool,
    started: Instant,
}

/// Why a run ended without a backup.
#[derive(Debug)]
enum Failure {
    Stopped,
    Blocked(Vec<Blocker>),
    Error(BackupRunError),
}

/// A backup file renamed to its final name, and what its row records.
struct Written {
    snapshot_at_ms: i64,
    bytes: u64,
    sha256: String,
    watermarks: Watermarks,
    sortie_files_missing: u32,
}

/// Whether the schedule should start a run, by the wall clock. A negative age is due.
fn due(now_ms: i64, last_success_ms: Option<i64>, last_failed_started_ms: Option<i64>) -> bool {
    let within = |at: i64, span: i64| (0..span).contains(&now_ms.saturating_sub(at));
    if last_failed_started_ms.is_some_and(|started| within(started, FAILED_RETRY_MS)) {
        return false;
    }
    !last_success_ms.is_some_and(|taken| within(taken, DUE_AFTER_MS))
}

/// When the schedule next runs by the wall clock: now when it is due.
fn next_due_ms(
    now_ms: i64,
    last_success_ms: Option<i64>,
    last_failed_started_ms: Option<i64>,
) -> i64 {
    if due(now_ms, last_success_ms, last_failed_started_ms) {
        return now_ms;
    }
    let after = |at: Option<i64>, span: i64| at.map_or(now_ms, |at| at.saturating_add(span));
    after(last_success_ms, DUE_AFTER_MS)
        .max(after(last_failed_started_ms, FAILED_RETRY_MS))
        .max(now_ms)
}

/// No usable backup, or the newest is older than 48 h. A backup from the future is not stale.
fn stale(now_ms: i64, last_success_ms: Option<i64>) -> bool {
    last_success_ms.is_none_or(|taken| now_ms.saturating_sub(taken) > STALE_AFTER_MS)
}

fn work_name(id: i64) -> String {
    format!(".work-{id}")
}

fn partial_name(file_name: &str) -> String {
    format!("{file_name}.partial")
}

/// Removes a file a run owns. Already gone is fine.
fn discard_file(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, path = %path.display(), "backup file not removed"),
    }
}

fn discard_dir(path: &Path) {
    match fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "backup work folder not removed");
        }
    }
}

/// The partial, the work folder and the final-named file of a run that did not end `done`.
fn discard_run_files(dir: &Path, id: i64, file_name: Option<&str>) {
    if let Some(name) = file_name {
        discard_file(&dir.join(partial_name(name)));
        discard_file(&dir.join(name));
    }
    discard_dir(&dir.join(work_name(id)));
}

impl Backups {
    /// Marks a run the last process left `running` as `interrupted` and removes its files, and
    /// marks each `done` row whose file is gone as `file_missing`.
    pub async fn open(parts: BackupParts) -> Result<Backups, StoreError> {
        let dir = parts.var.join(BACKUP_DIR);
        let (interrupted, done) = parts
            .store
            .read(|conn| {
                let mut running = conn
                    .prepare("SELECT id, file_name FROM backup_runs WHERE outcome = 'running'")?;
                let running = running
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<(i64, Option<String>)>, _>>()?;
                let mut done = conn.prepare(
                    "SELECT id, file_name FROM backup_runs
                     WHERE outcome = 'done' AND pruned_at_ms IS NULL AND missing_at_ms IS NULL",
                )?;
                let done = done
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<(i64, String)>, _>>()?;
                Ok::<_, StoreError>((running, done))
            })
            .await?;
        for (id, file_name) in &interrupted {
            discard_run_files(&dir, *id, file_name.as_deref());
        }
        let missing: Vec<i64> = done
            .into_iter()
            .filter(|(_, name)| {
                matches!(fs::symlink_metadata(dir.join(name)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound)
            })
            .map(|(id, _)| id)
            .collect();
        let now = (parts.wall_ms)();
        parts
            .store
            .write(Durability::Normal, move |tx| {
                for (id, _) in &interrupted {
                    tx.execute(
                        "UPDATE backup_runs SET outcome = 'interrupted', finished_at_ms = ?2
                         WHERE id = ?1",
                        (id, now),
                    )?;
                }
                for id in &missing {
                    tx.execute(
                        "UPDATE backup_runs SET missing_at_ms = ?2 WHERE id = ?1",
                        (id, now),
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        let inner = Inner {
            parts,
            stop: watch::channel(false).0,
            monitor: Mutex::new(None),
            task: tokio::sync::Mutex::new(None),
            going: watch::channel(None).0,
            kept: Mutex::new(Vec::new()),
            deferred: Mutex::new(None),
            not_before: Mutex::new(None),
        };
        inner.reload_kept().await?;
        Ok(Backups {
            inner: Arc::new(inner),
        })
    }

    /// Ticks every [`TICK`], the first one tick after start, until [`Backups::stop`].
    pub fn spawn_monitor(&self) {
        let backups = self.clone();
        let task = tokio::spawn(async move {
            let mut stopped = backups.inner.stop.subscribe();
            loop {
                tokio::select! {
                    () = tokio::time::sleep(TICK) => {}
                    _ = stopped.wait_for(|stopped| *stopped) => return,
                }
                backups.tick().await;
            }
        });
        *lock(&self.inner.monitor) = Some(task);
    }

    /// One scheduler check: starts a scheduled run when one is due and every vehicle is clear,
    /// or records the deferral. Returns once a run started or did not.
    pub async fn tick(&self) {
        self.inner.tick().await;
    }

    /// Stops the monitor and any run, and resolves once nothing of the backups writes any more.
    /// A stopped run ends `interrupted` with no partial file.
    pub async fn stop(&self) {
        self.inner.stop.send_replace(true);
        let monitor = lock(&self.inner.monitor).take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
        let task = self.inner.task.lock().await.take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// What retention reads: the newest `done` backup by id that is not pruned and whose file
    /// exists, and whether a run goes.
    pub fn facts_port(&self) -> BackupPort {
        let inner = Arc::clone(&self.inner);
        Arc::new(move || inner.facts())
    }

    /// Resolves once no run is going.
    #[cfg(test)]
    pub async fn settled(&self) {
        let mut going = self.inner.going.subscribe();
        let _ = going.wait_for(Option::is_none).await;
    }
}

/// What a run checks before each step and every [`GUARD_EVERY_BYTES`] of a member.
#[derive(Clone)]
struct Interlock {
    guard: ArmedGuard,
    stop: watch::Receiver<bool>,
}

impl Interlock {
    fn check(&self) -> Result<(), Failure> {
        if *self.stop.borrow() {
            return Err(Failure::Stopped);
        }
        clear(&self.guard).map_err(Failure::Blocked)
    }
}

/// Every vehicle the GCS knows must be clear for `BackupRun`.
fn clear(guard: &ArmedGuard) -> Result<(), Vec<Blocker>> {
    match guard.check(GuardSite::BackupRun, &GuardScope::AllVehicles) {
        GuardDecision::Clear => Ok(()),
        GuardDecision::Blocked(blockers) => Err(blockers),
    }
}

/// Runs file work off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("backup file work does not panic")
}

impl Inner {
    fn now_ms(&self) -> i64 {
        (self.parts.wall_ms)()
    }

    fn dir(&self) -> PathBuf {
        self.parts.var.join(BACKUP_DIR)
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    fn interlock(&self) -> Interlock {
        Interlock {
            guard: self.parts.guard.clone(),
            stop: self.stop.subscribe(),
        }
    }

    fn facts(&self) -> BackupFacts {
        let running = self.going.borrow().is_some();
        let newest = lock(&self.kept)
            .iter()
            .find(|kept| kept.file.is_file())
            .cloned();
        BackupFacts {
            last_success_at_ms: newest.as_ref().map(|kept| kept.snapshot_at_ms),
            running,
            watermarks: newest.map(|kept| kept.watermarks),
        }
    }

    async fn reload_kept(&self) -> Result<(), StoreError> {
        let dir = self.dir();
        let kept = self
            .parts
            .store
            .read(move |conn| {
                let mut kept = conn.prepare(
                    "SELECT file_name, snapshot_at_ms, gcs_events_max, message_log_max,
                         audit_events_max
                     FROM backup_runs
                     WHERE outcome = 'done' AND pruned_at_ms IS NULL AND missing_at_ms IS NULL
                     ORDER BY id DESC LIMIT ?1",
                )?;
                let kept = kept
                    .query_map([KEEP as i64], |row| {
                        Ok(KeptBackup {
                            file: dir.join(row.get::<_, String>(0)?),
                            snapshot_at_ms: row.get(1)?,
                            watermarks: Watermarks {
                                gcs_events: row.get(2)?,
                                message_log: row.get(3)?,
                                audit_events: row.get(4)?,
                            },
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(kept)
            })
            .await?;
        *lock(&self.kept) = kept;
        Ok(())
    }

    async fn schedule(&self) -> Result<BackupSchedule, BackupError> {
        match self.parts.settings.read(SettingsSection::Backup).await {
            Ok(view) => match view.settings {
                SectionSettings::Backup(backup) => Ok(backup.schedule),
                _ => unreachable!("the backup section reads as its own document"),
            },
            Err(error) => {
                tracing::error!(?error, "backup schedule unreadable");
                Err(BackupError::StoreUnavailable)
            }
        }
    }

    /// The start of the newest run that failed for a reason other than a vehicle, when no run
    /// was done after it.
    async fn last_failed_started(&self) -> Result<Option<i64>, StoreError> {
        self.parts
            .store
            .read(|conn| {
                let last: Option<(String, i64)> = conn
                    .query_row(
                        "SELECT outcome, started_at_ms FROM backup_runs
                         WHERE outcome = 'done'
                             OR (outcome = 'failed' AND error != 'maintenance_blocked')
                         ORDER BY id DESC LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                Ok::<_, StoreError>(
                    last.filter(|(outcome, _)| outcome == "failed")
                        .map(|(_, started)| started),
                )
            })
            .await
    }

    /// One monitor tick. `deferred` says why the schedule waits, so a tick that learns the
    /// schedule does not wait on a vehicle clears it.
    async fn tick(self: &Arc<Self>) {
        if self.stopping() {
            return;
        }
        match self.scheduled().await {
            Waits::OnNothing => *lock(&self.deferred) = None,
            Waits::OnVehicles(blockers) => self.defer(&blockers),
            Waits::Unchanged => {}
        }
    }

    /// Starts the scheduled run when it is due, and says what the schedule waits on.
    async fn scheduled(self: &Arc<Self>) -> Waits {
        let Ok(schedule) = self.schedule().await else {
            return Waits::Unchanged;
        };
        if !schedule.enabled || lock(&self.not_before).is_some_and(|at| Instant::now() < at) {
            return Waits::OnNothing;
        }
        let failed = match self.last_failed_started().await {
            Ok(failed) => failed,
            Err(error) => {
                tracing::warn!(%error, "backup schedule unreadable");
                return Waits::Unchanged;
            }
        };
        if !due(self.now_ms(), self.facts().last_success_at_ms, failed) {
            return Waits::OnNothing;
        }
        match self
            .start(Trigger::Schedule, schedule.include_sortie_archives)
            .await
        {
            Ok(_) | Err(BackupError::InProgress { .. }) => Waits::Unchanged,
            Err(BackupError::Blocked(blockers)) => Waits::OnVehicles(blockers),
            Err(BackupError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes,
            }) => {
                tracing::warn!(needed_bytes, free_bytes, "scheduled backup has no room");
                *lock(&self.not_before) = Some(Instant::now() + FAILED_SPACING);
                if let Err(error) = self.record_no_room(schedule.include_sortie_archives).await {
                    tracing::error!(%error, "backup failure not recorded");
                }
                Waits::OnNothing
            }
            Err(BackupError::StoreUnavailable) => {
                tracing::warn!("scheduled backup not started");
                Waits::Unchanged
            }
        }
    }

    /// Records that the schedule waits for `blockers`, keeping when the wait began.
    fn defer(&self, blockers: &[Blocker]) {
        let now = self.now_ms();
        let mut deferred = lock(&self.deferred);
        let since_ms = deferred.as_ref().map_or(now, |deferred| deferred.since_ms);
        *deferred = Some(BackupDeferral {
            since_ms,
            blockers: blockers.iter().map(HoldBlocker::from).collect(),
        });
    }

    /// Starts a run, or says why it cannot. A refusal writes no row.
    async fn start(
        self: &Arc<Self>,
        trigger: Trigger,
        archives: bool,
    ) -> Result<BackupRun, BackupError> {
        let mut task = self.task.lock().await;
        if self.stopping() {
            return Err(BackupError::StoreUnavailable);
        }
        let going = *self.going.borrow();
        if let Some(run_id) = going {
            return Err(BackupError::InProgress { run_id });
        }
        clear(&self.parts.guard).map_err(BackupError::Blocked)?;
        self.check_space(archives).await?;
        let run = self.insert_running(&trigger, archives).await?;
        let file_name = run.file_name.clone().expect("a running row names its file");
        self.going.send_replace(Some(run.id));
        if matches!(trigger, Trigger::Schedule) {
            *lock(&self.deferred) = None;
        }
        let plan = Plan {
            id: run.id,
            trigger,
            file_name,
            archives,
            started: Instant::now(),
        };
        *task = Some(tokio::spawn(Arc::clone(self).execute(plan)));
        Ok(run)
    }

    /// Refuses when the copy, the tar and the floor do not fit: both copies of the database
    /// exist at once, beside the archive files and the archive floor.
    async fn check_space(&self, archives: bool) -> Result<(), BackupError> {
        let space = match (self.parts.disk_space)() {
            Ok(space) => space,
            Err(error) => {
                tracing::warn!(%error, "free space unreadable; the backup writes decide");
                return Ok(());
            }
        };
        let archive_bytes = if archives {
            self.parts
                .store
                .read(|conn| {
                    Ok::<_, StoreError>(
                        index::all(conn)?
                            .iter()
                            .flat_map(|sortie| &sortie.files)
                            .map(|file| file.bytes)
                            .sum::<u64>(),
                    )
                })
                .await?
        } else {
            0
        };
        let database: u64 = [DB_FILE.to_owned(), format!("{DB_FILE}-wal")]
            .iter()
            .map(|name| fs::metadata(self.parts.var.join(name)).map_or(0, |meta| meta.len()))
            .sum();
        let needed_bytes = database
            .saturating_mul(2)
            .saturating_add(archive_bytes)
            .saturating_add(ops_records::archive_io::STORAGE_FLOOR_BYTES);
        if space.free_bytes < needed_bytes {
            return Err(BackupError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes: space.free_bytes,
            });
        }
        Ok(())
    }

    /// Commits the `running` row and its file name before any file of the run exists.
    async fn insert_running(
        &self,
        trigger: &Trigger,
        archives: bool,
    ) -> Result<BackupRun, StoreError> {
        let (kind, actor, now) = (wire(&trigger.kind()), trigger.actor(), self.now_ms());
        self.parts
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "INSERT INTO backup_runs (trigger, actor, started_at_ms, outcome,
                         includes_sortie_archives)
                     VALUES (?1, ?2, ?3, 'running', ?4)",
                    (&kind, &actor, now, archives),
                )?;
                let id = tx.last_insert_rowid();
                tx.execute(
                    "UPDATE backup_runs
                     SET file_name = 'simi-backup-' || id || '-'
                         || strftime('%Y%m%dT%H%M%SZ', started_at_ms / 1000, 'unixepoch') || '.tar'
                     WHERE id = ?1",
                    [id],
                )?;
                keep_newest_runs(tx)?;
                Ok::<_, StoreError>(tx.query_row(
                    &format!("{RUN_COLUMNS} WHERE id = ?1"),
                    [id],
                    run_from_row,
                )?)
            })
            .await
    }

    /// A scheduled run that never began because the volume has no room.
    async fn record_no_room(&self, archives: bool) -> Result<(), StoreError> {
        let now = self.now_ms();
        self.parts
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO backup_runs (trigger, started_at_ms, finished_at_ms, outcome,
                         error, includes_sortie_archives)
                     VALUES ('schedule', ?1, ?1, 'failed', 'insufficient_disk_space', ?2)",
                    (now, archives),
                )?;
                keep_newest_runs(tx)?;
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// The run task: the file, then its outcome, the rotation and the facts.
    async fn execute(self: Arc<Self>, plan: Plan) {
        let written = self.write_backup(&plan).await;
        match written {
            Ok(written) => {
                *lock(&self.not_before) = Some(plan.started + DONE_SPACING);
                match self.record_done(plan.id, &written).await {
                    Ok(()) => {
                        *lock(&self.deferred) = None;
                        self.rotate().await;
                    }
                    Err(error) => tracing::error!(%error, run = plan.id, "backup not recorded"),
                }
            }
            Err(failure) => {
                discard_run_files(&self.dir(), plan.id, Some(&plan.file_name));
                let error = match failure {
                    Failure::Stopped => None,
                    Failure::Blocked(blockers) => {
                        if matches!(plan.trigger, Trigger::Schedule) {
                            self.defer(&blockers);
                        }
                        Some(BackupRunError::MaintenanceBlocked)
                    }
                    Failure::Error(error) => {
                        *lock(&self.not_before) = Some(plan.started + FAILED_SPACING);
                        Some(error)
                    }
                };
                if let Err(error) = self.record_ended(plan.id, error).await {
                    tracing::error!(%error, run = plan.id, "backup outcome not recorded");
                }
            }
        }
        if let Err(error) = self.reload_kept().await {
            tracing::error!(%error, "kept backups unreadable");
        }
        self.going.send_replace(None);
    }

    async fn record_done(&self, id: i64, written: &Written) -> Result<(), StoreError> {
        let now = self.now_ms();
        let (snapshot, bytes, sha256, marks, missing) = (
            written.snapshot_at_ms,
            i64::try_from(written.bytes).unwrap_or(i64::MAX),
            written.sha256.clone(),
            written.watermarks,
            written.sortie_files_missing,
        );
        self.parts
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE backup_runs
                     SET outcome = 'done', snapshot_at_ms = ?2, finished_at_ms = ?3, bytes = ?4,
                         sha256 = ?5, sortie_files_missing = ?6, gcs_events_max = ?7,
                         message_log_max = ?8, audit_events_max = ?9
                     WHERE id = ?1",
                    (
                        id,
                        snapshot,
                        now,
                        bytes,
                        &sha256,
                        missing,
                        marks.gcs_events,
                        marks.message_log,
                        marks.audit_events,
                    ),
                )?;
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// `failed` with `error`, or `interrupted` when the run was stopped.
    async fn record_ended(&self, id: i64, error: Option<BackupRunError>) -> Result<(), StoreError> {
        let now = self.now_ms();
        let (outcome, error) = match error {
            Some(error) => (BackupOutcome::Failed, Some(wire(&error))),
            None => (BackupOutcome::Interrupted, None),
        };
        let outcome = wire(&outcome);
        self.parts
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE backup_runs SET outcome = ?2, error = ?3, finished_at_ms = ?4
                     WHERE id = ?1",
                    (id, &outcome, &error, now),
                )?;
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// Deletes the files of `done` backups beyond the newest [`KEEP`], each file first and its
    /// `pruned` mark second, so a crash between them converges on the next rotation.
    async fn rotate(&self) {
        let beyond = self
            .parts
            .store
            .read(|conn| {
                let mut beyond = conn.prepare(
                    "SELECT id, file_name FROM backup_runs
                     WHERE outcome = 'done' AND pruned_at_ms IS NULL
                     ORDER BY id DESC LIMIT -1 OFFSET ?1",
                )?;
                let beyond = beyond
                    .query_map([KEEP as i64], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(beyond)
            })
            .await;
        let beyond = match beyond {
            Ok(beyond) => beyond,
            Err(error) => {
                tracing::error!(%error, "backup rotation unreadable");
                return;
            }
        };
        let dir = self.dir();
        for (id, name) in beyond {
            match fs::remove_file(dir.join(&name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(%error, file = name, "old backup not deleted");
                    continue;
                }
            }
            let now = self.now_ms();
            let pruned = self
                .parts
                .store
                .write(Durability::Normal, move |tx| {
                    tx.execute(
                        "UPDATE backup_runs SET pruned_at_ms = ?2 WHERE id = ?1",
                        (id, now),
                    )?;
                    Ok::<_, StoreError>(())
                })
                .await;
            if let Err(error) = pruned {
                tracing::error!(%error, run = id, "pruned backup not recorded");
            }
        }
    }

    /// Awaits the test hook at `step`. A stop while it waits ends the run.
    async fn step(&self, step: Step) -> Result<(), Failure> {
        if let Some(hook) = &self.parts.step {
            let mut stopped = self.stop.subscribe();
            tokio::select! {
                () = hook(step) => {}
                _ = stopped.wait_for(|stopped| *stopped) => return Err(Failure::Stopped),
            }
        }
        Ok(())
    }

    /// The copy, the var files read right after it, the members, the manifest, then the rename.
    /// Key material goes from memory straight into the private partial file, never through the
    /// work folder.
    async fn write_backup(&self, plan: &Plan) -> Result<Written, Failure> {
        let dir = self.dir();
        let work = dir.join(work_name(plan.id));
        let partial = dir.join(partial_name(&plan.file_name));
        let interlock = self.interlock();
        interlock.check()?;
        fs::create_dir_all(&work).map_err(|error| {
            tracing::error!(%error, "backup work folder not made");
            Failure::Error(BackupRunError::CopyFailed)
        })?;
        let copy = work.join(DB_FILE);
        let snapshot_at_ms = self.now_ms();
        self.parts.store.vacuum_into(&copy).await.map_err(|error| {
            tracing::error!(%error, "VACUUM INTO failed");
            Failure::Error(BackupRunError::CopyFailed)
        })?;
        let var = self.parts.var.clone();
        let var_files = blocking(move || VarFiles::read(&var)).await?;
        self.step(Step::AfterCopy).await?;
        interlock.check()?;

        let (inspected, var, archives) = (copy.clone(), self.parts.var.clone(), plan.archives);
        let copied = blocking(move || Copied::inspect(&inspected, &var, archives)).await?;
        let file =
            crate::install_token::create_private(&partial).map_err(|error| write_failed(&error))?;
        let mut tar = Tarball::new(file, u64::try_from(snapshot_at_ms / 1000).unwrap_or(0));
        let check = interlock.clone();
        tar = blocking(move || {
            let size = fs::metadata(&copy)
                .map_err(|error| write_failed(&error))?
                .len();
            let source = File::open(&copy).map_err(|error| write_failed(&error))?;
            tar.append(&format!("var/{DB_FILE}"), size, source, &check)?;
            for (member, bytes) in &var_files.present {
                tar.append(member, bytes.len() as u64, bytes.as_slice(), &check)?;
            }
            Ok::<_, Failure>(tar)
        })
        .await?;

        let mut sortie_files = Vec::new();
        for (n, sortie) in (0u32..).zip(copied.sorties) {
            let size = sortie
                .disk
                .as_deref()
                .and_then(|disk| fs::metadata(disk).ok())
                .filter(fs::Metadata::is_file)
                .map(|meta| meta.len());
            let mut status = SortieFileStatus::Missing;
            if let (Some(disk), Some(size)) = (sortie.disk, size) {
                self.step(Step::BeforeArchiveFile(n)).await?;
                interlock.check()?;
                if let Ok(source) = File::open(&disk) {
                    let (check, member) = (interlock.clone(), sortie.member.clone());
                    let sha256;
                    (tar, sha256) = blocking(move || {
                        let sha256 = tar.append(&member, size, source, &check)?;
                        Ok::<_, Failure>((tar, sha256))
                    })
                    .await?;
                    status = if sha256 == sortie.sha256 {
                        SortieFileStatus::Ok
                    } else {
                        SortieFileStatus::Mismatch
                    };
                }
            }
            sortie_files.push(ManifestSortieFile {
                path: sortie.member,
                sha256: sortie.sha256,
                status,
            });
        }
        let sortie_files_missing = sortie_files
            .iter()
            .filter(|file| file.status != SortieFileStatus::Ok)
            .count();

        let (run_id, check) = (plan.id, interlock.clone());
        let (bytes, sha256) = blocking(move || {
            let manifest = serde_json::to_vec_pretty(&Manifest {
                format: MANIFEST_FORMAT,
                version: MANIFEST_VERSION,
                run_id,
                gcs_id: &var_files.gcs_id,
                snapshot_at_ms,
                software_version: env!("CARGO_PKG_VERSION"),
                includes_sortie_archives: archives,
                members: &tar.members,
                absent: &var_files.absent,
                sortie_files: &sortie_files,
            })
            .expect("a manifest serializes");
            tar.write_member(MANIFEST, manifest.len() as u64, manifest.as_slice(), &check)?;
            tar.finish()
        })
        .await?;
        let final_path = dir.join(&plan.file_name);
        blocking(move || {
            fs::rename(&partial, &final_path)?;
            #[cfg(unix)]
            File::open(final_path.parent().expect("a backup sits in var/backups"))?.sync_all()?;
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|error| write_failed(&error))?;
        discard_dir(&work);
        Ok(Written {
            snapshot_at_ms,
            bytes,
            sha256,
            watermarks: copied.watermarks,
            sortie_files_missing: u32::try_from(sortie_files_missing).unwrap_or(u32::MAX),
        })
    }

    async fn status(&self) -> Result<BackupStatus, BackupError> {
        let schedule = self.schedule().await?;
        let failed = self.last_failed_started().await?;
        let (running, last_success, last_failure, kept, runs) = self
            .parts
            .store
            .read(|conn| {
                let newest = |filter: &str| {
                    conn.query_row(
                        &format!("{RUN_COLUMNS} WHERE {filter} ORDER BY id DESC LIMIT 1"),
                        [],
                        run_from_row,
                    )
                    .optional()
                };
                let list = |sql: String| -> rusqlite::Result<Vec<BackupRun>> {
                    conn.prepare(&sql)?.query_map([], run_from_row)?.collect()
                };
                Ok::<_, StoreError>((
                    newest("outcome = 'running'")?,
                    newest("outcome = 'done'")?,
                    newest("outcome = 'failed'")?,
                    list(format!(
                        "{RUN_COLUMNS} WHERE outcome = 'done' AND pruned_at_ms IS NULL
                         ORDER BY id DESC"
                    ))?,
                    list(format!(
                        "{RUN_COLUMNS} ORDER BY id DESC LIMIT {LISTED_RUNS}"
                    ))?,
                ))
            })
            .await?;
        let now = self.now_ms();
        let last_success_at_ms = self.facts().last_success_at_ms;
        Ok(BackupStatus {
            schedule: BackupScheduleView {
                enabled: schedule.enabled,
                include_sortie_archives: schedule.include_sortie_archives,
                interval_hours: INTERVAL_HOURS,
                keep: KEEP as u32,
            },
            running,
            last_success,
            last_failure,
            stale: stale(now, last_success_at_ms),
            next_due_at_ms: schedule
                .enabled
                .then(|| next_due_ms(now, last_success_at_ms, failed)),
            deferred: if schedule.enabled {
                lock(&self.deferred).clone()
            } else {
                None
            },
            kept,
            runs,
        })
    }
}

fn write_failed(error: &io::Error) -> Failure {
    tracing::error!(%error, "backup file not written");
    Failure::Error(BackupRunError::FileWriteFailed)
}

/// The key, the secrets and the config, read into memory right after the copy.
struct VarFiles {
    gcs_id: String,
    /// `(member path, bytes)` in member order.
    present: Vec<(&'static str, Zeroizing<Vec<u8>>)>,
    absent: Vec<&'static str>,
}

impl VarFiles {
    /// A missing or unreadable key fails the run. A secrets or config file may be absent, but
    /// not unreadable.
    fn read(var: &Path) -> Result<VarFiles, Failure> {
        let unreadable_key = |error: &dyn std::fmt::Display| {
            tracing::error!(%error, "GCS identity key unreadable");
            Failure::Error(BackupRunError::IdentityUnreadable)
        };
        let key_path = var.join(KEY_FILE);
        let key = Zeroizing::new(fs::read(&key_path).map_err(|error| unreadable_key(&error))?);
        // The key was just read, so this loads it and never creates one.
        let gcs_id = match GcsIdentity::load_or_create(&key_path) {
            Ok((identity, KeyOrigin::Loaded)) => identity.gcs_id().to_owned(),
            Ok((_, KeyOrigin::Created)) => return Err(unreadable_key(&"the key went away")),
            Err(error) => return Err(unreadable_key(&error)),
        };
        let mut present = vec![("var/gcs-identity.key", key)];
        let mut absent = Vec::new();
        for (file, member) in [
            (SECRETS_FILE, "var/gcs-secrets.json"),
            (CONFIG_FILE, "var/gcs-config.json"),
        ] {
            match fs::read(var.join(file)) {
                Ok(bytes) => present.push((member, Zeroizing::new(bytes))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => absent.push(member),
                Err(error) => {
                    tracing::error!(%error, file, "var file unreadable");
                    return Err(Failure::Error(BackupRunError::VarFileUnreadable));
                }
            }
        }
        Ok(VarFiles {
            gcs_id,
            present,
            absent,
        })
    }
}

/// What the database copy says: its watermarks, and the sortie files its index names.
struct Copied {
    watermarks: Watermarks,
    sorties: Vec<SortieMember>,
}

/// One file the copy's index names.
struct SortieMember {
    /// `var/sorties/<device>/<sortie>/g<n>/<path>`.
    member: String,
    /// `None` when the index path would leave its generation directory.
    disk: Option<PathBuf>,
    /// What the index says the file hashes to.
    sha256: String,
}

impl Copied {
    /// `var` is where the live sortie files are; the index comes from the copy.
    fn inspect(copy: &Path, var: &Path, archives: bool) -> Result<Copied, Failure> {
        let failed = |error: rusqlite::Error| {
            tracing::error!(%error, "database copy unreadable");
            Failure::Error(BackupRunError::CopyFailed)
        };
        let corrupt = |error: &dyn std::fmt::Display| {
            tracing::error!(%error, "database copy is corrupt");
            Failure::Error(BackupRunError::CopyCorrupt)
        };
        let conn = rusqlite::Connection::open_with_flags(
            copy,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(failed)?;
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| corrupt(&error))?;
        if check != "ok" {
            return Err(corrupt(&check));
        }
        let max = |table: &str| -> Result<i64, Failure> {
            conn.query_row(
                &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
                [],
                |row| row.get(0),
            )
            .map_err(|error| corrupt(&error))
        };
        let watermarks = Watermarks {
            gcs_events: max("gcs_events")?,
            message_log: max("message_log")?,
            audit_events: max("audit_events")?,
        };
        let sorties = if archives {
            index::all(&conn)
                .map_err(|error| corrupt(&error))?
                .iter()
                .flat_map(|sortie| {
                    sortie
                        .files
                        .iter()
                        .map(|file| SortieMember::of(var, sortie, file))
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Copied {
            watermarks,
            sorties,
        })
    }
}

impl SortieMember {
    fn of(var: &Path, sortie: &IndexedSortie, file: &SortieFile) -> SortieMember {
        let key = &sortie.row.key;
        let generation = index::generation_dir_name(sortie.row.generation);
        let member = format!(
            "var/{ARCHIVE_DIR}/{}/{}/{generation}/{}",
            key.device, key.sortie, file.path
        );
        let inside = !file.path.is_empty()
            && file.path.split('/').all(|part| {
                !part.is_empty() && part != "." && part != ".." && !part.contains(['\\', ':'])
            });
        let disk = inside.then(|| {
            index::Archive::new(var.join(ARCHIVE_DIR))
                .generation_dir(key, sortie.row.generation)
                .join(&file.path)
        });
        SortieMember {
            member,
            disk,
            sha256: file.sha256.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SortieFileStatus {
    Ok,
    Missing,
    Mismatch,
}

#[derive(Serialize)]
struct ManifestSortieFile {
    path: String,
    sha256: String,
    status: SortieFileStatus,
}

#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    version: u32,
    run_id: i64,
    gcs_id: &'a str,
    snapshot_at_ms: i64,
    software_version: &'static str,
    includes_sortie_archives: bool,
    members: &'a [ManifestMember],
    absent: &'a [&'static str],
    sortie_files: &'a [ManifestSortieFile],
}

/// Writing the tar. Its traits stay in here.
mod tarball {
    use std::fs::File;
    use std::io::{self, Read, Write};

    use serde::Serialize;
    use sha2::{Digest as _, Sha256};

    use super::{BackupRunError, Failure, GUARD_EVERY_BYTES, Interlock, write_failed};

    /// Hashes and counts everything written to the backup file.
    struct Hashing {
        file: File,
        sha: Sha256,
        bytes: u64,
    }

    impl Write for Hashing {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let written = self.file.write(buf)?;
            self.sha.update(&buf[..written]);
            self.bytes += written as u64;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    /// Reads exactly the member's bytes, hashes them, and re-checks the vehicles every
    /// [`GUARD_EVERY_BYTES`].
    struct MemberReader<'a, R> {
        source: io::Take<R>,
        sha: Sha256,
        read: u64,
        next_check: u64,
        interlock: &'a Interlock,
        failure: Option<Failure>,
    }

    impl<R: Read> Read for MemberReader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.read >= self.next_check {
                self.next_check += GUARD_EVERY_BYTES;
                if let Err(failure) = self.interlock.check() {
                    self.failure = Some(failure);
                    return Err(io::Error::other("the backup must stop"));
                }
            }
            let read = self.source.read(buf)?;
            self.sha.update(&buf[..read]);
            self.read += read as u64;
            Ok(read)
        }
    }

    #[derive(Serialize)]
    pub(super) struct ManifestMember {
        path: String,
        bytes: u64,
        sha256: String,
    }

    /// The backup file as it is written: ustar headers, a GNU long-name entry for a path that does
    /// not fit, every member 0600 and stamped with the snapshot time.
    pub(super) struct Tarball {
        builder: tar::Builder<Hashing>,
        mtime: u64,
        pub(super) members: Vec<ManifestMember>,
    }

    impl Tarball {
        pub(super) fn new(file: File, mtime: u64) -> Tarball {
            Tarball {
                builder: tar::Builder::new(Hashing {
                    file,
                    sha: Sha256::new(),
                    bytes: 0,
                }),
                mtime,
                members: Vec::new(),
            }
        }

        /// Writes a member and lists it in the manifest. Returns its sha256.
        pub(super) fn append(
            &mut self,
            path: &str,
            size: u64,
            source: impl Read,
            interlock: &Interlock,
        ) -> Result<String, Failure> {
            let sha256 = self.write_member(path, size, source, interlock)?;
            self.members.push(ManifestMember {
                path: path.to_owned(),
                bytes: size,
                sha256: sha256.clone(),
            });
            Ok(sha256)
        }

        /// Writes exactly `size` bytes of `source` as `path`. A source that yields fewer fails the
        /// run, since the header already promised `size`.
        pub(super) fn write_member(
            &mut self,
            path: &str,
            size: u64,
            source: impl Read,
            interlock: &Interlock,
        ) -> Result<String, Failure> {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(size);
            header.set_mode(0o600);
            header.set_mtime(self.mtime);
            header.set_uid(0);
            header.set_gid(0);
            let mut reader = MemberReader {
                source: source.take(size),
                sha: Sha256::new(),
                read: 0,
                next_check: GUARD_EVERY_BYTES,
                interlock,
                failure: None,
            };
            let appended = self.builder.append_data(&mut header, path, &mut reader);
            if let Some(failure) = reader.failure {
                return Err(failure);
            }
            appended.map_err(|error| write_failed(&error))?;
            if reader.read != size {
                tracing::error!(
                    path,
                    size,
                    read = reader.read,
                    "a backup member changed size"
                );
                return Err(Failure::Error(BackupRunError::FileWriteFailed));
            }
            Ok(hex::encode(reader.sha.finalize()))
        }

        /// Ends the archive and makes it durable. Returns the file's size and sha256.
        pub(super) fn finish(self) -> Result<(u64, String), Failure> {
            let mut hashing = self
                .builder
                .into_inner()
                .map_err(|error| write_failed(&error))?;
            hashing.flush().map_err(|error| write_failed(&error))?;
            hashing
                .file
                .sync_all()
                .map_err(|error| write_failed(&error))?;
            Ok((hashing.bytes, hex::encode(hashing.sha.finalize())))
        }
    }
}

/// Keeps the newest [`KEPT_RUNS`] rows, every kept backup's row, and the running row.
fn keep_newest_runs(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM backup_runs
         WHERE id <= (SELECT id FROM backup_runs ORDER BY id DESC LIMIT 1 OFFSET ?1)
             AND outcome != 'running'
             AND NOT (outcome = 'done' AND pruned_at_ms IS NULL)",
        [KEPT_RUNS],
    )
}

const RUN_COLUMNS: &str = "SELECT id, trigger, actor, started_at_ms, snapshot_at_ms,
         finished_at_ms, outcome, error, file_name, bytes, sha256, includes_sortie_archives,
         sortie_files_missing, pruned_at_ms IS NOT NULL, missing_at_ms IS NOT NULL
     FROM backup_runs";

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackupRun> {
    Ok(BackupRun {
        id: row.get(0)?,
        trigger: from_wire(row.get(1)?)?,
        actor: row.get(2)?,
        started_at_ms: row.get(3)?,
        snapshot_at_ms: row.get(4)?,
        finished_at_ms: row.get(5)?,
        outcome: from_wire(row.get(6)?)?,
        error: row
            .get::<_, Option<String>>(7)?
            .map(from_wire)
            .transpose()?,
        file_name: row.get(8)?,
        bytes: row
            .get::<_, Option<i64>>(9)?
            .map(|bytes| u64::try_from(bytes).unwrap_or(0)),
        sha256: row.get(10)?,
        includes_sortie_archives: row.get(11)?,
        sortie_files_missing: row.get(12)?,
        pruned: row.get(13)?,
        file_missing: row.get(14)?,
    })
}

/// An enum as its wire value, which is also its text in `backup_runs`.
fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => unreachable!("a backup enum serializes as its name"),
    }
}

fn from_wire<T: DeserializeOwned>(text: String) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(text)).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupTrigger {
    Schedule,
    Person,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupOutcome {
    Running,
    Done,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupRunError {
    MaintenanceBlocked,
    InsufficientDiskSpace,
    IdentityUnreadable,
    VarFileUnreadable,
    CopyFailed,
    CopyCorrupt,
    FileWriteFailed,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupRun {
    pub id: i64,
    pub trigger: BackupTrigger,
    pub actor: Option<String>,
    pub started_at_ms: i64,
    pub snapshot_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub outcome: BackupOutcome,
    pub error: Option<BackupRunError>,
    /// Under `var/backups/`.
    pub file_name: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub includes_sortie_archives: bool,
    pub sortie_files_missing: u32,
    pub pruned: bool,
    pub file_missing: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupScheduleView {
    pub enabled: bool,
    pub include_sortie_archives: bool,
    pub interval_hours: u32,
    pub keep: u32,
}

/// Why the schedule waits, since when, and which vehicles hold it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupDeferral {
    pub since_ms: i64,
    pub blockers: Vec<HoldBlocker>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupStatus {
    pub schedule: BackupScheduleView,
    pub running: Option<BackupRun>,
    pub last_success: Option<BackupRun>,
    pub last_failure: Option<BackupRun>,
    pub stale: bool,
    pub next_due_at_ms: Option<i64>,
    pub deferred: Option<BackupDeferral>,
    /// Newest first.
    pub kept: Vec<BackupRun>,
    /// The newest 20, newest first.
    pub runs: Vec<BackupRun>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartBackup {
    /// Overrides the schedule setting for this run.
    pub include_sortie_archives: Option<bool>,
}

#[derive(Debug)]
pub enum BackupError {
    InProgress {
        run_id: i64,
    },
    /// Appendix B refuses these vehicles. Nothing started.
    Blocked(Vec<Blocker>),
    InsufficientDiskSpace {
        needed_bytes: u64,
        free_bytes: u64,
    },
    StoreUnavailable,
}

impl From<StoreError> for BackupError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "backup store failed");
        BackupError::StoreUnavailable
    }
}

impl DomainError for BackupError {
    fn code(&self) -> &'static str {
        match self {
            BackupError::InProgress { .. } => "backup_in_progress",
            BackupError::Blocked(_) => "maintenance_blocked",
            BackupError::InsufficientDiskSpace { .. } => "insufficient_disk_space",
            BackupError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            BackupError::InProgress { .. } | BackupError::Blocked(_) => StatusCode::CONFLICT,
            BackupError::InsufficientDiskSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
            BackupError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            BackupError::InProgress { run_id } => {
                params.insert("run_id".into(), (*run_id).into());
            }
            BackupError::Blocked(blockers) => {
                params.insert("blockers".into(), blockers_param(blockers));
            }
            BackupError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes,
            } => {
                params.insert("needed_bytes".into(), (*needed_bytes).into());
                params.insert("free_bytes".into(), (*free_bytes).into());
            }
            BackupError::StoreUnavailable => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "database_backup_dump_backup_failed",
            "database_backup_dump_backup_failed_2",
            "database_backup_produce_backup_failed",
            "database_backup_produce_backup_failed_2",
            "database_backup_produce_insufficient_space",
            "database_backup_verify_backup_verify_failed",
            "database_backup_verify_backup_verify_failed_2",
            "database_backups_refusal_backup_in_progress",
            // Answered as `maintenance_blocked` with the blocking vehicles.
            "fleet_arming_guard_vehicles_blocking_maintenance_telemetry_stale",
            "fleet_arming_guard_vehicles_blocking_maintenance_vehicle_armed",
        ]
    }
}

/// `GET /backups` and `POST /backups`, to nest under `/api/platform/v1`.
pub fn routes(backups: Backups) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_backups),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(post_backup),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("platform.backup.run")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(backups)
}

/// The schedule, the running and last runs, the deferral, and the kept backups.
#[utoipa::path(get, path = "/backups", responses(
    (status = 200, body = BackupStatus),
    (status = 503, description = "`store_unavailable`"),
))]
async fn get_backups(State(backups): State<Backups>) -> Result<Json<BackupStatus>, ApiError> {
    Ok(Json(backups.inner.status().await?))
}

/// Starts a backup now, unless a vehicle may be armed.
#[utoipa::path(
    post,
    path = "/backups",
    request_body = StartBackup,
    responses(
        (status = 202, body = BackupRun),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`; `backup_in_progress` with `params.run_id`"),
        (status = 503, description = "`store_unavailable`"),
        (status = 507, description = "`insufficient_disk_space` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_backup(
    actor: Actor,
    State(backups): State<Backups>,
    Json(StartBackup {
        include_sortie_archives,
    }): Json<StartBackup>,
) -> Result<(StatusCode, Json<BackupRun>), ApiError> {
    let archives = match include_sortie_archives {
        Some(archives) => archives,
        None => backups.inner.schedule().await?.include_sortie_archives,
    };
    let run = backups
        .inner
        .start(Trigger::Person(actor), archives)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}
