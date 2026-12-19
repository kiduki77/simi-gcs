//! Scheduled and immediate backups (spec PLT-20, appendix B `BackupRun`).
//!
//! A backup is one private tar under `var/backups/`: a `VACUUM INTO` copy of `gcs.db`, the GCS
//! identity key, `gcs-secrets.json`, `gcs-config.json`, on request the held sortie archive files,
//! and `manifest.json` last. Extracting it into an empty `var/` gives a GCS with the same data
//! and the same identity. No step runs while a vehicle may be armed: a scheduled backup defers, a
//! person's is refused. Retention reads the newest kept backup's facts through
//! [`Backups::facts_port`].
#![expect(
    dead_code,
    reason = "G8-01 acceptance-test scaffolding; the implementation wires backups and removes this"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::ArmedGuard;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, EventKind, Role, RouteSpec, Routes,
};
use simi_store::{MigrationSet, Store, StoreError};
use utoipa::ToSchema;

use super::health::HoldBlocker;
use super::retention::{BackupPort, DiskSpacePort, WallClock};
use super::settings::Settings;

#[cfg(test)]
mod tests;

/// The `backup_runs` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_backup", ["0004_backup_runs"]);

/// How often the monitor checks whether a backup is due. The first check comes one tick after
/// start.
pub const TICK: Duration = Duration::from_secs(300);

/// Kept `done` backups, shared by scheduled and person runs.
pub const KEEP: usize = 7;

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
    pub fn product(_store: Store, _var: &Path, _guard: ArmedGuard) -> BackupParts {
        todo!("G8-01")
    }
}

/// The backup runs and their monitor. Cheap to clone.
#[derive(Clone)]
pub struct Backups {
    parts: Arc<BackupParts>,
}

impl Backups {
    /// Marks a run the last process left `running` as `interrupted` and removes its files, and
    /// marks each `done` row whose file is gone as `file_missing`.
    pub async fn open(_parts: BackupParts) -> Result<Backups, StoreError> {
        todo!("G8-01")
    }

    /// Ticks every [`TICK`], the first one tick after start, until [`Backups::stop`].
    pub fn spawn_monitor(&self) {
        todo!("G8-01")
    }

    /// One scheduler check: starts a scheduled run when one is due and every vehicle is clear,
    /// or records the deferral. Returns once a run started or did not.
    pub async fn tick(&self) {
        todo!("G8-01")
    }

    /// Stops the monitor and any run, and resolves once nothing of the backups writes any more.
    /// A stopped run ends `interrupted` with no partial file.
    pub async fn stop(&self) {
        todo!("G8-01")
    }

    /// What retention reads: the newest `done` backup by id that is not pruned and whose file
    /// exists, and whether a run goes.
    pub fn facts_port(&self) -> BackupPort {
        todo!("G8-01")
    }

    /// Resolves once no run is going.
    #[cfg(test)]
    pub async fn settled(&self) {
        todo!("G8-01")
    }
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
async fn get_backups(State(_backups): State<Backups>) -> Result<Json<BackupStatus>, ApiError> {
    todo!("G8-01")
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
    _actor: Actor,
    State(_backups): State<Backups>,
    Json(_body): Json<StartBackup>,
) -> Result<(StatusCode, Json<BackupRun>), ApiError> {
    todo!("G8-01")
}
