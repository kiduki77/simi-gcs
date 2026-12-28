//! `/api/fleet/v1/transfer/status`, and the rollout and job control routes: `/rollouts`,
//! `/rollouts/{id}` with its pause, resume and cancel, `/jobs/{id}` with its cancel, abandon and
//! activate.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::Blocker;
use serde::Deserialize;
use serde_json::json;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use simi_store::StoreError;
use utoipa::ToSchema;

use crate::engine::{AuditBy, ControlError, Engine, StartError};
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
        .route(
            simi_http::handler!(activate_job),
            admin(AssistantClass::Proposal),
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
    VehicleBusy {
        sysids: Vec<u8>,
    },
    InvalidWorkload,
    /// The guard refuses the switch for these vehicles now.
    MaintenanceBlocked {
        blockers: Vec<Blocker>,
    },
    JobWithdrawn,
    /// The job's kind has no prepared step to switch.
    ActivationUnsupported,
    JobNotStaged,
    /// The vehicle's current attempt succeeded, or a retry of it already runs.
    NothingToRetry,
    JobNotFinished,
    NotInRollout,
    /// The vehicle's cached active release is not the one the job expects.
    ActiveChanged,
    /// No cached report says which release is active.
    ActiveUnknown,
    /// A later AI deploy or rollback was sent to the vehicle.
    Superseded,
    /// The release row or its bundle file is gone.
    ReleaseMissing,
    ArtifactUnavailable {
        name: String,
    },
    RollbackUnsupported {
        kind: String,
    },
    NothingToRollBack,
    /// The vehicles a rollback would send back now differ from the preview's.
    PlanStale {
        added: Vec<u8>,
        removed: Vec<u8>,
    },
    InvalidRollbackRequest,
}

impl From<ControlError> for ControlFailure {
    fn from(error: ControlError) -> Self {
        ControlFailure::Control(error)
    }
}

impl From<StoreError> for ControlFailure {
    fn from(error: StoreError) -> Self {
        ControlError::from(error).into()
    }
}

impl From<StartError> for ControlFailure {
    fn from(error: StartError) -> Self {
        match error {
            StartError::VehicleBusy(busy) => ControlFailure::VehicleBusy {
                sysids: busy.iter().map(|sysid| sysid.get()).collect(),
            },
            error => {
                tracing::error!(?error, "rollout not started");
                ControlFailure::Control(ControlError::Storage)
            }
        }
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
            Self::MaintenanceBlocked { .. } => "maintenance_blocked",
            Self::JobWithdrawn => "job_withdrawn",
            Self::ActivationUnsupported => "activation_unsupported",
            Self::JobNotStaged => "job_not_staged",
            Self::NothingToRetry => "nothing_to_retry",
            Self::JobNotFinished => "job_not_finished",
            Self::NotInRollout => "not_in_rollout",
            Self::ActiveChanged => "active_changed",
            Self::ActiveUnknown => "active_unknown",
            Self::Superseded => "superseded",
            Self::ReleaseMissing => "release_missing",
            Self::ArtifactUnavailable { .. } => "artifact_unavailable",
            Self::RollbackUnsupported { .. } => "rollback_unsupported",
            Self::NothingToRollBack => "nothing_to_roll_back",
            Self::PlanStale { .. } => "plan_stale",
            Self::InvalidRollbackRequest => "invalid_rollback_request",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::Control(ControlError::UnknownRollout | ControlError::UnknownJob)
            | Self::UnknownVehicle
            | Self::NotInRollout => StatusCode::NOT_FOUND,
            Self::Control(
                ControlError::RolloutFinished
                | ControlError::RolloutCanceled
                | ControlError::JobFinished,
            )
            | Self::NotPaired
            | Self::VehicleBusy { .. }
            | Self::MaintenanceBlocked { .. }
            | Self::JobWithdrawn
            | Self::ActivationUnsupported
            | Self::JobNotStaged
            | Self::NothingToRetry
            | Self::JobNotFinished
            | Self::ActiveChanged
            | Self::ActiveUnknown
            | Self::Superseded
            | Self::ReleaseMissing
            | Self::ArtifactUnavailable { .. }
            | Self::RollbackUnsupported { .. }
            | Self::NothingToRollBack
            | Self::PlanStale { .. } => StatusCode::CONFLICT,
            Self::Control(ControlError::InvalidCursor)
            | Self::InvalidAbandonReason
            | Self::InvalidWorkload
            | Self::InvalidRollbackRequest => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Control(ControlError::Storage) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            Self::VehicleBusy { sysids } => json!({ "sysids": sysids }),
            Self::MaintenanceBlocked { blockers } => json!({
                "blockers": blockers
                    .iter()
                    .map(|blocker| json!({
                        "sysid": blocker.sysid.get(),
                        "reason": blocker.reason.as_str(),
                    }))
                    .collect::<Vec<_>>(),
            }),
            Self::ArtifactUnavailable { name } => json!({ "name": name }),
            Self::RollbackUnsupported { kind } => json!({ "kind": kind }),
            Self::PlanStale { added, removed } => json!({ "added": added, "removed": removed }),
            _ => return Params::new(),
        };
        match value {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_deploy_already_switched",
            "ai_deploy_job_finished",
            "ai_deploy_job_not_finished",
            "ai_deploy_not_in_rollout",
            "ai_deploy_not_paired",
            "ai_deploy_not_staged",
            "ai_deploy_nothing_to_retry",
            "ai_deploy_nothing_to_roll_back",
            "ai_deploy_retry_vehicle_unknown_vehicle",
            "ai_deploy_rollback_version_mismatch",
            "ai_deploy_rollout_canceled",
            "ai_deploy_rollout_not_paused",
            "ai_deploy_unknown_job",
            "ai_deploy_unknown_rollout",
            "ai_deploy_unknown_workload",
            "vehicle_software_run_finished",
            "vehicle_software_unknown_run",
            "ai_deployment_service_abandon_job_job_finished",
            "ai_deployment_service_activate_job_job_finished",
            "ai_deployment_service_activate_job_not_staged",
            "ai_deployment_service_cancel_job_already_switched",
            "ai_deployment_service_cancel_job_job_finished",
            "ai_deployment_service_get_job_unknown_job",
            "ai_deployment_service_get_rollout_unknown_rollout",
            "ai_deployment_service_resume_rollout_rollout_canceled",
            "ai_deployment_service_resume_rollout_rollout_not_paused",
            "ai_deployment_service_retry_vehicle_job_not_finished",
            "ai_deployment_service_retry_vehicle_not_in_rollout",
            "ai_deployment_service_retry_vehicle_not_paired",
            "ai_deployment_service_retry_vehicle_nothing_to_retry",
            "ai_deployment_service_retry_vehicle_rollout_canceled",
            "ai_deployment_service_rollback_rollout_nothing_to_roll_back",
            "ai_deployment_service_rollback_rollout_nothing_to_roll_back_2",
            "ai_deployment_service_rollback_rollout_nothing_to_roll_back_3",
            "ai_deployment_service_rollback_rollout_rollback_version_mismatch",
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

/// Asks the engine to switch one prepared job of a paused rollout at its next observe. Nothing
/// is sent here; the engine sends the switch once `ArmedGuard(AiActivate)` passes right then.
#[utoipa::path(post, path = "/jobs/{job_id}/activate", responses((status = 202, body = JobView),
    (status = 409, description = "`maintenance_blocked`; `params.blockers` lists the vehicle and why")))]
async fn activate_job(
    actor: Actor,
    State(engine): State<Engine>,
    Path(job_id): Path<String>,
) -> Result<(StatusCode, Json<JobView>), ApiError> {
    let by = audit_by(actor, &format!("/jobs/{job_id}/activate"));
    let id = JobId::from_db(job_id);
    let view = engine.activate_job_by(&id, by).await?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}
