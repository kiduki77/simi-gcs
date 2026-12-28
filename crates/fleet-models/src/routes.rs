//! `/api/fleet/v1/models`.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::{Extension, Json};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use record_api::model_validation::MAX_FILE_BYTES;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use simi_http::{
    Actor, AssistantClass, Audit, AuditOutcome, Auth, EventKind, Role, RouteSpec, Routes,
};
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;

use crate::archive::parse_acknowledgement;
use crate::error::ModelsError;
use crate::format::{ModelFormat, SNIFF_BYTES};
use crate::settings::Located;
use crate::{
    CompatibilityReport, FleetModels, Model, ModelApprovalView, ModelApproveRequest,
    ModelArchiveResult, ModelDeleted, ModelEvidence, ModelEvidenceDetail, ModelInfo, ModelList,
    ModelPersonRecordRequest, ModelRevokePreview, ModelRevokeRequest, ModelRevokeResult, Stored,
    audit_outcome,
};

const UPLOAD: EventKind = EventKind::setting("fleet.models.upload");
const VALIDATION_RECORD: EventKind = EventKind::setting("fleet.models.validation_record");
const BENCH_RECORD: EventKind = EventKind::setting("fleet.models.bench_record");
const APPROVE: EventKind = EventKind::setting("fleet.models.approve");
const REVOKE: EventKind = EventKind::setting("fleet.models.revoke");
const ARCHIVE: EventKind = EventKind::setting("fleet.models.archive");
const DELETE: EventKind = EventKind::setting("fleet.models.delete");
const THRESHOLDS: EventKind = EventKind::setting("fleet.ai_settings.thresholds");
const MODEL_STORE: EventKind = EventKind::setting("fleet.ai_settings.model_store");
const MODEL_STORE_ADOPT: EventKind = EventKind::setting("fleet.ai_settings.model_store_adopt");
const RECORD_SIGNER_ADD: EventKind = EventKind::setting("fleet.models.record_signer_add");
const RECORD_SIGNER_REMOVE: EventKind = EventKind::setting("fleet.models.record_signer_remove");

/// Room for the multipart framing and the text fields around the file.
const FORM_OVERHEAD_BYTES: u64 = 1024 * 1024;
/// The most one text field may hold.
const MAX_TEXT_BYTES: u64 = 64 * 1024;
const MAX_FILENAME_CHARS: usize = 255;

pub fn routes(models: FleetModels) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let admin = |kind| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(kind),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(upload), admin(UPLOAD))
        .route(simi_http::handler!(list), read)
        .route(simi_http::handler!(get), read)
        .route(simi_http::handler!(compatibility), read)
        .route(
            simi_http::handler!(refresh_compatibility),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("asks vehicles a read-only question"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(approval_view), read)
        .route(simi_http::handler!(evidence_detail), read)
        .route(
            simi_http::handler!(import_validation_record),
            admin(VALIDATION_RECORD),
        )
        .route(simi_http::handler!(add_bench_record), admin(BENCH_RECORD))
        .route(simi_http::handler!(approve), admin(APPROVE))
        .route(simi_http::handler!(revoke_preview), read)
        .route(simi_http::handler!(revoke), admin(REVOKE))
        .route(simi_http::handler!(archive), admin(ARCHIVE))
        .route(simi_http::handler!(delete), admin(DELETE))
        .route(
            simi_http::handler!(crate::download::download),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only; downloads are logged"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(crate::settings::ai_settings),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(crate::settings::put_thresholds),
            admin(THRESHOLDS),
        )
        .route(
            simi_http::handler!(crate::settings::move_store),
            admin(MODEL_STORE),
        )
        .route(
            simi_http::handler!(crate::settings::adopt_store),
            admin(MODEL_STORE_ADOPT),
        )
        .route(
            simi_http::handler!(crate::trust::list_record_signers),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(crate::trust::add_record_signer),
            admin(RECORD_SIGNER_ADD),
        )
        .route(
            simi_http::handler!(crate::trust::remove_record_signer),
            admin(RECORD_SIGNER_REMOVE),
        )
        .with_state(models)
}

/// The multipart form of an upload. Only `file` is required.
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)]
struct UploadForm {
    /// `.onnx`, `.pt`, `.pth`, `.engine`, `.plan`, `.tflite`, `.blob`, or
    /// `.dxmodel`.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
    name: Option<String>,
    version: Option<String>,
    /// One label per line or comma separated.
    labels: Option<String>,
    notes: Option<String>,
}

/// The uploaded name as the list shows it: its last path component, with
/// control and bidirectional formatting characters dropped.
fn display_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let name: String = base
        .chars()
        .filter(|&c| !c.is_control() && !bidi(c))
        .take(MAX_FILENAME_CHARS)
        .collect();
    match name.trim() {
        "" => "upload".to_owned(),
        name => name.to_owned(),
    }
}

fn text_field(text: &str) -> Option<String> {
    Some(text.trim().to_owned()).filter(|text| !text.is_empty())
}

fn parse_labels(text: &str) -> Vec<String> {
    text.split(['\n', ',']).filter_map(text_field).collect()
}

fn multipart_error(error: &multer::Error) -> ModelsError {
    match error {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            ModelsError::UploadTooLarge
        }
        _ => ModelsError::BadUpload,
    }
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    hex::encode(bytes)
}

/// Streams the `file` part to `tmp/`, hashing as it goes. Nothing is left
/// behind on failure.
async fn store_file(
    models: &FleetModels,
    located: &Located,
    mut field: multer::Field<'static>,
) -> Result<Stored, ModelsError> {
    let raw_name = field.file_name().ok_or(ModelsError::BadUpload)?;
    let format = ModelFormat::from_filename(raw_name).ok_or(ModelsError::UnsupportedFile)?;
    let filename = display_name(raw_name);
    let temp = models.temp_path_in(&located.root, &new_id());
    let written = async {
        let mut file = tokio::fs::File::create(&temp)
            .await
            .map_err(|_| ModelsError::Storage)?;
        let mut sha256 = Sha256::new();
        let mut size = 0u64;
        let mut head = Vec::with_capacity(SNIFF_BYTES);
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|error| multipart_error(&error))?
        {
            size += chunk.len() as u64;
            if size > models.max_upload_bytes() {
                return Err(ModelsError::UploadTooLarge);
            }
            if head.len() < SNIFF_BYTES {
                let take = (SNIFF_BYTES - head.len()).min(chunk.len());
                head.extend_from_slice(&chunk[..take]);
                if head.len() == SNIFF_BYTES && !format.sniff(&head) {
                    return Err(ModelsError::FormatMismatch);
                }
            }
            sha256.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|_| ModelsError::Storage)?;
        }
        if head.len() < SNIFF_BYTES && !format.sniff(&head) {
            return Err(ModelsError::FormatMismatch);
        }
        file.sync_all().await.map_err(|_| ModelsError::Storage)?;
        Ok((hex::encode(sha256.finalize()), size))
    }
    .await;
    match written {
        Ok((sha256, size)) => Ok(Stored {
            temp,
            sha256,
            size,
            format,
            filename,
        }),
        Err(error) => {
            let _ = tokio::fs::remove_file(&temp).await;
            Err(error)
        }
    }
}

async fn read_form(
    models: &FleetModels,
    located: &Located,
    form: &mut multer::Multipart<'static>,
    stored: &mut Option<Stored>,
    info: &mut ModelInfo,
) -> Result<(), ModelsError> {
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|error| multipart_error(&error))?
    {
        let name = field.name().ok_or(ModelsError::BadUpload)?.to_owned();
        if name == "file" {
            if stored.is_some() {
                return Err(ModelsError::BadUpload);
            }
            *stored = Some(store_file(models, located, field).await?);
            continue;
        }
        let text = field
            .text()
            .await
            .map_err(|error| multipart_error(&error))?;
        match name.as_str() {
            "name" => info.name = text_field(&text),
            "version" => info.version = text_field(&text),
            "labels" => info.labels = parse_labels(&text),
            "notes" => info.notes = text_field(&text),
            _ => return Err(ModelsError::BadUpload),
        }
    }
    Ok(())
}

/// Uploads a model. 201 with the new model, or 200 with the one already
/// stored when the same file was uploaded before.
#[utoipa::path(post, path = "/models",
    request_body(content = UploadForm, content_type = "multipart/form-data"),
    responses((status = 201, body = Model), (status = 200, body = Model),
        (status = 409, description = "`model_revoked` or `model_store_moving`"),
        (status = 503, description = "`model_store_unavailable`")))]
async fn upload(
    actor: Actor,
    State(models): State<FleetModels>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Option<Extension<AuditOutcome>>, Json<Model>), ModelsError> {
    let limit = models.max_upload_bytes() + FORM_OVERHEAD_BYTES;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(ModelsError::UploadTooLarge);
    }
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| multer::parse_boundary(value).ok())
        .ok_or(ModelsError::BadUpload)?;
    let mut size_limit = multer::SizeLimit::new().whole_stream(limit);
    for text in ["name", "version", "labels", "notes"] {
        size_limit = size_limit.for_field(text, MAX_TEXT_BYTES);
    }
    let constraints = multer::Constraints::new().size_limit(size_limit);
    let mut form =
        multer::Multipart::with_constraints(body.into_data_stream(), boundary, constraints);
    let _store_use = models.store_user().await?;
    let located = models.usable_store().await?;
    let mut stored = None;
    let mut info = ModelInfo::default();
    if let Err(error) = read_form(&models, &located, &mut form, &mut stored, &mut info).await {
        if let Some(stored) = stored {
            let _ = tokio::fs::remove_file(&stored.temp).await;
        }
        if matches!(error, ModelsError::Storage) && !models.still_available(&located).await {
            return Err(FleetModels::unavailable(&located.root));
        }
        return Err(error);
    }
    let stored = stored.ok_or(ModelsError::BadUpload)?;
    let added = models.add(stored, info, &actor).await?;
    let status = if added.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let outcome = added
        .restored
        .then(|| audit_outcome(json!({ "file_restored": true })));
    Ok((status, outcome, Json(added.model)))
}

#[utoipa::path(get, path = "/models", responses((status = 200, body = ModelList)))]
async fn list(State(models): State<FleetModels>) -> Result<Json<ModelList>, ModelsError> {
    Ok(Json(models.list().await?))
}

#[utoipa::path(get, path = "/models/{sha256}", params(("sha256" = String, Path)),
    responses((status = 200, body = Model)))]
async fn get(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<Model>, ModelsError> {
    models
        .get(&sha256)
        .await?
        .map(Json)
        .ok_or(ModelsError::UnknownModel)
}

/// What the vehicles report about this model now, from their last capability reports. No
/// vehicle is asked.
#[utoipa::path(get, path = "/models/{sha256}/compatibility", params(("sha256" = String, Path)),
    responses((status = 200, body = CompatibilityReport), (status = 404, description = "`unknown_model`"),
        (status = 503, description = "`vehicle_facts_unavailable`")))]
async fn compatibility(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<CompatibilityReport>, ModelsError> {
    Ok(Json(models.compatibility(&sha256).await?))
}

/// Asks every vehicle with a paired companion for its capabilities, at most 2 s each and 5 s in
/// all, then answers as the GET does with each row's `asked`.
#[utoipa::path(post, path = "/models/{sha256}/compatibility/refresh",
    params(("sha256" = String, Path)),
    responses((status = 200, body = CompatibilityReport), (status = 404, description = "`unknown_model`"),
        (status = 503, description = "`vehicle_facts_unavailable`")))]
async fn refresh_compatibility(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<CompatibilityReport>, ModelsError> {
    Ok(Json(models.refresh_compatibility(&sha256).await?))
}

#[utoipa::path(get, path = "/models/{sha256}/approval", params(("sha256" = String, Path)),
    responses((status = 200, body = ModelApprovalView), (status = 404, description = "`unknown_model`"),
        (status = 503, description = "`signer_trust_unavailable`")))]
async fn approval_view(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<ModelApprovalView>, ModelsError> {
    Ok(Json(models.approval_view(&sha256).await?))
}

#[utoipa::path(get, path = "/models/{sha256}/evidence/{evidence_id}",
    params(("sha256" = String, Path), ("evidence_id" = i64, Path)),
    responses((status = 200, body = ModelEvidenceDetail),
        (status = 404, description = "`unknown_model` or `unknown_evidence`"),
        (status = 503, description = "`signer_trust_unavailable`")))]
async fn evidence_detail(
    State(models): State<FleetModels>,
    Path((sha256, evidence_id)): Path<(String, i64)>,
) -> Result<Json<ModelEvidenceDetail>, ModelsError> {
    Ok(Json(models.evidence_detail(&sha256, evidence_id).await?))
}

#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
#[expect(dead_code, reason = "only describes the request body")]
struct ValidationRecordFile(Vec<u8>);

/// Imports a validation record file a paired Studio signed for this model. 201 with the new
/// evidence, or 200 with the stored one when the same signed payload was imported before.
#[utoipa::path(post, path = "/models/{sha256}/validation-records",
    params(("sha256" = String, Path)),
    request_body(content = inline(ValidationRecordFile), content_type = "application/octet-stream"),
    responses((status = 201, body = ModelEvidence), (status = 200, body = ModelEvidence),
        (status = 404, description = "`unknown_model`"),
        (status = 409, description = "`model_revoked`, `model_archived`, `too_many_validation_records` or `validation_records_too_large`"),
        (status = 413, description = "`payload_too_large`"),
        (status = 422, description = "`invalid_validation_record`, `validation_record_unsupported_version`, `validation_record_signature_invalid`, `validation_record_signer_untrusted` or `validation_record_subject_mismatch`"),
        (status = 503, description = "`signer_trust_unavailable`")))]
async fn import_validation_record(
    actor: Actor,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
    body: Body,
) -> Result<(StatusCode, Extension<AuditOutcome>, Json<ModelEvidence>), ModelsError> {
    let file = Limited::new(body, MAX_FILE_BYTES)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                ModelsError::UploadTooLarge
            } else {
                ModelsError::BadUpload
            }
        })?
        .to_bytes()
        .to_vec();
    let imported = models.import_record(&sha256, file, &actor).await?;
    let status = if imported.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let outcome = evidence_outcome(&imported.evidence, Some(imported.created));
    Ok((status, outcome, Json(imported.evidence)))
}

fn evidence_outcome(evidence: &ModelEvidence, created: Option<bool>) -> Extension<AuditOutcome> {
    let (id, source) = match evidence {
        ModelEvidence::StudioSimulation { id, .. } => (*id, "studio_simulation"),
        ModelEvidence::PersonEntered { id, .. } => (*id, "person_entered"),
    };
    let mut outcome = json!({ "evidence_id": id, "source": source });
    if let Some(created) = created {
        outcome["created"] = json!(created);
    }
    audit_outcome(outcome)
}

/// Records a bench or field test result an admin enters by hand. It is a person's statement,
/// never a Studio-signed record.
#[utoipa::path(post, path = "/models/{sha256}/bench-records", params(("sha256" = String, Path)),
    request_body = ModelPersonRecordRequest,
    responses((status = 201, body = ModelEvidence), (status = 404, description = "`unknown_model`"),
        (status = 409, description = "`model_revoked`, `model_archived` or `too_many_validation_records`"),
        (status = 422, description = "`invalid_person_record`")))]
async fn add_bench_record(
    actor: Actor,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
    Json(request): Json<ModelPersonRecordRequest>,
) -> Result<(StatusCode, Extension<AuditOutcome>, Json<ModelEvidence>), ModelsError> {
    let evidence = models.add_person_record(&sha256, request, &actor).await?;
    let outcome = evidence_outcome(&evidence, None);
    Ok((StatusCode::CREATED, outcome, Json(evidence)))
}

#[utoipa::path(post, path = "/models/{sha256}/approve", params(("sha256" = String, Path)),
    request_body = ModelApproveRequest,
    responses((status = 200, body = ModelApprovalView), (status = 404, description = "`unknown_model`"),
        (status = 409, description = "`validation_record_required`, `approval_evidence_failed`, `exception_not_needed`, `already_approved`, `approval_stale`, `model_revoked` or `model_archived`"),
        (status = 422, description = "`invalid_approval`"),
        (status = 503, description = "`signer_trust_unavailable`")))]
async fn approve(
    actor: Actor,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
    Json(request): Json<ModelApproveRequest>,
) -> Result<Json<ModelApprovalView>, ModelsError> {
    Ok(Json(models.approve(&sha256, request, &actor).await?))
}

/// What a revoke of the model would touch now: the vehicles running or holding it, its open
/// deploy jobs and their rollouts. Changes nothing.
#[utoipa::path(get, path = "/models/{sha256}/revoke-preview", params(("sha256" = String, Path)),
    responses((status = 200, body = ModelRevokePreview), (status = 404, description = "`unknown_model`")))]
async fn revoke_preview(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<ModelRevokePreview>, ModelsError> {
    Ok(Json(models.revoke_preview(&sha256).await?))
}

#[utoipa::path(post, path = "/models/{sha256}/revoke", params(("sha256" = String, Path)),
    request_body = ModelRevokeRequest,
    responses((status = 200, body = ModelRevokeResult), (status = 404, description = "`unknown_model`"),
        (status = 409, description = "`model_not_approved`")))]
async fn revoke(
    actor: Actor,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
    Json(request): Json<ModelRevokeRequest>,
) -> Result<(Extension<AuditOutcome>, Json<ModelRevokeResult>), ModelsError> {
    let (result, sysids) = models.revoke(&sha256, &request.reason, &actor).await?;
    let outcome = audit_outcome(json!({ "changed": result.changed, "sysids": sysids }));
    Ok((outcome, Json(result)))
}

#[utoipa::path(post, path = "/models/{sha256}/archive", params(("sha256" = String, Path)),
    responses((status = 200, body = ModelArchiveResult), (status = 404, description = "`unknown_model`")))]
async fn archive(
    actor: Actor,
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
) -> Result<Json<ModelArchiveResult>, ModelsError> {
    Ok(Json(models.archive(&sha256, &actor).await?))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteQuery {
    /// Comma-separated sysids of paired vehicles never observed, exactly as the last
    /// `model_use_unknown` named them.
    acknowledge_unobserved: Option<String>,
}

/// Deletes an archived model that no vehicle and no open deploy job uses.
#[utoipa::path(delete, path = "/models/{sha256}", params(("sha256" = String, Path), DeleteQuery),
    responses((status = 200, body = ModelDeleted), (status = 404, description = "`unknown_model`"),
        (status = 409, description = "`model_not_archived`, `model_in_deployment`, `model_in_use` or `model_use_unknown`"),
        (status = 422, description = "`invalid_acknowledgement`"),
        (status = 503, description = "`model_use_unavailable`")))]
async fn delete(
    State(models): State<FleetModels>,
    Path(sha256): Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<(Extension<AuditOutcome>, Json<ModelDeleted>), ModelsError> {
    let acknowledged = parse_acknowledgement(query.acknowledge_unobserved.as_deref())?;
    let (deleted, audit) = models.delete(&sha256, acknowledged).await?;
    let mut sysids: Vec<u8> = deleted
        .stale_sysids
        .iter()
        .chain(&deleted.unpaired_sysids)
        .chain(&deleted.acknowledged_sysids)
        .copied()
        .collect();
    sysids.sort_unstable();
    sysids.dedup();
    let outcome = audit_outcome(json!({
        "approval_state": audit.approval_state,
        "evidence_count": audit.evidence_count,
        "stale_sysids": deleted.stale_sysids,
        "unpaired_sysids": deleted.unpaired_sysids,
        "acknowledged_sysids": deleted.acknowledged_sysids,
        "files_deferred": deleted.files_deferred,
        "sysids": sysids,
    }));
    Ok((outcome, Json(deleted)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_names_are_safe_to_show() {
        assert_eq!(display_name("C:\\Users\\a\\det.onnx"), "det.onnx");
        assert_eq!(display_name("../../etc/det.dxmodel"), "det.dxmodel");
        assert_eq!(display_name("de\u{7}t\u{202e}xnno.onnx"), "detxnno.onnx");
        assert_eq!(display_name("dir/"), "upload");
    }

    #[test]
    fn labels_split_on_lines_and_commas() {
        assert_eq!(
            parse_labels("person, car\n\n truck \n"),
            ["person", "car", "truck"]
        );
    }
}
