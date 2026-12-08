//! `/api/fleet/v1/vehicles`, `/candidates` and `/enrollments`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use crate::{
    DevicePairing, EnrollRequest, Enrollment, Registry, RegistryError, RegistryPatch,
    RegistryVehicle,
};

const AUDITED_IN_TRANSACTION: &str = "audited in the change's own transaction with what was set, so     the row exists exactly when the change committed";

pub fn routes(registry: Registry) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(list_vehicles),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(patch_vehicle),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(hide_candidate),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(registry)
}

#[derive(Clone)]
struct Enrolling {
    registry: Registry,
    pairing: Arc<dyn DevicePairing>,
}

pub fn enrollment_routes(registry: Registry, pairing: Arc<dyn DevicePairing>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(enroll),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                // It claims a drone, which cannot be taken back.
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(Enrolling { registry, pairing })
}

/// Pairs the device at `address` with the code its operator reads off the drone, and registers its
/// vehicle under the sysid the drone flies as. Sending the same request again is safe: a device
/// already paired with this GCS is not claimed again, and a claim whose enrollment failed is
/// finished with rather than lost.
#[utoipa::path(post, path = "/enrollments", request_body = EnrollRequest,
    responses((status = 200, body = Enrollment)))]
async fn enroll(
    actor: Actor,
    State(enrolling): State<Enrolling>,
    Json(request): Json<EnrollRequest>,
) -> Result<Json<Enrollment>, RegistryError> {
    let enrollment = enrolling
        .registry
        .enroll(request, enrolling.pairing.as_ref(), actor)
        .await?;
    Ok(Json(enrollment))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CandidateVisibility {
    pub hidden: bool,
}

/// Hides an enrollment candidate from the list, or shows it again. Kept across restarts. A hidden
/// device that beacons again is counted, not listed.
#[utoipa::path(put, path = "/candidates/{device_id}/hidden", params(("device_id" = String, Path)),
    request_body = CandidateVisibility, responses((status = 204)))]
async fn hide_candidate(
    actor: Actor,
    State(registry): State<Registry>,
    Path(device_id): Path<String>,
    Json(body): Json<CandidateVisibility>,
) -> Result<StatusCode, RegistryError> {
    registry
        .set_candidate_hidden(&device_id, body.hidden, actor)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RegistryList {
    /// By sysid.
    pub vehicles: Vec<RegistryVehicle>,
    /// The caller may change the registry. Screens lock their edit controls when false.
    pub can_edit: bool,
}

#[utoipa::path(get, path = "/vehicles", responses((status = 200, body = RegistryList)))]
async fn list_vehicles(actor: Actor, State(registry): State<Registry>) -> Json<RegistryList> {
    let can_edit = matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    );
    Json(RegistryList {
        vehicles: registry.vehicles().values().cloned().collect(),
        can_edit,
    })
}

/// Changes a vehicle's name, color, visibility or notes. A sysid that is not registered yet is
/// registered by this call.
#[utoipa::path(patch, path = "/vehicles/{sysid}", params(("sysid" = u8, Path)),
    request_body = RegistryPatch, responses((status = 200, body = RegistryVehicle)))]
async fn patch_vehicle(
    actor: Actor,
    State(registry): State<Registry>,
    Path(sysid): Path<u8>,
    Json(body): Json<RegistryPatch>,
) -> Result<Json<RegistryVehicle>, RegistryError> {
    let sysid = Sysid::new(sysid).ok_or(RegistryError::InvalidSysid)?;
    Ok(Json(registry.patch(sysid, body, actor).await?))
}
