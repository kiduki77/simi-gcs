//! Deploying an approved `.dxmodel` to vehicles (DEP-10). The agent always
//! gets `install_only` with `allow_armed`, so an armed vehicle downloads and
//! prepares; the GCS switches the running model only through
//! [`JobKindSpec::activate`], right after `ArmedGuard(AiActivate)`.

pub(crate) mod preview;
mod release;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{BlockReason, GuardSite, Sysid};
use serde::{Deserialize, Serialize};
use simi_wire::ai::{
    ActivationPolicy, AgentState, DeployKind, DeployPolicy, DeployRefusal, DeploySchema,
    DeploySource, DownloadPolicy, RequestId, Word,
};

use crate::kind::{
    BoxFuture, CancelAnswer, DeferReason, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError,
    Progress,
};
use crate::model::{Job, TransferTarget};
use crate::state::Finish;

pub use preview::{
    AgentFacts, AiRolloutDraft, AiRolloutExclusion, AiRolloutJob, AiRolloutNote, AiRolloutParts,
    AiRolloutPreview, AiRolloutRequest, AiRolloutStart, AiRolloutStarted, AiRolloutTarget,
    AiRolloutTargetGroup, AiRolloutWaitReason, AiRolloutWave, AiRollouts, Compatibility,
    DraftQuery, FactsUnavailable, RolloutFacts, RolloutStartBody, RolloutVehicle,
};
pub use release::{DeriveError, DerivedRelease, derive_release};
/// The wire types [`AiDeployAgent`] carries, for the assembly that implements it.
pub use simi_wire::ai::{ApprovalState, DeployJobStatus, DeployRequest};

/// The `kind` rollouts and jobs of this kind are stored with.
pub const KIND: &str = "ai_model";

/// What an `ai_model` job carries, fixed when the rollout starts so a resend
/// is the same request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiModelPayload {
    /// The registered `.dxmodel` package.
    pub model_sha256: String,
    pub workload: String,
    pub release_digest: String,
    pub release_sha256: String,
    pub release_size: u64,
    pub blob_sha256: String,
    pub blob_size: u64,
    pub approval_state: ApprovalState,
    /// 0 is unlimited.
    pub max_kbps: u64,
}

/// How the agent answered a request it did not carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    /// No answer, or one this build cannot read. The request may have
    /// arrived.
    Unreachable,
    /// The agent's error code and its detail, verbatim.
    Refused {
        code: Word<DeployRefusal>,
        detail: String,
    },
}

/// The agent's answer to a submit or an activate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAccepted {
    pub job_id: String,
    pub state: Word<AgentState>,
}

/// A vehicle's AI deploy agent, by the vehicle's sysid.
pub trait AiDeployAgent: Send + Sync + 'static {
    /// `POST /api/v1/ai/deploy/jobs`.
    fn submit(
        &self,
        sysid: Sysid,
        request: DeployRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>>;

    /// `GET /api/v1/ai/deploy/jobs?workload=`.
    fn jobs(
        &self,
        sysid: Sysid,
        workload: String,
    ) -> BoxFuture<'_, Result<Vec<DeployJobStatus>, AgentError>>;

    /// `POST /api/v1/ai/deploy/jobs/{job_id}/activate`.
    fn activate(
        &self,
        sysid: Sysid,
        job_id: String,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>>;

    /// `POST /api/v1/ai/deploy/jobs/{job_id}/cancel`.
    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<(), AgentError>>;
}

/// The agent's deploy routes and how their answers read, for an [`AiDeployAgent`] that carries
/// the requests over HTTP (`dxsky_agent/routes/ai_deploy.py`).
pub mod agent_http {
    use serde::Deserialize;
    use serde_json::Value;
    use simi_wire::ai::{DeployJobStatus, DeployRefusal, DeployRequest, Word};

    use super::{AgentAccepted, AgentError};

    const JOBS: &str = "/api/v1/ai/deploy/jobs";

    /// Everything outside RFC 3986's unreserved set is percent-encoded.
    pub(crate) fn segment(text: &str) -> String {
        text.bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    }

    pub fn submit_path() -> &'static str {
        JOBS
    }

    pub fn jobs_path(workload: &str) -> String {
        format!("{JOBS}?workload={}", segment(workload))
    }

    pub fn activate_path(job_id: &str) -> String {
        format!("{JOBS}/{}/activate", segment(job_id))
    }

    pub fn cancel_path(job_id: &str) -> String {
        format!("{JOBS}/{}/cancel", segment(job_id))
    }

    /// `POST /api/v1/ai/workloads/{workload}/rollback`.
    pub fn rollback_path(workload: &str) -> String {
        format!("/api/v1/ai/workloads/{}/rollback", segment(workload))
    }

    /// A rollback body never carries `policy`, so the agent switches only when the GCS sends it.
    pub fn rollback_body(request: &simi_wire::ai::RollbackRequest) -> Vec<u8> {
        let request = simi_wire::ai::RollbackRequest {
            policy: None,
            ..request.clone()
        };
        serde_json::to_vec(&request).expect("a rollback request serializes")
    }

    pub fn submit_body(request: &DeployRequest) -> Vec<u8> {
        serde_json::to_vec(request).expect("a deploy request serializes")
    }

    /// A refusal is FastAPI's `{"detail": {"code": .., "error": .., ..extra}}`. Its detail is
    /// the agent's own `detail` text, or else the extra fields as they came, such as the other
    /// `job_id` of `workload_busy`. An answer without a code may not have been the agent's.
    fn refusal(status: u16, body: &[u8]) -> AgentError {
        #[derive(Deserialize)]
        struct Envelope {
            detail: serde_json::Map<String, Value>,
        }
        let Ok(Envelope { mut detail }) = serde_json::from_slice::<Envelope>(body) else {
            tracing::debug!(status, "an agent refusal without a code");
            return AgentError::Unreachable;
        };
        let Some(Value::String(code)) = detail.remove("code") else {
            return AgentError::Unreachable;
        };
        detail.remove("error");
        let text = match detail.remove("detail") {
            Some(Value::String(text)) => text,
            _ if detail.is_empty() => String::new(),
            _ => Value::Object(detail).to_string(),
        };
        let code = serde_json::from_value::<Word<DeployRefusal>>(Value::String(code))
            .expect("a string reads as a word");
        AgentError::Refused { code, detail: text }
    }

    fn success(status: u16) -> bool {
        (200..300).contains(&status)
    }

    /// The answer to a submit or an activate: the agent's job status.
    pub fn accepted(status: u16, body: &[u8]) -> Result<AgentAccepted, AgentError> {
        if !success(status) {
            return Err(refusal(status, body));
        }
        let job: DeployJobStatus =
            serde_json::from_slice(body).map_err(|_| AgentError::Unreachable)?;
        Ok(AgentAccepted {
            job_id: job.job_id,
            state: job.state,
        })
    }

    /// The answer to a jobs listing. A job this build cannot read is left out.
    pub fn jobs(status: u16, body: &[u8]) -> Result<Vec<DeployJobStatus>, AgentError> {
        #[derive(Deserialize)]
        struct Listing {
            jobs: Vec<Value>,
        }
        if !success(status) {
            return Err(refusal(status, body));
        }
        let listing: Listing = serde_json::from_slice(body).map_err(|_| AgentError::Unreachable)?;
        Ok(listing
            .jobs
            .into_iter()
            .filter_map(|job| serde_json::from_value(job).ok())
            .collect())
    }

    /// The answer to a cancel.
    pub fn canceled(status: u16, body: &[u8]) -> Result<(), AgentError> {
        if success(status) {
            Ok(())
        } else {
            Err(refusal(status, body))
        }
    }
}

/// Cancels the agent job a GCS job sent: finds it by request id in the workload's listing,
/// then asks the agent to cancel it. The `ai_model` and `ai_rollback` kinds share it.
pub(super) async fn cancel_agent_job(
    agent: &dyn AiDeployAgent,
    job: &Job,
    workload: String,
) -> CancelAnswer {
    let Ok(jobs) = agent.jobs(job.sysid, workload).await else {
        return CancelAnswer::Unreachable;
    };
    let request_id = job.id.request_id();
    let Some(found) = jobs
        .into_iter()
        .find(|status| status.request_id == request_id)
    else {
        return CancelAnswer::NotFound;
    };
    match agent.cancel(job.sysid, found.job_id).await {
        Ok(()) => CancelAnswer::Sent,
        Err(AgentError::Refused {
            code: Word::Known(DeployRefusal::AlreadySwitched),
            ..
        }) => CancelAnswer::TooLate,
        Err(AgentError::Refused {
            code: Word::Known(DeployRefusal::JobNotFound),
            ..
        }) => CancelAnswer::NotFound,
        Err(_) => CancelAnswer::Unreachable,
    }
}

/// Where a model goes, from the GCS registry's origin of the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelTarget {
    Real,
    Sim,
}

/// Why the model registry refused a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelGateError {
    UnknownModel,
    ModelRevoked,
    ModelArchived,
    ApprovalRequired,
    SignerTrustUnavailable,
    Storage,
}

/// A registered model file as the registry keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPackage {
    /// The registry's format word, such as `dxmodel` or `onnx`.
    pub format: String,
    pub path: PathBuf,
    pub size: u64,
}

/// The model registry's deploy gate.
pub trait ModelGate: Send + Sync + 'static {
    /// The approval word a deploy of this model carries to `target`.
    fn gate(
        &self,
        model_sha256: String,
        target: ModelTarget,
    ) -> BoxFuture<'_, Result<ApprovalState, ModelGateError>>;

    /// The registered file, or `None` for a sha256 the registry does not know.
    fn package(
        &self,
        model_sha256: String,
    ) -> BoxFuture<'_, Result<Option<ModelPackage>, ModelGateError>>;
}

impl ModelGateError {
    /// The refusal word a job records, or `None` for one that may pass once the registry
    /// answers again.
    pub const fn refusal(self) -> Option<&'static str> {
        match self {
            Self::UnknownModel => Some("model_unknown"),
            Self::ModelRevoked => Some("model_revoked"),
            Self::ModelArchived => Some("model_archived"),
            Self::ApprovalRequired => Some("approval_required"),
            Self::SignerTrustUnavailable | Self::Storage => None,
        }
    }
}

impl From<TransferTarget> for ModelTarget {
    fn from(target: TransferTarget) -> Self {
        match target {
            TransferTarget::Real => ModelTarget::Real,
            TransferTarget::Sim { .. } => ModelTarget::Sim,
        }
    }
}

/// The job word while the registry cannot answer.
const GATE_UNAVAILABLE: &str = "gate_unavailable";
/// The reason a committed job records when its model was refused after the switch.
const ROLLBACK_RECOMMENDED: &str = "rollback_recommended";

pub struct AiModelKind {
    agent: Arc<dyn AiDeployAgent>,
    gate: Arc<dyn ModelGate>,
    poll_every: Duration,
}

impl AiModelKind {
    pub fn new(
        agent: Arc<dyn AiDeployAgent>,
        gate: Arc<dyn ModelGate>,
        poll_every: Duration,
    ) -> AiModelKind {
        AiModelKind {
            agent,
            gate,
            poll_every,
        }
    }

    async fn gate(&self, job: &Job, payload: &AiModelPayload) -> Result<(), ModelGateError> {
        self.gate
            .gate(payload.model_sha256.clone(), job.transfer.into())
            .await
            .map(|_| ())
    }

    /// What an agent state says, with the model asked again where that matters: while the job
    /// can still be canceled, and at `committed`. The gate is the last await before the
    /// engine's guard, so a revoke during the agent read is seen.
    async fn progress(&self, job: &Job, payload: &AiModelPayload, status: AgentStatus) -> Progress {
        let AgentStatus {
            job_id,
            state,
            reason,
            detail,
        } = status;
        let known = match state {
            Word::Known(known) => known,
            Word::Unknown(word) => return working(word, false),
        };
        let word = known.as_str().to_owned();
        if known.is_cancelable() {
            match self.gate(job, payload).await {
                Ok(()) => {}
                Err(error) => {
                    return match error.refusal() {
                        Some(refusal) => self.withdraw_refused(job, job_id, &word, refusal).await,
                        None => working(GATE_UNAVAILABLE.to_owned(), holds_slot(known)),
                    };
                }
            }
        }
        match known {
            AgentState::Staged => Progress::Staged {
                word,
                handle: job_id,
            },
            AgentState::Committed => match self.gate(job, payload).await {
                Ok(()) => done(Finish::Succeeded, word, None, detail),
                Err(error) => match error.refusal() {
                    Some(_) => done(
                        Finish::Succeeded,
                        word,
                        Some(ROLLBACK_RECOMMENDED.to_owned()),
                        detail,
                    ),
                    None => working(GATE_UNAVAILABLE.to_owned(), false),
                },
            },
            AgentState::Failed | AgentState::Reverted | AgentState::RevertFailed => {
                done(Finish::Failed, word, reason, detail)
            }
            AgentState::Canceled => done(Finish::Canceled, word, reason, detail),
            other => working(word, holds_slot(other)),
        }
    }

    /// Withdraws a job whose model the registry refused before it switched.
    async fn withdraw_refused(
        &self,
        job: &Job,
        job_id: String,
        word: &str,
        refusal: &str,
    ) -> Progress {
        match self.agent.cancel(job.sysid, job_id).await {
            Ok(()) => done(
                Finish::Canceled,
                AgentState::Canceled.as_str().to_owned(),
                Some(refusal.to_owned()),
                String::new(),
            ),
            // Not canceled (yet): the next observe asks again, or finds it switched.
            Err(_) => working(word.to_owned(), false),
        }
    }
}

/// The parts of an agent job status this kind reads.
pub(super) struct AgentStatus {
    pub(super) job_id: String,
    pub(super) state: Word<AgentState>,
    pub(super) reason: Option<String>,
    pub(super) detail: String,
}

impl From<DeployJobStatus> for AgentStatus {
    fn from(status: DeployJobStatus) -> Self {
        AgentStatus {
            job_id: status.job_id,
            state: status.state,
            reason: status.reason.map(|reason| match reason {
                Word::Known(reason) => reason.as_str().to_owned(),
                Word::Unknown(text) => text,
            }),
            detail: status.detail,
        }
    }
}

const fn holds_slot(state: AgentState) -> bool {
    matches!(state, AgentState::Downloading)
}

pub(super) fn working(word: String, holds_slot: bool) -> Progress {
    Progress::Working { word, holds_slot }
}

pub(super) fn done(
    finish: Finish,
    word: String,
    reason: Option<String>,
    detail: String,
) -> Progress {
    Progress::Done {
        finish,
        word,
        reason,
        detail,
    }
}

fn payload_of(job: &Job) -> Result<AiModelPayload, DispatchError> {
    serde_json::from_value(job.payload.clone()).map_err(|_| DispatchError::Rejected {
        reason: "payload_invalid".to_owned(),
        detail: String::new(),
    })
}

/// What a refusal of a submit, an activate or a rollback means for the job.
pub(super) fn refused(code: Word<DeployRefusal>, detail: String) -> DispatchError {
    let flight = |reason| DispatchError::Deferred(DeferReason::Flight(reason));
    match code {
        Word::Known(DeployRefusal::VehicleArmed) => flight(BlockReason::Armed),
        Word::Known(DeployRefusal::FlightStateUnknown | DeployRefusal::FlightStateForeignBoot) => {
            flight(BlockReason::ArmedUnknown)
        }
        Word::Known(DeployRefusal::FlightStateStale) => flight(BlockReason::Stale),
        Word::Known(DeployRefusal::ThermalHigh) => {
            DispatchError::Deferred(DeferReason::ThermalHigh)
        }
        Word::Known(code) => DispatchError::Rejected {
            reason: code.as_str().to_owned(),
            detail,
        },
        Word::Unknown(code) => DispatchError::Rejected {
            reason: code,
            detail,
        },
    }
}

fn request(send: &Dispatch<'_>, payload: &AiModelPayload) -> Result<DeployRequest, DispatchError> {
    let job = send.job;
    let unavailable = || DispatchError::Rejected {
        reason: "transfer_unavailable".to_owned(),
        detail: String::new(),
    };
    let (Some(ticket), Some(base_url)) = (send.ticket.clone(), send.base_url) else {
        return Err(unavailable());
    };
    let request_id = RequestId::try_from(job.id.request_id()).map_err(|_| unavailable())?;
    Ok(DeployRequest {
        schema: DeploySchema::V1,
        request_id,
        kind: DeployKind::ModelDeploy,
        vehicle_id: job.sysid.get(),
        workload: payload.workload.clone(),
        release_digest: payload.release_digest.clone(),
        blob_sha256: payload.blob_sha256.clone(),
        blob_size: payload.blob_size,
        approval_state: payload.approval_state,
        rollout_id: job.rollout.as_str().to_owned(),
        source: DeploySource::new(
            base_url,
            ticket,
            &payload.blob_sha256,
            &payload.release_digest,
            payload.release_sha256.clone(),
            payload.release_size,
        ),
        policy: DeployPolicy {
            activation: ActivationPolicy::InstallOnly,
            download: DownloadPolicy {
                allow_armed: true,
                max_kbps: payload.max_kbps,
            },
        },
    })
}

impl JobKindSpec for AiModelKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        Gate::Staged(GuardSite::AiActivate)
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let job = send.job;
            let payload = payload_of(job)?;
            if let Err(error) = self.gate(job, &payload).await {
                return Err(match error.refusal() {
                    Some(refusal) => DispatchError::Rejected {
                        reason: refusal.to_owned(),
                        detail: String::new(),
                    },
                    None => DispatchError::Deferred(DeferReason::GateUnavailable),
                });
            }
            let request = request(&send, &payload)?;
            match self.agent.submit(job.sysid, request).await {
                // The model was gated just above; a replayed answer needs no second ask.
                Ok(accepted) => Ok(answered(accepted)),
                Err(AgentError::Unreachable) => Err(DispatchError::Unreachable),
                Err(AgentError::Refused { code, detail }) => Err(refused(code, detail)),
            }
        })
    }

    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async move {
            let Ok(payload) = payload_of(job) else {
                return Ok(done(
                    Finish::Failed,
                    "payload_invalid".to_owned(),
                    Some("payload_invalid".to_owned()),
                    String::new(),
                ));
            };
            let jobs = self
                .agent
                .jobs(job.sysid, payload.workload.clone())
                .await
                .map_err(|_| ObserveError::Unreachable)?;
            let request_id = job.id.request_id();
            let status = jobs
                .into_iter()
                .find(|status| status.request_id == request_id)
                .ok_or(ObserveError::NotFound)?;
            Ok(self.progress(job, &payload, status.into()).await)
        })
    }

    fn activate<'a>(
        &'a self,
        job: &'a Job,
        handle: &'a str,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let answer = self.agent.activate(job.sysid, handle.to_owned()).await;
            match answer {
                Ok(accepted) => Ok(answered(accepted)),
                Err(AgentError::Unreachable) => Err(DispatchError::Unreachable),
                // The read that saw `staged` raced a switch already under way; the next observe
                // says where it is.
                Err(AgentError::Refused {
                    code:
                        Word::Known(
                            DeployRefusal::NotStaged
                            | DeployRefusal::AlreadySwitched
                            | DeployRefusal::JobNotFound,
                        ),
                    ..
                }) => Ok(working(AgentState::Staged.as_str().to_owned(), false)),
                Err(AgentError::Refused { code, detail }) => Err(refused(code, detail)),
            }
        })
    }

    fn cancel<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, CancelAnswer> {
        Box::pin(async move {
            let Ok(payload) = payload_of(job) else {
                return CancelAnswer::NotFound;
            };
            cancel_agent_job(self.agent.as_ref(), job, payload.workload).await
        })
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}

/// An agent's answer to a submit or activate. Activation comes from an observe only, so a
/// `staged` answer is a hold check, and `committed` waits for the next observe to ask the gate.
fn answered(accepted: AgentAccepted) -> Progress {
    match accepted.state {
        Word::Known(AgentState::Staged) => Progress::Staged {
            word: AgentState::Staged.as_str().to_owned(),
            handle: accepted.job_id,
        },
        Word::Known(
            state @ (AgentState::Failed | AgentState::Reverted | AgentState::RevertFailed),
        ) => done(
            Finish::Failed,
            state.as_str().to_owned(),
            None,
            String::new(),
        ),
        Word::Known(AgentState::Canceled) => done(
            Finish::Canceled,
            AgentState::Canceled.as_str().to_owned(),
            None,
            String::new(),
        ),
        Word::Known(state) => working(state.as_str().to_owned(), holds_slot(state)),
        Word::Unknown(word) => working(word, false),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use simi_wire::ai::{DeployRefusal, Word};

    use super::{AgentError, agent_http};

    fn body(value: &serde_json::Value) -> Vec<u8> {
        value.to_string().into_bytes()
    }

    #[test]
    fn agent_refusals_keep_the_code_and_the_detail() {
        let busy = body(&json!({ "detail": {
            "code": "workload_busy", "error": "workload_busy", "job_id": "agent-5-9" } }));
        assert_eq!(
            agent_http::accepted(409, &busy),
            Err(AgentError::Refused {
                code: Word::Known(DeployRefusal::WorkloadBusy),
                detail: r#"{"job_id":"agent-5-9"}"#.to_owned(),
            })
        );
        let armed =
            body(&json!({ "detail": { "code": "vehicle_armed", "error": "vehicle_armed" } }));
        assert_eq!(
            agent_http::accepted(409, &armed),
            Err(AgentError::Refused {
                code: Word::Known(DeployRefusal::VehicleArmed),
                detail: String::new(),
            })
        );
        let newer = body(&json!({ "detail": { "code": "battery_low", "detail": "12 %" } }));
        assert_eq!(
            agent_http::canceled(409, &newer),
            Err(AgentError::Refused {
                code: Word::Unknown("battery_low".to_owned()),
                detail: "12 %".to_owned(),
            })
        );
        for (status, text) in [(500, "oops"), (401, r#"{"detail":"bad signature"}"#)] {
            assert_eq!(
                agent_http::jobs(status, text.as_bytes()),
                Err(AgentError::Unreachable),
                "an answer without a code may not be the agent's"
            );
        }
    }

    #[test]
    fn a_job_this_build_cannot_read_is_left_out() {
        let listing = body(&json!({ "jobs": [
            { "job_id": "a-1", "request_id": "gcs-1", "kind": "model_deploy",
              "workload": "camera.detection", "state": "staged", "stage": "test",
              "created_at": "t", "updated_at": "t", "history": [] },
            { "job_id": "a-2", "kind": "profile_push" },
        ] }));
        let jobs = agent_http::jobs(200, &listing).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, "a-1");
    }

    #[test]
    fn paths_percent_encode_their_segments() {
        assert_eq!(
            agent_http::jobs_path("camera.detection"),
            "/api/v1/ai/deploy/jobs?workload=camera.detection"
        );
        assert_eq!(
            agent_http::activate_path("a b/c"),
            "/api/v1/ai/deploy/jobs/a%20b%2Fc/activate"
        );
    }
}
