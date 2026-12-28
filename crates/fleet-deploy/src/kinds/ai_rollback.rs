//! Rolling one vehicle back to its previous model (DEP-14): a one-job rollout of kind
//! `ai_rollback`. The rollback switches the running model, so it is sent only right after
//! `ArmedGuard(AiActivate)` passed, and never with a `policy`, so the agent never switches on
//! its own later.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::{ArmedGuard, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec};
use simi_store::StoreError;
use simi_store::rusqlite::Connection;
/// The wire type [`AiRollbackAgent`] carries, for the assembly that implements it.
pub use simi_wire::ai::RollbackRequest;
use simi_wire::ai::{AgentState, DeploySchema, RequestId, RollbackKind, Word};
use utoipa::ToSchema;

use super::ai_model::{
    self, AgentAccepted, AgentError, AgentStatus, AiDeployAgent, AiModelPayload, AiRolloutJob,
    AiRolloutWaitReason, cancel_agent_job, done, refused, working,
};
use super::software::{self, SoftwareUpdates};
use crate::engine::{Engine, RetryCheck, WithStart, cancel_in, retry_target};
use crate::kind::{
    BoxFuture, CancelAnswer, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress,
};
use crate::model::{
    Job, JobState, NewRollout, RolloutId, RolloutPolicy, Strategy, Target, TransferTarget,
};
use crate::routes::{AUDITED_IN_TRANSACTION, ControlFailure, audit_by};
use crate::state::Finish;
use crate::views::JobView;
use crate::{ControlError, store, waves};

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

/// `POST /vehicles/{sysid}/ai/rollback`, a whole AI rollout's rollback with its preview, and the
/// retry of one vehicle inside its rollout.
#[derive(Clone)]
pub struct AiRollbacks {
    engine: Engine,
    vehicles: Arc<dyn RollbackVehicles>,
    /// Asked up front for a rollout rollback's targets; the engine asks again before each send.
    guard: ArmedGuard,
    /// Retries a `software` job under the library lock.
    software: Option<SoftwareUpdates>,
}

impl AiRollbacks {
    pub fn new(
        engine: Engine,
        vehicles: Arc<dyn RollbackVehicles>,
        guard: ArmedGuard,
    ) -> AiRollbacks {
        AiRollbacks {
            engine,
            vehicles,
            guard,
            software: None,
        }
    }

    /// A retry of a `software` job checks and inserts under `software`'s library lock.
    pub fn with_software(mut self, software: SoftwareUpdates) -> AiRollbacks {
        self.software = Some(software);
        self
    }

    pub fn routes(&self) -> simi_http::Routes {
        let admin = |assistant| RouteSpec {
            auth: Auth::Session(Role::Admin),
            audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
            assistant,
        };
        simi_http::Routes::new()
            .route(
                simi_http::handler!(start_rollback),
                admin(AssistantClass::Proposal),
            )
            .route(
                simi_http::handler!(rollback_preview),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited("read only"),
                    assistant: AssistantClass::Read,
                },
            )
            .route(
                simi_http::handler!(rollout_rollback),
                admin(AssistantClass::Proposal),
            )
            .route(
                simi_http::handler!(retry_vehicle),
                admin(AssistantClass::Proposal),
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
    let audit: WithStart<ControlFailure> = Box::new(move |tx, rollout, _| {
        let params = json!({ "rollout_id": rollout.as_str(), "sysid": sysid });
        simi_http::record_audit(tx, &by.actor, START, &by.target, &params)
            .map_err(StoreError::from)?;
        Ok(())
    });
    let one = NonZeroU32::new(1).expect("1 is not zero");
    let rollout = rollbacks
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
        .await?;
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

/// Where a vehicle of an `ai_model` rollout stands for a rollback of the whole rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RollbackGroup {
    Rollbackable,
    Excluded,
    InProgress,
    NotSucceeded,
}

/// One vehicle of the rollout and whether a rollback would send it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RollbackCandidate {
    pub sysid: u8,
    pub group: RollbackGroup,
    /// Why an `excluded` vehicle is left out: `not_paired`, `active_unknown`, `active_changed`,
    /// `no_previous`, `superseded` or `deploy_in_progress`.
    pub reason: Option<String>,
    /// Why a `rollbackable` vehicle would wait at its send now.
    pub wait: Option<AiRolloutWaitReason>,
    pub from_release: Option<String>,
    pub to_release: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RolloutRollbackPreview {
    pub rollout_id: String,
    pub workload: String,
    pub release_digest: String,
    /// In target order, one per vehicle's current attempt.
    pub vehicles: Vec<RollbackCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
pub struct RolloutRollbackRequest {
    /// The preview's `rollbackable` sysids, 1 to 255 of them.
    pub expected: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RolloutRollbackStarted {
    pub rollout_id: String,
    pub jobs: Vec<AiRolloutJob>,
    /// The origin's vehicles whose open jobs were withdrawn.
    pub withdrawn: Vec<u8>,
}

/// The kinds whose jobs change which model a vehicle runs.
const AI_KINDS: [&str; 2] = [ai_model::KIND, KIND];

/// What a rollout rollback's job carries: the one-vehicle payload and the rollout it undoes.
#[derive(Serialize)]
struct RolloutRollbackPayload {
    #[serde(flatten)]
    payload: AiRollbackPayload,
    origin_rollout_id: String,
}

/// An `ai_model` rollout a rollback would undo, with each vehicle's cached report as read once.
struct Origin {
    id: RolloutId,
    max_concurrent: NonZeroU32,
    workload: String,
    release_digest: String,
    vehicles: HashMap<Sysid, RollbackVehicle>,
}

/// One vehicle's current attempt in the origin, and where it stands for a rollback.
struct Judged {
    job: Job,
    vehicle: Option<RollbackVehicle>,
    group: RollbackGroup,
    reason: Option<&'static str>,
}

/// Where `job`, a vehicle's current attempt in the origin, stands. A vehicle is rolled back only
/// from the release this rollout installed, while this rollout's job is the vehicle's newest AI
/// job and nothing else runs on it, so no path rolls a vehicle back twice.
fn judge(
    conn: &Connection,
    job: &Job,
    vehicle: Option<&RollbackVehicle>,
    release: &str,
) -> Result<(RollbackGroup, Option<&'static str>), StoreError> {
    let excluded = |reason| Ok((RollbackGroup::Excluded, Some(reason)));
    if !job.state.is_terminal() {
        return Ok((RollbackGroup::InProgress, None));
    }
    if job.state != JobState::Succeeded {
        return Ok((RollbackGroup::NotSucceeded, None));
    }
    let Some(vehicle) = vehicle.filter(|vehicle| vehicle.paired) else {
        return excluded("not_paired");
    };
    match vehicle.active.as_deref() {
        None => return excluded("active_unknown"),
        Some(active) if active != release => return excluded("active_changed"),
        Some(_) => {}
    }
    if vehicle.previous.is_none() {
        return excluded("no_previous");
    }
    if store::newer_job(conn, &job.id, job.sysid, &AI_KINDS)? {
        return excluded("superseded");
    }
    if !store::busy(conn, &[job.sysid])?.is_empty() {
        return excluded("deploy_in_progress");
    }
    Ok((RollbackGroup::Rollbackable, None))
}

/// Every current attempt of the origin as the store has it on `conn`, in target order.
fn judged(conn: &Connection, origin: &Origin) -> Result<Vec<Judged>, StoreError> {
    let (_, jobs) = store::rollout(conn, &origin.id)?
        .ok_or_else(|| StoreError::from(simi_store::rusqlite::Error::QueryReturnedNoRows))?;
    waves::current(&jobs)
        .into_iter()
        .map(|job| {
            let vehicle = origin.vehicles.get(&job.sysid);
            let (group, reason) = judge(conn, job, vehicle, &origin.release_digest)?;
            Ok(Judged {
                job: job.clone(),
                vehicle: vehicle.cloned(),
                group,
                reason,
            })
        })
        .collect()
}

fn rollbackable(judged: &[Judged]) -> Vec<u8> {
    judged
        .iter()
        .filter(|judged| judged.group == RollbackGroup::Rollbackable)
        .map(|judged| judged.job.sysid.get())
        .collect()
}

/// `PlanStale` unless `now` holds exactly the sysids in `expected`.
fn unchanged(expected: &BTreeSet<u8>, now: &[u8]) -> Result<(), ControlFailure> {
    let now: BTreeSet<u8> = now.iter().copied().collect();
    let added: Vec<u8> = now.difference(expected).copied().collect();
    let removed: Vec<u8> = expected.difference(&now).copied().collect();
    if added.is_empty() && removed.is_empty() {
        Ok(())
    } else {
        Err(ControlFailure::PlanStale { added, removed })
    }
}

fn storage() -> ControlFailure {
    ControlFailure::Control(ControlError::Storage)
}

impl AiRollbacks {
    async fn origin(&self, rollout_id: String) -> Result<Origin, ControlFailure> {
        let id = RolloutId::from_db(rollout_id);
        let view = self
            .engine
            .rollout(&id)
            .await
            .map_err(|_| storage())?
            .ok_or(ControlError::UnknownRollout)?;
        if view.rollout.kind != ai_model::KIND {
            return Err(ControlFailure::RollbackUnsupported {
                kind: view.rollout.kind,
            });
        }
        let payload: AiModelPayload = view
            .jobs
            .first()
            .and_then(|job| serde_json::from_value(job.payload.clone()).ok())
            .ok_or_else(storage)?;
        let mut vehicles = HashMap::new();
        for job in waves::current(&view.jobs) {
            let workload = payload.workload.clone();
            if let Some(vehicle) = self.vehicles.vehicle(job.sysid, workload).await {
                vehicles.insert(job.sysid, vehicle);
            }
        }
        Ok(Origin {
            id,
            max_concurrent: view.rollout.policy.max_concurrent,
            workload: payload.workload,
            release_digest: payload.release_digest,
            vehicles,
        })
    }

    async fn judged(&self, origin: &Arc<Origin>) -> Result<Vec<Judged>, ControlFailure> {
        let origin = Arc::clone(origin);
        Ok(self
            .engine
            .store()
            .read(move |conn| judged(conn, &origin))
            .await?)
    }

    /// Why the guard would hold a rollback of `sysid` at its send now.
    fn wait(&self, sysid: Sysid) -> Option<AiRolloutWaitReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.guard.check(GuardSite::AiActivate, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => {
                blockers.first().map(|blocker| blocker.reason.into())
            }
        }
    }
}

/// Which vehicles a rollback of the whole `ai_model` rollout would send back to their previous
/// model, and why the others would not.
#[utoipa::path(get, path = "/rollouts/{rollout_id}/rollback-preview",
    responses((status = 200, body = RolloutRollbackPreview)))]
async fn rollback_preview(
    State(rollbacks): State<AiRollbacks>,
    Path(rollout_id): Path<String>,
) -> Result<Json<RolloutRollbackPreview>, ApiError> {
    let origin = Arc::new(rollbacks.origin(rollout_id).await?);
    let vehicles = rollbacks
        .judged(&origin)
        .await?
        .into_iter()
        .map(|judged| {
            let sysid = judged.job.sysid;
            let rollbackable = judged.group == RollbackGroup::Rollbackable;
            RollbackCandidate {
                sysid: sysid.get(),
                group: judged.group,
                reason: judged.reason.map(str::to_owned),
                wait: rollbackable.then(|| rollbacks.wait(sysid)).flatten(),
                from_release: judged.vehicle.as_ref().and_then(|v| v.active.clone()),
                to_release: judged.vehicle.and_then(|v| v.previous),
            }
        })
        .collect();
    Ok(Json(RolloutRollbackPreview {
        rollout_id: origin.id.as_str().to_owned(),
        workload: origin.workload.clone(),
        release_digest: origin.release_digest.clone(),
        vehicles,
    }))
}

/// Starts one `ai_rollback` rollout for the preview's `rollbackable` vehicles and cancels the
/// origin. Nothing is sent here.
#[utoipa::path(post, path = "/rollouts/{rollout_id}/rollback", request_body = RolloutRollbackRequest,
    responses((status = 201, body = RolloutRollbackStarted),
        (status = 409, description = "`plan_stale` with `params.added` and `params.removed`, or `maintenance_blocked` with `params.blockers`")))]
async fn rollout_rollback(
    actor: Actor,
    State(rollbacks): State<AiRollbacks>,
    Path(rollout_id): Path<String>,
    Json(request): Json<RolloutRollbackRequest>,
) -> Result<(StatusCode, Json<RolloutRollbackStarted>), ApiError> {
    let expected: BTreeSet<u8> = request.expected.iter().copied().collect();
    if expected.is_empty() || expected.len() != request.expected.len() || expected.contains(&0) {
        return Err(ControlFailure::InvalidRollbackRequest.into());
    }
    let by = audit_by(actor.clone(), &format!("/rollouts/{rollout_id}/rollback"));
    let origin = Arc::new(rollbacks.origin(rollout_id).await?);
    let candidates = rollbacks.judged(&origin).await?;
    let sysids = rollbackable(&candidates);
    if sysids.is_empty() {
        return Err(ControlFailure::NothingToRollBack.into());
    }
    unchanged(&expected, &sysids)?;
    let scope = GuardScope::Vehicles(
        SysidSet::new(sysids.iter().filter_map(|&id| Sysid::new(id))).ok_or_else(storage)?,
    );
    if let GuardDecision::Blocked(blockers) = rollbacks.guard.check(GuardSite::AiActivate, &scope) {
        return Err(ControlFailure::MaintenanceBlocked { blockers }.into());
    }
    let targets: Vec<Target> = candidates
        .iter()
        .filter(|judged| judged.group == RollbackGroup::Rollbackable)
        .filter_map(|judged| {
            let vehicle = judged.vehicle.as_ref()?;
            let payload = RolloutRollbackPayload {
                payload: AiRollbackPayload {
                    workload: origin.workload.clone(),
                    from_release: vehicle.active.clone(),
                    to_release: vehicle.previous.clone(),
                },
                origin_rollout_id: origin.id.as_str().to_owned(),
            };
            Some(Target {
                sysid: vehicle.sysid,
                transfer: vehicle.transfer,
                payload: serde_json::to_value(payload).expect("a payload serializes"),
                artifacts: Vec::new(),
            })
        })
        .collect();
    let withdrawn = Arc::new(Mutex::new(Vec::new()));
    let now = rollbacks.engine.now_ms();
    let check: WithStart<ControlFailure> = {
        let (origin, withdrawn) = (Arc::clone(&origin), Arc::clone(&withdrawn));
        Box::new(move |tx, rollout, jobs| {
            unchanged(&expected, &rollbackable(&judged(tx, &origin)?))?;
            let (_, origin_jobs) = store::rollout(tx, &origin.id)?.ok_or_else(storage)?;
            let canceled = cancel_in(tx, &origin.id, &origin_jobs, now)?;
            let sysids: Vec<u8> = jobs.iter().map(|job| job.sysid.get()).collect();
            let params = json!({
                "rollout_id": rollout.as_str(),
                "origin_rollout_id": origin.id.as_str(),
                "sysids": sysids,
                "withdrawn_sysids": canceled,
            });
            simi_http::record_audit(tx, &by.actor, START, &by.target, &params)
                .map_err(StoreError::from)?;
            *withdrawn.lock().expect("withdrawn lock") = canceled;
            Ok(())
        })
    };
    let policy = RolloutPolicy {
        strategy: Strategy::AllAtOnce,
        max_concurrent: origin.max_concurrent,
        max_failures: u32::try_from(targets.len()).unwrap_or(u32::MAX),
        scheduled_at: None,
    };
    let new = NewRollout {
        kind: KIND.to_owned(),
        policy,
        targets,
        created_by: actor_name(&actor),
    };
    let id = rollbacks.engine.start_with(new, Some(check)).await?;
    let view = rollbacks
        .engine
        .rollout(&id)
        .await
        .map_err(|_| storage())?
        .ok_or_else(storage)?;
    let jobs = view
        .jobs
        .iter()
        .map(|job| AiRolloutJob {
            job_id: job.id.as_str().to_owned(),
            sysid: job.sysid.get(),
            wave: job.wave,
        })
        .collect();
    let withdrawn = std::mem::take(&mut *withdrawn.lock().expect("withdrawn lock"));
    Ok((
        StatusCode::CREATED,
        Json(RolloutRollbackStarted {
            rollout_id: id.as_str().to_owned(),
            jobs,
            withdrawn,
        }),
    ))
}

/// Refuses a retry that would install over, or roll back past, a later AI job of the vehicle.
fn superseded() -> RetryCheck {
    Box::new(|tx, job| {
        if store::newer_job(tx, &job.id, job.sysid, &AI_KINDS)? {
            return Err(ControlFailure::Superseded);
        }
        Ok(())
    })
}

fn no_check() -> RetryCheck {
    Box::new(|_, _| Ok(()))
}

/// A rollback is sent again only while the vehicle's cached report still runs the release it
/// rolls back from. Otherwise the first send may have rolled it back already, and the agent
/// would go back once more.
fn still_on_from_release(job: &Job, vehicle: &RollbackVehicle) -> Result<(), ControlFailure> {
    let from = payload_of(job).and_then(|payload| payload.from_release);
    match vehicle.active.as_deref() {
        None => Err(ControlFailure::ActiveUnknown),
        Some(active) if from.as_deref() != Some(active) => Err(ControlFailure::ActiveChanged),
        Some(_) => Ok(()),
    }
}

/// Sends one vehicle's ended job again inside its rollout, as a new job with a new request id.
#[utoipa::path(post, path = "/rollouts/{rollout_id}/vehicles/{sysid}/retry",
    params(("rollout_id" = String, Path), ("sysid" = u8, Path, minimum = 1, maximum = 255)),
    responses((status = 201, body = JobView)))]
async fn retry_vehicle(
    actor: Actor,
    State(rollbacks): State<AiRollbacks>,
    Path((rollout_id, sysid)): Path<(String, u8)>,
) -> Result<(StatusCode, Json<JobView>), ApiError> {
    let by = audit_by(
        actor,
        &format!("/rollouts/{rollout_id}/vehicles/{sysid}/retry"),
    );
    let sysid = Sysid::new(sysid).ok_or(ControlFailure::UnknownVehicle)?;
    let id = RolloutId::from_db(rollout_id);
    let view = rollbacks
        .engine
        .rollout(&id)
        .await
        .map_err(|_| storage())?
        .ok_or(ControlFailure::Control(ControlError::UnknownRollout))?;
    let of = retry_target(&view.rollout, &view.jobs, sysid)?.clone();
    let workload = of
        .payload
        .get("workload")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let vehicle = rollbacks
        .vehicles
        .vehicle(sysid, workload)
        .await
        .ok_or(ControlFailure::UnknownVehicle)?;
    if !vehicle.paired {
        return Err(ControlFailure::NotPaired.into());
    }
    let engine = &rollbacks.engine;
    let view = match of.kind.as_str() {
        KIND => {
            still_on_from_release(&of, &vehicle)?;
            engine.retry_by(&of, superseded(), by).await?
        }
        ai_model::KIND => engine.retry_by(&of, superseded(), by).await?,
        software::KIND => {
            let library = rollbacks.software.as_ref().ok_or_else(storage)?;
            let _held = library.hold_release(&of).await?;
            engine.retry_by(&of, no_check(), by).await?
        }
        _ => engine.retry_by(&of, no_check(), by).await?,
    };
    Ok((StatusCode::CREATED, Json(view)))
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
