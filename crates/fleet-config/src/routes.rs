//! `/api/fleet/v1/site-profiles`, `/rtk-profiles`, `/vehicles/{sysid}/site-profile`, and
//! `/vehicles/{sysid}/config`, `/runs`, and `/work-profiles`.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use utoipa::{IntoParams, ToSchema};

use crate::approval::ApprovalView;
use crate::error::{ConfigPushError, RunError};
use crate::job::ConfigJob;
use crate::push::{
    ApproveRequest, ConfigPreview, ConfigPreviewRequest, ConfigStatus, PushRequest, VehicleConfigs,
};
use crate::run::{Run, RunKind, RunList, RunPreview, Runs, StartRun};
use crate::signing::{SigningView, VehicleSignings};
use crate::{
    ProfileError, Profiles, RtkDeleted, RtkProfile, RtkProfileDraft, RtkProfileId, SiteDeleted,
    SiteProfile, SiteProfileDraft, SiteProfileId, VehicleSite, VehiclesGo,
};
use crate::{
    WorkProfile, WorkProfileDraft, WorkProfileError, WorkProfileId, WorkProfileRevision,
    WorkProfileUpdate, WorkProfiles,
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

/// Approvals and pushes write their audit row in the transaction that saves them, with the digest.
const AUDITED_IN_TRANSACTION: &str = "audited in the transaction that saves it, with the digest";

fn vehicle(sysid: u8) -> Result<Sysid, ConfigPushError> {
    Sysid::new(sysid).ok_or(ConfigPushError::InvalidSysid)
}

/// `/api/fleet/v1/vehicles/{sysid}/config`, `/config/preview`, `/config/push`, `/config/approve`.
pub(crate) fn config_routes(configs: VehicleConfigs) -> Routes {
    Routes::new()
        .route(simi_http::handler!(config_status), READ)
        .route(
            simi_http::handler!(config_preview),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: asks the agent and changes nothing"),
                assistant: AssistantClass::Proposal,
            },
        )
        .route(
            simi_http::handler!(config_push),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(config_approve),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(configs)
}

/// The vehicle's last config job and approval, without asking the vehicle. 404
/// `unknown_vehicle` when no vehicle is registered as the sysid.
#[utoipa::path(get, path = "/vehicles/{sysid}/config", params(("sysid" = u8, Path)),
    responses((status = 200, body = ConfigStatus)))]
async fn config_status(
    State(configs): State<VehicleConfigs>,
    Path(sysid): Path<u8>,
) -> Result<Json<ConfigStatus>, ConfigPushError> {
    Ok(Json(configs.status(vehicle(sysid)?).await?))
}

/// Reads the vehicle's config from its agent and shows what a push would change: the diff, the
/// secrets it would deliver, the services it restarts, whether appendix B allows it now, and
/// whether the caller needs an admin's approval. The `token` confirms this preview in the push.
/// The body is optional. Its `link`, from the connection wizard, goes back with the push.
#[utoipa::path(post, path = "/vehicles/{sysid}/config/preview", params(("sysid" = u8, Path)),
    request_body = ConfigPreviewRequest, responses((status = 200, body = ConfigPreview)))]
async fn config_preview(
    actor: Actor,
    State(configs): State<VehicleConfigs>,
    Path(sysid): Path<u8>,
    request: Option<Json<ConfigPreviewRequest>>,
) -> Result<Json<ConfigPreview>, ConfigPushError> {
    let request = request.map(|Json(request)| request).unwrap_or_default();
    Ok(Json(
        configs.preview(&actor, vehicle(sysid)?, request).await?,
    ))
}

/// Pushes the previewed document. Refused with 409 `preview_stale` when anything changed since
/// the preview, 403 `config_approval_required` for an operator without an admin's approval, and
/// 409 `vehicle_armed` when the vehicle is armed or its state unknown and the push changes paths
/// outside `ai.` and `payload.camera.`. The job streams as `Fleet(ConfigJob)` until it is
/// `applied`, `not_applied`, or `unknown`.
#[utoipa::path(post, path = "/vehicles/{sysid}/config/push", params(("sysid" = u8, Path)),
    request_body = PushRequest, responses((status = 202, body = ConfigJob)))]
async fn config_push(
    actor: Actor,
    State(configs): State<VehicleConfigs>,
    Path(sysid): Path<u8>,
    Json(request): Json<PushRequest>,
) -> Result<(StatusCode, Json<ConfigJob>), ConfigPushError> {
    let job = configs.push(&actor, vehicle(sysid)?, request).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Approves the previewed document for operators. 409 `approval_stale` when it changed since.
#[utoipa::path(post, path = "/vehicles/{sysid}/config/approve", params(("sysid" = u8, Path)),
    request_body = ApproveRequest, responses((status = 200, body = ApprovalView)))]
async fn config_approve(
    actor: Actor,
    State(configs): State<VehicleConfigs>,
    Path(sysid): Path<u8>,
    Json(request): Json<ApproveRequest>,
) -> Result<Json<ApprovalView>, ConfigPushError> {
    Ok(Json(
        configs.approve(&actor, vehicle(sysid)?, request).await?,
    ))
}

/// `/api/fleet/v1/runs`, `/runs/preview`, `/runs/{id}`, `/runs/{id}/stop`.
pub(crate) fn run_routes(runs: Runs) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(run_preview),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: asks each vehicle and changes nothing"),
                assistant: AssistantClass::Proposal,
            },
        )
        .route(
            simi_http::handler!(run_start),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(run_stop),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("audited with the run's sysids once the stop is accepted"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(run_get), READ)
        .route(simi_http::handler!(run_list), READ)
        .with_state(runs)
}

/// Lists the vehicles a run would change and why each other one is left out. The `plan_id`
/// starts the run within ten minutes.
#[utoipa::path(post, path = "/runs/preview", request_body = RunKind,
    responses((status = 200, body = RunPreview)))]
async fn run_preview(
    State(runs): State<Runs>,
    Json(kind): Json<RunKind>,
) -> Result<Json<RunPreview>, RunError> {
    Ok(Json(runs.preview(kind).await?))
}

/// Starts a previewed plan: one vehicle at a time, stopping at the first step that does not
/// succeed. 409 `plan_stale` when the included vehicles changed since the preview, `plan_expired`
/// past ten minutes, `run_in_progress` while another run is under way. Steps stream as
/// `Fleet(Run)`.
#[utoipa::path(post, path = "/runs", request_body = StartRun,
    responses((status = 202, body = Run)))]
async fn run_start(
    actor: Actor,
    State(runs): State<Runs>,
    Json(request): Json<StartRun>,
) -> Result<(StatusCode, Json<Run>), RunError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(runs.start(&actor, request).await?),
    ))
}

/// Stops the run before its next vehicle. The step under way finishes. 409 `run_finished` when
/// it already ended.
#[utoipa::path(post, path = "/runs/{id}/stop", params(("id" = String, Path)),
    responses((status = 202, body = Run)))]
async fn run_stop(
    actor: Actor,
    State(runs): State<Runs>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Run>), RunError> {
    Ok((StatusCode::ACCEPTED, Json(runs.stop(&actor, &id).await?)))
}

#[utoipa::path(get, path = "/runs/{id}", params(("id" = String, Path)),
    responses((status = 200, body = Run)))]
async fn run_get(State(runs): State<Runs>, Path(id): Path<String>) -> Result<Json<Run>, RunError> {
    Ok(Json(runs.run(&id).await?))
}

/// The newest runs, newest first.
#[utoipa::path(get, path = "/runs", responses((status = 200, body = RunList)))]
async fn run_list(State(runs): State<Runs>) -> Result<Json<RunList>, RunError> {
    Ok(Json(runs.list().await?))
}

pub(crate) fn signing_routes(signings: VehicleSignings) -> Routes {
    Routes::new()
        .route(simi_http::handler!(link_signing), READ)
        .with_state(signings)
}

/// The vehicle's MAVLink signing: its stage, key version, enforcement and what the links saw of
/// its frames. Never a key. Staging, enforcing, relaxing and rotating are runs
/// (`POST /runs/preview` with a `site_signing` or `vehicle_signing` kind). 404 `unknown_vehicle`
/// when the sysid is not registered, heard on no link, at no site, and has no signing record.
#[utoipa::path(get, path = "/vehicles/{sysid}/link-signing", params(("sysid" = u8, Path)),
    responses((status = 200, body = SigningView)))]
async fn link_signing(
    State(signings): State<VehicleSignings>,
    actor: Actor,
    Path(sysid): Path<u8>,
) -> Result<Json<SigningView>, RunError> {
    let sysid = Sysid::new(sysid).ok_or(RunError::InvalidSysid)?;
    Ok(Json(signings.view(&actor, sysid).await?))
}

pub fn work_profile_routes(profiles: WorkProfiles) -> Routes {
    Routes::new()
        .route(simi_http::handler!(list_work_profiles), READ)
        .route(simi_http::handler!(get_work_profile), READ)
        .route(simi_http::handler!(work_profile_revisions), READ)
        .route(
            simi_http::handler!(create_work_profile),
            admin("fleet.work_profile.create"),
        )
        .route(
            simi_http::handler!(update_work_profile),
            admin("fleet.work_profile.update"),
        )
        .route(
            simi_http::handler!(delete_work_profile),
            admin("fleet.work_profile.delete"),
        )
        .with_state(profiles)
}

fn work_profile_id(text: &str) -> Result<WorkProfileId, WorkProfileError> {
    WorkProfileId::parse(text).ok_or(WorkProfileError::WorkProfileNotFound)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct WorkProfileList {
    /// By name.
    pub profiles: Vec<WorkProfile>,
    pub can_edit: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct WorkProfileRevisions {
    /// Newest first.
    pub revisions: Vec<WorkProfileRevision>,
}

#[utoipa::path(get, path = "/work-profiles", responses((status = 200, body = WorkProfileList)))]
async fn list_work_profiles(
    actor: Actor,
    State(profiles): State<WorkProfiles>,
) -> Result<Json<WorkProfileList>, WorkProfileError> {
    Ok(Json(WorkProfileList {
        profiles: profiles.list().await?,
        can_edit: can_edit(&actor),
    }))
}

#[utoipa::path(get, path = "/work-profiles/{id}", params(("id" = String, Path)),
    responses((status = 200, body = WorkProfile)))]
async fn get_work_profile(
    State(profiles): State<WorkProfiles>,
    Path(id): Path<String>,
) -> Result<Json<WorkProfile>, WorkProfileError> {
    Ok(Json(profiles.get(&work_profile_id(&id)?).await?))
}

#[utoipa::path(get, path = "/work-profiles/{id}/revisions", params(("id" = String, Path)),
    responses((status = 200, body = WorkProfileRevisions)))]
async fn work_profile_revisions(
    State(profiles): State<WorkProfiles>,
    Path(id): Path<String>,
) -> Result<Json<WorkProfileRevisions>, WorkProfileError> {
    Ok(Json(WorkProfileRevisions {
        revisions: profiles.revisions(&work_profile_id(&id)?).await?,
    }))
}

#[utoipa::path(post, path = "/work-profiles", request_body = WorkProfileDraft,
    responses((status = 201, body = WorkProfile)))]
async fn create_work_profile(
    actor: Actor,
    State(profiles): State<WorkProfiles>,
    Json(draft): Json<WorkProfileDraft>,
) -> Result<(StatusCode, Json<WorkProfile>), WorkProfileError> {
    Ok((
        StatusCode::CREATED,
        Json(profiles.create(&actor, draft).await?),
    ))
}

/// Saves an edit. A changed body becomes a new revision; assigned vehicles get it with their
/// next apply.
#[utoipa::path(put, path = "/work-profiles/{id}", params(("id" = String, Path)),
    request_body = WorkProfileUpdate, responses((status = 200, body = WorkProfile)))]
async fn update_work_profile(
    actor: Actor,
    State(profiles): State<WorkProfiles>,
    Path(id): Path<String>,
    Json(update): Json<WorkProfileUpdate>,
) -> Result<Json<WorkProfile>, WorkProfileError> {
    Ok(Json(
        profiles
            .update(&actor, &work_profile_id(&id)?, update)
            .await?,
    ))
}

/// Deletes a profile no vehicle is assigned; otherwise 409 `work_profile_assigned`.
#[utoipa::path(delete, path = "/work-profiles/{id}", params(("id" = String, Path)),
    responses((status = 204)))]
async fn delete_work_profile(
    State(profiles): State<WorkProfiles>,
    Path(id): Path<String>,
) -> Result<StatusCode, WorkProfileError> {
    profiles.delete(&work_profile_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
