//! `POST /api/ops/v1/shapes/import`: one file in, its shapes out. Nothing is stored, so nothing is
//! audited.

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use serde::Deserialize;
use simi_http::{ApiError, HttpError};
use tokio::sync::Semaphore;
use utoipa::ToSchema;

use super::limits::MAX_FILE_BYTES;
use super::{ImportRefusal, ShapeFormat, ShapeImport, import, parse_crs};

/// Room for the multipart framing and the `crs` field around the file.
const FORM_OVERHEAD_BYTES: u64 = 64 * 1024;
const MAX_CRS_BYTES: u64 = 64;
/// A file may unpack to 100 MiB and parse to several times that, so few run at once.
static IMPORTS: Semaphore = Semaphore::const_new(2);

/// The multipart form of an import. Only `file` is required.
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)]
struct ShapeImportForm {
    /// `.kml`, `.kmz`, `.zip` (shapefiles), `.geojson`, `.json` or `.dxf`, at most 20 MiB.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
    /// `5186` or `EPSG:5186`: the CRS of a DXF or of a shapefile without `.prj`. One of 4326, 5179
    /// and 5185 to 5188. A file that names its own CRS is read in that one.
    crs: Option<String>,
}

fn bad_request() -> ApiError {
    HttpError::Status(StatusCode::BAD_REQUEST).into()
}

fn multipart_error(error: &multer::Error) -> ApiError {
    match error {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            ImportRefusal::FileTooLarge.into()
        }
        _ => bad_request(),
    }
}

/// Reads a boundary or line file into WGS84 shapes. A refusal is one of the `ImportRefusal`
/// codes, with `index` or `crs` in its params.
#[utoipa::path(post, path = "/shapes/import",
    request_body(content = ShapeImportForm, content_type = "multipart/form-data"),
    responses((status = 200, body = ShapeImport)))]
pub async fn import_shapes(headers: HeaderMap, body: Body) -> Result<Json<ShapeImport>, ApiError> {
    let limit = MAX_FILE_BYTES + FORM_OVERHEAD_BYTES;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(ImportRefusal::FileTooLarge.into());
    }
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| multer::parse_boundary(value).ok())
        .ok_or_else(bad_request)?;
    let constraints = multer::Constraints::new()
        .allowed_fields(vec!["file", "crs"])
        .size_limit(
            multer::SizeLimit::new()
                .whole_stream(limit)
                .for_field("file", MAX_FILE_BYTES)
                .for_field("crs", MAX_CRS_BYTES),
        );
    let mut form =
        multer::Multipart::with_constraints(body.into_data_stream(), boundary, constraints);
    let mut file = None;
    let mut crs = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|error| multipart_error(&error))?
    {
        match field.name() {
            Some("file") if file.is_none() => {
                let format = field
                    .file_name()
                    .and_then(ShapeFormat::from_filename)
                    .ok_or(ImportRefusal::UnsupportedFormat)?;
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| multipart_error(&error))?;
                file = Some((format, bytes));
            }
            Some("crs") if crs.is_none() => {
                crs = Some(
                    field
                        .text()
                        .await
                        .map_err(|error| multipart_error(&error))?,
                );
            }
            _ => return Err(bad_request()),
        }
    }
    let (format, bytes) = file.ok_or_else(bad_request)?;
    let requested = crs
        .filter(|text| !text.trim().is_empty())
        .map(|text| parse_crs(&text))
        .transpose()?;
    let _permit = IMPORTS.acquire().await.map_err(|_| bad_request())?;
    let imported = crate::http::blocking(move || import(format, &bytes, requested)).await?;
    Ok(Json(imported))
}
