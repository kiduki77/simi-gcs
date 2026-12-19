//! `POST` and `GET /missions/{key}/rehearsals` under `/api/ops/v1`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::Sysid;
use serde::Deserialize;
use sim_api::rehearsal::WindA1;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, HttpError, Role, RouteSpec, Routes};
use utoipa::{IntoParams, ToSchema};

use super::{ListFilter, RehearsalOrder, RehearsalView, Rehearsals, RequestError, check_wind};
use crate::library::{LibraryError, MissionKey};
use crate::upload::UploadError;

pub(super) fn routes(rehearsals: Rehearsals) -> Routes {
    let request = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("the rehearsal writes its own row with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let list = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(request_rehearsal), request)
        .route(simi_http::handler!(list_rehearsals), list)
        .with_state(rehearsals)
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalBody {
    pub revision: u32,
    /// The lane to rehearse. Required when the plan has lanes, absent when it has none.
    #[serde(default)]
    pub lane_id: Option<String>,
    pub sysid: u8,
    #[serde(default)]
    pub wind: Option<WindA1>,
}

/// Asks the paired Studio to fly one lane of a saved plan revision as `sysid` would get it.
/// Answers once the row is written; the rehearsal runs on and moves on the stream.
#[utoipa::path(post, path = "/missions/{key}/rehearsals", params(("key" = String, Path)),
    request_body = RehearsalBody,
    responses((status = 202, body = RehearsalView)))]
async fn request_rehearsal(
    actor: Actor,
    State(rehearsals): State<Rehearsals>,
    Path(key): Path<String>,
    body: Bytes,
) -> Result<(StatusCode, Json<RehearsalView>), ApiError> {
    let body: RehearsalBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::from(HttpError::Status(StatusCode::BAD_REQUEST)))?;
    check_wind(body.wind.as_ref())?;
    let key = MissionKey::parse(&key).ok_or(LibraryError::UnknownMission)?;
    let sysid = Sysid::new(body.sysid).ok_or(UploadError::UnknownVehicle)?;
    let order = RehearsalOrder {
        actor,
        key,
        revision: body.revision,
        lane_id: body.lane_id,
        sysid,
        wind: body.wind,
    };
    // The row and the call to Studio must not be cut by a caller leaving.
    let work = async move { rehearsals.request(order).await };
    match tokio::spawn(work).await {
        Ok(view) => Ok((StatusCode::ACCEPTED, Json(view?))),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct RehearsalsQuery {
    revision: Option<u32>,
    lane_id: Option<String>,
    sysid: Option<u8>,
    /// 1 to 100. Default 20.
    limit: Option<u32>,
}

/// The mission's rehearsals, newest first.
#[utoipa::path(get, path = "/missions/{key}/rehearsals",
    params(("key" = String, Path), RehearsalsQuery),
    responses((status = 200, body = Vec<RehearsalView>)))]
async fn list_rehearsals(
    State(rehearsals): State<Rehearsals>,
    Path(key): Path<String>,
    Query(query): Query<RehearsalsQuery>,
) -> Result<Json<Vec<RehearsalView>>, ApiError> {
    let Some(key) = MissionKey::parse(&key) else {
        return Ok(Json(Vec::new()));
    };
    let filter = ListFilter {
        revision: query.revision,
        lane_id: query.lane_id,
        sysid: query.sysid,
        limit: query.limit.unwrap_or(20).clamp(1, 100),
    };
    let views = rehearsals
        .list(&key, filter)
        .await
        .map_err(|_| RequestError::Storage)?;
    Ok(Json(views))
}
