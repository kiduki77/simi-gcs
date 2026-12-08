//! `/api/fleet/v1/models`.

use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;

use crate::checks::{Confirmation, SourceFormat};
use crate::error::ModelsError;
use crate::registry::{FleetModels, Import, ModelList, Upload, VersionDetail};

const IMPORT: EventKind = EventKind::setting("fleet.models.import");
const RECHECK: EventKind = EventKind::setting("fleet.models.import.recheck");
const CONFIRM: EventKind = EventKind::setting("fleet.models.import.confirm");

/// Longest file name kept for display, in characters.
const MAX_FILENAME_CHARS: usize = 255;

pub fn routes(models: FleetModels) -> Routes {
    let write = |kind| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(kind),
        assistant: AssistantClass::Forbidden,
    };
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(upload), write(IMPORT))
        .route(simi_http::handler!(get_import), read)
        .route(simi_http::handler!(recheck), write(RECHECK))
        .route(simi_http::handler!(confirm), write(CONFIRM))
        .route(simi_http::handler!(list), read)
        .route(simi_http::handler!(version), read)
        .with_state(models)
}

/// The multipart form of an upload.
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)]
struct UploadForm {
    /// A `.dxmodel` package or a bare `.onnx` model.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

fn format_of(filename: &str) -> Option<SourceFormat> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".dxmodel") {
        Some(SourceFormat::Dxmodel)
    } else if lower.ends_with(".onnx") {
        Some(SourceFormat::Onnx)
    } else {
        None
    }
}

/// The uploaded name as the screen shows it: its last path component, with
/// control and bidirectional formatting characters dropped, cut to
/// [`MAX_FILENAME_CHARS`].
fn display_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let bidi = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let name: String = base
        .chars()
        .filter(|&c| !c.is_control() && !bidi(c))
        .take(MAX_FILENAME_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        "upload".to_owned()
    } else {
        name.to_owned()
    }
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    hex::encode(bytes)
}

/// Waits for the next piece of an upload, at most `idle`.
async fn within<T>(idle: Duration, next: impl Future<Output = T>) -> Result<T, ModelsError> {
    tokio::time::timeout(idle, next)
        .await
        .map_err(|_| ModelsError::UploadStalled)
}

/// Uploads a model. The answer comes once the file is stored; the checks
/// run on, and `GET /models/imports/{id}` follows them. Refused before any
/// byte is read: a busy registry (429), a declared size over the limit
/// (413), a models volume that would fall below its reserve, or a full
/// draft list (507).
#[utoipa::path(post, path = "/models/imports",
    request_body(content = UploadForm, content_type = "multipart/form-data"),
    responses((status = 202, body = Import)))]
async fn upload(
    actor: Actor,
    State(models): State<FleetModels>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<Import>), ModelsError> {
    let limits = models.limits().clone();
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limits.max_upload_bytes) {
        return Err(ModelsError::UploadTooLarge);
    }
    let declared = declared.unwrap_or(limits.max_upload_bytes);
    let permit = models.slot()?;
    models.check_space(declared).await?;
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| multer::parse_boundary(value).ok())
        .ok_or(ModelsError::BadUpload)?;
    let constraints = multer::Constraints::new()
        .allowed_fields(vec!["file"])
        .size_limit(multer::SizeLimit::new().whole_stream(limits.max_upload_bytes));
    let mut form =
        multer::Multipart::with_constraints(body.into_data_stream(), boundary, constraints);
    let idle = limits.idle_timeout;
    let mut field = within(idle, form.next_field())
        .await?
        .map_err(|_| ModelsError::BadUpload)?
        .ok_or(ModelsError::BadUpload)?;
    let raw_name = field.file_name().ok_or(ModelsError::BadUpload)?;
    let format = format_of(raw_name).ok_or(ModelsError::UnsupportedFile)?;
    let filename = display_name(raw_name);
    if format == SourceFormat::Onnx {
        models.check_draft_room(declared).await?;
    }
    let id = new_id();
    let dir = models.import_dir(&id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|_| ModelsError::Storage)?;
    let stored = async {
        let mut file = tokio::fs::File::create(dir.join("upload"))
            .await
            .map_err(|_| ModelsError::Storage)?;
        let mut sha256 = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = within(idle, field.chunk())
            .await?
            .map_err(|error| match error {
                multer::Error::StreamSizeExceeded { .. } => ModelsError::UploadTooLarge,
                _ => ModelsError::BadUpload,
            })?
        {
            size += chunk.len() as u64;
            sha256.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|_| ModelsError::Storage)?;
        }
        file.sync_all().await.map_err(|_| ModelsError::Storage)?;
        Ok::<_, ModelsError>((
            hex::encode(sha256.finalize()).parse().expect("sha256 hex"),
            size,
        ))
    }
    .await;
    let (blob_sha256, blob_size) = match stored {
        Ok(stored) => stored,
        Err(error) => {
            // A half-written upload is never left behind.
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(error);
        }
    };
    let upload = Upload {
        id,
        format,
        filename,
        blob_sha256,
        blob_size,
        actor,
    };
    match models.start_import(permit, upload).await {
        Ok(import) => Ok((StatusCode::ACCEPTED, Json(import))),
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            Err(error)
        }
    }
}

#[utoipa::path(get, path = "/models/imports/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Import)))]
async fn get_import(
    State(models): State<FleetModels>,
    Path(id): Path<String>,
) -> Result<Json<Import>, ModelsError> {
    Ok(Json(models.import(&id).await?))
}

/// Checks again an import the GCS stopped in the middle of.
#[utoipa::path(post, path = "/models/imports/{id}/recheck", params(("id" = String, Path)),
    responses((status = 202, body = Import)))]
async fn recheck(
    State(models): State<FleetModels>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Import>), ModelsError> {
    Ok((StatusCode::ACCEPTED, Json(models.recheck(&id).await?)))
}

/// Settles a bare `.onnx`'s output format and labels, and checks it as a
/// version.
#[utoipa::path(post, path = "/models/imports/{id}/confirm", params(("id" = String, Path)),
    request_body = Confirmation, responses((status = 202, body = Import)))]
async fn confirm(
    State(models): State<FleetModels>,
    Path(id): Path<String>,
    Json(confirmation): Json<Confirmation>,
) -> Result<(StatusCode, Json<Import>), ModelsError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(models.confirm(&id, confirmation).await?),
    ))
}

#[utoipa::path(get, path = "/models", responses((status = 200, body = ModelList)))]
async fn list(State(models): State<FleetModels>) -> Result<Json<ModelList>, ModelsError> {
    Ok(Json(models.list().await?))
}

#[utoipa::path(get, path = "/models/{model_id}/versions/{version}",
    params(("model_id" = String, Path), ("version" = String, Path)),
    responses((status = 200, body = VersionDetail)))]
async fn version(
    State(models): State<FleetModels>,
    Path((model_id, version)): Path<(String, String)>,
) -> Result<Json<VersionDetail>, ModelsError> {
    Ok(Json(models.version(&model_id, &version).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_are_named_by_extension() {
        assert_eq!(format_of("Det.DXMODEL"), Some(SourceFormat::Dxmodel));
        assert_eq!(format_of("yolo.onnx"), Some(SourceFormat::Onnx));
        assert_eq!(format_of("model.zip"), None);
    }

    #[test]
    fn stored_names_are_safe_to_show() {
        assert_eq!(display_name("C:\\Users\\a\\det.onnx"), "det.onnx");
        assert_eq!(display_name("../../etc/det.dxmodel"), "det.dxmodel");
        assert_eq!(display_name("de\u{7}t\u{202e}xnno.onnx"), "detxnno.onnx");
        assert_eq!(display_name("dir/"), "upload");
        let long = format!("{}.onnx", "a".repeat(400));
        assert_eq!(display_name(&long).chars().count(), MAX_FILENAME_CHARS);
    }
}
