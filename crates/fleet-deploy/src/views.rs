//! What the deploy routes and the app stream show of rollouts and jobs, for every kind in one
//! shape (DEP-12, DEP-13).

use ops_api::Sysid;

use crate::model::{
    ActivationHold, CancelResult, HaltReason, HoldReason, JobId, JobState, RolloutId,
    RolloutPolicy, RolloutStatus,
};

/// Jobs of a rollout by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobCounts {
    pub queued: u32,
    pub dispatching: u32,
    pub running: u32,
    pub succeeded: u32,
    pub failed: u32,
    pub canceled: u32,
    pub abandoned: u32,
    pub lost: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RolloutSummary {
    pub id: RolloutId,
    pub kind: String,
    pub status: RolloutStatus,
    pub created_by: String,
    pub created_at: i64,
    pub scheduled_at: Option<i64>,
    /// From the first job's payload.
    pub model_sha256: Option<String>,
    pub workload: Option<String>,
    pub counts: JobCounts,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RolloutDetail {
    pub summary: RolloutSummary,
    pub policy: RolloutPolicy,
    pub released_wave: u32,
    pub failures_acknowledged: u32,
    pub halted: Option<(i64, HaltReason)>,
    pub paused_at: Option<i64>,
    pub canceled_at: Option<i64>,
    /// In target order.
    pub jobs: Vec<JobView>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobView {
    pub job_id: JobId,
    pub rollout_id: RolloutId,
    pub kind: String,
    pub sysid: Sysid,
    pub wave: u32,
    pub state: JobState,
    pub hold: Option<HoldReason>,
    pub activation_hold: Option<ActivationHold>,
    pub word: Option<String>,
    pub reason: Option<String>,
    pub detail: String,
    pub cancel: Option<CancelResult>,
    pub abandon_note: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobEvent {
    pub at: i64,
    pub from: Option<JobState>,
    pub to: JobState,
    pub word: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobDetail {
    pub view: JobView,
    /// Oldest first, the newest 500.
    pub events: Vec<JobEvent>,
}

/// `GET /rollouts` filters, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListQuery {
    pub kind: Option<String>,
    pub open: Option<bool>,
    /// Created at or after, Unix milliseconds.
    pub from: Option<i64>,
    /// Created before, Unix milliseconds.
    pub to: Option<i64>,
    pub limit: Option<u32>,
    /// The `next` cursor of the page before.
    pub before: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RolloutPage {
    pub rollouts: Vec<RolloutSummary>,
    pub next: Option<String>,
}
