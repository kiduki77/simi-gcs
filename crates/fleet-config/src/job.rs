//! A config push job as the GCS keeps it: its state, the agent's answers about it, and the
//! `config_jobs` rows that survive a restart.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use simi_store::Store;
use simi_store::rusqlite;
use utoipa::ToSchema;

use crate::error::ConfigPushError;
use crate::push::{AgentAnswer, GuardReason};

/// One push to one vehicle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ConfigJob {
    pub job_id: String,
    pub sysid: u8,
    /// The idempotency key the agent knows the push by.
    pub request_id: String,
    /// The digest of the pushed document.
    pub digest: String,
    pub dry_run: bool,
    pub restart: bool,
    /// The paths the push changes.
    pub changed: Vec<String>,
    pub by: String,
    /// Unix milliseconds.
    pub started_at: i64,
    pub updated_at: i64,
    #[serde(flatten)]
    pub state: JobState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobState {
    /// Saved, the request not answered yet.
    Sending,
    /// The agent took the push and is applying it, or restarting after it.
    Applying,
    /// The agent reports the pushed digest as its document's.
    Applied,
    /// A dry run the agent accepted. Nothing changed on the vehicle.
    Rehearsed,
    NotApplied {
        reason: NotApplied,
    },
    /// The GCS cannot tell whether the vehicle runs the document. Preview it again to see.
    Unknown {
        reason: UnknownReason,
    },
}

impl JobState {
    pub(crate) fn finished(&self) -> bool {
        !matches!(self, JobState::Sending | JobState::Applying)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotApplied {
    /// Appendix B refused it right before sending. Nothing was sent.
    VehicleArmed { guard: GuardReason },
    /// The request never reached the agent.
    NotSent,
    /// The agent has no record of the request.
    NotReceived,
    /// The agent refused the request; `code` is the drone's word for why.
    Refused { code: String },
    /// The agent took the request and its apply failed.
    Failed { code: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    /// The agent stopped answering before it said how the push ended.
    AgentUnreachable,
    /// The agent was still applying when the GCS stopped waiting.
    Timeout,
    /// The agent said it applied the push and reports another digest.
    DigestDisagrees,
    /// The agent says the dry-run flag was lost, so the vehicle may have applied it.
    DryRunMismatch,
}

/// The latest job of each vehicle, by sysid.
pub type ConfigJobs = BTreeMap<u8, ConfigJob>;

/// The agent's job status, `{ job_id, status, error: { code } | null, .. }`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AgentStatus {
    pub(crate) status: String,
    #[serde(default, deserialize_with = "error_code")]
    pub(crate) error: Option<String>,
}

impl AgentStatus {
    pub(crate) fn finished(&self) -> bool {
        matches!(self.status.as_str(), "succeeded" | "failed")
    }
}

fn error_code<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    Ok(Option::<Code>::deserialize(d)?.map(|code| code.code))
}

pub(crate) enum AgentJob {
    Status(AgentStatus),
    /// A 4xx refusal: `{ detail: { code } }`. The agent kept no job.
    Refused(String),
    /// Neither: a 5xx or a body the GCS does not read. The agent may hold the job.
    Unreadable,
}

pub(crate) fn agent_job(answer: &AgentAnswer) -> AgentJob {
    #[derive(Deserialize)]
    struct Refusal {
        detail: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        code: String,
    }
    match answer.status {
        200 | 202 => serde_json::from_slice::<AgentStatus>(&answer.body)
            .map_or(AgentJob::Unreadable, AgentJob::Status),
        400..=499 => AgentJob::Refused(
            serde_json::from_slice::<Refusal>(&answer.body)
                .map_or_else(|_| format!("http_{}", answer.status), |r| r.detail.code),
        ),
        _ => AgentJob::Unreadable,
    }
}

pub(crate) fn state_json(state: &JobState) -> String {
    serde_json::to_string(state).expect("a job state serializes")
}

pub(crate) async fn load_latest_jobs(store: &Store) -> Result<ConfigJobs, ConfigPushError> {
    store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT job_id, sysid, request_id, digest, dry_run, restart, changed_json, \
                 by_user, started_at, updated_at, state_json FROM config_jobs j \
                 WHERE started_at = (SELECT MAX(started_at) FROM config_jobs k WHERE k.sysid = j.sysid) \
                 ORDER BY sysid, job_id",
            )?;
            let rows = statement.query_map([], |row| {
                let changed: String = row.get(6)?;
                let state: String = row.get(10)?;
                Ok(ConfigJob {
                    job_id: row.get(0)?,
                    sysid: row.get(1)?,
                    request_id: row.get(2)?,
                    digest: row.get(3)?,
                    dry_run: row.get(4)?,
                    restart: row.get(5)?,
                    changed: serde_json::from_str(&changed).map_err(|e| bad(6, e))?,
                    by: row.get(7)?,
                    started_at: row.get(8)?,
                    updated_at: row.get(9)?,
                    state: serde_json::from_str(&state).map_err(|e| bad(10, e))?,
                })
            })?;
            let mut jobs = ConfigJobs::new();
            for job in rows {
                let job = job?;
                jobs.insert(job.sysid, job);
            }
            Ok(jobs)
        })
        .await
}

fn bad(column: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
}
