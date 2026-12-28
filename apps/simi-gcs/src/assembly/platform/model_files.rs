//! `POST /model-files/restore`: the AI model files of a `.dxsmodels` archive on a removable
//! drive, back into the model store (spec PLT-22).
//!
//! The archive opens with the backup password through the old DX-Sky seal. `fleet-models` stages
//! and places the files: nothing enters the store before the whole archive authenticated, it
//! belongs to this database, and every file hashes to its name. Only a named archive under the
//! drive's `Simi GCS Backups/` is read.

use std::fs;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fleet_models::{FleetModels, ModelFilesRestored, ModelsError, StageError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{
    ApiError, AssistantClass, Audit, AuditCloser, AuditOutcome, Auth, DomainError, EventKind,
    Params, Role, RouteSpec, Routes,
};
use tokio::sync::watch;
use utoipa::ToSchema;

use super::backup::export::MODELS_SUFFIX;
use super::backup::sealed::{
    Bounds, OpeningReader, PASSWORD_MAX_CHARS, Password, SealError, password_bounds,
};
use super::removable::{self, ByteSeam, DrivesPort, SeamedReader, is_link};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod listing_tests;

/// The longest archive name before its suffix.
const MAX_STEM_CHARS: usize = 200;

pub struct ModelFilesParts {
    pub models: FleetModels,
    pub drives: DrivesPort,
    /// Before each read from the archive file.
    pub read: Option<ByteSeam>,
}

impl ModelFilesParts {
    /// What `main` wires: the OS's removable drives and no seam.
    pub fn product(models: FleetModels) -> ModelFilesParts {
        ModelFilesParts {
            models,
            drives: removable::product(),
            read: None,
        }
    }
}

/// Model file restores. One at a time. Cheap to clone.
#[derive(Clone)]
pub struct ModelFiles {
    inner: Arc<Inner>,
}

struct Inner {
    parts: ModelFilesParts,
    /// Set by `stop`; staging reads it between pieces.
    stop: Arc<AtomicBool>,
    /// How many restores run.
    running: watch::Sender<usize>,
}

/// One running restore, counted until it ends.
struct Running(Arc<Inner>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|running| *running -= 1);
    }
}

impl ModelFiles {
    pub fn new(parts: ModelFilesParts) -> ModelFiles {
        ModelFiles {
            inner: Arc::new(Inner {
                parts,
                stop: Arc::new(AtomicBool::new(false)),
                running: watch::channel(0).0,
            }),
        }
    }

    /// Stops a restore that stages and resolves once it ended with nothing staged.
    pub async fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let mut running = self.inner.running.subscribe();
        let _ = running.wait_for(|running| *running == 0).await;
    }

    fn running(&self) -> Running {
        self.inner.running.send_modify(|running| *running += 1);
        Running(Arc::clone(&self.inner))
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreModelFiles {
    /// The backup password the archive was sealed with: 1 to 1024 characters.
    #[schema(value_type = String)]
    pub password: Password,
    /// A listed removable drive's mount.
    pub drive: String,
    /// A file name under the drive's `Simi GCS Backups/`: `[A-Za-z0-9._-]{1,200}.dxsmodels`.
    pub file_name: String,
}

#[derive(Debug)]
pub enum RestoreError {
    PasswordTooShort,
    PasswordTooLong,
    DriveNotRemovable,
    ModelFileNotFound,
    Seal(SealError),
    OtherDatabase,
    Store(ModelsError),
    Failed,
}

impl DomainError for RestoreError {
    fn code(&self) -> &'static str {
        match self {
            RestoreError::PasswordTooShort => "password_too_short",
            RestoreError::PasswordTooLong => "password_too_long",
            RestoreError::DriveNotRemovable => "drive_not_removable",
            RestoreError::ModelFileNotFound => "model_file_not_found",
            RestoreError::Seal(seal) => seal.code(),
            RestoreError::OtherDatabase => "model_archive_of_another_db",
            RestoreError::Store(ModelsError::Storage) | RestoreError::Failed => {
                "model_restore_failed"
            }
            RestoreError::Store(error) => error.code(),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RestoreError::PasswordTooShort
            | RestoreError::PasswordTooLong
            | RestoreError::DriveNotRemovable
            | RestoreError::Seal(_) => StatusCode::UNPROCESSABLE_ENTITY,
            RestoreError::ModelFileNotFound => StatusCode::NOT_FOUND,
            RestoreError::OtherDatabase => StatusCode::CONFLICT,
            RestoreError::Store(ModelsError::Storage) | RestoreError::Failed => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            RestoreError::Store(error) => error.status(),
        }
    }

    fn params(&self) -> Params {
        match self {
            RestoreError::PasswordTooShort => object(json!({ "min_chars": 1 })),
            RestoreError::PasswordTooLong => object(json!({ "max_chars": PASSWORD_MAX_CHARS })),
            RestoreError::Store(error) => error.params(),
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

fn object(value: Value) -> Params {
    match value {
        Value::Object(params) => params,
        _ => Params::new(),
    }
}

/// A plain archive name: `[A-Za-z0-9._-]{1,200}.dxsmodels`.
fn archive_name(name: &str) -> bool {
    name.strip_suffix(MODELS_SUFFIX).is_some_and(|stem| {
        (1..=MAX_STEM_CHARS).contains(&stem.len())
            && stem
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

impl ModelFiles {
    async fn answer(
        &self,
        closer: AuditCloser,
        request: Result<Json<RestoreModelFiles>, JsonRejection>,
    ) -> Response {
        let Json(request) = match request {
            Ok(request) => request,
            Err(rejection) => {
                let response = rejection.into_response();
                closer.close(
                    response.status(),
                    outcome(json!({ "reason": "bad_request" })),
                );
                return response;
            }
        };
        let file_name = request.file_name.clone();
        match self.restore(request).await {
            Ok(restored) => {
                let mut row = json!(restored);
                row["file_name"] = file_name.into();
                closer.close(StatusCode::OK, outcome(row));
                (StatusCode::OK, Json(restored)).into_response()
            }
            Err(error) => {
                closer.close(
                    error.status(),
                    outcome(json!({ "file_name": file_name, "reason": error.code() })),
                );
                ApiError::from(error).into_response()
            }
        }
    }

    async fn restore(
        &self,
        request: RestoreModelFiles,
    ) -> Result<ModelFilesRestored, RestoreError> {
        let RestoreModelFiles {
            password,
            drive,
            file_name,
        } = request;
        password_bounds(password.as_str(), 1).map_err(|bounds| match bounds {
            Bounds::TooShort => RestoreError::PasswordTooShort,
            Bounds::TooLong => RestoreError::PasswordTooLong,
        })?;
        let parts = &self.inner.parts;
        let drives = Arc::clone(&parts.drives);
        let drive = tokio::task::spawn_blocking(move || removable::find(&drives, &drive))
            .await
            .map_err(|_| RestoreError::Failed)?
            .ok_or(RestoreError::DriveNotRemovable)?;
        if !archive_name(&file_name) {
            return Err(RestoreError::ModelFileNotFound);
        }
        let folder = drive.root.join(removable::BACKUP_FOLDER);
        let path = folder.join(&file_name);
        let plain = |path: &std::path::Path, dir: bool| {
            fs::symlink_metadata(path).is_ok_and(|meta| {
                !is_link(&meta) && if dir { meta.is_dir() } else { meta.is_file() }
            })
        };
        if !plain(&folder, true) || !plain(&path, false) {
            return Err(RestoreError::ModelFileNotFound);
        }
        let archive_bytes = fs::metadata(&path)
            .map_err(|_| RestoreError::ModelFileNotFound)?
            .len();
        let _running = self.running();
        let mut restore = parts
            .models
            .model_files_restore(archive_bytes)
            .await
            .map_err(RestoreError::Store)?;
        let (seam, stop) = (parts.read.clone(), Arc::clone(&self.inner.stop));
        let (restore, staged) = tokio::task::spawn_blocking(move || {
            let staged = stage(&mut restore, &path, &password, seam, &stop);
            (restore, staged)
        })
        .await
        .map_err(|_| RestoreError::Failed)?;
        staged?;
        restore.commit().await.map_err(RestoreError::Store)
    }
}

/// Opens the archive through the seal and stages it. Blocking.
fn stage(
    restore: &mut fleet_models::ModelFilesRestore,
    path: &std::path::Path,
    password: &Password,
    seam: Option<ByteSeam>,
    stop: &AtomicBool,
) -> Result<(), RestoreError> {
    let file = fs::File::open(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            RestoreError::ModelFileNotFound
        } else {
            read_failed(&error)
        }
    })?;
    let mut reader = OpeningReader::new(SeamedReader::new(file, seam), password.as_str())
        .map_err(|error| seal_or_failed(&error))?;
    restore
        .stage(&mut reader, stop)
        .map_err(|error| match error {
            StageError::Invalid => RestoreError::Seal(SealError::BundleInvalid),
            StageError::OtherDatabase => RestoreError::OtherDatabase,
            StageError::Read(error) => seal_or_failed(&error),
            StageError::Stopped | StageError::Storage => RestoreError::Failed,
        })
}

fn seal_or_failed(error: &io::Error) -> RestoreError {
    match SealError::of(error) {
        Some(seal) => RestoreError::Seal(seal),
        None => read_failed(error),
    }
}

fn read_failed(error: &io::Error) -> RestoreError {
    tracing::error!(%error, "a model archive could not be read");
    RestoreError::Failed
}

fn outcome(value: Value) -> Option<AuditOutcome> {
    match value {
        Value::Object(map) => Some(AuditOutcome(map)),
        _ => None,
    }
}

/// `POST /model-files/restore` and `GET /model-files`, to nest under `/api/platform/v1`.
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
        .route(
            simi_http::handler!(get_model_files),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(model_files)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ModelFilesQuery {
    /// A listed removable drive's mount.
    pub drive: String,
}

/// The `.dxsmodels` archives a restore on the drive opens, by name descending.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelFileList {
    pub files: Vec<ModelFileEntry>,
    /// More archives are on the drive than the list holds.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelFileEntry {
    /// What a restore's `file_name` names.
    pub file_name: String,
    pub size_bytes: u64,
    /// When the file was last written, `null` when the drive does not say.
    pub modified_at_ms: Option<i64>,
}

/// The model file archives under a removable drive's `Simi GCS Backups/`, before a restore. No
/// archive is opened and no password is asked.
#[utoipa::path(
    get,
    path = "/model-files",
    params(ModelFilesQuery),
    responses(
        (status = 200, body = ModelFileList),
        (status = 422, description = "`drive_not_removable`"),
        (status = 500, description = "`model_files_unreadable`"),
    ),
)]
async fn get_model_files(
    State(_model_files): State<ModelFiles>,
    Query(query): Query<ModelFilesQuery>,
) -> Response {
    let _drive = query.drive;
    todo!("G8-09: list the archives a restore opens")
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
    request: Result<Json<RestoreModelFiles>, JsonRejection>,
) -> Response {
    // The restore, its slot, its staged files and its audit row live in this task; a client
    // that leaves must not drop them.
    let task = tokio::spawn(async move { model_files.answer(closer, request).await });
    task.await
        .unwrap_or_else(|_| ApiError::from(RestoreError::Failed).into_response())
}

#[cfg(test)]
mod own_tests {
    use super::*;

    #[test]
    fn only_plain_archive_names_are_read() {
        for name in [
            "simi-backup-1-20261219T030405Z.dxsmodels",
            "a.dxsmodels",
            "A_b-9.x.dxsmodels",
        ] {
            assert!(archive_name(name), "{name}");
        }
        let long = format!("{}.dxsmodels", "a".repeat(201));
        for name in [
            "",
            ".dxsmodels",
            "x.dxsbak",
            "a/b.dxsmodels",
            "a\\b.dxsmodels",
            "../x.dxsmodels",
            "x.dxsmodels ",
            "가.dxsmodels",
            long.as_str(),
        ] {
            assert!(!archive_name(name), "{name:?}");
        }
        assert!(archive_name(&format!("{}.dxsmodels", "a".repeat(200))));
    }

    #[test]
    fn a_request_never_shows_its_password() {
        let request: RestoreModelFiles = serde_json::from_value(json!({
            "password": "correct horse battery staple",
            "drive": "E:",
            "file_name": "a.dxsmodels",
        }))
        .unwrap();
        assert!(!format!("{request:?}").contains("horse"), "{request:?}");
    }
}
