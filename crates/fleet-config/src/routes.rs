//! `/api/fleet/v1/site-profiles`, `/rtk-profiles`, and `/vehicles/{sysid}/site-profile`.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use utoipa::{IntoParams, ToSchema};

use crate::{
    ProfileError, Profiles, RtkDeleted, RtkProfile, RtkProfileDraft, RtkProfileId, SiteDeleted,
    SiteProfile, SiteProfileDraft, SiteProfileId, VehicleSite, VehiclesGo,
};

const READ: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("read only"),
    assistant: AssistantClass::Read,
};

const fn admin(kind: &'static str) -> RouteSpec {
    RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting(kind)),
        assistant: AssistantClass::Forbidden,
    }
}

pub fn routes(profiles: Profiles) -> Routes {
    Routes::new()
        .route(simi_http::handler!(list_sites), READ)
        .route(simi_http::handler!(get_site), READ)
        .route(
            simi_http::handler!(create_site),
            admin("fleet.site_profile.create"),
        )
        .route(
            simi_http::handler!(update_site),
            admin("fleet.site_profile.update"),
        )
        .route(
            simi_http::handler!(delete_site),
            admin("fleet.site_profile.delete"),
        )
        .route(
            simi_http::handler!(assign_site),
            admin("fleet.site_profile.assign"),
        )
        .route(simi_http::handler!(list_rtks), READ)
        .route(simi_http::handler!(get_rtk), READ)
        .route(
            simi_http::handler!(create_rtk),
            admin("fleet.rtk_profile.create"),
        )
        .route(
            simi_http::handler!(update_rtk),
            admin("fleet.rtk_profile.update"),
        )
        .route(
            simi_http::handler!(delete_rtk),
            admin("fleet.rtk_profile.delete"),
        )
        .with_state(profiles)
}

fn can_edit(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::User {
            role: Role::Admin,
            ..
        }
    )
}

fn site_id(text: &str) -> Result<SiteProfileId, ProfileError> {
    SiteProfileId::parse(text).ok_or(ProfileError::SiteProfileNotFound)
}

fn rtk_id(text: &str) -> Result<RtkProfileId, ProfileError> {
    RtkProfileId::parse(text).ok_or(ProfileError::RtkProfileNotFound)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SiteProfileList {
    /// By name.
    pub profiles: Vec<SiteProfile>,
    /// The caller may change site profiles. Screens lock their edit controls when false.
    pub can_edit: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RtkProfileList {
    /// By name.
    pub profiles: Vec<RtkProfile>,
    pub can_edit: bool,
}

#[utoipa::path(get, path = "/site-profiles", responses((status = 200, body = SiteProfileList)))]
async fn list_sites(
    actor: Actor,
    State(profiles): State<Profiles>,
) -> Result<Json<SiteProfileList>, ProfileError> {
    Ok(Json(SiteProfileList {
        profiles: profiles.site_profiles().await?,
        can_edit: can_edit(&actor),
    }))
}

#[utoipa::path(get, path = "/site-profiles/{id}", params(("id" = String, Path)),
    responses((status = 200, body = SiteProfile)))]
async fn get_site(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
) -> Result<Json<SiteProfile>, ProfileError> {
    Ok(Json(profiles.site_profile(&site_id(&id)?).await?))
}

#[utoipa::path(post, path = "/site-profiles", request_body = SiteProfileDraft,
    responses((status = 201, body = SiteProfile)))]
async fn create_site(
    State(profiles): State<Profiles>,
    Json(draft): Json<SiteProfileDraft>,
) -> Result<(StatusCode, Json<SiteProfile>), ProfileError> {
    Ok((
        StatusCode::CREATED,
        Json(profiles.create_site(draft).await?),
    ))
}

#[utoipa::path(put, path = "/site-profiles/{id}", params(("id" = String, Path)),
    request_body = SiteProfileDraft, responses((status = 200, body = SiteProfile)))]
async fn update_site(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
    Json(draft): Json<SiteProfileDraft>,
) -> Result<Json<SiteProfile>, ProfileError> {
    Ok(Json(profiles.update_site(&site_id(&id)?, draft).await?))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteSiteQuery {
    /// Moves the site's vehicles to this site.
    move_vehicles_to: Option<String>,
    /// Leaves the site's vehicles with no site.
    #[serde(default)]
    release_vehicles: bool,
}

/// Deletes a site profile. With vehicles at the site, one of `move_vehicles_to` or
/// `release_vehicles` must say where they go; without either the answer is 409
/// `site_profile_in_use` listing them.
#[utoipa::path(delete, path = "/site-profiles/{id}", params(("id" = String, Path), DeleteSiteQuery),
    responses((status = 200, body = SiteDeleted)))]
async fn delete_site(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
    Query(query): Query<DeleteSiteQuery>,
) -> Result<Json<SiteDeleted>, ProfileError> {
    let invalid = ProfileError::InvalidSiteProfile {
        field: "move_vehicles_to",
    };
    let vehicles_go = match (query.move_vehicles_to, query.release_vehicles) {
        (Some(_), true) => return Err(invalid),
        (Some(target), false) => VehiclesGo::To(SiteProfileId::parse(&target).ok_or(invalid)?),
        (None, true) => VehiclesGo::Released,
        (None, false) => VehiclesGo::Nowhere,
    };
    Ok(Json(
        profiles.delete_site(&site_id(&id)?, vehicles_go).await?,
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SiteAssignment {
    /// `null` takes the vehicle off every site.
    pub site_profile: Option<SiteProfileId>,
}

/// Puts a vehicle at a site.
#[utoipa::path(put, path = "/vehicles/{sysid}/site-profile", params(("sysid" = u8, Path)),
    request_body = SiteAssignment, responses((status = 200, body = VehicleSite)))]
async fn assign_site(
    State(profiles): State<Profiles>,
    Path(sysid): Path<u8>,
    Json(body): Json<SiteAssignment>,
) -> Result<Json<VehicleSite>, ProfileError> {
    let sysid = Sysid::new(sysid).ok_or(ProfileError::InvalidSysid)?;
    Ok(Json(profiles.assign(sysid, body.site_profile).await?))
}

#[utoipa::path(get, path = "/rtk-profiles", responses((status = 200, body = RtkProfileList)))]
async fn list_rtks(
    actor: Actor,
    State(profiles): State<Profiles>,
) -> Result<Json<RtkProfileList>, ProfileError> {
    Ok(Json(RtkProfileList {
        profiles: profiles.rtk_profiles().await?,
        can_edit: can_edit(&actor),
    }))
}

#[utoipa::path(get, path = "/rtk-profiles/{id}", params(("id" = String, Path)),
    responses((status = 200, body = RtkProfile)))]
async fn get_rtk(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
) -> Result<Json<RtkProfile>, ProfileError> {
    Ok(Json(profiles.rtk_profile(&rtk_id(&id)?).await?))
}

#[utoipa::path(post, path = "/rtk-profiles", request_body = RtkProfileDraft,
    responses((status = 201, body = RtkProfile)))]
async fn create_rtk(
    State(profiles): State<Profiles>,
    Json(draft): Json<RtkProfileDraft>,
) -> Result<(StatusCode, Json<RtkProfile>), ProfileError> {
    Ok((StatusCode::CREATED, Json(profiles.create_rtk(draft).await?)))
}

/// Replaces an RTK profile. Moving to another caster host or port while keeping a stored
/// password is refused with 422 `password_required_for_new_host`.
#[utoipa::path(put, path = "/rtk-profiles/{id}", params(("id" = String, Path)),
    request_body = RtkProfileDraft, responses((status = 200, body = RtkProfile)))]
async fn update_rtk(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
    Json(draft): Json<RtkProfileDraft>,
) -> Result<Json<RtkProfile>, ProfileError> {
    Ok(Json(profiles.update_rtk(&rtk_id(&id)?, draft).await?))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteRtkQuery {
    /// Confirms that the sites using the profile lose it.
    #[serde(default)]
    release_sites: bool,
}

/// Deletes an RTK profile and its password. With sites using it and no `release_sites`, the
/// answer is 409 `rtk_profile_in_use` listing them.
#[utoipa::path(delete, path = "/rtk-profiles/{id}", params(("id" = String, Path), DeleteRtkQuery),
    responses((status = 200, body = RtkDeleted)))]
async fn delete_rtk(
    State(profiles): State<Profiles>,
    Path(id): Path<String>,
    Query(query): Query<DeleteRtkQuery>,
) -> Result<Json<RtkDeleted>, ProfileError> {
    Ok(Json(
        profiles
            .delete_rtk(&rtk_id(&id)?, query.release_sites)
            .await?,
    ))
}
