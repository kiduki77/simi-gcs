//! `/api/fleet/v1/models`.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;

use crate::error::ModelsError;
use crate::format::{ModelFormat, SNIFF_BYTES};
use crate::{FleetModels, Model, ModelInfo, ModelList, Stored};

const UPLOAD: EventKind = EventKind::setting("fleet.models.upload");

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
    Routes::new()
        .route(
            simi_http::handler!(upload),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(UPLOAD),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(list), read)
        .route(simi_http::handler!(get), read)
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
    mut field: multer::Field<'static>,
) -> Result<Stored, ModelsError> {
    let raw_name = field.file_name().ok_or(ModelsError::BadUpload)?;
    let format = ModelFormat::from_filename(raw_name).ok_or(ModelsError::UnsupportedFile)?;
    let filename = display_name(raw_name);
    let temp = models.temp_path(&new_id());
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
            *stored = Some(store_file(models, field).await?);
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
    responses((status = 201, body = Model), (status = 200, body = Model)))]
async fn upload(
    actor: Actor,
    State(models): State<FleetModels>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<Model>), ModelsError> {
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
    let mut stored = None;
    let mut info = ModelInfo::default();
    if let Err(error) = read_form(&models, &mut form, &mut stored, &mut info).await {
        if let Some(stored) = stored {
            let _ = tokio::fs::remove_file(&stored.temp).await;
        }
        return Err(error);
    }
    let stored = stored.ok_or(ModelsError::BadUpload)?;
    let (model, created) = models.add(stored, info, &actor).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(model)))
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
