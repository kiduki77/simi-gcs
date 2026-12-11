//! Deploying an approved `.dxmodel` to vehicles (DEP-10). The agent always
//! gets `install_only` with `allow_armed`, so an armed vehicle downloads and
//! prepares; the GCS switches the running model only through
//! [`JobKindSpec::activate`], right after `ArmedGuard(AiActivate)`.

mod preview;
mod release;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_wire::ai::{
    AgentState, ApprovalState, DeployJobStatus, DeployRefusal, DeployRequest, Word,
};

use crate::kind::{BoxFuture, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress};
use crate::model::Job;

pub use preview::{
    AgentFacts, AiRolloutDraft, AiRolloutExclusion, AiRolloutNote, AiRolloutParts,
    AiRolloutPreview, AiRolloutRequest, AiRolloutStart, AiRolloutStarted, AiRolloutTarget,
    AiRolloutTargetGroup, AiRolloutWave, AiRollouts, Compatibility, DraftQuery, FactsUnavailable,
    RolloutFacts, RolloutVehicle, StartedJob, WaitReason,
};
pub use release::{DeriveError, DerivedRelease, derive_release};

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
}

impl JobKindSpec for AiModelKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        todo!("G5-26: Gate::Staged(GuardSite::AiActivate)")
    }

    fn dispatch<'a>(
        &'a self,
        _send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        let _ = (&self.agent, &self.gate);
        todo!("G5-26: gate the model, then submit install_only with allow_armed")
    }

    fn observe<'a>(&'a self, _job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        todo!("G5-26: read the agent's job, then gate the model as the last await")
    }

    fn activate<'a>(
        &'a self,
        _job: &'a Job,
        _handle: &'a str,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        todo!("G5-26: one activate request")
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}
