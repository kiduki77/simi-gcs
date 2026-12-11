//! `GET /models/{sha256}/file`: the model file as uploaded, digest-checked while it streams.
#![allow(
    dead_code,
    reason = "G5-23 acceptance scaffolding; the implementation wires it"
)]

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use simi_http::Actor;

use crate::FleetModels;
use crate::format::ModelFormat;

/// The path parameter: exactly 64 characters of `[0-9a-f]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSha256(String);

impl ModelSha256 {
    pub(crate) fn parse(text: &str) -> Option<ModelSha256> {
        let _ = text;
        todo!("G5-23 A9, A10")
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The `Content-Disposition` value for an uploaded name: an ASCII `filename` fallback built
/// from an allowlist and the UTF-8 name in `filename*` (RFC 8187).
pub(crate) fn content_disposition(filename: &str, format: ModelFormat) -> String {
    let _ = (filename, format);
    todo!("G5-23 A31")
}

/// Downloads the model file. `HEAD` answers the headers only.
#[utoipa::path(get, path = "/models/{sha256}/file", params(("sha256" = String, Path)),
    responses((status = 200, description = "The model file as uploaded",
            content_type = "application/octet-stream", body = inline(Vec<u8>)),
        (status = 401, description = "`unauthenticated`"),
        (status = 404, description = "`unknown_model` or `model_file_missing`"),
        (status = 409, description = "`model_revoked`"),
        (status = 500, description = "`model_file_corrupt` or `model_file_unreadable`"),
        (status = 503, description = "`model_downloads_busy` or `model_store_unavailable`")))]
pub(crate) async fn download(
    actor: Actor,
    method: Method,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Response {
    let _ = (actor, method, models, sha256);
    todo!("G5-23 section A")
}

#[cfg(test)]
mod tests;
