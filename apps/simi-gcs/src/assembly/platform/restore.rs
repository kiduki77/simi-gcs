//! Restore from a backup (spec PLT-23, appendix B `RestoreRestart`).
//!
//! `POST /restore` takes a kept backup by id or an uploaded `.dxsbak` with its password. Every
//! check on the backup runs on a private copy under `var/restore/staged-<id>/` while the GCS
//! serves. Only then, and only while no vehicle may be armed, is `var/restore/pending.json`
//! written and the process restarted. At the next start [`apply_pending`] swaps the files in
//! before anything opens them, carries forward the replay floors and model revocations the
//! backup cannot know, keeps the replaced set in `var/restore/previous-<id>/`, and returns to it
//! when the restored set does not open.

// Scaffolding for the frozen acceptance tests; the implementation wires these into `serve` and
// removes this allow.
#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use ops_api::ArmedGuard;
use serde::{Deserialize, Serialize};
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, Authenticator, BoxFuture, RouteSpec, Routes,
};
use simi_store::{MigrationSet, Store, StoreError};
use utoipa::ToSchema;

use super::backup::Backups;
use super::first_run::RestartRequest;
use super::listener::LinksHeard;
use super::retention::{DiskSpacePort, WallClock};

#[cfg(test)]
mod tests;

/// The largest upload, as the old GCS allowed.
pub const MAX_UPLOAD_BYTES: u64 = 32 << 30;
/// Space that must stay free on `var`'s volume while a restore stages.
pub const FREE_MARGIN_BYTES: u64 = 1 << 30;
/// Staging re-reads the free space after this many bytes written.
pub const SPACE_CHECK_EVERY_BYTES: u64 = 64 << 20;

/// The size and space bounds a restore enforces while it stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreLimits {
    /// An upload longer than this is refused, declared or not.
    pub max_upload_bytes: u64,
    /// Staging stops once less than this would stay free.
    pub free_margin_bytes: u64,
    pub space_check_every_bytes: u64,
}

impl RestoreLimits {
    pub const PRODUCT: RestoreLimits = RestoreLimits {
        max_upload_bytes: MAX_UPLOAD_BYTES,
        free_margin_bytes: FREE_MARGIN_BYTES,
        space_check_every_bytes: SPACE_CHECK_EVERY_BYTES,
    };
}

/// Where a staging restore waits on the test hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStep {
    /// Every check on the staged copy passed. The second guard check and `pending.json` come
    /// next.
    AfterStage,
}

/// Awaited at each [`RestoreStep`]. `None` in the product.
pub type RestoreHook = Arc<dyn Fn(RestoreStep) -> BoxFuture<'static, ()> + Send + Sync>;

/// Whether an admin account exists.
pub type AdminExists = Arc<dyn Fn() -> BoxFuture<'static, Result<bool, StoreError>> + Send + Sync>;

pub struct RestoreParts {
    /// The live `gcs.db`: kept backups, the request audit row.
    pub store: Store,
    /// Kept backups by id.
    pub backups: Backups,
    /// Holds the live files; staging goes to `var/restore/`.
    pub var: PathBuf,
    /// Every migration set of this binary. A staged database is checked and migrated with these.
    pub migrations: &'static [MigrationSet],
    /// Checked for `RestoreRestart` over every vehicle the GCS knows.
    pub guard: ArmedGuard,
    /// The links must have run long enough that the fleet holds every vehicle that flies.
    pub links: LinksHeard,
    pub restart: RestartRequest,
    /// Who the request's session is. The route is public because a fresh PC has no admin.
    pub authenticator: Arc<dyn Authenticator>,
    pub admin_exists: AdminExists,
    /// Free and total space of the volume that holds `var`.
    pub disk_space: DiskSpacePort,
    pub limits: RestoreLimits,
    pub wall_ms: WallClock,
    pub step: Option<RestoreHook>,
}

/// The restore route's state. Cheap to clone.
#[derive(Clone)]
pub struct Restores {
    inner: Arc<Inner>,
}

struct Inner {
    parts: RestoreParts,
}

impl Restores {
    pub fn new(parts: RestoreParts) -> Restores {
        Restores {
            inner: Arc::new(Inner { parts }),
        }
    }

    /// Ends a staging restore and resolves once nothing of it writes any more. A stopped restore
    /// leaves no staging folder and no `pending.json`.
    pub async fn stop(&self) {
        let _ = &self.inner.parts;
        todo!("G8-03: stop a staging restore")
    }

    /// Resolves once no restore stages.
    #[cfg(test)]
    pub async fn settled(&self) {
        todo!("G8-03: await the staging task")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestoreSource {
    /// A backup kept in `var/backups/`, by id.
    Kept,
    /// An uploaded `.dxsbak`.
    Upload,
}

/// The backup's sortie archive files against `var/sorties/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct SortieFileCounts {
    /// Absent here; the restore adds them.
    pub add: u32,
    /// Here with the same bytes.
    pub present: u32,
    /// Here with other bytes; left as they are.
    pub conflict: u32,
    /// Named by the backup's index but not in the backup.
    pub missing: u32,
}

/// What `POST /restore` accepted. The GCS then restarts to apply it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestoreAccepted {
    pub restore_id: String,
    pub source: RestoreSource,
    pub gcs_id: String,
    pub run_id: i64,
    pub snapshot_at_ms: i64,
    pub software_version: String,
    pub includes_sortie_archives: bool,
    /// Counted at staging; the start that applies counts again.
    pub sortie_files: SortieFileCounts,
}

/// The form of `POST /restore`, in part order: `backup_id`, or `password` then `file` last.
#[derive(ToSchema)]
pub struct RestoreForm {
    /// A kept backup's id.
    pub backup_id: Option<i64>,
    /// The upload's password: 1 to 1024 characters. Never stored, logged or audited.
    pub password: Option<String>,
    /// The `.dxsbak`.
    #[schema(value_type = Option<String>, format = Binary)]
    pub file: Option<Vec<u8>>,
}

/// `POST /restore`, to nest under `/api/platform/v1`.
pub fn routes(restores: Restores) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(post_restore),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited(
                    "a refused restore changes nothing; an accepted one is audited by the \
                     handler, then again in the restored DB",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(restores)
}

/// Checks a backup and restarts the GCS to restore it, unless a vehicle may be armed. With no
/// admin, only a local request with the install token in `X-Setup-Token`.
#[utoipa::path(
    post,
    path = "/restore",
    request_body(content = RestoreForm, content_type = "multipart/form-data"),
    responses(
        (status = 202, body = RestoreAccepted),
        (status = 401, description = "`unauthorized`"),
        (status = 403, description = "`forbidden`, `restore_local_only`, `install_token_invalid`"),
        (status = 404, description = "`unknown_backup`, `backup_file_missing`"),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`; `links_settling` with `params.retry_after_s`; `restore_in_progress`; `restart_pending`"),
        (status = 413, description = "`bundle_too_large` with `params.max_bytes`"),
        (status = 422, description = "`restore_form_invalid`, `password_too_short`, `password_too_long`, `wrong_password`, `bundle_invalid`, `bundle_unsupported`, `bundle_tampered`, `backup_invalid` with `params.reason`, `backup_corrupt`, `backup_from_newer_version` with `params.unknown`"),
        (status = 500, description = "`restore_failed`"),
        (status = 503, description = "`store_unavailable`"),
        (status = 507, description = "`insufficient_disk_space` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_restore(
    State(restores): State<Restores>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<RestoreAccepted>), ApiError> {
    let _ = (restores, peer, headers, body);
    todo!("G8-03: POST /restore")
}

/// Where an apply waits on the test hook. A test that drops the apply there crashes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyStep {
    /// After the `n`-th rename of the swap, counted from 0.
    AfterMove(u32),
    /// The swap released its own lock on `var/gcs.lock`; the verify's `Store::open` comes next.
    BetweenLocks,
    /// After the `n`-th write or check of the verify, counted from 0.
    AfterVerifyStep(u32),
    /// After the `n`-th rename or removal of a rollback, counted from 0.
    AfterRollbackStep(u32),
}

/// Awaited at each [`ApplyStep`]. `None` in the product.
pub type ApplyHook = Arc<dyn Fn(ApplyStep) -> BoxFuture<'static, ()> + Send + Sync>;

/// A failure a test makes the verify meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFault {
    /// The verify fails after the restored DB wrote to its WAL.
    AfterRestoredWrite,
    /// The previous DB's signing and beacon floors cannot be read.
    PreviousFloorsUnreadable,
}

pub struct ApplyParts {
    pub var: PathBuf,
    pub migrations: &'static [MigrationSet],
    pub hook: Option<ApplyHook>,
    pub fault: Option<ApplyFault>,
}

/// How a start's apply ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// No `pending.json`. Stale staging folders are removed.
    NothingPending,
    Applied {
        restore_id: String,
    },
    /// The previous set is live again; `last.json` says why.
    RolledBack {
        restore_id: String,
    },
}

#[derive(Debug)]
pub enum ApplyError {
    /// Another process holds `var/gcs.lock`.
    AlreadyRunning,
    /// The journal or a file could not be read, written or moved.
    Io(io::Error),
}

/// Applies or rolls back `var/restore/pending.json`. `serve` calls it after logging starts and
/// before anything opens a file in `var`.
pub async fn apply_pending(
    var: &Path,
    migrations: &'static [MigrationSet],
) -> Result<ApplyOutcome, ApplyError> {
    apply(ApplyParts {
        var: var.to_owned(),
        migrations,
        hook: None,
        fault: None,
    })
    .await
}

/// [`apply_pending`] with the test seams.
pub async fn apply(parts: ApplyParts) -> Result<ApplyOutcome, ApplyError> {
    let _ = parts;
    todo!("G8-03: apply a pending restore")
}
