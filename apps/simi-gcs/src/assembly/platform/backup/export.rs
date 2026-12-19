//! `POST /backups/{id}/export`: a kept backup sealed with the admin's backup password in the old
//! DX-Sky format (spec PLT-21), streamed as a download or written to a removable drive under
//! `Simi GCS Backups/`, optionally with the AI model files beside it as a `.dxsmodels`.
//!
//! The export re-streams the kept tar through the sealing writer. It reads the tar's manifest
//! first, checks every member's sha256 against it while streaming, and writes the final record
//! only after every member matched and the vehicles were checked once more. No export starts
//! while a vehicle may be armed, and none completes if one arms midway (appendix B `BackupRun`).
//! A drive file is written as `.partial` and renamed over the final name only when complete.
#![expect(
    dead_code,
    reason = "G8-02 acceptance-test scaffolding; the implementation wires exports and removes this"
)]

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::Response;
use fleet_models::FleetModels;
use ops_api::ArmedGuard;
use serde::{Deserialize, Serialize};
use simi_http::{
    AssistantClass, Audit, AuditCloser, Auth, BoxFuture, EventKind, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use super::Backups;
use super::sealed::Kdf;
use crate::assembly::platform::removable::{ByteSeam, DrivesPort};

#[cfg(test)]
mod tests;

/// The largest file a FAT32 drive holds.
pub const FAT_MAX_FILE_BYTES: u64 = (4 << 30) - 1;
pub const BACKUP_SUFFIX: &str = ".dxsbak";
pub const MODELS_SUFFIX: &str = ".dxsmodels";

/// Where an export waits on the test hook. Each hook is awaited before the guard check of its
/// step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "named after the design's hook points"
)]
pub enum ExportStep {
    /// Before the `n`-th member of the kept tar, counted from 0 in member order. The tar is
    /// already open.
    BeforeMember(u32),
    /// Every member went out and matched; the final record is next.
    BeforeFinal,
    /// The `.dxsbak` is final; the `.dxsmodels` is next.
    BeforeModels,
}

/// Awaited at each [`ExportStep`]. `None` in the product.
pub type ExportHook = Arc<dyn Fn(ExportStep) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct ExportParts {
    /// The kept backups and their folder.
    pub backups: Backups,
    /// The model files a removable export writes beside the backup.
    pub models: FleetModels,
    /// Checked for `BackupRun` over every vehicle the GCS knows.
    pub guard: ArmedGuard,
    pub drives: DrivesPort,
    /// [`Kdf::WRITER`] in the product.
    pub kdf: Kdf,
    /// The largest file a FAT drive takes: [`FAT_MAX_FILE_BYTES`] in the product.
    pub fat_max_file_bytes: u64,
    /// Before each write to a drive file.
    pub write: Option<ByteSeam>,
    pub step: Option<ExportHook>,
}

/// The exports. One at a time. Cheap to clone.
#[derive(Clone)]
pub struct Exports {
    parts: Arc<ExportParts>,
}

impl Exports {
    pub fn new(parts: ExportParts) -> Exports {
        Exports {
            parts: Arc::new(parts),
        }
    }

    /// Stops the export that goes and resolves once it ended: no `.partial` stays, and a
    /// download is cut before its final record.
    pub async fn stop(&self) {
        todo!("G8-02")
    }

    /// Resolves once no export goes.
    #[cfg(test)]
    pub async fn settled(&self) {
        todo!("G8-02")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExportDestination {
    /// The sealed file is the response body.
    Download,
    /// The sealed file goes to `<drive>/Simi GCS Backups/`.
    Removable,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportBackup {
    /// The backup password: 10 to 1024 characters. Never stored, logged or audited.
    pub password: String,
    pub destination: ExportDestination,
    /// A listed removable drive's mount. Required for `removable`.
    pub drive: Option<String>,
    /// Defaults to what the backup holds. `true` for a backup without originals is refused.
    pub include_sortie_archives: Option<bool>,
    /// Writes the live models' files beside the backup. Removable only.
    #[serde(default)]
    pub include_models: bool,
}

/// How the `.dxsmodels` part of a removable export ended. Its failure never undoes the backup.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ModelsExported {
    Written {
        file_name: String,
        bytes: u64,
        sha256: String,
        count: u32,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupExported {
    pub backup_id: i64,
    pub file_name: String,
    /// The folder the file is in.
    pub location: String,
    pub bytes: u64,
    pub sha256: String,
    pub includes_sortie_archives: bool,
    pub models: Option<ModelsExported>,
}

/// `POST /backups/{id}/export`, to nest under `/api/platform/v1`.
pub fn routes(exports: Exports) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(post_export),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("platform.backup.export")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(exports)
}

/// Seals a kept backup to a download or a removable drive, unless a vehicle may be armed.
#[utoipa::path(
    post,
    path = "/backups/{id}/export",
    params(("id" = i64, Path)),
    request_body = ExportBackup,
    responses(
        (status = 200, description = "The sealed backup, `application/octet-stream`"),
        (status = 201, body = BackupExported),
        (status = 404, description = "`unknown_backup`, `backup_file_missing`"),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`; `export_in_progress`"),
        (status = 422, description = "`password_too_short`, `password_too_long`, `drive_not_removable`, `models_need_removable`, `sortie_archives_not_in_backup`, `file_too_large_for_drive`"),
        (status = 500, description = "`backup_corrupt`, `export_write_failed`"),
        (status = 503, description = "`store_unavailable`"),
        (status = 507, description = "`insufficient_disk_space` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_export(
    State(exports): State<Exports>,
    Path(id): Path<i64>,
    closer: AuditCloser,
    Json(request): Json<ExportBackup>,
) -> Response {
    let _ = (exports, id, closer, request);
    todo!("G8-02")
}
