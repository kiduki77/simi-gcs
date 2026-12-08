//! `/api/fleet/v1/payload-units` and the mounts of `/api/fleet/v1/vehicles/{sysid}`.

use axum::Json;
use axum::extract::{Path, Query, State};
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::{IntoParams, ToSchema};

use crate::{
    Mount, MountChange, MountRequest, PayloadUnit, PayloadUnitId, PayloadUnitInput, Payloads,
    RegistryError, VehicleMounts,
};

pub fn routes(payloads: Payloads) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let write = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited(
            "audited in the change's own transaction, whose audit time the mount record takes",
        ),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(list_units), read)
        .route(simi_http::handler!(create_unit), write)
        .route(simi_http::handler!(update_unit), write)
        .route(simi_http::handler!(remove_unit), write)
        .route(simi_http::handler!(mount), write)
        .route(simi_http::handler!(unmount), write)
        .route(simi_http::handler!(vehicle_mounts), read)
        .with_state(payloads)
}

fn sysid(number: u8) -> Result<Sysid, RegistryError> {
    Sysid::new(number).ok_or(RegistryError::InvalidSysid)
}

fn unit_id(text: &str) -> Result<PayloadUnitId, RegistryError> {
    PayloadUnitId::parse(text).ok_or(RegistryError::PayloadUnitNotFound)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PayloadUnitList {
    /// Units in use, oldest first.
    pub units: Vec<PayloadUnit>,
    /// The caller may change units and mounts. Screens lock their edit controls when false.
    pub can_edit: bool,
}

#[utoipa::path(get, path = "/payload-units", responses((status = 200, body = PayloadUnitList)))]
async fn list_units(
    actor: Actor,
    State(payloads): State<Payloads>,
) -> Result<Json<PayloadUnitList>, RegistryError> {
    let can_edit = matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    );
    Ok(Json(PayloadUnitList {
        units: payloads.units().await?,
        can_edit,
    }))
}

#[utoipa::path(post, path = "/payload-units", request_body = PayloadUnitInput,
    responses((status = 200, body = PayloadUnit)))]
async fn create_unit(
    actor: Actor,
    State(payloads): State<Payloads>,
    Json(body): Json<PayloadUnitInput>,
) -> Result<Json<PayloadUnit>, RegistryError> {
    Ok(Json(payloads.create_unit(body, actor).await?))
}

/// Replaces a unit's part, serial and notes. A mounted unit's part cannot change.
#[utoipa::path(put, path = "/payload-units/{id}", params(("id" = String, Path)),
    request_body = PayloadUnitInput, responses((status = 200, body = PayloadUnit)))]
async fn update_unit(
    actor: Actor,
    State(payloads): State<Payloads>,
    Path(id): Path<String>,
    Json(body): Json<PayloadUnitInput>,
) -> Result<Json<PayloadUnit>, RegistryError> {
    Ok(Json(
        payloads.update_unit(unit_id(&id)?, body, actor).await?,
    ))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Removed {
    pub removed: bool,
}

/// Takes a unit out of use. Its mount history stays. A mounted unit is refused.
#[utoipa::path(delete, path = "/payload-units/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Removed)))]
async fn remove_unit(
    actor: Actor,
    State(payloads): State<Payloads>,
    Path(id): Path<String>,
) -> Result<Json<Removed>, RegistryError> {
    payloads.remove_unit(unit_id(&id)?, actor).await?;
    Ok(Json(Removed { removed: true }))
}

/// Mounts a unit on one of the vehicle's stations. A unit on another station or vehicle is
/// refused; a station that holds another unit gets the new one, and the old mount ends.
/// Mounting the same unit again changes nothing.
#[utoipa::path(post, path = "/vehicles/{sysid}/mounts", params(("sysid" = u8, Path)),
    request_body = MountRequest, responses((status = 200, body = MountChange)))]
async fn mount(
    actor: Actor,
    State(payloads): State<Payloads>,
    Path(number): Path<u8>,
    Json(body): Json<MountRequest>,
) -> Result<Json<MountChange>, RegistryError> {
    Ok(Json(payloads.mount(sysid(number)?, body, actor).await?))
}

/// Ends a mount now. An ended mount is answered as it is.
#[utoipa::path(post, path = "/mounts/{id}/unmount", params(("id" = String, Path)),
    responses((status = 200, body = Mount)))]
async fn unmount(
    actor: Actor,
    State(payloads): State<Payloads>,
    Path(id): Path<String>,
) -> Result<Json<Mount>, RegistryError> {
    Ok(Json(payloads.unmount(&id, actor).await?))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MountsQuery {
    /// RFC 3339 (`2026-12-08T09:00:00+09:00`), on the audit log's clock. Default now.
    pub at: Option<String>,
}

/// What was mounted on a vehicle at a time, with the stations it offers now. A deleted vehicle
/// offers none, and its past mounts still read.
#[utoipa::path(get, path = "/vehicles/{sysid}/mounts", params(("sysid" = u8, Path), MountsQuery),
    responses((status = 200, body = VehicleMounts)))]
async fn vehicle_mounts(
    State(payloads): State<Payloads>,
    Path(number): Path<u8>,
    Query(query): Query<MountsQuery>,
) -> Result<Json<VehicleMounts>, RegistryError> {
    Ok(Json(
        payloads.vehicle_mounts(sysid(number)?, query.at).await?,
    ))
}
