//! Rolling one vehicle back to its previous model (DEP-14): a one-job rollout of kind
//! `ai_rollback`. The rollback switches the running model, so it is sent only right after
//! `ArmedGuard(AiActivate)` passed, and never with a `policy`, so the agent never switches on
//! its own later.

use std::sync::Arc;
use std::time::Duration;

use ops_api::Sysid;
use serde::{Deserialize, Serialize};
/// The wire type [`AiRollbackAgent`] carries, for the assembly that implements it.
pub use simi_wire::ai::RollbackRequest;

use super::ai_model::{AgentAccepted, AgentError, AiDeployAgent};
use crate::engine::Engine;
use crate::kind::{BoxFuture, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress};
use crate::model::{Job, TransferTarget};

/// The `kind` rollouts and jobs of this kind are stored with.
pub const KIND: &str = "ai_rollback";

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

impl JobKindSpec for AiRollbackKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        let _ = (&self.rollback, &self.agent);
        todo!("G5-27 rollback gate")
    }

    fn dispatch<'a>(
        &'a self,
        _send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        todo!("G5-27 rollback dispatch")
    }

    fn observe<'a>(&'a self, _job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        todo!("G5-27 rollback observe")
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
        let _ = (&self.engine, &self.vehicles);
        todo!("G5-27 rollback route")
    }
}
