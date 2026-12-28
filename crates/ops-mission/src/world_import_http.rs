//! `/api/ops/v1/world-packages`: importing, listing and forgetting world packages.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;

use crate::world_import::{WorldImportError, WorldPackageList, WorldPackageView, WorldPackages};

/// Room for the multipart framing around the file.
const FORM_OVERHEAD_BYTES: u64 = 1024 * 1024;
/// Free disk left over once an upload's archive and staged blobs are written.
const DISK_MARGIN_BYTES: u64 = 1 << 30;

pub fn routes(packages: WorldPackages) -> Routes {
    let admin = |name| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(import),
            admin("ops.world_package.import"),
        )
        .route(
            simi_http::handler!(list),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(delete),
            admin("ops.world_package.delete"),
        )
        .with_state(packages)
}

/// The multipart form of an import.
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)]
struct ImportForm {
    /// A `.simiworld` archive of profile `gcs`.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
}

fn multipart_error(error: &multer::Error) -> WorldImportError {
    match error {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            WorldImportError::UploadTooLarge
        }
        _ => WorldImportError::BadUpload,
    }
}

/// Streams the one `file` part to `path`, dropping an upload that stalls for `upload_idle` or
/// runs past `upload_total`.
async fn receive(
    packages: &WorldPackages,
    form: &mut multer::Multipart<'static>,
    path: &std::path::Path,
) -> Result<(), WorldImportError> {
    let config = packages.config();
    let idle = config.upload_idle;
    let timed = async {
        let mut received = false;
        while let Some(mut field) = tokio::time::timeout(idle, form.next_field())
            .await
            .map_err(|_| WorldImportError::UploadTimeout)?
            .map_err(|error| multipart_error(&error))?
        {
            if field.name() != Some("file") || received {
                return Err(WorldImportError::BadUpload);
            }
            received = true;
            let mut file = tokio::fs::File::create(path)
                .await
                .map_err(|_| WorldImportError::Storage)?;
            let mut size = 0u64;
            while let Some(chunk) = tokio::time::timeout(idle, field.chunk())
                .await
                .map_err(|_| WorldImportError::UploadTimeout)?
                .map_err(|error| multipart_error(&error))?
            {
                size += chunk.len() as u64;
                if size > config.max_upload_bytes {
                    return Err(WorldImportError::UploadTooLarge);
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|_| WorldImportError::Storage)?;
            }
            file.flush().await.map_err(|_| WorldImportError::Storage)?;
        }
        if received {
            Ok(())
        } else {
            Err(WorldImportError::BadUpload)
        }
    };
    tokio::time::timeout(config.upload_total, timed)
        .await
        .map_err(|_| WorldImportError::UploadTimeout)?
}

/// Refuses an upload of `length` bytes unless the disk holds it twice (the archive and its staged
/// blobs) with [`DISK_MARGIN_BYTES`] to spare.
fn room_for(length: u64, available_bytes: u64) -> Result<(), WorldImportError> {
    let needed_bytes = length.saturating_mul(2).saturating_add(DISK_MARGIN_BYTES);
    if available_bytes < needed_bytes {
        return Err(WorldImportError::DiskSpace {
            needed_bytes,
            available_bytes,
        });
    }
    Ok(())
}

/// Imports a `gcs` profile world package. Every embedded artifact must match its sha256 and
/// every terrain layer must be EGM2008 in EPSG:4326, or nothing is kept. 201 with the new
/// package, or 200 with the kept one when it was imported before.
#[utoipa::path(post, path = "/world-packages",
    request_body(content = ImportForm, content_type = "multipart/form-data"),
    responses(
        (status = 201, body = WorldPackageView),
        (status = 200, body = WorldPackageView),
        (status = 408, description = "`upload_timeout`: nothing arrived for 60 s, or the upload \
            ran past 4 h"),
        (status = 409, description = "`world_import_busy`: another upload is running"),
        (status = 413, description = "`payload_too_large`"),
        (status = 507, description = "`insufficient_disk_space` with `needed_bytes` and \
            `available_bytes`: the disk must hold the upload twice plus 1 GiB. Without a \
            Content-Length the upload is counted at the size limit"),
        (status = 422, description = "`world_package_invalid` with `reason` (and `artifact_id` \
            where one is at fault), `world_package_checksum_mismatch` with `artifact_id`, \
            `world_package_profile_unsupported` with `profile`, `terrain_datum_unsupported` with \
            `artifact_id` and `datum`, `terrain_crs_unsupported`, `terrain_unreadable` or \
            `terrain_nodata_missing` with `artifact_id`. `reason` is `extent_invalid` when the \
            extent is not a valid polygon in the UTM-K area"),
    ))]
async fn import(
    actor: Actor,
    State(packages): State<WorldPackages>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<WorldPackageView>), WorldImportError> {
    let limit = packages.config().max_upload_bytes + FORM_OVERHEAD_BYTES;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(WorldImportError::UploadTooLarge);
    }
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| multer::parse_boundary(value).ok())
        .ok_or(WorldImportError::BadUpload)?;
    let constraints =
        multer::Constraints::new().size_limit(multer::SizeLimit::new().whole_stream(limit));
    let _uploading = packages.try_upload()?;
    let dir = packages.config().dir.clone();
    let available = tokio::task::spawn_blocking(move || fs4::available_space(dir))
        .await
        .map_err(|_| WorldImportError::Storage)?
        .map_err(|_| WorldImportError::Storage)?;
    room_for(declared.unwrap_or(limit), available)?;
    let mut form =
        multer::Multipart::with_constraints(body.into_data_stream(), boundary, constraints);
    let upload = packages.incoming();
    let imported = match receive(&packages, &mut form, upload.path()).await {
        Ok(()) => {
            packages
                .import(upload.path(), crate::library::updated_by(&actor))
                .await
        }
        Err(error) => Err(error),
    };
    upload.remove().await;
    let (view, created) = imported?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

/// Every imported package, newest first, with its external artifacts' hashes and its licenses.
#[utoipa::path(get, path = "/world-packages", responses((status = 200, body = WorldPackageList)))]
async fn list(
    State(packages): State<WorldPackages>,
) -> Result<Json<WorldPackageList>, WorldImportError> {
    Ok(Json(packages.list().await?))
}

/// Forgets a package. Terrain stops reading it at once.
#[utoipa::path(delete, path = "/world-packages/{id}", params(("id" = String, Path)),
    responses((status = 204), (status = 404, description = "`world_package_unknown`")))]
async fn delete(
    State(packages): State<WorldPackages>,
    Path(id): Path<String>,
) -> Result<StatusCode, WorldImportError> {
    packages.delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

impl DomainError for WorldImportError {
    fn code(&self) -> &'static str {
        match self {
            WorldImportError::BadUpload => "bad_request",
            WorldImportError::UploadTooLarge => "payload_too_large",
            WorldImportError::Busy => "world_import_busy",
            WorldImportError::DiskSpace { .. } => "insufficient_disk_space",
            WorldImportError::UploadTimeout => "upload_timeout",
            WorldImportError::Invalid { .. } => "world_package_invalid",
            WorldImportError::ChecksumMismatch { .. } => "world_package_checksum_mismatch",
            WorldImportError::ProfileUnsupported { .. } => "world_package_profile_unsupported",
            WorldImportError::TerrainDatumUnsupported { .. } => "terrain_datum_unsupported",
            WorldImportError::TerrainCrsUnsupported { .. } => "terrain_crs_unsupported",
            WorldImportError::TerrainUnreadable { .. } => "terrain_unreadable",
            WorldImportError::TerrainNodataMissing { .. } => "terrain_nodata_missing",
            WorldImportError::UnknownPackage => "world_package_unknown",
            WorldImportError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            WorldImportError::BadUpload => StatusCode::BAD_REQUEST,
            WorldImportError::UploadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            WorldImportError::Busy => StatusCode::CONFLICT,
            WorldImportError::DiskSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
            WorldImportError::UploadTimeout => StatusCode::REQUEST_TIMEOUT,
            WorldImportError::Invalid { .. }
            | WorldImportError::ChecksumMismatch { .. }
            | WorldImportError::ProfileUnsupported { .. }
            | WorldImportError::TerrainDatumUnsupported { .. }
            | WorldImportError::TerrainCrsUnsupported { .. }
            | WorldImportError::TerrainUnreadable { .. }
            | WorldImportError::TerrainNodataMissing { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            WorldImportError::UnknownPackage => StatusCode::NOT_FOUND,
            WorldImportError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            WorldImportError::Invalid {
                reason,
                artifact_id,
            } => {
                params.insert("reason".into(), (*reason).into());
                if let Some(artifact_id) = artifact_id {
                    params.insert("artifact_id".into(), artifact_id.clone().into());
                }
            }
            WorldImportError::ChecksumMismatch { artifact_id }
            | WorldImportError::TerrainCrsUnsupported { artifact_id }
            | WorldImportError::TerrainUnreadable { artifact_id }
            | WorldImportError::TerrainNodataMissing { artifact_id } => {
                params.insert("artifact_id".into(), artifact_id.clone().into());
            }
            WorldImportError::TerrainDatumUnsupported { artifact_id, datum } => {
                params.insert("artifact_id".into(), artifact_id.clone().into());
                let datum = serde_json::to_value(datum).unwrap_or_default();
                params.insert("datum".into(), datum);
            }
            WorldImportError::ProfileUnsupported { profile } => {
                params.insert("profile".into(), (*profile).into());
            }
            WorldImportError::DiskSpace {
                needed_bytes,
                available_bytes,
            } => {
                params.insert("needed_bytes".into(), (*needed_bytes).into());
                params.insert("available_bytes".into(), (*available_bytes).into());
            }
            WorldImportError::BadUpload
            | WorldImportError::UploadTooLarge
            | WorldImportError::Busy
            | WorldImportError::UploadTimeout
            | WorldImportError::UnknownPackage
            | WorldImportError::Storage => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            // Terrain packages arrive inside a WorldPackage (spec MIS-29).
            "errors_mission_terrain_package_checksum_mismatch",
            "errors_mission_terrain_package_duplicate",
            "errors_mission_terrain_package_empty",
            "errors_mission_terrain_package_exists",
            "errors_mission_terrain_package_incomplete",
            "errors_mission_terrain_package_invalid",
            "errors_mission_terrain_package_version",
        ]
    }
}

impl IntoResponse for WorldImportError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upload_needs_room_for_itself_twice_and_a_margin() {
        let length = 10 << 30;
        assert_eq!(room_for(length, 2 * length + DISK_MARGIN_BYTES), Ok(()));
        assert_eq!(
            room_for(length, 2 * length + DISK_MARGIN_BYTES - 1),
            Err(WorldImportError::DiskSpace {
                needed_bytes: 2 * length + DISK_MARGIN_BYTES,
                available_bytes: 2 * length + DISK_MARGIN_BYTES - 1,
            })
        );
        assert!(room_for(u64::MAX, u64::MAX - 1).is_err());
    }
}
