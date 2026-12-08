//! `/api/fleet/v1/vehicles`.

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Sysid;
use serde::Serialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use crate::{Registry, RegistryError, RegistryPatch, RegistryVehicle};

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
                audit: Audit::NotAudited(
                    "audited in the change's own transaction with what was set, so the row \
                     exists exactly when the change committed",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(registry)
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
