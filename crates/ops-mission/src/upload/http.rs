//! `POST /vehicles/{sysid}/mission`, `DELETE /vehicles/{sysid}/mission`,
//! `POST /vehicles/{sysid}/mission/verify`, `POST /vehicles/{sysid}/mission/resume` and
//! `GET /vehicles/{sysid}/mission/uploads` under `/api/ops/v1`.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::{AltitudeLimit, ArmedGuard, Permit, Sysid};
use serde::Deserialize;
use serde_json::Value;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, HttpError, Role, RouteSpec, Routes};
use simi_store::Store;
use utoipa::{IntoParams, ToSchema};

use super::resume::{MissionResumed, ResumeRequest, resume};
use super::verify::{MissionVerification, VerifyError, verify};
use super::{
    MissionUploadRecord, UploadError, UploadGate, UploadOrder, UploadSlots, UploadVehicle, clear,
    list, upload,
};
use crate::http::FenceSource;
use crate::library::{Library, LibraryError, MissionKey};
use crate::safety::{
    AckWarning, ConfirmLinkLoss, LinkLossChoice, PassCache, SafetyVehicle, VehicleTurns,
    require_link_loss,
};
use crate::terrain::Terrain;
use crate::vworld::SpatialHost;
use crate::vworld::store::SpatialStore;

/// What the routes need. Cheap to clone.
#[derive(Clone)]
pub struct UploadApi {
    pub vehicle: Arc<dyn UploadVehicle>,
    pub gate: Arc<dyn UploadGate>,
    pub safety: Arc<dyn SafetyVehicle>,
    pub turns: VehicleTurns,
    pub guard: ArmedGuard,
    pub store: Store,
    pub cache: PassCache,
    pub library: Library,
    pub fences: Arc<dyn FenceSource>,
    pub terrain: Terrain,
    pub spatial: SpatialStore,
    /// `map.airspace.max_age_days`.
    pub spatial_host: Arc<dyn SpatialHost>,
    pub limit: Arc<dyn AltitudeLimit>,
}

#[derive(Clone)]
struct Uploads {
    api: UploadApi,
    slots: UploadSlots,
}

pub fn routes(api: UploadApi) -> Routes {
    let upload = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("the upload writes its own rows with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let verify = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("audited in the transaction that writes last_verify"),
        assistant: AssistantClass::Forbidden,
    };
    let clear = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("the clear writes its own row with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let resume = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("the resume writes its own row with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let list = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(upload_vehicle_mission), upload)
        .route(simi_http::handler!(verify_vehicle_mission), verify)
        .route(simi_http::handler!(clear_vehicle_mission), clear)
        .route(simi_http::handler!(resume_vehicle_mission), resume)
        .route(simi_http::handler!(list_vehicle_uploads), list)
        .with_state(Uploads {
            api,
            slots: UploadSlots::default(),
        })
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadRequest {
    pub library_key: String,
    pub revision: u32,
    /// The lane to upload. Required when the plan has lanes, absent when it has none.
    #[serde(default)]
    pub lane_id: Option<String>,
    /// The approval number that lets the path cross a blocking airspace zone.
    #[serde(default)]
    pub airspace_permit: Option<UploadPermit>,
    /// The operator acknowledges that the airspace could not be checked.
    #[serde(default)]
    pub airspace_unverified_ack: bool,
    /// The approval number that lets the mission fly above the altitude limit.
    #[serde(default)]
    pub altitude_permit: Option<UploadPermit>,
    /// Missing or `null` is 422 `link_loss_required`.
    #[serde(default)]
    #[schema(required = true)]
    pub link_loss: Option<LinkLossChoice>,
    #[serde(default)]
    pub confirm_link_loss: Option<ConfirmLinkLoss>,
    /// The safety warnings the operator acknowledged.
    #[serde(default)]
    pub ack_warnings: Vec<AckWarning>,
    /// The operator acknowledges that the newest rehearsal of this revision, lane and vehicle
    /// failed. Ignored unless it did.
    #[serde(default)]
    pub rehearsal_failed_ack: bool,
}

/// An approval number, as a command's `altitude_permit` takes it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadPermit {
    /// 1 to 64 characters after trimming, no control or format characters.
    pub number: String,
    /// At most 500 characters after trimming. Blank is none.
    #[serde(default)]
    pub note: Option<String>,
}

/// `field` names the request's permit: `airspace_permit` or `altitude_permit`.
fn permit(field: &'static str, given: Option<UploadPermit>) -> Result<Option<Permit>, UploadError> {
    let Some(given) = given else {
        return Ok(None);
    };
    Permit::new(&given.number, given.note.as_deref())
        .map(Some)
        .map_err(|error| UploadError::InvalidPermit {
            field: match (field, error.field) {
                ("airspace_permit", "number") => "airspace_permit.number",
                ("airspace_permit", _) => "airspace_permit.note",
                (_, "number") => "altitude_permit.number",
                _ => "altitude_permit.note",
            },
            reason: error.reason,
        })
}

/// Uploads one lane of a saved plan revision to the vehicle once every check of spec appendix C
/// passed and the safety values were pushed and read back. The upload runs to its end even when
/// the caller goes away.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission",
    params(("sysid" = u8, Path)), request_body = UploadRequest,
    responses((status = 200, body = MissionUploadRecord)))]
async fn upload_vehicle_mission(
    actor: Actor,
    State(uploads): State<Uploads>,
    Path(sysid): Path<u8>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body: UploadRequest = serde_json::from_slice(&body)
        .map_err(|_| ApiError::from(HttpError::Status(StatusCode::BAD_REQUEST)))?;
    let choice = require_link_loss(body.link_loss, body.confirm_link_loss)?;
    let airspace_permit = permit("airspace_permit", body.airspace_permit)?;
    let altitude_permit = permit("altitude_permit", body.altitude_permit)?;
    let sysid = Sysid::new(sysid).ok_or(UploadError::UnknownVehicle)?;
    let key = MissionKey::parse(&body.library_key).ok_or(LibraryError::UnknownMission)?;
    let slot = uploads.slots.take(sysid).ok_or(UploadError::Busy)?;
    let order = UploadOrder {
        sysid,
        actor,
        key,
        revision: body.revision,
        lane_id: body.lane_id,
        airspace_permit,
        airspace_unverified_ack: body.airspace_unverified_ack,
        altitude_permit,
        choice,
        acks: body.ack_warnings,
        rehearsal_failed_ack: body.rehearsal_failed_ack,
    };
    let work = async move {
        let record = upload(&uploads.api, order).await;
        drop(slot);
        record
    };
    match tokio::spawn(work).await {
        Ok(record) => Ok(Json(record?)),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Reads the vehicle's mission and compares it with the newest upload it may hold. Holds the
/// vehicle's upload slot, so an upload and a verify of one vehicle never overlap. The verify runs
/// to its end even when the caller goes away.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/verify",
    params(("sysid" = u8, Path)),
    responses((status = 200, body = MissionVerification)))]
async fn verify_vehicle_mission(
    actor: Actor,
    State(uploads): State<Uploads>,
    Path(sysid): Path<u8>,
) -> Result<Json<MissionVerification>, ApiError> {
    let sysid = Sysid::new(sysid).ok_or(VerifyError::UnknownVehicle)?;
    let slot = uploads.slots.take(sysid).ok_or(VerifyError::Busy)?;
    let work = async move {
        let verified = verify(&uploads.api, sysid, actor).await;
        drop(slot);
        verified
    };
    match tokio::spawn(work).await {
        Ok(verified) => Ok(Json(verified?)),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Clears the mission on a vehicle on the ground. Onboard fences and rally points stay. The
/// clear runs to its end even when the caller goes away.
#[utoipa::path(delete, path = "/vehicles/{sysid}/mission",
    params(("sysid" = u8, Path)),
    responses((status = 204)))]
async fn clear_vehicle_mission(
    actor: Actor,
    State(uploads): State<Uploads>,
    Path(sysid): Path<u8>,
) -> Result<StatusCode, ApiError> {
    let sysid = Sysid::new(sysid).ok_or(UploadError::UnknownVehicle)?;
    let slot = uploads.slots.take(sysid).ok_or(UploadError::Busy)?;
    let work = async move {
        let cleared = clear(&uploads.api, sysid, &actor).await;
        drop(slot);
        cleared
    };
    match tokio::spawn(work).await {
        Ok(cleared) => Ok(cleared.map(|()| StatusCode::NO_CONTENT)?),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Resumes the PX4 mission the vehicle holds from the item the server judges, once the vehicle
/// landed and disarmed (MIS-26). Holds the vehicle's upload slot to the end; the resume runs to
/// its end even when the caller goes away.
#[utoipa::path(post, path = "/vehicles/{sysid}/mission/resume",
    params(("sysid" = u8, Path)), request_body = ResumeRequest,
    responses((status = 200, body = MissionResumed)))]
async fn resume_vehicle_mission(
    actor: Actor,
    State(uploads): State<Uploads>,
    Path(sysid): Path<u8>,
    body: Bytes,
) -> Result<Json<MissionResumed>, ApiError> {
    let body: ResumeRequest = serde_json::from_slice(&body)
        .map_err(|_| ApiError::from(HttpError::Status(StatusCode::BAD_REQUEST)))?;
    let sysid = Sysid::new(sysid).ok_or(UploadError::UnknownVehicle)?;
    let slot = uploads.slots.take(sysid).ok_or(UploadError::Busy)?;
    let work = async move {
        let resumed = resume(&uploads.api, sysid, actor, body).await;
        drop(slot);
        resumed
    };
    match tokio::spawn(work).await {
        Ok(resumed) => Ok(Json(resumed?)),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct UploadsQuery {
    /// 1 to 20. Default 5.
    limit: Option<u32>,
}

/// The vehicle's uploads, newest first, with the wire items each sent.
#[utoipa::path(get, path = "/vehicles/{sysid}/mission/uploads",
    params(("sysid" = u8, Path), UploadsQuery),
    responses((status = 200, body = Vec<MissionUploadRecord>)))]
async fn list_vehicle_uploads(
    State(uploads): State<Uploads>,
    Path(sysid): Path<u8>,
    Query(query): Query<UploadsQuery>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let Some(sysid) = Sysid::new(sysid) else {
        return Ok(Json(Vec::new()));
    };
    let limit = query.limit.unwrap_or(5).clamp(1, 20);
    let records = list(&uploads.api.store, sysid, limit)
        .await
        .map_err(|_| UploadError::Storage)?;
    Ok(Json(records))
}
