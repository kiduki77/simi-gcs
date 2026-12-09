//! `/api/fleet/v1/vehicles`, `/designs`, `/candidates`, `/enrollments`, `/teams` and `/readiness`.

use std::sync::Arc;

use tokio::sync::watch;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use design_api::{ContentHash, MAX_DESIGN_BYTES};
use ops_api::Sysid;
use ops_api::readiness::ReadinessBook;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use crate::readiness::FleetReadiness;
use crate::{
    DesignImport, DesignInfo, DevicePairing, EnrollRequest, Enrollment, Registry, RegistryError,
    RegistryPatch, RegistryVehicle, Removal, Team, TeamId, TeamInput, Unpaired, VehicleDeleted,
};

const AUDITED_IN_TRANSACTION: &str = "audited in the change's own transaction with what was set, so \
     the row exists exactly when the change committed";

pub fn routes(registry: Registry) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let write = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(list_vehicles), read)
        .route(simi_http::handler!(patch_vehicle), write)
        .route(simi_http::handler!(import_design), write)
        .route(simi_http::handler!(list_designs), read)
        .route(simi_http::handler!(get_vehicle_design), read)
        .route(simi_http::handler!(put_vehicle_design), write)
        .route(simi_http::handler!(hide_candidate), write)
        .route(simi_http::handler!(list_teams), read)
        .route(simi_http::handler!(create_team), write)
        .route(simi_http::handler!(update_team), write)
        .route(simi_http::handler!(delete_team), write)
        .with_state(registry)
}

#[derive(Clone)]
struct Judging {
    readiness: watch::Receiver<ReadinessBook>,
    registry: Registry,
}

pub fn readiness_routes(registry: Registry, readiness: watch::Receiver<ReadinessBook>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(fleet_readiness),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(Judging {
            readiness,
            registry,
        })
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

#[derive(Clone)]
struct Removing {
    registry: Registry,
    removal: Removal,
}

pub fn removal_routes(registry: Registry, removal: Removal) -> Routes {
    let write = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(unpair_device), write)
        .route(simi_http::handler!(delete_vehicle), write)
        .with_state(Removing { registry, removal })
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ConfirmQuery {
    /// The `vehicle_name` a `confirm_required` answer named, to remove a vehicle that has no live
    /// link or was never seen.
    confirm: Option<String>,
}

/// Releases a companion device from its vehicle, then tells its agent to forget this GCS. The
/// vehicle stays registered. Refused while the vehicle is armed, or live but last seen disarmed
/// too long ago. A vehicle with no live link or never seen first gets 409 `confirm_required`
/// with `vehicle_name`, and the same call with `?confirm=<vehicle_name>` unpairs it. A released
/// device changes nothing, and its agent is told again.
#[utoipa::path(delete, path = "/devices/{device_id}/pairing",
    params(("device_id" = String, Path), ConfirmQuery),
    responses(
        (status = 200, body = Unpaired),
        (status = 404, description = "`device_not_found`"),
        (status = 409, description = "`maintenance_blocked`, where `params.blockers` lists the vehicle and why; or `confirm_required`, where `params` has `vehicle_name` and `reason` (`link_lost` or `armed_unknown`)"),
    ))]
async fn unpair_device(
    actor: Actor,
    State(removing): State<Removing>,
    Path(device_id): Path<String>,
    Query(query): Query<ConfirmQuery>,
) -> Result<Json<Unpaired>, RegistryError> {
    let unpaired = removing
        .registry
        .unpair(&device_id, query.confirm, &removing.removal, actor)
        .await?;
    Ok(Json(unpaired))
}

/// Deletes a vehicle from the registry in one transaction: its device is released, its open
/// mounts end, it leaves its site, and the audit row is written. History stays readable.
/// Refused while the vehicle is armed, or live but last seen disarmed too long ago. A vehicle with
/// no live link or never seen first gets 409 `confirm_required` with `vehicle_name`, and the same
/// call with `?confirm=<vehicle_name>` deletes it.
#[utoipa::path(delete, path = "/vehicles/{sysid}", params(("sysid" = u8, Path), ConfirmQuery),
    responses(
        (status = 200, body = VehicleDeleted),
        (status = 404, description = "`vehicle_not_registered`"),
        (status = 409, description = "`maintenance_blocked`, where `params.blockers` lists the vehicle and why; or `confirm_required`, where `params` has `vehicle_name` and `reason` (`link_lost` or `armed_unknown`)"),
    ))]
async fn delete_vehicle(
    actor: Actor,
    State(removing): State<Removing>,
    Path(number): Path<u8>,
    Query(query): Query<ConfirmQuery>,
) -> Result<Json<VehicleDeleted>, RegistryError> {
    let deleted = removing
        .registry
        .delete_vehicle(sysid(number)?, query.confirm, &removing.removal, actor)
        .await?;
    Ok(Json(deleted))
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

fn sysid(number: u8) -> Result<Sysid, RegistryError> {
    Sysid::new(number).ok_or(RegistryError::InvalidSysid)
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

/// Changes a vehicle's name, color, visibility, notes or hardware. A sysid that is not registered yet is
/// registered by this call.
#[utoipa::path(patch, path = "/vehicles/{sysid}", params(("sysid" = u8, Path)),
    request_body = RegistryPatch, responses((status = 200, body = RegistryVehicle)))]
async fn patch_vehicle(
    actor: Actor,
    State(registry): State<Registry>,
    Path(number): Path<u8>,
    Json(body): Json<RegistryPatch>,
) -> Result<Json<RegistryVehicle>, RegistryError> {
    Ok(Json(registry.patch(sysid(number)?, body, actor).await?))
}

/// A `.simidesign` file's bytes.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
#[expect(dead_code, reason = "only describes the request body")]
struct DesignFileBody(Vec<u8>);

/// Imports a `.simidesign` file, the request body as is. A file the registry already has
/// changes nothing. A refused file stores nothing.
#[utoipa::path(
    post,
    path = "/designs",
    request_body(
        content = inline(DesignFileBody),
        content_type = "application/octet-stream",
        description = "A .simidesign file"
    ),
    responses((status = 200, body = DesignImport))
)]
async fn import_design(
    actor: Actor,
    State(registry): State<Registry>,
    body: Body,
) -> Result<Json<DesignImport>, RegistryError> {
    let bytes = axum::body::to_bytes(body, MAX_DESIGN_BYTES)
        .await
        .map_err(|_| RegistryError::DesignTooLarge)?;
    Ok(Json(registry.import_design(bytes.to_vec(), actor).await?))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct DesignList {
    /// By design id and revision.
    pub designs: Vec<DesignInfo>,
}

#[utoipa::path(get, path = "/designs", responses((status = 200, body = DesignList)))]
async fn list_designs(State(registry): State<Registry>) -> Result<Json<DesignList>, RegistryError> {
    Ok(Json(DesignList {
        designs: registry.designs().await?,
    }))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VehicleDesignLink {
    /// Null when the vehicle has no design; then it offers no stations.
    pub design: Option<DesignInfo>,
}

/// The design linked to a vehicle, with the stations a payload can mount on.
#[utoipa::path(get, path = "/vehicles/{sysid}/design", params(("sysid" = u8, Path)),
    responses((status = 200, body = VehicleDesignLink)))]
async fn get_vehicle_design(
    State(registry): State<Registry>,
    Path(number): Path<u8>,
) -> Result<Json<VehicleDesignLink>, RegistryError> {
    let linked = registry.design_of(sysid(number)?).await?;
    Ok(Json(VehicleDesignLink {
        design: linked.map(|(file, imported_at)| DesignInfo::of(&file, imported_at)),
    }))
}

/// Which imported design a vehicle is built to.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DesignLinkRequest {
    /// The design's digest, or null to unlink.
    #[schema(pattern = "^[0-9a-f]{64}$")]
    pub content_hash: Option<String>,
}

/// Links an imported design to a registered vehicle, or unlinks it.
#[utoipa::path(put, path = "/vehicles/{sysid}/design", params(("sysid" = u8, Path)),
    request_body = DesignLinkRequest, responses((status = 200, body = RegistryVehicle)))]
async fn put_vehicle_design(
    actor: Actor,
    State(registry): State<Registry>,
    Path(number): Path<u8>,
    Json(body): Json<DesignLinkRequest>,
) -> Result<Json<RegistryVehicle>, RegistryError> {
    let sysid = sysid(number)?;
    let hash = body
        .content_hash
        .map(|text| text.parse::<ContentHash>())
        .transpose()
        .map_err(|_| RegistryError::InvalidContentHash)?;
    Ok(Json(registry.link_design(sysid, hash, actor).await?))
}

fn team_id(text: &str) -> Result<TeamId, RegistryError> {
    TeamId::parse(text).ok_or(RegistryError::TeamNotFound)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TeamList {
    /// By name, ignoring case.
    pub teams: Vec<Team>,
    /// The caller may change teams. Screens lock their edit controls when false.
    pub can_edit: bool,
}

#[utoipa::path(get, path = "/teams", responses((status = 200, body = TeamList)))]
async fn list_teams(actor: Actor, State(registry): State<Registry>) -> Json<TeamList> {
    let mut teams: Vec<Team> = registry.teams().values().cloned().collect();
    teams.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    let can_edit = matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    );
    Json(TeamList { teams, can_edit })
}

const TEAM_REFUSALS: &str = "`invalid_team_name`; `team_member_not_registered` with      `params.sysids`; `duplicate_team_member` with `params.sysid`";

/// Creates a team with its name, color and members in one transaction. A vehicle in another
/// team moves to this one.
#[utoipa::path(post, path = "/teams", request_body = TeamInput,
    responses(
        (status = 200, body = Team),
        (status = 409, description = "`team_name_taken`"),
        (status = 422, description = TEAM_REFUSALS),
    ))]
async fn create_team(
    actor: Actor,
    State(registry): State<Registry>,
    Json(body): Json<TeamInput>,
) -> Result<Json<Team>, RegistryError> {
    Ok(Json(registry.create_team(body, actor).await?))
}

/// Replaces a team's name, color and members in one transaction. A vehicle in another team
/// moves to this one; a vehicle left out leaves it.
#[utoipa::path(put, path = "/teams/{id}", params(("id" = String, Path)), request_body = TeamInput,
    responses(
        (status = 200, body = Team),
        (status = 404, description = "`team_not_found`"),
        (status = 409, description = "`team_name_taken`"),
        (status = 422, description = TEAM_REFUSALS),
    ))]
async fn update_team(
    actor: Actor,
    State(registry): State<Registry>,
    Path(id): Path<String>,
    Json(body): Json<TeamInput>,
) -> Result<Json<Team>, RegistryError> {
    Ok(Json(
        registry.update_team(&team_id(&id)?, body, actor).await?,
    ))
}

/// Deletes a team and answers it as it was. Its vehicles stay registered, in no team.
#[utoipa::path(delete, path = "/teams/{id}", params(("id" = String, Path)),
    responses(
        (status = 200, body = Team),
        (status = 404, description = "`team_not_found`"),
    ))]
async fn delete_team(
    actor: Actor,
    State(registry): State<Registry>,
    Path(id): Path<String>,
) -> Result<Json<Team>, RegistryError> {
    Ok(Json(registry.delete_team(&team_id(&id)?, actor).await?))
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ReadinessQuery {
    /// Only this team.
    team: Option<String>,
}

/// Every registered vehicle's readiness, by team, with one status per team. The same result the
/// app stream sends as `fleet` `readiness` when it changes. A team is ready only when it has
/// members and every one is ready; a vehicle that cannot be judged is `unknown`, never ready.
#[utoipa::path(get, path = "/readiness", params(ReadinessQuery),
    responses(
        (status = 200, body = FleetReadiness),
        (status = 404, description = "`team_not_found`"),
    ))]
async fn fleet_readiness(
    State(judging): State<Judging>,
    Query(query): Query<ReadinessQuery>,
) -> Result<Json<FleetReadiness>, RegistryError> {
    let now = crate::readiness::now(&judging.readiness, &judging.registry);
    match query.team {
        None => Ok(Json(now)),
        Some(id) => now
            .of_team(&team_id(&id)?)
            .map(Json)
            .ok_or(RegistryError::TeamNotFound),
    }
}
