//! The write phase: acknowledgements, parameters, rally points, the onboard fence, then everything
//! read back and compared. Nothing is rolled back; pushing again writes only what still differs.

use std::collections::BTreeSet;

use ops_api::ArmedGuard;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, DomainError, Params};
use simi_store::Store;
use utoipa::ToSchema;

use super::{
    AckWarning, ConfirmLinkLoss, CurrentLinkLoss, FirmwareName, LinkLossChoice, PassCache,
    RawParam, SafetyError, SafetyField, SafetyPlan, SafetyVehicle, SafetyWarning,
};
use crate::plan::{FenceAction, RallyPoint};

/// Proof that every safety value landed and read back. Only [`push_safety`] makes one, and an
/// upload opens its mission transaction only with one.
pub struct SafetyPushed {
    applied: SafetyApplied,
}

impl SafetyPushed {
    pub fn applied(&self) -> &SafetyApplied {
        &self.applied
    }
}

/// What a push left on the vehicle, for the upload record, the verification and the response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SafetyApplied {
    pub firmware: FirmwareName,
    /// `"4.6.3"`. A push never runs without the version.
    pub firmware_version: String,
    /// For information only: unique within one server run.
    pub link_epoch: u64,
    pub params: Vec<AppliedParam>,
    pub link_loss: AppliedLinkLoss,
    /// Names only read, with the values the judgment used. The final read-back found them
    /// unchanged.
    pub premises: Vec<RawParam>,
    pub rally: AppliedRally,
    pub fence: Option<AppliedFence>,
    pub warnings: Vec<SafetyWarning>,
    pub verified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedParam {
    pub name: String,
    pub fields: BTreeSet<SafetyField>,
    pub previous: ExactValue,
    pub value: ExactValue,
    pub wrote: bool,
    pub compared: Compared,
}

/// A parameter value written exactly (`"i4537"`, or `"f"` and the float32 bits in hex) and as a
/// number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExactValue {
    pub exact: String,
    pub value: f64,
}

/// The part of a value the read-back and the start check compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Compared {
    Whole,
    /// The bits the push owns and the bits it recorded without owning.
    Bits { owned: u32, recorded: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedLinkLoss {
    pub choice: LinkLossChoice,
    pub confirm: Option<ConfirmLinkLoss>,
    /// The vehicle's link-loss values as read before the push, decoded.
    pub vehicle: CurrentLinkLoss,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedRally {
    pub previous: Vec<RallyPoint>,
    pub value: Vec<RallyPoint>,
    pub wrote: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedFence {
    pub names: Vec<String>,
    pub action: FenceAction,
    pub wrote: bool,
}

/// A push that stopped: why, how far each item got, and what the vehicle may hold.
#[derive(Debug, Clone, PartialEq)]
pub struct SafetyFailure {
    pub error: SafetyError,
    pub progress: Vec<ItemOutcome>,
    pub onboard: OnboardChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnboardChange {
    Untouched,
    Changed,
    Unknown,
}

/// One parameter name, `rally` or `fence`, and how far it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ItemOutcome {
    pub item: String,
    pub outcome: ItemState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Written,
    Unchanged,
    Failed,
    NotAttempted,
}

impl DomainError for SafetyFailure {
    fn code(&self) -> &'static str {
        todo!()
    }

    fn status(&self) -> axum::http::StatusCode {
        todo!()
    }

    fn params(&self) -> Params {
        todo!()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// Writes `plan`. Each actual write passes the guard right before it; the final read-back must
/// match what was written and what the judgment read. Success replaces the vehicle's verified
/// record.
pub async fn push_safety(
    _vehicle: &dyn SafetyVehicle,
    _guard: &ArmedGuard,
    _store: &Store,
    _cache: &PassCache,
    _plan: SafetyPlan,
    _acks: &[AckWarning],
    _actor: Actor,
) -> Result<SafetyPushed, SafetyFailure> {
    todo!()
}
