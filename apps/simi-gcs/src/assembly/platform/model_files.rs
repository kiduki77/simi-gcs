//! `POST /model-files/restore`: the AI model files of a `.dxsmodels` archive on a removable
//! drive, back into the model store (spec PLT-22).
//!
//! The archive opens with the backup password through the old DX-Sky seal. `fleet-models` stages
//! and places the files: nothing enters the store before the whole archive authenticated, it
//! belongs to this database, and every file hashes to its name. Only a named archive under the
//! drive's `Simi GCS Backups/` is read.
#![expect(
    dead_code,
    reason = "G8-02 acceptance-test scaffolding; the implementation wires the restore and removes this"
)]

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::response::Response;
use fleet_models::FleetModels;
use serde::Deserialize;
use simi_http::{AssistantClass, Audit, AuditCloser, Auth, EventKind, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use super::removable::{ByteSeam, DrivesPort};

#[cfg(test)]
mod tests;

pub struct ModelFilesParts {
    pub models: FleetModels,
    pub drives: DrivesPort,
    /// Before each read from the archive file.
    pub read: Option<ByteSeam>,
}

/// Model file restores. One at a time. Cheap to clone.
#[derive(Clone)]
pub struct ModelFiles {
    parts: Arc<ModelFilesParts>,
}

impl ModelFiles {
    pub fn new(parts: ModelFilesParts) -> ModelFiles {
        ModelFiles {
            parts: Arc::new(parts),
        }
    }

    /// Stops a restore that stages and resolves once it ended with nothing staged.
    pub async fn stop(&self) {
        todo!("G8-02")
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreModelFiles {
    /// The backup password the archive was sealed with: 1 to 1024 characters.
    pub password: String,
    /// A listed removable drive's mount.
    pub drive: String,
    /// A file name under the drive's `Simi GCS Backups/`: `[A-Za-z0-9._-]{1,200}.dxsmodels`.
    pub file_name: String,
}

/// `POST /model-files/restore`, to nest under `/api/platform/v1`.
pub fn routes(model_files: ModelFiles) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(post_restore),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("platform.model_files.restore")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(model_files)
}

/// Puts the model files of an archive on a removable drive back into the model store.
#[utoipa::path(
    post,
    path = "/model-files/restore",
    request_body = RestoreModelFiles,
    responses(
        (status = 200, body = fleet_models::ModelFilesRestored),
        (status = 404, description = "`model_file_not_found`"),
        (status = 409, description = "`model_restore_in_progress`, `model_archive_of_another_db`, `model_store_busy`, `model_store_moving`"),
        (status = 422, description = "`drive_not_removable`, `password_too_short`, `password_too_long`, `wrong_password`, `bundle_invalid`, `bundle_unsupported`, `bundle_tampered`"),
        (status = 500, description = "`model_restore_failed`"),
        (status = 503, description = "`model_store_unavailable` with `params.path`"),
        (status = 507, description = "`insufficient_storage` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_restore(
    State(model_files): State<ModelFiles>,
    closer: AuditCloser,
    Json(request): Json<RestoreModelFiles>,
) -> Response {
    let _ = (model_files, closer, request);
    todo!("G8-02")
}
