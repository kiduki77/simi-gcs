//! `/ai-settings`: AI thresholds, the model store view, the store move and adoption.
#![allow(
    dead_code,
    reason = "G5-23 acceptance scaffolding; the implementation wires it"
)]

use std::path::{Path, PathBuf};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AuditCloser};
use utoipa::ToSchema;

use crate::FleetModels;
use crate::error::ModelsError;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelStoreMoveRequest {
    pub path: String,
    #[serde(default)]
    pub discard_missing: bool,
}

/// A store path that passed the allowlist of path forms. Built only by `parse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorePath(PathBuf);

impl StorePath {
    /// The refusal is the `invalid_model_store_path` reason: `empty`, `too_long`,
    /// `not_absolute`, `unsupported_prefix`, `dot_segments`, `bad_component` or
    /// `reserved_name`.
    pub(crate) fn parse(text: &str) -> Result<StorePath, &'static str> {
        let _ = text;
        todo!("G5-23 E3")
    }

    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }
}

/// The deepest existing ancestor canonicalized, the rest appended, case-folded on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathIdentity(Vec<std::ffi::OsString>);

impl PathIdentity {
    pub(crate) fn of(path: &Path) -> std::io::Result<PathIdentity> {
        let _ = path;
        todo!("G5-23 D9")
    }

    /// `self` is `other` or lies inside it, component-wise.
    pub(crate) fn is_within(&self, other: &PathIdentity) -> bool {
        let _ = other;
        todo!("G5-23 E4")
    }
}

#[utoipa::path(get, path = "/ai-settings", responses((status = 200, body = ModelAiSettings)))]
pub(crate) async fn ai_settings(
    State(models): State<FleetModels>,
) -> Result<Json<ModelAiSettings>, ModelsError> {
    let _ = models;
    todo!("G5-23 C1, D1")
}

#[utoipa::path(put, path = "/ai-settings/thresholds", request_body = ModelAiThresholds,
    responses((status = 200, body = ModelAiThresholds),
        (status = 422, description = "`invalid_ai_thresholds`")))]
pub(crate) async fn put_thresholds(
    actor: Actor,
    State(models): State<FleetModels>,
    Json(request): Json<ModelAiThresholds>,
) -> Result<Json<ModelAiThresholds>, ModelsError> {
    let _ = (actor, models, request);
    todo!("G5-23 C2-C10")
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
    Json(request): Json<ModelStoreMoveRequest>,
) -> Result<(StatusCode, Json<ModelStoreView>), ModelsError> {
    let _ = (actor, closer, models, request);
    todo!("G5-23 section E")
}

#[utoipa::path(post, path = "/ai-settings/model-store/adopt",
    responses((status = 200, body = ModelStoreView),
        (status = 409, description = "`model_store_not_adoptable` or `model_store_moving`"),
        (status = 503, description = "`model_store_unavailable`")))]
pub(crate) async fn adopt_store(
    actor: Actor,
    State(models): State<FleetModels>,
) -> Result<Json<ModelStoreView>, ModelsError> {
    let _ = (actor, models);
    todo!("G5-23 D12, D15, D16")
}

#[cfg(test)]
mod tests;
