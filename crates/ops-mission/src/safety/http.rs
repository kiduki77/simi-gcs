//! `POST /vehicles/{sysid}/mission/safety/preview` and `POST /vehicles/{sysid}/mission/safety`
//! under `/api/ops/v1`.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::{ArmedGuard, FenceName, LinkUnavailable, Sysid};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, HttpError, Role, RouteSpec, Routes};
use simi_store::Store;
use utoipa::ToSchema;

use super::{
    AckWarning, BUILTIN_SUGGESTION, ConfirmLinkLoss, LinkLossChoice, PassCache, SafetyApplied,
    SafetyError, SafetyPreview, SafetyVehicle, Suggested, SuggestedFrom, VehicleTurns,
    prepare_safety, preview_lanes, push_safety, require_link_loss,
};
use crate::library::{Library, LibraryError, MissionKey};
use crate::plan::{MissionItem, MissionPlan, SafetyProfile};
use crate::validate::safety_issues;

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
    /// The warnings the operator acknowledged, as the mission upload takes them (M7, M8).
    #[serde(default)]
    pub ack_warnings: Vec<AckWarning>,
}

/// The vehicle's safety values now, the suggestion, and what a push would write. Writes nothing.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/safety/preview",
    params(("sysid" = u8, Path)), request_body = SafetyPreviewRequest,
    responses((status = 200, body = SafetyPreview)))]
async fn preview_vehicle_safety(
    State(api): State<SafetyApi>,
    Path(sysid): Path<u8>,
    body: Bytes,
) -> Result<Json<SafetyPreview>, ApiError> {
    let body: SafetyPreviewRequest = parse(&body)?;
    let sysid = vehicle_sysid(sysid)?;
    let plan = match &body.plan {
        Some(reference) => {
            let key =
                MissionKey::parse(&reference.library_key).ok_or(LibraryError::UnknownMission)?;
            Some(api.library.revision(key, reference.revision).await?.plan)
        }
        None => None,
    };
    let suggested = match plan.as_ref().and_then(|plan| plan.safety.link_loss) {
        Some(choice) => Suggested {
            choice,
            source: SuggestedFrom::Plan,
        },
        None => Suggested {
            choice: BUILTIN_SUGGESTION,
            source: SuggestedFrom::Builtin,
        },
    };
    let profile = plan
        .as_ref()
        .map(|plan| plan.safety.clone())
        .unwrap_or_default();
    let lanes: Vec<Vec<MissionItem>> = match &plan {
        None => Vec::new(),
        Some(plan) => flown_lanes(plan, body.lane.as_deref()),
    };
    let lanes: Vec<&[MissionItem]> = lanes.iter().map(Vec::as_slice).collect();
    let fences = plan.as_ref().map(plan_fences).unwrap_or_default();
    let preview = preview_lanes(
        api.vehicle.as_ref(),
        &api.turns,
        sysid,
        &profile,
        body.link_loss,
        suggested,
        &lanes,
        &fences,
    )
    .await?;
    Ok(Json(preview))
}

/// Pushes the safety profile alone, with the operator's link-loss choice. The push runs to its
/// end even when the caller goes away.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/safety",
    params(("sysid" = u8, Path)), request_body = SafetyPushRequest,
    responses((status = 200, body = SafetyApplied)))]
async fn push_vehicle_safety(
    actor: Actor,
    State(api): State<SafetyApi>,
    Path(sysid): Path<u8>,
    body: Bytes,
) -> Result<Json<SafetyApplied>, ApiError> {
    let body: SafetyPushRequest = parse(&body)?;
    let choice = require_link_loss(body.link_loss, body.confirm_link_loss)?;
    let issues = safety_issues(&body.profile);
    if !issues.is_empty() {
        return Err(LibraryError::InvalidPlan(issues).into());
    }
    let sysid = vehicle_sysid(sysid)?;
    let work = async move {
        let plan = prepare_safety(
            api.vehicle.as_ref(),
            &api.turns,
            sysid,
            &body.profile,
            choice,
            None,
            &[],
        )
        .await?;
        let pushed = push_safety(
            Arc::clone(&api.vehicle),
            api.guard.clone(),
            api.store.clone(),
            api.cache.clone(),
            plan,
            body.ack_warnings,
            actor,
        )
        .await?;
        Ok::<_, ApiError>(pushed.applied().clone())
    };
    // Prepare holds the vehicle's turn; the push it leads to must not be cut by a caller leaving.
    match tokio::spawn(work).await {
        Ok(applied) => Ok(Json(applied?)),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// A body that is not the request's JSON, or names a field it does not have, is 400 (D2).
fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|_| HttpError::Status(StatusCode::BAD_REQUEST).into())
}

fn vehicle_sysid(value: u8) -> Result<Sysid, SafetyError> {
    Sysid::new(value).ok_or(SafetyError::Link(LinkUnavailable::NoRoute))
}

/// What a vehicle flies for each lane of `plan`, or for `lane` alone.
fn flown_lanes(plan: &MissionPlan, lane: Option<&str>) -> Vec<Vec<MissionItem>> {
    let items = |lane| {
        plan.flight_order(lane)
            .into_iter()
            .map(|(_, step)| step.item.clone())
            .collect()
    };
    match lane {
        Some(id) => vec![items(plan.lane(id))],
        None if plan.lanes.is_empty() => vec![items(None)],
        None => plan.lanes.iter().map(|lane| items(Some(lane))).collect(),
    }
}

/// The plan's named fences, as the onboard fence would carry them.
fn plan_fences(plan: &MissionPlan) -> Vec<FenceName> {
    plan.fences
        .iter()
        .filter_map(|name| FenceName::new(name))
        .collect()
}
