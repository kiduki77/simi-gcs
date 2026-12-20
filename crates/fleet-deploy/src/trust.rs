//! The Ed25519 keys trusted to sign drone software (PLT-30), in `drone_release_keys`. An upload
//! needs its signer here, and so does a start of the release it signed.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use simi_http::ApiError;

use crate::kinds::software::SoftwareUpdates;

#[utoipa::path(get, path = "/software/trusted-keys",
    responses((status = 200, description = "The trusted keys")))]
pub(crate) async fn list_keys(
    State(_software): State<SoftwareUpdates>,
) -> Result<Json<serde_json::Value>, ApiError> {
    todo!("G5-29: list the trusted keys")
}

#[utoipa::path(post, path = "/software/trusted-keys",
    request_body(content = inline(Object), content_type = "application/json"),
    responses((status = 201, description = "The added key")))]
pub(crate) async fn add_key(
    State(_software): State<SoftwareUpdates>,
    Json(_body): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    todo!("G5-29: add a PEM or base64 Ed25519 key")
}

#[utoipa::path(delete, path = "/software/trusted-keys/{key_id}",
    params(("key_id" = String, Path)), responses((status = 204)))]
pub(crate) async fn remove_key(
    State(_software): State<SoftwareUpdates>,
    Path(_key_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    todo!("G5-29: remove a trusted key")
}
