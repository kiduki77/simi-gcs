//! The operator's AI switch (`PUT /api/v1/ai/workloads/{workload}/enabled`) and the runtime log tail
//! (`GET /api/v1/ai/logs`).

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{RequestId, lenient};

pub const ACTOR_ID_MAX: usize = 64;
pub const ACTOR_NAME_MAX: usize = 128;
pub const REASON_MAX: usize = 200;

pub const AI_LOGS_DEFAULT_LINES: u16 = 200;
pub const AI_LOGS_MAX_LINES: u16 = 500;

vocabulary! {
    pub enum ControlRefusal {
        RequestIdReusedWithDifferentPayload = "request_id_reused_with_different_payload",
        InvalidControlRequest = "invalid_control_request",
        WorkloadUnsupported = "workload_unsupported",
        ControlWriteFailed = "control_write_failed",
    }
}

vocabulary! {
    pub enum LogsRefusal {
        InvalidLogsRequest = "invalid_logs_request",
        WorkloadUnsupported = "workload_unsupported",
    }
}

/// Built only through [`AiControlRequest::new`], which applies the agent's checks so the agent never
/// answers `invalid_control_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AiControlRequest {
    enabled: bool,
    actor: ControlActor,
    reason: Option<String>,
    request_id: RequestId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlActor {
    id: String,
    name: String,
}

/// The field the agent would refuse. Lengths count characters, as Python's `len` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRequestError {
    /// Blank, over [`ACTOR_ID_MAX`], or holding a newline, carriage return, or NUL.
    ActorId,
    /// Blank, over [`ACTOR_NAME_MAX`], or holding a newline, carriage return, or NUL.
    ActorName,
    /// Over [`REASON_MAX`], or holding a newline, carriage return, or NUL.
    Reason,
}

impl fmt::Display for ControlRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ActorId => "actor.id is blank, too long, or holds a line break or NUL",
            Self::ActorName => "actor.name is blank, too long, or holds a line break or NUL",
            Self::Reason => "reason is too long or holds a line break or NUL",
        })
    }
}

impl std::error::Error for ControlRequestError {}

impl AiControlRequest {
    pub fn new(
        enabled: bool,
        actor_id: String,
        actor_name: String,
        reason: Option<String>,
        request_id: RequestId,
    ) -> Result<Self, ControlRequestError> {
        if !fits(&actor_id, ACTOR_ID_MAX) || actor_id.trim().is_empty() {
            return Err(ControlRequestError::ActorId);
        }
        if !fits(&actor_name, ACTOR_NAME_MAX) || actor_name.trim().is_empty() {
            return Err(ControlRequestError::ActorName);
        }
        if reason
            .as_deref()
            .is_some_and(|reason| !fits(reason, REASON_MAX))
        {
            return Err(ControlRequestError::Reason);
        }
        Ok(Self {
            enabled,
            actor: ControlActor {
                id: actor_id,
                name: actor_name,
            },
            reason,
            request_id,
        })
    }
}

fn fits(text: &str, limit: usize) -> bool {
    text.chars().count() <= limit && !text.contains(['\n', '\r', '\0'])
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct AiControlResponse {
    #[serde(deserialize_with = "lenient::value")]
    pub workload: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub enabled: Option<bool>,
    /// `DXSKY_AI_ENABLED=0` on the vehicle keeps the runtime off whatever was asked.
    #[serde(deserialize_with = "lenient::value")]
    pub forced_by_env: bool,
    #[serde(deserialize_with = "lenient::value")]
    pub changed_at: Option<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AiLogsQuery {
    workload: String,
    lines: u16,
}

/// `lines` is outside `1..=AI_LOGS_MAX_LINES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogsQueryError;

impl fmt::Display for LogsQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "lines is between 1 and {AI_LOGS_MAX_LINES}")
    }
}

impl std::error::Error for LogsQueryError {}

impl AiLogsQuery {
    pub fn new(workload: String, lines: u16) -> Result<Self, LogsQueryError> {
        if (1..=AI_LOGS_MAX_LINES).contains(&lines) {
            Ok(Self { workload, lines })
        } else {
            Err(LogsQueryError)
        }
    }

    pub fn workload(&self) -> &str {
        &self.workload
    }

    pub fn lines(&self) -> u16 {
        self.lines
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct AiLogsResponse {
    #[serde(deserialize_with = "lenient::value")]
    pub workload: Option<String>,
    #[serde(deserialize_with = "lenient::list")]
    pub lines: Vec<String>,
    #[serde(deserialize_with = "lenient::value")]
    pub truncated: bool,
}
