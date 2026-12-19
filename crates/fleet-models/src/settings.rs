//! `/ai-settings`: AI thresholds, the model store view, the store move and adoption.

mod moving;
mod store;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, AuditCloser, AuditOutcome, DomainError};
use simi_store::Durability;
use simi_store::rusqlite::{self, Connection};
use utoipa::ToSchema;

use crate::error::ModelsError;
use crate::seams::{FsEvent, Point, Seams};
use crate::{FleetModels, actor_name, audit_outcome, now_ms};

pub(crate) use moving::{Inspection, MoveStatus, Prepared};
pub(crate) use store::{
    BLOBS_DIR, BlockingSlot, CHECK_BOUND, Located, MarkerCheck, MarkerOutcome, MarkerTask,
    StoreLocation, StoreState, Sweep, TMP_DIR, check_marker, read_free_space, read_known,
    reset_tmp,
};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelAiThresholds {
    /// 1 to 10 000.
    pub latency_ms: u32,
    /// Above 0, at most 1.
    pub fps_ratio: f64,
    /// 0 to 100.
    pub drop_pct: f64,
}

impl ModelAiThresholds {
    fn check(&self) -> Result<(), ModelsError> {
        let field = if !(1..=10_000).contains(&self.latency_ms) {
            "latency_ms"
        } else if !(self.fps_ratio > 0.0 && self.fps_ratio <= 1.0) {
            "fps_ratio"
        } else if !(0.0..=100.0).contains(&self.drop_pct) {
            "drop_pct"
        } else {
            return Ok(());
        };
        Err(ModelsError::InvalidAiThresholds { field })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelAiSettings {
    pub thresholds: ModelAiThresholds,
    pub model_store: ModelStoreView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelStoreView {
    /// Absolute, as configured.
    pub path: String,
    pub default: bool,
    pub state: ModelStoreState,
    /// Sum of model sizes from gcs.db.
    pub used_bytes: u64,
    /// `None` when unreadable, slower than 2 s, or the store is unavailable.
    pub free_bytes: Option<u64>,
    pub r#move: Option<ModelStoreMove>,
    /// The folder the last move left with its files.
    pub previous_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelStoreState {
    Available,
    Unavailable { reason: ModelStoreUnavailableReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelStoreUnavailableReason {
    Missing,
    NotThisStore,
    Unreadable,
    Unreachable,
    Unwritable,
    Linked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelStoreMove {
    pub target: String,
    pub started_by: String,
    pub started_at_ms: i64,
    #[serde(flatten)]
    pub state: ModelStoreMoveState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelStoreMoveState {
    Copying {
        copied_bytes: u64,
        total_bytes: u64,
    },
    Done {
        at_ms: i64,
        discarded: Vec<String>,
    },
    Failed {
        at_ms: i64,
        #[serde(flatten)]
        failure: ModelStoreMoveFailure,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ModelStoreMoveFailure {
    SourceCorrupt { sha256: String },
    SourceMissing { sha256: String },
    SourceUnreadable { sha256: String },
    InsufficientStorage,
    Io,
    Stopped,
}

impl ModelStoreMoveFailure {
    fn reason(&self) -> &'static str {
        match self {
            ModelStoreMoveFailure::SourceCorrupt { .. } => "source_corrupt",
            ModelStoreMoveFailure::SourceMissing { .. } => "source_missing",
            ModelStoreMoveFailure::SourceUnreadable { .. } => "source_unreadable",
            ModelStoreMoveFailure::InsufficientStorage => "insufficient_storage",
            ModelStoreMoveFailure::Io => "io",
            ModelStoreMoveFailure::Stopped => "stopped",
        }
    }

    fn sha256(&self) -> Option<&str> {
        match self {
            ModelStoreMoveFailure::SourceCorrupt { sha256 }
            | ModelStoreMoveFailure::SourceMissing { sha256 }
            | ModelStoreMoveFailure::SourceUnreadable { sha256 } => Some(sha256),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelStoreMoveRequest {
    pub path: String,
    #[serde(default)]
    pub discard_missing: bool,
}

/// The thresholds in force with the `model_settings.version` that committed them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Published {
    pub version: i64,
    pub thresholds: ModelAiThresholds,
}

/// The `model_settings` row as `open` needs it.
pub(crate) struct SettingsRow {
    pub published: Published,
    pub store_id: String,
    pub store_path: Option<String>,
}

pub(crate) fn read_settings(conn: &Connection) -> rusqlite::Result<SettingsRow> {
    conn.query_row(
        "SELECT latency_ms, fps_ratio, drop_pct, version, store_id, store_path \
         FROM model_settings WHERE id = 1",
        [],
        |row| {
            Ok(SettingsRow {
                published: Published {
                    version: row.get(3)?,
                    thresholds: ModelAiThresholds {
                        latency_ms: row.get(0)?,
                        fps_ratio: row.get(1)?,
                        drop_pct: row.get(2)?,
                    },
                },
                store_id: row.get(4)?,
                store_path: row.get(5)?,
            })
        },
    )
}

/// Runs the filesystem seam for `event`, if a test installed one.
pub(crate) fn fs_event(seams: &Seams, event: FsEvent<'_>) -> io::Result<()> {
    seams.fs.as_ref().map_or(Ok(()), |seam| seam(event))
}

/// A store path that passed the allowlist of path forms. Built only by `parse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorePath(PathBuf);

const MAX_STORE_PATH_CHARS: usize = 1024;

impl StorePath {
    /// The refusal is the `invalid_model_store_path` reason: `empty`, `too_long`,
    /// `not_absolute`, `unsupported_prefix`, `dot_segments`, `bad_component` or
    /// `reserved_name`.
    pub(crate) fn parse(text: &str) -> Result<StorePath, &'static str> {
        if text.is_empty() {
            return Err("empty");
        }
        if text.chars().count() > MAX_STORE_PATH_CHARS {
            return Err("too_long");
        }
        if text.chars().any(char::is_control) {
            return Err("bad_component");
        }
        let path = Path::new(text);
        let mut components = path.components();
        #[cfg(windows)]
        {
            use std::path::Prefix;
            match components.next() {
                Some(Component::Prefix(prefix)) => match prefix.kind() {
                    Prefix::Disk(_) | Prefix::UNC(..) => {}
                    _ => return Err("unsupported_prefix"),
                },
                _ => return Err("not_absolute"),
            }
        }
        if components.next() != Some(Component::RootDir) {
            return Err("not_absolute");
        }
        let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
        if text
            .split(separators)
            .any(|segment| segment == "." || segment == "..")
        {
            return Err("dot_segments");
        }
        for component in components {
            let Component::Normal(name) = component else {
                return Err("dot_segments");
            };
            check_component(name)?;
        }
        Ok(StorePath(path.to_path_buf()))
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }
}

#[cfg(windows)]
fn check_component(name: &OsStr) -> Result<(), &'static str> {
    let name = name.to_string_lossy();
    if name.ends_with(['.', ' ']) || name.contains([':', '<', '>', '"', '|', '?', '*']) {
        return Err("bad_component");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|digit| digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit())
    };
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT")
    {
        return Err("reserved_name");
    }
    Ok(())
}

#[cfg(not(windows))]
fn check_component(_: &OsStr) -> Result<(), &'static str> {
    Ok(())
}

/// The deepest existing ancestor canonicalized, the rest appended, case-folded on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathIdentity(Vec<OsString>);

impl PathIdentity {
    #[cfg(test)]
    pub(crate) fn of(path: &Path) -> io::Result<PathIdentity> {
        PathIdentity::of_with(path, &Seams::default())
    }

    pub(crate) fn of_with(path: &Path, seams: &Seams) -> io::Result<PathIdentity> {
        let mut absent = Vec::new();
        let mut base = path;
        while std::fs::symlink_metadata(base).is_err() {
            match (base.parent(), base.file_name()) {
                (Some(parent), Some(name)) => {
                    absent.push(name.to_owned());
                    base = parent;
                }
                _ => break,
            }
        }
        let mut canonical = None;
        fs_event(
            seams,
            FsEvent::Canonicalize {
                path: base,
                canonical: &mut canonical,
            },
        )?;
        let canonical = match canonical {
            Some(canonical) => canonical,
            None => std::fs::canonicalize(base)?,
        };
        let mut parts: Vec<OsString> = canonical
            .components()
            .map(|component| match component {
                Component::Normal(name) => fold(name),
                other => fold_special(other.as_os_str()),
            })
            .collect();
        parts.extend(absent.iter().rev().map(|name| fold(name)));
        Ok(PathIdentity(parts))
    }

    /// `self` is `other` or lies inside it, component-wise.
    pub(crate) fn is_within(&self, other: &PathIdentity) -> bool {
        self.0.len() >= other.0.len() && self.0[..other.0.len()] == other.0[..]
    }
}

#[cfg(windows)]
fn fold(name: &OsStr) -> OsString {
    name.to_string_lossy()
        .trim_end_matches(['.', ' '])
        .to_lowercase()
        .into()
}

#[cfg(windows)]
fn fold_special(name: &OsStr) -> OsString {
    name.to_string_lossy().to_lowercase().into()
}

#[cfg(not(windows))]
fn fold(name: &OsStr) -> OsString {
    name.to_owned()
}

#[cfg(not(windows))]
fn fold_special(name: &OsStr) -> OsString {
    name.to_owned()
}

impl FleetModels {
    /// Saves the thresholds and publishes them. The write and the publish run in one task, so
    /// a client that leaves after the commit does not skip the publish.
    async fn save_thresholds(
        &self,
        values: ModelAiThresholds,
        actor: &Actor,
    ) -> Result<ModelAiThresholds, ModelsError> {
        let models = self.clone();
        let by = actor_name(actor);
        let task = tokio::spawn(async move {
            let at = now_ms();
            let version = models
                .inner
                .store
                .write(Durability::Normal, move |tx| {
                    Ok::<_, ModelsError>(tx.query_row(
                        "UPDATE model_settings SET latency_ms = ?1, fps_ratio = ?2, \
                         drop_pct = ?3, version = version + 1, updated_by = ?4, updated_at = ?5 \
                         WHERE id = 1 RETURNING version",
                        rusqlite::params![
                            values.latency_ms,
                            values.fps_ratio,
                            values.drop_pct,
                            by,
                            at
                        ],
                        |row| row.get::<_, i64>(0),
                    )?)
                })
                .await?;
            models.point(Point::ThresholdsCommitted { version }).await;
            models.inner.thresholds.send_if_modified(|published| {
                if version > published.version {
                    *published = Published {
                        version,
                        thresholds: values,
                    };
                    true
                } else {
                    false
                }
            });
            Ok(values)
        });
        task.await.map_err(|_| ModelsError::Storage)?
    }
}

#[utoipa::path(get, path = "/ai-settings", responses((status = 200, body = ModelAiSettings)))]
pub(crate) async fn ai_settings(
    State(models): State<FleetModels>,
) -> Result<Json<ModelAiSettings>, ModelsError> {
    Ok(Json(ModelAiSettings {
        thresholds: models.thresholds(),
        model_store: models.store_view().await?,
    }))
}

#[utoipa::path(put, path = "/ai-settings/thresholds", request_body = ModelAiThresholds,
    responses((status = 200, body = ModelAiThresholds),
        (status = 422, description = "`invalid_ai_thresholds`")))]
pub(crate) async fn put_thresholds(
    actor: Actor,
    State(models): State<FleetModels>,
    Json(request): Json<ModelAiThresholds>,
) -> Result<(Extension<AuditOutcome>, Json<ModelAiThresholds>), ModelsError> {
    request.check()?;
    let saved = models.save_thresholds(request, &actor).await?;
    let outcome = audit_outcome(serde_json::to_value(saved).expect("thresholds serialize"));
    Ok((outcome, Json(saved)))
}

/// The audit reason of a refused move.
fn refusal_reason(error: &ModelsError) -> &'static str {
    match error {
        ModelsError::InvalidModelStorePath { reason } => reason,
        other => other.code(),
    }
}

#[utoipa::path(put, path = "/ai-settings/model-store", request_body = ModelStoreMoveRequest,
    responses((status = 202, body = ModelStoreView, description = "The move started"),
        (status = 200, body = ModelStoreView, description = "The path is the current store"),
        (status = 409, description = "`model_store_busy` or `model_store_moving`"),
        (status = 422, description = "`invalid_model_store_path`"),
        (status = 503, description = "`model_store_unavailable`"),
        (status = 507, description = "`insufficient_storage`")))]
pub(crate) async fn move_store(
    actor: Actor,
    closer: AuditCloser,
    State(models): State<FleetModels>,
    request: Result<Json<ModelStoreMoveRequest>, JsonRejection>,
) -> Response {
    // Between the start and the spawned copy, the move's state, write guard, created folders
    // and audit row live in this request; a client that leaves must not drop them.
    let task = tokio::spawn(answer_move(actor, closer, models, request));
    task.await
        .unwrap_or_else(|_| ModelsError::Storage.into_response())
}

async fn answer_move(
    actor: Actor,
    closer: AuditCloser,
    models: FleetModels,
    request: Result<Json<ModelStoreMoveRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match request {
        Ok(request) => request,
        Err(rejection) => {
            let response = rejection.into_response();
            closer.close(
                response.status(),
                Some(outcome_of(json!({ "reason": "bad_request" }))),
            );
            return response;
        }
    };
    match models.prepare_move(&actor, request).await {
        Err(error) => {
            let outcome = json!({ "reason": refusal_reason(&error) });
            closer.close(DomainError::status(&error), Some(outcome_of(outcome)));
            error.into_response()
        }
        Ok(Prepared::Same) => {
            closer.close(
                StatusCode::OK,
                Some(outcome_of(json!({ "changed": false }))),
            );
            view_response(&models, StatusCode::OK).await
        }
        Ok(Prepared::Start(plan)) => {
            let started = view_response(&models, StatusCode::ACCEPTED).await;
            models.spawn_move(*plan, closer);
            started
        }
    }
}

async fn view_response(models: &FleetModels, status: StatusCode) -> Response {
    match models.store_view().await {
        Ok(view) => (status, Json(view)).into_response(),
        Err(error) => error.into_response(),
    }
}

fn outcome_of(value: serde_json::Value) -> AuditOutcome {
    audit_outcome(value).0
}

#[utoipa::path(post, path = "/ai-settings/model-store/adopt",
    responses((status = 200, body = ModelStoreView),
        (status = 409, description = "`model_store_not_adoptable` or `model_store_moving`"),
        (status = 503, description = "`model_store_unavailable`")))]
pub(crate) async fn adopt_store(
    State(models): State<FleetModels>,
) -> Result<(Extension<AuditOutcome>, Json<ModelStoreView>), ModelsError> {
    let outcome = models.adopt().await?;
    let view = models.store_view().await?;
    Ok((audit_outcome(outcome), Json(view)))
}

#[cfg(test)]
mod tests;
