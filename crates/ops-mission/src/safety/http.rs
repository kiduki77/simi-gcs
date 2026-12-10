//! `POST /vehicles/{sysid}/mission/safety/preview` and `POST /vehicles/{sysid}/mission/safety`
//! under `/api/ops/v1`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::ArmedGuard;
use serde::Deserialize;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_store::Store;
use utoipa::ToSchema;

use super::{
    ConfirmLinkLoss, LinkLossChoice, PassCache, SafetyApplied, SafetyPreview, SafetyVehicle,
    VehicleTurns,
};
use crate::library::Library;
use crate::plan::SafetyProfile;

/// What both routes need. Cheap to clone.
#[derive(Clone)]
pub struct SafetyApi {
    pub vehicle: Arc<dyn SafetyVehicle>,
    pub turns: VehicleTurns,
    pub guard: ArmedGuard,
    pub store: Store,
    pub cache: PassCache,
    pub library: Library,
}

pub fn routes(api: SafetyApi) -> Routes {
    let preview = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("reads the vehicle only"),
        assistant: AssistantClass::Forbidden,
    };
    let push = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("push_safety writes its own start and end rows with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(preview_vehicle_safety), preview)
        .route(simi_http::handler!(push_vehicle_safety), push)
        .with_state(api)
}

/// A saved plan by library key and revision.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanRef {
    pub library_key: String,
    pub revision: u32,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SafetyPreviewRequest {
    #[serde(default)]
    pub plan: Option<PlanRef>,
    #[serde(default)]
    pub lane: Option<String>,
    #[serde(default)]
    pub link_loss: Option<LinkLossChoice>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SafetyPushRequest {
    pub profile: SafetyProfile,
    /// Missing or `null` is 422 `link_loss_required`.
    #[serde(default)]
    #[schema(required = true)]
    pub link_loss: Option<LinkLossChoice>,
    #[serde(default)]
    pub confirm_link_loss: Option<ConfirmLinkLoss>,
}

/// The vehicle's safety values now, the suggestion, and what a push would write. Writes nothing.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/safety/preview",
    params(("sysid" = u8, Path)), request_body = SafetyPreviewRequest,
    responses((status = 200, body = SafetyPreview)))]
async fn preview_vehicle_safety(
    State(_api): State<SafetyApi>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<SafetyPreviewRequest>,
) -> Result<Json<SafetyPreview>, ApiError> {
    todo!()
}

/// Pushes the safety profile alone, with the operator's link-loss choice.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/safety",
    params(("sysid" = u8, Path)), request_body = SafetyPushRequest,
    responses((status = 200, body = SafetyApplied)))]
async fn push_vehicle_safety(
    _actor: Actor,
    State(_api): State<SafetyApi>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<SafetyPushRequest>,
) -> Result<Json<SafetyApplied>, ApiError> {
    todo!()
}
