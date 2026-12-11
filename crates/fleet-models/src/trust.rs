//! `/model-record-signers`: Studio certificate fingerprints whose signed validation records
//! count as evidence without a network pairing.
#![allow(
    dead_code,
    reason = "G5-23 acceptance scaffolding; the implementation wires it"
)]

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use simi_http::Actor;
use utoipa::ToSchema;

use crate::FleetModels;
use crate::error::ModelsError;

/// A certificate fingerprint: 64 lowercase hex characters. Built only by `parse`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordSignerFingerprint(String);

impl RecordSignerFingerprint {
    /// Accepts 64 hex characters in any case, or 32 colon-separated pairs, with surrounding
    /// spaces.
    pub fn parse(text: &str) -> Option<RecordSignerFingerprint> {
        let _ = text;
        todo!("G5-23 B2, B3")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSigner {
    pub fingerprint: String,
    pub name: String,
    pub added_by: String,
    pub added_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSignerList {
    /// Newest first.
    pub signers: Vec<ModelRecordSigner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelRecordSignerRequest {
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordSignerAdded {
    pub signer: ModelRecordSigner,
    pub created: bool,
}

#[utoipa::path(get, path = "/model-record-signers",
    responses((status = 200, body = ModelRecordSignerList)))]
pub(crate) async fn list_record_signers(
    State(models): State<FleetModels>,
) -> Result<Json<ModelRecordSignerList>, ModelsError> {
    let _ = models;
    todo!("G5-23 B25")
}

#[utoipa::path(post, path = "/model-record-signers", request_body = ModelRecordSignerRequest,
    responses((status = 201, body = ModelRecordSignerAdded), (status = 200, body = ModelRecordSignerAdded),
        (status = 409, description = "`record_signer_exists` or `too_many_record_signers`"),
        (status = 422, description = "`invalid_record_signer`")))]
pub(crate) async fn add_record_signer(
    actor: Actor,
    State(models): State<FleetModels>,
    Json(request): Json<ModelRecordSignerRequest>,
) -> Result<(StatusCode, Json<ModelRecordSignerAdded>), ModelsError> {
    let _ = (actor, models, request);
    todo!("G5-23 B1-B8")
}

#[utoipa::path(delete, path = "/model-record-signers/{fingerprint}",
    params(("fingerprint" = String, Path)),
    responses((status = 200, body = ModelRecordSigner),
        (status = 404, description = "`unknown_record_signer`")))]
pub(crate) async fn remove_record_signer(
    State(models): State<FleetModels>,
    Path(fingerprint): Path<String>,
) -> Result<Json<ModelRecordSigner>, ModelsError> {
    let _ = (models, fingerprint);
    todo!("G5-23 B9-B11")
}

#[cfg(test)]
mod tests;
