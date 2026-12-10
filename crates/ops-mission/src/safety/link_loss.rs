//! The GCS link-loss behaviour (user decision 2026-12-10): the operator picks it per upload, the
//! server never picks it, and `off` and `keep_vehicle` need a confirmation that repeats them.

use serde::{Deserialize, Serialize};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use super::{RawParam, ReadSet, SafetyError};
use crate::plan::{LinkLossPrefill, MissionItem, PrefillAction};

/// What the vehicle does when the GCS link is lost for `gcs_timeout_s` (5..=120).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinkLossChoice {
    Rtl { gcs_timeout_s: u32 },
    Land { gcs_timeout_s: u32 },
    /// Keeps flying the mission; outside it, returns.
    Continue { gcs_timeout_s: u32 },
    /// No GCS link-loss failsafe. A struct variant, so an unknown field is refused.
    Off {},
    /// Leaves the vehicle's values as they are, recorded and compared.
    KeepVehicle {},
}

/// Repeats `off` or `keep_vehicle` to confirm it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmLinkLoss {
    Off,
    KeepVehicle,
}

/// The operator's choice, past the request boundary. Only [`require_link_loss`] makes one.
#[derive(Debug, Clone)]
pub struct OperatorChoice {
    choice: LinkLossChoice,
    confirm: Option<ConfirmLinkLoss>,
}

impl OperatorChoice {
    pub fn choice(&self) -> LinkLossChoice {
        self.choice
    }

    pub fn confirm(&self) -> Option<ConfirmLinkLoss> {
        self.confirm
    }
}

/// The request boundary of the upload and the safety-only push: no choice, a timeout out of
/// range, a missing or stray confirmation are refused here, before anything is read.
pub fn require_link_loss(
    _link_loss: Option<LinkLossChoice>,
    _confirm: Option<ConfirmLinkLoss>,
) -> Result<OperatorChoice, SafetyError> {
    todo!()
}

/// Where the preview's suggestion came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedFrom {
    Plan,
    Builtin,
}

/// The preview's suggestion. A prefill, so never an operator choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct Suggested {
    pub choice: LinkLossPrefill,
    pub source: SuggestedFrom,
}

pub const BUILTIN_SUGGESTION: LinkLossPrefill = LinkLossPrefill {
    action: PrefillAction::Rtl,
    gcs_timeout_s: 10,
};

/// The vehicle's link-loss values as one of the five choices, or as they are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CurrentLinkLoss {
    Choice(LinkLossChoice),
    VehicleSpecific { params: Vec<RawParam> },
}

/// Total over every value the vehicle may hold.
pub fn decode_link_loss(_firmware: Firmware, _read: &ReadSet) -> CurrentLinkLoss {
    todo!()
}

/// A warning the upload request acknowledges in `ack_warnings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AckWarning {
    MissionEndIgnoresLinkLoss,
}

/// The link-loss values the vehicle flies with after the push: the values written, or for
/// `keep_vehicle` the values read. ArduPilot `FS_GCS_ENABLE` and `FS_OPTIONS`, PX4 `NAV_DLL_ACT`
/// and `COM_DLL_EXCEPT`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkLossValues {
    pub action: i64,
    pub exceptions: i64,
}

/// Whether a mission ending with `end` leaves the vehicle where `effective` ignores a lost GCS
/// link for good. `rtl_alt_final` is ArduPilot's final return altitude in metres.
pub fn mission_end_ignores_link_loss(
    _firmware: Firmware,
    _effective: &LinkLossValues,
    _end: &MissionItem,
    _rtl_alt_final: Option<f64>,
) -> bool {
    todo!()
}
