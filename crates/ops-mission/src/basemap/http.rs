//! `/api/ops/v1/basemap`: tiles, downloads, kept regions and place search.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use utoipa::IntoParams;

use super::{
    Basemap, BasemapDownload, BasemapError, BasemapRegions, NewDownload, SearchResults, TileId,
    TileLayer,
};

/// `kept` or `online`.
pub const TILE_SOURCE: HeaderName = HeaderName::from_static("x-simi-tile-source");

pub fn routes(basemap: Basemap) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let operate = |name| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::Audited(EventKind::setting(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(basemap_tile),
            RouteSpec {
                assistant: AssistantClass::Forbidden,
                ..read
            },
        )
        .route(
            simi_http::handler!(start_basemap_download),
            operate("ops.basemap.download.start"),
        )
        .route(
            simi_http::handler!(cancel_basemap_download),
            operate("ops.basemap.download.cancel"),
        )
        .route(simi_http::handler!(list_basemap_regions), read)
        .route(
            simi_http::handler!(delete_basemap_region),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                ..operate("ops.basemap.region.delete")
            },
        )
        .route(simi_http::handler!(search_places), read)
        .with_state(basemap)
}

/// One map tile, kept on this PC or, when V-World answers within 3 s, from V-World. The
/// `x-simi-tile-source` header says which. 404 when neither has it, so a missing tile is never
/// drawn as empty sea.
#[utoipa::path(get, path = "/basemap/{layer}/{z}/{x}/{y}",
    params(
        ("layer" = TileLayer, Path),
        ("z" = u8, Path, minimum = 6, maximum = 19),
        ("x" = u32, Path),
        ("y" = u32, Path, description = "XYZ row, 0 in the north"),
    ),
    responses(
        (status = 200, description = "The tile: png or jpeg", content_type = "image/*"),
        (status = 404, description = "`basemap_tile_not_found`"),
    ))]
async fn basemap_tile(
    State(basemap): State<Basemap>,
    Path((layer, z, x, y)): Path<(TileLayer, u8, u32, u32)>,
) -> Result<Response, BasemapError> {
    let id = TileId::new(z, x, y).ok_or(BasemapError::TileNotFound)?;
    let tile = basemap.tile(layer, id).await?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(tile.content_type),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (TILE_SOURCE, HeaderValue::from_static(tile.source.as_str())),
        ],
        tile.bytes,
    )
        .into_response())
}

/// Keeps a new region and starts downloading its tiles, zoom 6 up to `max_zoom`. Tiles another
/// region already keeps are not fetched again. Progress is the app stream's `ops`
/// `basemap_download`.
#[utoipa::path(post, path = "/basemap/downloads", request_body = NewDownload,
    responses(
        (status = 202, body = BasemapDownload),
        (status = 409, description = "`basemap_download_busy` with the running download's `id`"),
        (status = 422, description = "`basemap_invalid_download` with `field` and `reason`"),
        (status = 507, description = "`basemap_full` with `file_bytes` and `max_bytes`"),
    ))]
async fn start_basemap_download(
    actor: Actor,
    State(basemap): State<Basemap>,
    Json(body): Json<NewDownload>,
) -> Result<(StatusCode, Json<BasemapDownload>), BasemapError> {
    let created_by = crate::library::updated_by(&actor);
    let download = basemap.start_download(body, created_by).await?;
    Ok((StatusCode::ACCEPTED, Json(download)))
}

/// Stops a download after the tiles in flight. Its region keeps what arrived and becomes
/// `partial`. A download that already ended has nothing to stop.
#[utoipa::path(delete, path = "/basemap/downloads/{id}", params(("id" = i64, Path)),
    responses(
        (status = 202),
        (status = 404, description = "`basemap_unknown_region`"),
    ))]
async fn cancel_basemap_download(
    State(basemap): State<Basemap>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BasemapError> {
    basemap.cancel_download(id).await?;
    Ok(StatusCode::ACCEPTED)
}

/// The kept regions with their tiles and size, and the file's size and limit.
#[utoipa::path(get, path = "/basemap/regions", responses((status = 200, body = BasemapRegions)))]
async fn list_basemap_regions(
    State(basemap): State<Basemap>,
) -> Result<Json<BasemapRegions>, BasemapError> {
    Ok(Json(basemap.regions().await?))
}

/// Forgets a region. Tiles another region holds stay.
#[utoipa::path(delete, path = "/basemap/regions/{id}", params(("id" = i64, Path)),
    responses(
        (status = 204),
        (status = 404, description = "`basemap_unknown_region`"),
        (status = 409, description = "`basemap_download_busy`: this region is downloading"),
    ))]
async fn delete_basemap_region(
    State(basemap): State<Basemap>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BasemapError> {
    basemap.delete_region(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchQuery {
    /// 1 to 100 characters.
    pub q: String,
}

/// Places and road addresses from V-World search. Needs the internet and the map key.
#[utoipa::path(get, path = "/basemap/search", params(SearchQuery),
    responses(
        (status = 200, body = SearchResults),
        (status = 422, description = "`basemap_invalid_query`"),
        (status = 502, description = "`basemap_search_failed` with `reason`"),
    ))]
async fn search_places(
    State(basemap): State<Basemap>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResults>, BasemapError> {
    Ok(Json(basemap.search(&query.q).await?))
}

impl DomainError for BasemapError {
    fn code(&self) -> &'static str {
        match self {
            BasemapError::InvalidDownload { .. } => "basemap_invalid_download",
            BasemapError::InvalidQuery => "basemap_invalid_query",
            BasemapError::TileNotFound => "basemap_tile_not_found",
            BasemapError::UnknownRegion => "basemap_unknown_region",
            BasemapError::DownloadBusy { .. } => "basemap_download_busy",
            BasemapError::Full { .. } => "basemap_full",
            BasemapError::Search(_) => "basemap_search_failed",
            BasemapError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            BasemapError::InvalidDownload { .. } | BasemapError::InvalidQuery => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            BasemapError::TileNotFound | BasemapError::UnknownRegion => StatusCode::NOT_FOUND,
            BasemapError::DownloadBusy { .. } => StatusCode::CONFLICT,
            BasemapError::Full { .. } => StatusCode::INSUFFICIENT_STORAGE,
            BasemapError::Search(_) => StatusCode::BAD_GATEWAY,
            BasemapError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            BasemapError::InvalidDownload { field, reason } => {
                params.insert("field".into(), (*field).into());
                params.insert("reason".into(), (*reason).into());
            }
            BasemapError::DownloadBusy { id } => {
                params.insert("id".into(), (*id).into());
            }
            BasemapError::Full { file_bytes } => {
                params.insert("file_bytes".into(), (*file_bytes).into());
                params.insert("max_bytes".into(), super::MAX_FILE_BYTES.into());
            }
            BasemapError::Search(error) => {
                if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(error) {
                    params.extend(fields);
                }
            }
            BasemapError::InvalidQuery
            | BasemapError::TileNotFound
            | BasemapError::UnknownRegion
            | BasemapError::Storage => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "basemap_rejection_busy",
            "basemap_rejection_cache_full",
            "basemap_rejection_no_source",
            "basemap_rejection_store_unavailable",
            "basemap_rejection_too_many_tiles",
            "basemap_rejection_zoom_too_low",
        ]
    }
}

impl IntoResponse for BasemapError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
