//! `/api/fleet/v1/transfer/status`, and the rollout and job control routes: `/rollouts`,
//! `/rollouts/{id}` with its pause, resume and cancel, `/jobs/{id}` with its cancel and abandon.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use crate::engine::{AuditBy, ControlError, Engine};
use crate::model::{JobId, RolloutId};
use crate::transfer::{Transfer, TransferStatus};
use crate::views::{JobDetail, JobView, ListQuery, RolloutDetail, RolloutPage};

const PREFIX: &str = "/api/fleet/v1";
pub(crate) const AUDITED_IN_TRANSACTION: &str =
    "audited in the transaction that writes it, with the vehicles it names";
/// The abandon note's bounds, in characters once trimmed.
const NOTE_CHARS: std::ops::RangeInclusive<usize> = 1..=500;

pub fn routes(transfer: Transfer) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(transfer_status),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(transfer)
}

#[utoipa::path(get, path = "/transfer/status", responses((status = 200, body = TransferStatus)))]
async fn transfer_status(State(transfer): State<Transfer>) -> Json<TransferStatus> {
    Json(transfer.status())
}

pub fn control(engine: Engine) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let admin = |assistant| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
        assistant,
    };
    Routes::new()
        .route(simi_http::handler!(list_rollouts), read)
        .route(simi_http::handler!(get_rollout), read)
        .route(
            simi_http::handler!(pause_rollout),
            admin(AssistantClass::Proposal),
        )
        .route(
            simi_http::handler!(resume_rollout),
            admin(AssistantClass::Proposal),
        )
        .route(
            simi_http::handler!(cancel_rollout),
            admin(AssistantClass::Proposal),
        )
        .route(simi_http::handler!(get_job), read)
        .route(
            simi_http::handler!(cancel_job),
            admin(AssistantClass::Proposal),
        )
        .route(
            simi_http::handler!(abandon_job),
            admin(AssistantClass::Forbidden),
        )
        .with_state(engine)
}

/// Why a control route refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControlFailure {
    Control(ControlError),
    InvalidAbandonReason,
    UnknownVehicle,
    NotPaired,
    VehicleBusy { sysids: Vec<u8> },
    InvalidWorkload,
}

impl From<ControlError> for ControlFailure {
    fn from(error: ControlError) -> Self {
        ControlFailure::Control(error)
    }
}

impl DomainError for ControlFailure {
    fn code(&self) -> &'static str {
        match self {
            Self::Control(ControlError::UnknownRollout) => "unknown_rollout",
            Self::Control(ControlError::UnknownJob) => "unknown_job",
            Self::Control(ControlError::RolloutFinished) => "rollout_finished",
            Self::Control(ControlError::RolloutCanceled) => "rollout_canceled",
            Self::Control(ControlError::JobFinished) => "job_finished",
            Self::Control(ControlError::InvalidCursor) => "invalid_cursor",
            Self::Control(ControlError::Storage) => "deploy_storage_failed",
            Self::InvalidAbandonReason => "invalid_abandon_reason",
            Self::UnknownVehicle => "unknown_vehicle",
            Self::NotPaired => "not_paired",
            Self::VehicleBusy { .. } => "vehicle_busy",
            Self::InvalidWorkload => "invalid_workload",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::Control(ControlError::UnknownRollout | ControlError::UnknownJob)
            | Self::UnknownVehicle => StatusCode::NOT_FOUND,
            Self::Control(
                ControlError::RolloutFinished
                | ControlError::RolloutCanceled
                | ControlError::JobFinished,
            )
            | Self::NotPaired
            | Self::VehicleBusy { .. } => StatusCode::CONFLICT,
            Self::Control(ControlError::InvalidCursor)
            | Self::InvalidAbandonReason
            | Self::InvalidWorkload => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Control(ControlError::Storage) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        match self {
            Self::VehicleBusy { sysids } => {
                let mut params = Params::new();
                params.insert("sysids".to_owned(), serde_json::json!(sysids));
                params
            }
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_deploy_already_switched",
            "ai_deploy_job_finished",
            "ai_deploy_not_paired",
            "ai_deploy_rollout_canceled",
            "ai_deploy_rollout_not_paused",
            "ai_deploy_unknown_job",
            "ai_deploy_unknown_rollout",
            "ai_deploy_unknown_workload",
            "vehicle_software_run_finished",
            "vehicle_software_unknown_run",
            "ai_deployment_service_abandon_job_job_finished",
            "ai_deployment_service_cancel_job_already_switched",
            "ai_deployment_service_cancel_job_job_finished",
            "ai_deployment_service_get_job_unknown_job",
            "ai_deployment_service_get_rollout_unknown_rollout",
            "ai_deployment_service_resume_rollout_rollout_canceled",
            "ai_deployment_service_resume_rollout_rollout_not_paused",
            "postgres_ai_deployment_store_save_job_job_conflict",
        ]
    }
}

fn refused(error: ControlError) -> ApiError {
    ControlFailure::from(error).into()
}

pub(crate) fn audit_by(actor: Actor, path: &str) -> AuditBy {
    AuditBy {
        actor,
        target: format!("{PREFIX}{path}"),
    }
}

#[utoipa::path(get, path = "/rollouts", params(ListQuery),
    responses((status = 200, body = RolloutPage)))]
async fn list_rollouts(
    State(engine): State<Engine>,
    Query(query): Query<ListQuery>,
) -> Result<Json<RolloutPage>, ApiError> {
    engine.rollouts(query).await.map(Json).map_err(refused)
}

#[utoipa::path(get, path = "/rollouts/{rollout_id}", responses((status = 200, body = RolloutDetail)))]
async fn get_rollout(
    State(engine): State<Engine>,
    Path(rollout_id): Path<String>,
) -> Result<Json<RolloutDetail>, ApiError> {
    let id = RolloutId::from_db(rollout_id);
    engine.rollout_detail(&id).await.map(Json).map_err(refused)
}

#[utoipa::path(post, path = "/rollouts/{rollout_id}/pause", responses((status = 200, body = RolloutDetail)))]
async fn pause_rollout(
    actor: Actor,
    State(engine): State<Engine>,
    Path(rollout_id): Path<String>,
) -> Result<Json<RolloutDetail>, ApiError> {
    let by = audit_by(actor, &format!("/rollouts/{rollout_id}/pause"));
    let id = RolloutId::from_db(rollout_id);
    engine.pause_by(&id, by).await.map(Json).map_err(refused)
}

#[utoipa::path(post, path = "/rollouts/{rollout_id}/resume", responses((status = 200, body = RolloutDetail)))]
async fn resume_rollout(
    actor: Actor,
    State(engine): State<Engine>,
    Path(rollout_id): Path<String>,
) -> Result<Json<RolloutDetail>, ApiError> {
    let by = audit_by(actor, &format!("/rollouts/{rollout_id}/resume"));
    let id = RolloutId::from_db(rollout_id);
    engine.resume_by(&id, by).await.map(Json).map_err(refused)
}

#[utoipa::path(post, path = "/rollouts/{rollout_id}/cancel", responses((status = 200, body = RolloutDetail)))]
async fn cancel_rollout(
    actor: Actor,
    State(engine): State<Engine>,
    Path(rollout_id): Path<String>,
) -> Result<Json<RolloutDetail>, ApiError> {
    let by = audit_by(actor, &format!("/rollouts/{rollout_id}/cancel"));
    let id = RolloutId::from_db(rollout_id);
    engine.cancel_by(&id, by).await.map(Json).map_err(refused)
}

#[utoipa::path(get, path = "/jobs/{job_id}", responses((status = 200, body = JobDetail)))]
async fn get_job(
    State(engine): State<Engine>,
    Path(job_id): Path<String>,
) -> Result<Json<JobDetail>, ApiError> {
    let id = JobId::from_db(job_id);
    engine
        .job(&id)
        .await
        .map_err(refused)?
        .map(Json)
        .ok_or_else(|| refused(ControlError::UnknownJob))
}

#[utoipa::path(post, path = "/jobs/{job_id}/cancel", responses((status = 200, body = JobView)))]
async fn cancel_job(
    actor: Actor,
    State(engine): State<Engine>,
    Path(job_id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    let by = audit_by(actor, &format!("/jobs/{job_id}/cancel"));
    let id = JobId::from_db(job_id);
    engine
        .cancel_job_by(&id, Some(by))
        .await
        .map(Json)
        .map_err(refused)
}

/// Why an admin closes a job without waiting for its vehicle.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct AbandonRequest {
    /// 1 to 500 characters once trimmed.
    pub reason: String,
}

#[utoipa::path(post, path = "/jobs/{job_id}/abandon", request_body = AbandonRequest,
    responses((status = 200, body = JobView)))]
async fn abandon_job(
    actor: Actor,
    State(engine): State<Engine>,
    Path(job_id): Path<String>,
    Json(request): Json<AbandonRequest>,
) -> Result<Json<JobView>, ApiError> {
    let note = request.reason.trim();
    if !NOTE_CHARS.contains(&note.chars().count()) {
        return Err(ControlFailure::InvalidAbandonReason.into());
    }
    let by = audit_by(actor, &format!("/jobs/{job_id}/abandon"));
    let id = JobId::from_db(job_id);
    engine
        .abandon_job_by(&id, note, Some(by))
        .await
        .map(Json)
        .map_err(refused)
}
