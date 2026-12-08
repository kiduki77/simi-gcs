//! Onboard AI contract with the drone agent (`docs/references/onboard_ai_contracts.md` in the old GCS),
//! pinned by `vectors/vectors-ai.json`.
//!
//! Two reading postures, both taken from the old GCS:
//! - What the agent reports about itself (capabilities, control and log replies) is read leniently. A
//!   field of the wrong type, a value out of range, or a word this build does not know reads as unknown
//!   (`None`) and never fails the whole report.
//! - What the GCS sends (deploy and rollback requests, task profiles, control requests) and the deploy
//!   job status are typed after the agent's own pydantic models.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A closed vocabulary: one enum whose serde names are the wire words, plus `ALL` and `as_str` generated
/// from the same list so the vector tests compare the whole set.
macro_rules! vocabulary {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident = $word:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        $vis enum $name {
            $(#[serde(rename = $word)] $variant,)+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word,)+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

mod capabilities;
mod control;
mod deploy;
mod lenient;
mod task_profile;

pub use capabilities::{
    AI_SCHEMA_MAJOR, AiBackend, AiBlock, AiCapability, AiDeployBlock, AiStorage, CapabilityReport,
    CommitState, Compute, DisabledBy, DisabledByActor, DisabledBySource, EngineCacheEntry, Gpu,
    LoadingPhase, Ratio, RuntimeEngine, RuntimeState, SelfTest, Slot, Slots, Video, VideoRelay,
    Workload, WorkloadRuntime,
};
pub use control::{
    ACTOR_ID_MAX, ACTOR_NAME_MAX, AI_LOGS_DEFAULT_LINES, AI_LOGS_MAX_LINES, AiControlRequest,
    AiControlResponse, AiLogsQuery, AiLogsResponse, ControlActor, ControlRefusal,
    ControlRequestError, LogsQueryError, LogsRefusal, REASON_MAX,
};
pub use deploy::{
    ActivationPolicy, AgentReason, AgentState, ApprovalState, DeployJobStatus, DeployKind,
    DeployPolicy, DeployRefusal, DeployRequest, DeploySchema, DeploySource, DownloadPolicy,
    FlightState, GcsJobKind, GcsOnlyState, GcsReason, HistoryRow, JobDownload, JobEngine, JobKind,
    JobSafety, JobTest, LOG_TAIL_MAX_BYTES, LOG_TAIL_MAX_LINES, ParseTicketError, ProbationReport,
    ProbationSelfTest, ProbationVerdict, RollbackKind, RollbackPolicy, RollbackRequest,
    RollbackWhen, Stage, TestItem, TestItemKey, TestItemState, Ticket, TransferRefusal,
    WaitingReason, blob_path, release_path,
};
pub use task_profile::{
    ARMED_APPLY_EXCEPTION_PREFIX, AiSection, FRAME_COORDINATE, MAX_HZ, MAX_REGIONS, NMS_IOU,
    REGION_POINTS, REVISION_MIN, Region, RegionMode, SCORE_THRESHOLD, TASK_PROFILE_PATH, TOP_K,
    TaskProfile, TaskProfileBody, TaskProfileError, TaskProfileOutputs, TaskProfileRoi,
};

/// A word from a closed vocabulary that a newer agent may extend. The old GCS keeps an unknown word as
/// text (`unknown_agent_state`, a reason shown verbatim) instead of refusing the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Word<T> {
    Known(T),
    Unknown(String),
}

impl<T: Copy> Word<T> {
    pub fn known(&self) -> Option<T> {
        match self {
            Self::Known(word) => Some(*word),
            Self::Unknown(_) => None,
        }
    }
}

/// `^[A-Za-z0-9._:-]{8,128}$`, the agent's idempotency key for deploy, rollback, and control requests.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RequestId(String);

/// The text does not match the agent's request id pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseRequestIdError;

impl fmt::Display for ParseRequestIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a request id is 8 to 128 of A-Z a-z 0-9 . _ : -")
    }
}

impl std::error::Error for ParseRequestIdError {}

impl RequestId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RequestId {
    type Error = ParseRequestIdError;

    fn try_from(text: String) -> Result<Self, ParseRequestIdError> {
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte);
        if (8..=128).contains(&text.len()) && text.bytes().all(allowed) {
            Ok(Self(text))
        } else {
            Err(ParseRequestIdError)
        }
    }
}

impl From<RequestId> for String {
    fn from(id: RequestId) -> Self {
        id.0
    }
}
