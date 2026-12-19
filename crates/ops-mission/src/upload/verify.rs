//! `POST /vehicles/{sysid}/mission/verify` (MIS-24, G4-10): the vehicle's mission read back and
//! compared, wire against wire, with the newest upload row it may hold. The verdict is kept on
//! that row as `last_verify`.

use serde::Serialize;
use utoipa::ToSchema;

use super::{MissionUploadRecord, UploadedItem};

/// What one verify found. `first_seq` is a wire seq: on ArduPilot the plan item's index plus one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VerifyResult {
    Match,
    Differs { first_seq: u32 },
    NoRecord,
}

/// A verdict as an upload row keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Verdict {
    Match,
    Differs { first_seq: u32 },
}

/// The last finished verify of one upload row. It speaks only for that row.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LastVerify {
    pub result: Verdict,
    /// Unix milliseconds.
    pub at_ms: i64,
    /// The user name of who verified.
    pub actor: String,
}

/// The mission as the vehicle answered it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReadMission {
    /// Every MISSION_ITEM_INT with the vehicle's own seq.
    pub wire: Vec<UploadedItem>,
    /// The logical items, `null` when the firmware's codec could not decode the wire.
    pub items: Option<Vec<UploadedItem>>,
    /// The codec's error code when `items` is `null`.
    pub decode_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionVerification {
    pub result: VerifyResult,
    /// The upload row compared with, with its `last_verify` after this verify. `null` when the
    /// vehicle has no row to compare with.
    pub upload: Option<MissionUploadRecord>,
    pub read: ReadMission,
    /// Whether this verify wrote the row's `last_verify`.
    pub recorded: bool,
}
