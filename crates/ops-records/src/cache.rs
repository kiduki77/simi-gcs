//! The derived sortie cache `var/sortie-cache.db` (spec REC-24, architecture "저장소"): whatever is
//! computed from archived sortie files so a request only reads (map tracks, channel copies,
//! judgments). It is not backed up and it is never migrated. Deleting it, or changing any
//! [`DerivedStep`], empties it, and the [`Filler`] builds it again from the archive.
//!
//! Filling is background work. It waits while `ArmedGuard(BackgroundDefer, AllVehicles)` blocks
//! (spec appendix B decision 3), so a flight never shares the PC with it. A registered vehicle the
//! fleet has not heard since the GCS started counts as unknown, so a GCS that starts mid-flight does
//! not fill before it has heard the vehicle land.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use simi_store::rusqlite::{Connection, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use utoipa::ToSchema;

use crate::RecordsError;
use crate::index::{self, Archive, IndexedSortie, SortieKey, SortieKeyRef};

pub const CACHE_FILE: &str = "sortie-cache.db";
/// How often a deferred fill asks the guard again. Vehicle state has no event for "all landed".
pub const DEFER_RECHECK: Duration = Duration::from_secs(30);
/// How often the filler looks for work nobody woke it for, such as a sortie that failed before.
pub const RESCAN: Duration = Duration::from_secs(600);

/// The sysids registered on this GCS, read at each check.
pub type Registered = Arc<dyn Fn() -> Vec<Sysid> + Send + Sync>;

/// Who `ArmedGuard(BackgroundDefer)` blocks: every vehicle in the fleet, and every registered one,
/// which is unknown until the fleet has heard it. Empty when background work may run.
pub fn background_blockers(guard: &ArmedGuard, registered: &Registered) -> Vec<Blocker> {
    let mut blockers = Vec::new();
    if let GuardDecision::Blocked(found) =
        guard.check(GuardSite::BackgroundDefer, &GuardScope::AllVehicles)
    {
        blockers.extend(found);
    }
    if let Some(sysids) = SysidSet::new(registered())
        && let GuardDecision::Blocked(found) =
            guard.check(GuardSite::BackgroundDefer, &GuardScope::Vehicles(sysids))
    {
        blockers.extend(found);
    }
    blockers.sort_by_key(|blocker| blocker.sysid);
    blockers.dedup();
    blockers
}

/// The rows a step wrote for one sortie are replaced in one transaction with its bookkeeping row.
pub type CacheWrite = Box<dyn FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send>;

/// One kind of derived data. A step owns its tables and its rows for each sortie.
pub trait DerivedStep: Send + Sync + 'static {
    /// Unique among the steps.
    fn name(&self) -> &'static str;
    /// Raise it whenever what the step writes changes. The cache is then rebuilt.
    fn version(&self) -> u32;
    /// `CREATE TABLE` statements for this step's tables.
    fn schema(&self) -> &'static str;
    /// Reads `sortie`'s files under `dir` and returns the write that replaces this step's rows for
    /// it, deleting any rows of an older generation first. Runs on a blocking thread.
    fn derive(&self, sortie: &IndexedSortie, dir: &Path) -> Result<CacheWrite, DeriveError>;
    /// Deletes this step's rows for `key`, at any generation.
    fn forget(&self, tx: &Transaction<'_>, key: &SortieKey) -> Result<(), StoreError>;
}

/// Where the filler is, for `GET /archive/cache` and the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FillState {
    Idle,
    Filling,
    Deferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CacheFill {
    pub state: FillState,
    /// (sortie, step) pairs the filler still lacks.
    pub pending: u64,
    /// Derived since the last clear or start.
    pub derived: u64,
    /// Failed since the last clear or start.
    pub failed: u64,
    pub deferred_by: Vec<u8>,
    pub cleared_at_ms: Option<i64>,
}

/// `POST /archive/cache/rebuild`. No `keys` means the whole cache.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct CacheRebuildRequest {
    pub keys: Option<Vec<SortieKeyRef>>,
}

/// Why a step could not derive a sortie. The filler logs it and tries again on a later pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeriveError(pub String);

/// The open cache. Cheap to clone.
#[derive(Clone)]
pub struct SortieCache {
    store: Store,
}

impl SortieCache {
    /// Opens or creates the cache at `path` for `steps`. A cache built for other steps, or other
    /// versions of them, is emptied first. A cache that does not open, as when it is corrupt, is
    /// deleted and made again: everything in it comes from the archive.
    pub async fn open(path: &Path, steps: &[Arc<dyn DerivedStep>]) -> Result<Self, StoreError> {
        match Self::open_once(path, steps).await {
            Ok(cache) => Ok(cache),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "sortie cache unreadable, made again");
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let mut file = path.as_os_str().to_owned();
                    file.push(suffix);
                    match std::fs::remove_file(&file) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(StoreError::from(error)),
                    }
                }
                Self::open_once(path, steps).await
            }
        }
    }

    async fn open_once(path: &Path, steps: &[Arc<dyn DerivedStep>]) -> Result<Self, StoreError> {
        let store = Store::open(path)?;
        let format = format_of(steps);
        let schemas: Vec<&'static str> = steps.iter().map(|step| step.schema()).collect();
        let opened = store
            .write(Durability::Normal, move |tx| {
                let current: Option<String> = tx
                    .query_row("SELECT format FROM cache_format", [], |row| row.get(0))
                    .ok();
                if current.as_deref() == Some(format.as_str()) {
                    return Ok(());
                }
                if current.is_some() {
                    tracing::info!(
                        from = current,
                        to = format,
                        "sortie cache rebuilds for new steps"
                    );
                }
                drop_all_tables(tx)?;
                tx.execute_batch(
                    "CREATE TABLE cache_format (format TEXT NOT NULL);
                     CREATE TABLE derived (
                         step TEXT NOT NULL,
                         device_id TEXT NOT NULL,
                         sortie_id TEXT NOT NULL,
                         generation INTEGER NOT NULL,
                         PRIMARY KEY (step, device_id, sortie_id)
                     ) WITHOUT ROWID;",
                )?;
                for schema in schemas {
                    tx.execute_batch(schema)?;
                }
                tx.execute("INSERT INTO cache_format (format) VALUES (?1)", [format])?;
                Ok::<_, StoreError>(())
            })
            .await;
        match opened {
            Ok(()) => Ok(Self { store }),
            Err(error) => {
                // The file is deleted next, which Windows refuses while it is open.
                let _ = store.close().await;
                Err(error)
            }
        }
    }

    /// For the readers of derived rows.
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub async fn close(self) -> Result<(), StoreError> {
        self.store.close().await
    }
}

fn format_of(steps: &[Arc<dyn DerivedStep>]) -> String {
    let mut parts: Vec<String> = steps
        .iter()
        .map(|step| format!("{}@{}", step.name(), step.version()))
        .collect();
    parts.sort();
    format!("1;{}", parts.join(","))
}

fn drop_all_tables(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let tables: Vec<String> = tx
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        tx.execute_batch(&format!("DROP TABLE \"{}\"", table.replace('"', "\"\"")))?;
    }
    Ok(())
}

/// What one pass of the filler did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fill {
    /// Every held sortie was tried by every step. `failed` will be tried again on a later pass.
    Done { derived: usize, failed: usize },
    /// The guard blocked before the next piece of work. Nothing more was derived this pass.
    Deferred(Vec<Blocker>),
}

/// Builds the cache from the index and the archive.
#[derive(Clone)]
pub struct Filler {
    pub cache: SortieCache,
    /// `gcs.db`, holding the index.
    pub index: Store,
    pub archive: Archive,
    pub guard: ArmedGuard,
    pub registered: Registered,
    pub steps: Vec<Arc<dyn DerivedStep>>,
}

impl Filler {
    /// Derives what each step lacks for each held sortie at its held generation, asking the guard
    /// before each piece of work.
    pub async fn fill(&self) -> Result<Fill, StoreError> {
        let held = self.index.read(index::rows).await?;
        let done = self.cache.store.read(derived).await?;
        let (mut count, mut failed) = (0, 0);
        for row in held {
            let generation = i64::try_from(row.generation.get()).unwrap_or(i64::MAX);
            let mark = |step: &Arc<dyn DerivedStep>| {
                (
                    step.name().to_owned(),
                    row.key.device.as_str().to_owned(),
                    row.key.sortie.as_str().to_owned(),
                )
            };
            let pending: Vec<&Arc<dyn DerivedStep>> = self
                .steps
                .iter()
                .filter(|step| done.get(&mark(step)) != Some(&generation))
                .collect();
            if pending.is_empty() {
                continue;
            }
            let key = row.key.clone();
            // Removed or replaced since the rows were read: the next pass sees it as it is now.
            let Some(sortie) = self.index.read(move |conn| index::get(conn, &key)).await? else {
                continue;
            };
            if sortie.row.generation != row.generation {
                continue;
            }
            for step in pending {
                let mark = mark(step);
                let blockers = background_blockers(&self.guard, &self.registered);
                if !blockers.is_empty() {
                    return Ok(Fill::Deferred(blockers));
                }
                let (step, input, dir) = (
                    Arc::clone(step),
                    sortie.clone(),
                    self.archive.generation_dir(&row.key, row.generation),
                );
                let derived = tokio::task::spawn_blocking(move || step.derive(&input, &dir))
                    .await
                    .unwrap_or_else(|panic| Err(DeriveError(format!("step panicked: {panic}"))));
                let write = match derived {
                    Ok(write) => write,
                    Err(DeriveError(reason)) => {
                        tracing::warn!(
                            step = mark.0,
                            device = mark.1,
                            sortie = mark.2,
                            reason,
                            "derived data not built"
                        );
                        failed += 1;
                        continue;
                    }
                };
                self.cache
                    .store
                    .write(Durability::Normal, move |tx| {
                        write(tx)?;
                        tx.execute(
                            "INSERT INTO derived (step, device_id, sortie_id, generation)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT (step, device_id, sortie_id)
                             DO UPDATE SET generation = excluded.generation",
                            params![mark.0, mark.1, mark.2, generation],
                        )?;
                        Ok::<_, StoreError>(())
                    })
                    .await?;
                count += 1;
            }
        }
        Ok(Fill::Done {
            derived: count,
            failed,
        })
    }

    /// Fills now, again whenever [`FillerTask::wake`] is called, after [`DEFER_RECHECK`] while
    /// deferred, and every [`RESCAN`].
    pub fn spawn(self) -> FillerTask {
        let wake = Arc::new(Notify::new());
        let woken = Arc::clone(&wake);
        let task = tokio::spawn(async move {
            loop {
                let pause = match self.fill().await {
                    Ok(Fill::Deferred(blockers)) => {
                        tracing::debug!(
                            ?blockers,
                            "sortie cache fill deferred while vehicles may fly"
                        );
                        DEFER_RECHECK
                    }
                    Ok(Fill::Done { derived, failed }) => {
                        if derived + failed > 0 {
                            tracing::info!(derived, failed, "sortie cache filled");
                        }
                        RESCAN
                    }
                    Err(error) => {
                        tracing::error!(%error, "sortie cache fill failed");
                        RESCAN
                    }
                };
                tokio::select! {
                    () = woken.notified() => {}
                    () = tokio::time::sleep(pause) => {}
                }
            }
        });
        FillerTask { wake, task }
    }
}

/// The running filler. Stop it before closing the cache.
pub struct FillerTask {
    wake: Arc<Notify>,
    task: JoinHandle<()>,
}

impl FillerTask {
    /// A cloneable handle for the routes: wake, progress and rebuild.
    pub fn handle(&self) -> FillerHandle {
        FillerHandle {
            wake: Arc::clone(&self.wake),
        }
    }

    /// Asks for a pass now, as after a sortie was indexed.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// [`FillerTask::wake`] for whoever indexes sorties without holding the task.
    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let wake = Arc::clone(&self.wake);
        Arc::new(move || wake.notify_one())
    }

    pub async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// The routes' handle on the running filler. Cheap to clone.
#[derive(Clone)]
pub struct FillerHandle {
    wake: Arc<Notify>,
}

impl FillerHandle {
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The fill's progress, changed as it moves.
    pub fn progress(&self) -> watch::Receiver<CacheFill> {
        todo!("G6-10a: FillerHandle::progress")
    }

    /// Forgets the rows of `keys`, or of every sortie, then wakes the filler.
    pub async fn rebuild(&self, keys: Option<Vec<SortieKey>>) -> Result<CacheFill, StoreError> {
        let _ = keys;
        todo!("G6-10a: FillerHandle::rebuild")
    }
}

/// Empties the derived cache, or the rows of chosen sorties, and fills it again. Readers keep
/// answering meanwhile.
#[utoipa::path(post, path = "/archive/cache/rebuild",
    request_body = CacheRebuildRequest,
    responses(
        (status = 202, body = CacheFill),
        (status = 400, description = "too_many_sorties"),
    ))]
pub(crate) async fn rebuild_cache(
    State(filler): State<FillerHandle>,
    Json(request): Json<CacheRebuildRequest>,
) -> Result<(StatusCode, Json<CacheFill>), RecordsError> {
    let _ = (filler, request);
    todo!("G6-10a: POST /archive/cache/rebuild")
}

/// Where the derived cache fill is.
#[utoipa::path(get, path = "/archive/cache", responses((status = 200, body = CacheFill)))]
pub(crate) async fn cache_fill(
    State(filler): State<FillerHandle>,
) -> Result<Json<CacheFill>, RecordsError> {
    let _ = filler;
    todo!("G6-10a: GET /archive/cache")
}

type Mark = (String, String, String);

fn derived(conn: &Connection) -> Result<HashMap<Mark, i64>, StoreError> {
    let mut statement =
        conn.prepare("SELECT step, device_id, sortie_id, generation FROM derived")?;
    let rows = statement.query_map([], |row| {
        Ok(((row.get(0)?, row.get(1)?, row.get(2)?), row.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
