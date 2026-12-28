//! What the deploy routes and the app stream show of rollouts and jobs, for every kind in one
//! shape (DEP-12, DEP-13).

use ops_api::Sysid;
use serde::{Deserialize, Serialize, Serializer};
use utoipa::{IntoParams, ToSchema};

use crate::model::{
    ActivationHold, CancelResult, HaltReason, HoldReason, Job, JobId, JobState, Rollout, RolloutId,
    RolloutPolicy, RolloutStatus,
};
use crate::waves;

fn sysid_number<S: Serializer>(sysid: &Sysid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(sysid.get())
}

/// Jobs of a rollout by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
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

impl JobCounts {
    /// By each vehicle's current attempt.
    fn of(jobs: &[Job]) -> JobCounts {
        let mut counts = JobCounts::default();
        for job in waves::current(jobs) {
            let count = match job.state {
                JobState::Queued => &mut counts.queued,
                JobState::Dispatching => &mut counts.dispatching,
                JobState::Running => &mut counts.running,
                JobState::Succeeded => &mut counts.succeeded,
                JobState::Failed => &mut counts.failed,
                JobState::Canceled => &mut counts.canceled,
                JobState::Abandoned => &mut counts.abandoned,
                JobState::Lost => &mut counts.lost,
            };
            *count = count.saturating_add(1);
        }
        counts
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RolloutSummary {
    #[schema(value_type = String)]
    pub id: RolloutId,
    pub kind: String,
    pub status: RolloutStatus,
    pub created_by: String,
    pub created_at: i64,
    pub scheduled_at: Option<i64>,
    /// From the first job's payload.
    pub model_sha256: Option<String>,
    pub workload: Option<String>,
    /// The drone software version a `software` rollout installs.
    pub version: Option<String>,
    pub counts: JobCounts,
}

impl RolloutSummary {
    pub fn of(rollout: &Rollout, jobs: &[Job], now: i64) -> RolloutSummary {
        let first = jobs.first().map(|job| &job.payload);
        let text = |key: &str| {
            first
                .and_then(|payload| payload.get(key))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        RolloutSummary {
            id: rollout.id.clone(),
            kind: rollout.kind.clone(),
            status: waves::status(rollout, jobs, now),
            created_by: rollout.created_by.clone(),
            created_at: rollout.created_at,
            scheduled_at: rollout.policy.scheduled_at,
            model_sha256: text("model_sha256"),
            workload: text("workload"),
            version: text("version"),
            counts: JobCounts::of(jobs),
        }
    }
}

/// When a rollout halted, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct Halt {
    pub at: i64,
    pub reason: HaltReason,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RolloutDetail {
    #[serde(flatten)]
    pub summary: RolloutSummary,
    #[schema(value_type = Object)]
    pub policy: RolloutPolicy,
    pub released_wave: u32,
    pub failures_acknowledged: u32,
    pub halted: Option<Halt>,
    pub paused_at: Option<i64>,
    pub canceled_at: Option<i64>,
    /// Every attempt, in target order, a vehicle's retries after the attempt they retry.
    pub jobs: Vec<JobView>,
}

impl RolloutDetail {
    pub fn of(rollout: &Rollout, jobs: &[Job], now: i64) -> RolloutDetail {
        RolloutDetail {
            summary: RolloutSummary::of(rollout, jobs, now),
            policy: rollout.policy,
            released_wave: rollout.released_wave,
            failures_acknowledged: rollout.failures_acknowledged,
            halted: rollout.halted.map(|(at, reason)| Halt { at, reason }),
            paused_at: rollout.paused_at,
            canceled_at: rollout.canceled_at,
            jobs: jobs.iter().map(JobView::from).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JobView {
    #[schema(value_type = String)]
    pub job_id: JobId,
    #[schema(value_type = String)]
    pub rollout_id: RolloutId,
    pub kind: String,
    #[serde(serialize_with = "sysid_number")]
    #[schema(value_type = u8)]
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
    /// The vehicle prepared the change and waits for the switch.
    pub staged: bool,
    /// An admin asked to switch it while its rollout is paused.
    pub activate_requested: bool,
    /// The attempt of the same vehicle this job retries.
    #[schema(value_type = Option<String>)]
    pub retry_of: Option<JobId>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

impl From<&Job> for JobView {
    fn from(job: &Job) -> JobView {
        JobView {
            job_id: job.id.clone(),
            rollout_id: job.rollout.clone(),
            kind: job.kind.clone(),
            sysid: job.sysid,
            wave: job.wave,
            state: job.state,
            hold: job.hold,
            activation_hold: job.activation_hold,
            word: job.word.clone(),
            reason: job.reason.clone(),
            detail: job.detail.clone(),
            cancel: job.cancel,
            abandon_note: job.abandon_note.clone(),
            staged: job.staged,
            activate_requested: job.activate_requested_at.is_some(),
            retry_of: job.retry_of.clone(),
            created_at: job.created_at,
            updated_at: job.updated_at,
            finished_at: job.finished_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JobEvent {
    pub at: i64,
    pub from: Option<JobState>,
    pub to: JobState,
    pub word: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JobDetail {
    #[serde(flatten)]
    pub view: JobView,
    /// Oldest first, the newest 500.
    pub events: Vec<JobEvent>,
}

/// `GET /rollouts` filters, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListQuery {
    pub kind: Option<String>,
    pub open: Option<bool>,
    /// Created at or after, Unix milliseconds.
    pub from: Option<i64>,
    /// Created before, Unix milliseconds.
    pub to: Option<i64>,
    /// 1 to 200, 50 when absent.
    pub limit: Option<u32>,
    /// The `next` cursor of the page before.
    pub before: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RolloutPage {
    pub rollouts: Vec<RolloutSummary>,
    /// The `before` of the next page, or `None` on the last one.
    pub next: Option<String>,
}
