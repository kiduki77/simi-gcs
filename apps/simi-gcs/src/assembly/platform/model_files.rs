//! `POST /model-files/restore`: the AI model files of a `.dxsmodels` archive on a removable
//! drive, back into the model store (spec PLT-22).
//!
//! The archive opens with the backup password through the old DX-Sky seal. `fleet-models` stages
//! and places the files: nothing enters the store before the whole archive authenticated, it
//! belongs to this database, and every file hashes to its name. Only a named archive under the
//! drive's `Simi GCS Backups/` is read.
//!
//! `GET /model-files` lists the archives a restore opens, by the same predicate: a plain file
//! whose name passes [`archive_name`], found in the plain backup folder under exactly that name.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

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

/// The most archives a list holds.
const LIST_CAP: usize = 500;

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
    /// A list could not read the drive.
    ListUnreadable,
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
            RestoreError::ListUnreadable => "model_files_unreadable",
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
            RestoreError::Store(ModelsError::Storage)
            | RestoreError::Failed
            | RestoreError::ListUnreadable => StatusCode::INTERNAL_SERVER_ERROR,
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
        &[
            "model_registry_service_restore_artifacts_model_archive_incomplete",
            "model_registry_service_restore_artifacts_model_archive_of_another_db",
            "backup_model_archive_open_into_bundle_invalid",
            "backup_model_archive_open_into_bundle_invalid_2",
            "backup_model_archive_open_into_bundle_invalid_3",
            "backup_model_archive_open_into_bundle_invalid_4",
            "backup_model_archive_open_into_bundle_tampered",
            "backup_model_archive_open_into_bundle_tampered_2",
            "backup_model_archive_open_into_bundle_unsupported",
            "backup_model_archive_open_model_archive_bundle_invalid",
            "database_backups_models_gcs_storage_insufficient",
            "database_backups_models_model_archive_incomplete",
            "database_backups_models_model_archive_of_another_db",
            "database_backups_models_model_store_of_another_db",
            "database_backups_models_models_restore_failed",
            "database_backups_models_models_restore_in_progress",
            "database_backups_models_storage_unavailable",
            "database_backups_models_wrong_password",
            "database_backups_removable_models_directory_drive_not_removable",
            "database_backups_restore_models_models_file_not_found",
            "database_backups_restore_models_models_restore_in_progress",
        ]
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

fn plain_folder(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

/// The entry's exact name and metadata when it is a plain archive file. Never follows a link.
fn plain_archive(entry: &fs::DirEntry) -> Option<(String, fs::Metadata)> {
    let name = entry.file_name().into_string().ok()?;
    if !archive_name(&name) {
        return None;
    }
    let meta = fs::symlink_metadata(entry.path()).ok()?;
    (meta.is_file() && !is_link(&meta)).then_some((name, meta))
}

/// The archive a restore opens for `name`: an entry of the plain folder `folder` named exactly
/// `name`, byte for byte, that is a plain archive file. A volume that folds case never opens
/// another spelling.
fn archive_at(folder: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    if !archive_name(name) || !plain_folder(folder) {
        return Ok(None);
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_name() == name && plain_archive(&entry).is_some() {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Every archive [`archive_at`] opens in `folder`, the [`LIST_CAP`] greatest names first. `read` is
/// called with 0 before the folder is read. Blocking.
fn list_archives(folder: &Path, read: Option<&ByteSeam>) -> Result<ModelFileList, RestoreError> {
    let unreadable = |error: io::Error| {
        tracing::error!(%error, "a removable drive's model files could not be listed");
        RestoreError::ListUnreadable
    };
    if let Some(seam) = read {
        seam(0).map_err(unreadable)?;
    }
    let mut files = Vec::new();
    if plain_folder(folder) {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(unreadable(error)),
        };
        for entry in entries.into_iter().flatten() {
            if let Some((file_name, meta)) = plain_archive(&entry.map_err(unreadable)?) {
                files.push(ModelFileEntry {
                    file_name,
                    size_bytes: meta.len(),
                    modified_at_ms: meta
                        .modified()
                        .ok()
                        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                        .and_then(|since| i64::try_from(since.as_millis()).ok()),
                });
            }
        }
    }
    files.sort_by(|a, b| b.file_name.cmp(&a.file_name));
    let truncated = files.len() > LIST_CAP;
    files.truncate(LIST_CAP);
    Ok(ModelFileList { files, truncated })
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
        let folder = drive.root.join(removable::BACKUP_FOLDER);
        let path = tokio::task::spawn_blocking(move || archive_at(&folder, &file_name))
            .await
            .map_err(|_| RestoreError::Failed)?
            .or_else(|error| match error.kind() {
                io::ErrorKind::NotFound => Ok(None),
                _ => Err(read_failed(&error)),
            })?
            .ok_or(RestoreError::ModelFileNotFound)?;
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
    State(model_files): State<ModelFiles>,
    Query(query): Query<ModelFilesQuery>,
) -> Response {
    match model_files.list(query.drive).await {
        Ok(list) => (StatusCode::OK, Json(list)).into_response(),
        Err(error) => ApiError::from(error).into_response(),
    }
}

impl ModelFiles {
    async fn list(&self, drive: String) -> Result<ModelFileList, RestoreError> {
        let parts = &self.inner.parts;
        let (drives, read) = (Arc::clone(&parts.drives), parts.read.clone());
        tokio::task::spawn_blocking(move || {
            let drive = removable::find(&drives, &drive).ok_or(RestoreError::DriveNotRemovable)?;
            list_archives(&drive.root.join(removable::BACKUP_FOLDER), read.as_ref())
        })
        .await
        .map_err(|_| RestoreError::ListUnreadable)?
    }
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
