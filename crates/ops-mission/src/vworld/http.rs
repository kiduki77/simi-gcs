//! `/api/ops/v1/spatial`: kept V-World regions and their features.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use utoipa::{IntoParams, ToSchema};

use super::layers::LayerKind;
use super::{Bbox, FeatureList, RegionList, RegionView, Spatial, SpatialError};

pub fn routes(spatial: Spatial) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let admin = |name| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting(name)),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(create_region),
            admin("ops.spatial.region.create"),
        )
        .route(simi_http::handler!(list_regions), read)
        .route(
            simi_http::handler!(refresh_region),
            admin("ops.spatial.region.refresh"),
        )
        .route(
            simi_http::handler!(delete_region),
            admin("ops.spatial.region.delete"),
        )
        .route(
            simi_http::handler!(cancel_fetch),
            admin("ops.spatial.fetch.cancel"),
        )
        .route(simi_http::handler!(list_features), read)
        .with_state(spatial)
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewRegion {
    /// Trimmed, 1 to 100 characters.
    pub name: String,
    /// At most 100 km².
    pub bbox: Bbox,
}

/// Keeps a region and starts fetching every layer for it. Progress is the app stream's `ops`
/// `spatial_fetch`.
#[utoipa::path(post, path = "/spatial/regions", request_body = NewRegion,
    responses(
        (status = 200, body = RegionView),
        (status = 409, description = "`spatial_fetch_busy` with the running job's `region_id`"),
        (status = 422, description = "`spatial_invalid_region` with `field` and `reason`"),
    ))]
async fn create_region(
    actor: Actor,
    State(spatial): State<Spatial>,
    Json(body): Json<NewRegion>,
) -> Result<Json<RegionView>, SpatialError> {
    let created_by = crate::library::updated_by(&actor);
    Ok(Json(
        spatial
            .create_region(&body.name, body.bbox, created_by)
            .await?,
    ))
}

/// Every kept region with each layer's fetch time, status and freshness.
#[utoipa::path(get, path = "/spatial/regions", responses((status = 200, body = RegionList)))]
async fn list_regions(State(spatial): State<Spatial>) -> Result<Json<RegionList>, SpatialError> {
    Ok(Json(spatial.regions().await?))
}

/// Fetches every layer of a region again. A layer that fails keeps its last fetch.
#[utoipa::path(post, path = "/spatial/regions/{id}/refresh", params(("id" = i64, Path)),
    responses(
        (status = 202),
        (status = 404, description = "`spatial_unknown_region`"),
        (status = 409, description = "`spatial_fetch_busy` with the running job's `region_id`"),
    ))]
async fn refresh_region(
    State(spatial): State<Spatial>,
    Path(id): Path<i64>,
) -> Result<StatusCode, SpatialError> {
    spatial.refresh(id).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Forgets a region and everything kept for it.
#[utoipa::path(delete, path = "/spatial/regions/{id}", params(("id" = i64, Path)),
    responses(
        (status = 204),
        (status = 404, description = "`spatial_unknown_region`"),
        (status = 409, description = "`spatial_fetch_busy`: this region is being fetched"),
    ))]
async fn delete_region(
    State(spatial): State<Spatial>,
    Path(id): Path<i64>,
) -> Result<StatusCode, SpatialError> {
    spatial.delete_region(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Stops the running fetch after its current page. The layer it was on keeps what arrived as
/// `partial`. Nothing running is not an error.
#[utoipa::path(delete, path = "/spatial/fetch", responses((status = 204)))]
async fn cancel_fetch(State(spatial): State<Spatial>) -> StatusCode {
    spatial.cancel().await;
    StatusCode::NO_CONTENT
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FeatureQuery {
    // Inline, since a parameter's schema reference is not collected into the components.
    #[param(inline)]
    pub kind: LayerKind,
    /// `west,south,east,north` in degrees.
    pub bbox: String,
}

/// Kept features of one kind that meet a box, from every region, each with its fetch date.
/// Answers from `gcs.db` only, so it works offline.
#[utoipa::path(get, path = "/spatial/features", params(FeatureQuery),
    responses(
        (status = 200, body = FeatureList),
        (status = 422, description = "`spatial_invalid_query`: `bbox` is not a valid box"),
    ))]
async fn list_features(
    State(spatial): State<Spatial>,
    Query(query): Query<FeatureQuery>,
) -> Result<Json<FeatureList>, SpatialError> {
    let bbox = Bbox::parse(&query.bbox).ok_or(SpatialError::InvalidQuery)?;
    Ok(Json(spatial.features(query.kind, bbox).await?))
}

impl DomainError for SpatialError {
    fn code(&self) -> &'static str {
        match self {
            SpatialError::InvalidRegion { .. } => "spatial_invalid_region",
            SpatialError::InvalidQuery => "spatial_invalid_query",
            SpatialError::UnknownRegion => "spatial_unknown_region",
            SpatialError::FetchBusy { .. } => "spatial_fetch_busy",
            SpatialError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            SpatialError::InvalidRegion { .. } | SpatialError::InvalidQuery => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            SpatialError::UnknownRegion => StatusCode::NOT_FOUND,
            SpatialError::FetchBusy { .. } => StatusCode::CONFLICT,
            SpatialError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            SpatialError::InvalidRegion { field, reason } => {
                params.insert("field".into(), (*field).into());
                params.insert("reason".into(), (*reason).into());
            }
            SpatialError::FetchBusy { region_id } => {
                params.insert("region_id".into(), (*region_id).into());
            }
            SpatialError::InvalidQuery | SpatialError::UnknownRegion | SpatialError::Storage => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            // Map search reads V-World data (plan G4-07), not a satellite snapshot.
            "fleet_survey_assistant_map_snapshot_invalid_bounds",
            "fleet_survey_assistant_map_snapshot_no_key",
            "fleet_survey_assistant_map_snapshot_too_large",
            "fleet_survey_assistant_map_snapshot_unavailable",
            "map_snapshot_render_snapshot_map_snapshot_invalid_bounds",
            "map_snapshot_render_snapshot_map_snapshot_no_key",
            "map_snapshot_render_snapshot_map_snapshot_too_large",
            "map_snapshot_render_snapshot_map_snapshot_unavailable",
            "vworld_features_fetch_features_vworld_data_unavailable",
            "vworld_features_fetch_features_vworld_no_key",
        ]
    }
}

impl IntoResponse for SpatialError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
