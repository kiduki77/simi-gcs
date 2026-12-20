//! Rolling one vehicle back to its previous model (DEP-14): a one-job rollout of kind
//! `ai_rollback`. The rollback switches the running model, so it is sent only right after
//! `ArmedGuard(AiActivate)` passed, and never with a `policy`, so the agent never switches on
//! its own later.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::{GuardSite, Sysid};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec};
/// The wire type [`AiRollbackAgent`] carries, for the assembly that implements it.
pub use simi_wire::ai::RollbackRequest;
use simi_wire::ai::{AgentState, DeploySchema, RequestId, RollbackKind, Word};
use utoipa::ToSchema;

use super::ai_model::{
    AgentAccepted, AgentError, AgentStatus, AiDeployAgent, cancel_agent_job, done, refused, working,
};
use crate::engine::{AfterStart, Engine, StartError};
use crate::kind::{
    BoxFuture, CancelAnswer, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress,
};
use crate::model::{Job, NewRollout, RolloutPolicy, Strategy, Target, TransferTarget};
use crate::routes::{AUDITED_IN_TRANSACTION, ControlFailure, audit_by};
use crate::state::Finish;

/// The `kind` rollouts and jobs of this kind are stored with.
pub const KIND: &str = "ai_rollback";

const START: EventKind = EventKind::setting("fleet.rollback.start");

/// What an `ai_rollback` job carries. The releases are the vehicle's cached slots when the
/// rollback started, shown only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRollbackPayload {
    pub workload: String,
    pub from_release: Option<String>,
    pub to_release: Option<String>,
}

/// A vehicle's agent rollback route, by the vehicle's sysid.
pub trait AiRollbackAgent: Send + Sync + 'static {
    /// `POST /api/v1/ai/workloads/{workload}/rollback`.
    fn rollback(
        &self,
        sysid: Sysid,
        request: RollbackRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>>;
}

pub struct AiRollbackKind {
    rollback: Arc<dyn AiRollbackAgent>,
    agent: Arc<dyn AiDeployAgent>,
    poll_every: Duration,
}

impl AiRollbackKind {
    pub fn new(
        rollback: Arc<dyn AiRollbackAgent>,
        agent: Arc<dyn AiDeployAgent>,
        poll_every: Duration,
    ) -> AiRollbackKind {
        AiRollbackKind {
            rollback,
            agent,
            poll_every,
        }
    }
}

fn payload_of(job: &Job) -> Option<AiRollbackPayload> {
    serde_json::from_value(job.payload.clone()).ok()
}

/// What an agent rollback job's state means. Only `committed` succeeds, and nothing is ever
/// staged: the rollback itself is the switch.
fn progress(status: AgentStatus) -> Progress {
    let AgentStatus {
        state,
        reason,
        detail,
        ..
    } = status;
    match state {
        Word::Known(AgentState::Committed) => done(
            Finish::Succeeded,
            AgentState::Committed.as_str().to_owned(),
            None,
            detail,
        ),
        Word::Known(
            ended @ (AgentState::Failed | AgentState::Reverted | AgentState::RevertFailed),
        ) => done(Finish::Failed, ended.as_str().to_owned(), reason, detail),
        Word::Known(AgentState::Canceled) => done(
            Finish::Canceled,
            AgentState::Canceled.as_str().to_owned(),
            reason,
            detail,
        ),
        Word::Known(other) => working(other.as_str().to_owned(), false),
        Word::Unknown(word) => working(word, false),
    }
}

impl JobKindSpec for AiRollbackKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        Gate::Site(GuardSite::AiActivate)
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let job = send.job;
            let invalid = || DispatchError::Rejected {
                reason: "payload_invalid".to_owned(),
                detail: String::new(),
            };
            let payload = payload_of(job).ok_or_else(invalid)?;
            let request = RollbackRequest {
                schema: DeploySchema::V1,
                request_id: RequestId::try_from(job.id.request_id()).map_err(|_| invalid())?,
                kind: RollbackKind::ModelRollback,
                vehicle_id: job.sysid.get(),
                workload: payload.workload,
                policy: None,
            };
            match self.rollback.rollback(job.sysid, request).await {
                Ok(accepted) => Ok(progress(AgentStatus {
                    job_id: accepted.job_id,
                    state: accepted.state,
                    reason: None,
                    detail: String::new(),
                })),
                Err(AgentError::Unreachable) => Err(DispatchError::Unreachable),
                Err(AgentError::Refused { code, detail }) => Err(refused(code, detail)),
            }
        })
    }

    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async move {
            let Some(payload) = payload_of(job) else {
                return Ok(done(
                    Finish::Failed,
                    "payload_invalid".to_owned(),
                    Some("payload_invalid".to_owned()),
                    String::new(),
                ));
            };
            let jobs = self
                .agent
                .jobs(job.sysid, payload.workload)
                .await
                .map_err(|_| ObserveError::Unreachable)?;
            let request_id = job.id.request_id();
            let status = jobs
                .into_iter()
                .find(|status| status.request_id == request_id)
                .ok_or(ObserveError::NotFound)?;
            Ok(progress(status.into()))
        })
    }

    fn cancel<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, CancelAnswer> {
        Box::pin(async move {
            let Some(payload) = payload_of(job) else {
                return CancelAnswer::NotFound;
            };
            cancel_agent_job(self.agent.as_ref(), job, payload.workload).await
        })
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}

/// A registered vehicle as the rollback route reads it. No vehicle I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackVehicle {
    pub sysid: Sysid,
    pub transfer: TransferTarget,
    pub paired: bool,
    /// The workload's cached `active` and `previous` release digests.
    pub active: Option<String>,
    pub previous: Option<String>,
}

/// Registered vehicles and their cached capability reports.
pub trait RollbackVehicles: Send + Sync + 'static {
    /// `None` for a vehicle nobody registered.
    fn vehicle(&self, sysid: Sysid, workload: String) -> BoxFuture<'_, Option<RollbackVehicle>>;
}

/// `POST /vehicles/{sysid}/ai/rollback`.
#[derive(Clone)]
pub struct AiRollbacks {
    engine: Engine,
    vehicles: Arc<dyn RollbackVehicles>,
}

impl AiRollbacks {
    pub fn new(engine: Engine, vehicles: Arc<dyn RollbackVehicles>) -> AiRollbacks {
        AiRollbacks { engine, vehicles }
    }

    pub fn routes(&self) -> simi_http::Routes {
        simi_http::Routes::new()
            .route(
                simi_http::handler!(start_rollback),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
                    assistant: AssistantClass::Proposal,
                },
            )
            .with_state(self.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct AiRollbackRequest {
    /// The agent's workload key, such as `camera.detection`.
    pub workload: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AiRollbackStarted {
    pub rollout_id: String,
    pub job_id: String,
}

/// The agent's workload key grammar: `^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*){0,3}$`
/// (`dxsky_agent/ai_deploy/models.py`).
fn valid_workload(workload: &str) -> bool {
    let parts: Vec<&str> = workload.split('.').collect();
    parts.len() <= 4
        && parts.iter().all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|first| first.is_ascii_lowercase())
                && bytes
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

/// Starts a one-job rollout that rolls `sysid` back to its previous model. Nothing is sent
/// here; the engine sends it once `ArmedGuard(AiActivate)` passes.
#[utoipa::path(post, path = "/vehicles/{sysid}/ai/rollback", request_body = AiRollbackRequest,
    responses((status = 201, body = AiRollbackStarted)))]
async fn start_rollback(
    actor: Actor,
    State(rollbacks): State<AiRollbacks>,
    Path(sysid): Path<u8>,
    Json(request): Json<AiRollbackRequest>,
) -> Result<(StatusCode, Json<AiRollbackStarted>), ApiError> {
    if !valid_workload(&request.workload) {
        return Err(ControlFailure::InvalidWorkload.into());
    }
    let id = Sysid::new(sysid).ok_or(ControlFailure::UnknownVehicle)?;
    let vehicle = rollbacks
        .vehicles
        .vehicle(id, request.workload.clone())
        .await
        .ok_or(ControlFailure::UnknownVehicle)?;
    if !vehicle.paired {
        return Err(ControlFailure::NotPaired.into());
    }
    let payload = AiRollbackPayload {
        workload: request.workload,
        from_release: vehicle.active,
        to_release: vehicle.previous,
    };
    let by = audit_by(actor.clone(), &format!("/vehicles/{sysid}/ai/rollback"));
    let audit: AfterStart = Box::new(move |tx, rollout, _| {
        let params = json!({ "rollout_id": rollout.as_str(), "sysid": sysid });
        simi_http::record_audit(tx, &by.actor, START, &by.target, &params)?;
        Ok(())
    });
    let one = NonZeroU32::new(1).expect("1 is not zero");
    let started = rollbacks
        .engine
        .start_with(
            NewRollout {
                kind: KIND.to_owned(),
                policy: RolloutPolicy {
                    strategy: Strategy::AllAtOnce,
                    max_concurrent: one,
                    max_failures: 0,
                    scheduled_at: None,
                },
                targets: vec![Target {
                    sysid: id,
                    transfer: vehicle.transfer,
                    payload: serde_json::to_value(payload).expect("a payload serializes"),
                    artifacts: Vec::new(),
                }],
                created_by: actor_name(&actor),
            },
            Some(audit),
        )
        .await;
    let rollout = match started {
        Ok(rollout) => rollout,
        Err(StartError::VehicleBusy(busy)) => {
            return Err(ControlFailure::VehicleBusy {
                sysids: busy.iter().map(|sysid| sysid.get()).collect(),
            }
            .into());
        }
        Err(error) => {
            tracing::error!(?error, "rollback not started");
            return Err(ControlFailure::Control(crate::ControlError::Storage).into());
        }
    };
    let job = rollbacks
        .engine
        .rollout(&rollout)
        .await
        .ok()
        .flatten()
        .and_then(|view| view.jobs.into_iter().next())
        .ok_or(ControlFailure::Control(crate::ControlError::Storage))?;
    Ok((
        StatusCode::CREATED,
        Json(AiRollbackStarted {
            rollout_id: rollout.as_str().to_owned(),
            job_id: job.id.as_str().to_owned(),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::valid_workload;

    #[test]
    fn workload_keys_follow_the_agent_grammar() {
        for good in ["camera", "camera.detection", "a.b.c.d", "cam_1.det_2"] {
            assert!(valid_workload(good), "{good}");
        }
        for bad in [
            "",
            "Camera",
            "1cam",
            "camera.",
            ".camera",
            "a.b.c.d.e",
            "cam-1",
            "cam era",
        ] {
            assert!(!valid_workload(bad), "{bad}");
        }
    }
}
