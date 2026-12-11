//! Retention policy and runs, file usage per storage area, and the disk-low notice (spec PLT-24).
//!
//! A run deletes rows of the closed class registry only (`flight_events` over `gcs_events` and
//! `message_log`, `audit_events`), through the owner crates' prune functions. It runs only while
//! the newest successful backup is 0 to 24 h old, and deletes a row only when it is past its
//! class cutoff and its id is at or below that backup's watermark for its table. Each batch
//! commits its deletions, its audit row and its count in one transaction.

#![allow(
    dead_code,
    reason = "G6-10b acceptance scaffolding; the implementation wires it into main and the assembly"
)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, BoxFuture, DomainError, Params, Role, RouteSpec,
    Routes,
};
use simi_store::{MigrationSet, Store, StoreError};
use utoipa::ToSchema;

use super::settings::Settings;

/// The `retention_runs` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_retention", ["0003_retention_runs"]);

/// Rows one batch transaction deletes at most.
pub const BATCH_ROWS: usize = 5_000;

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

/// The retention runs and their monitor. Cheap to clone.
#[derive(Clone)]
pub struct Retention {
    parts: Arc<RetentionParts>,
}

impl Retention {
    /// Marks a run the last process left `running` as `interrupted`.
    pub async fn open(_parts: RetentionParts) -> Result<Retention, StoreError> {
        todo!("G6-10b")
    }

    /// Ticks once at once, then every 10 min, until [`Retention::stop`].
    pub fn spawn_monitor(&self) {
        todo!("G6-10b")
    }

    /// Stops the monitor and any run. A run ends at its next batch boundary. Resolves once
    /// nothing of the retention writes to the store any more, so the store may close.
    pub async fn stop(&self) {
        todo!("G6-10b")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionTrigger {
    Schedule,
    Person,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RetentionOutcome {
    Running,
    Done,
    Deferred,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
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

#[derive(Debug, Clone, Serialize, ToSchema)]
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
        &[]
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
    State(_retention): State<Retention>,
) -> Result<Json<RetentionStatus>, ApiError> {
    todo!("G6-10b")
}

/// Starts a run now.
#[utoipa::path(
    post,
    path = "/retention/run",
    responses(
        (status = 202, body = RetentionRun),
        (status = 409, description = "`retention_running`; `retention_deferred` with `params.reason`"),
    ),
)]
async fn run_retention(
    _actor: Actor,
    State(_retention): State<Retention>,
) -> Result<(StatusCode, Json<RetentionRun>), ApiError> {
    todo!("G6-10b")
}

#[cfg(test)]
mod tests;
