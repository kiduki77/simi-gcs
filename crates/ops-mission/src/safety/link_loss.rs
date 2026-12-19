//! The GCS link-loss behaviour (user decision 2026-12-10): the operator picks it per upload, the
//! server never picks it, and `off` and `keep_vehicle` need a confirmation that repeats them.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use simi_mavlink::{Firmware, ParamValue};
use utoipa::ToSchema;

use super::{RawParam, ReadSet, SafetyError, SafetyWarning};
use crate::plan::{LinkLossPrefill, MissionItem, PrefillAction};

/// What the vehicle does when the GCS link is lost for `gcs_timeout_s` (5..=120).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinkLossChoice {
    Rtl {
        gcs_timeout_s: u32,
    },
    Land {
        gcs_timeout_s: u32,
    },
    /// Keeps flying the mission; outside it, returns.
    Continue {
        gcs_timeout_s: u32,
    },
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
    link_loss: Option<LinkLossChoice>,
    confirm: Option<ConfirmLinkLoss>,
) -> Result<OperatorChoice, SafetyError> {
    let choice = link_loss.ok_or(SafetyError::LinkLossRequired)?;
    match (choice.confirmation(), confirm) {
        (None, None) => {}
        (None, Some(_)) => return Err(SafetyError::LinkLossConfirmUnexpected { choice }),
        (Some(wanted), Some(given)) if wanted == given => {}
        (Some(_), _) => {
            let warnings = match choice {
                LinkLossChoice::Off {} => vec![SafetyWarning::NoGcsFailsafe],
                _ => Vec::new(),
            };
            return Err(SafetyError::LinkLossConfirmRequired { choice, warnings });
        }
    }
    if let Some(seconds) = choice.gcs_timeout_s()
        && !GCS_TIMEOUT_S.contains(&seconds)
    {
        return Err(SafetyError::LinkLossInvalid {
            field: "gcs_timeout_s",
            min: *GCS_TIMEOUT_S.start(),
            max: *GCS_TIMEOUT_S.end(),
        });
    }
    Ok(OperatorChoice { choice, confirm })
}

/// Where ArduPilot's 2..120 s and PX4's 5..300 s overlap.
pub(crate) const GCS_TIMEOUT_S: RangeInclusive<u32> = 5..=120;

impl LinkLossChoice {
    /// The timeout of the three choices that act on a lost link.
    pub fn gcs_timeout_s(self) -> Option<u32> {
        match self {
            Self::Rtl { gcs_timeout_s }
            | Self::Land { gcs_timeout_s }
            | Self::Continue { gcs_timeout_s } => Some(gcs_timeout_s),
            Self::Off {} | Self::KeepVehicle {} => None,
        }
    }

    /// The confirmation `off` and `keep_vehicle` need.
    fn confirmation(self) -> Option<ConfirmLinkLoss> {
        match self {
            Self::Off {} => Some(ConfirmLinkLoss::Off),
            Self::KeepVehicle {} => Some(ConfirmLinkLoss::KeepVehicle),
            _ => None,
        }
    }

    pub(crate) fn from_prefill(prefill: LinkLossPrefill) -> LinkLossChoice {
        let gcs_timeout_s = prefill.gcs_timeout_s;
        match prefill.action {
            PrefillAction::Rtl => Self::Rtl { gcs_timeout_s },
            PrefillAction::Land => Self::Land { gcs_timeout_s },
            PrefillAction::Continue => Self::Continue { gcs_timeout_s },
        }
    }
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
pub fn decode_link_loss(firmware: Firmware, read: &ReadSet) -> CurrentLinkLoss {
    let names = link_loss_names(firmware);
    let value = |name: &str| read.value(name);
    let [action, timeout, exceptions] = names.map(value);
    let decoded = match (action, timeout, exceptions) {
        (Some(ParamValue::Int(0)), _, _) => Some(LinkLossChoice::Off {}),
        (Some(ParamValue::Int(action)), Some(timeout), Some(ParamValue::Int(bits))) => {
            whole_seconds(timeout).and_then(|gcs_timeout_s| match firmware {
                Firmware::ArduPilot => decode_ardupilot(action, gcs_timeout_s, bits),
                Firmware::Px4 => decode_px4(action, gcs_timeout_s, bits),
            })
        }
        _ => None,
    };
    match decoded {
        Some(choice) => CurrentLinkLoss::Choice(choice),
        None => CurrentLinkLoss::VehicleSpecific {
            params: names
                .iter()
                .filter_map(|name| Some(RawParam::of(name, value(name)?)))
                .collect(),
        },
    }
}

/// `FS_GCS_ENABLE` 1 or 5; `FS_OPTIONS` bit1 continues in Auto, bit4 ignores the loss in the
/// pilot modes and, on 4.5 and 4.6, in BRAKE.
fn decode_ardupilot(action: i64, gcs_timeout_s: u32, bits: i64) -> Option<LinkLossChoice> {
    if bits & AP_GCS_PILOT_MODES != 0 {
        return None;
    }
    let continues = bits & AP_GCS_CONTINUE_AUTO != 0;
    match (action, continues) {
        (1, false) => Some(LinkLossChoice::Rtl { gcs_timeout_s }),
        (1, true) => Some(LinkLossChoice::Continue { gcs_timeout_s }),
        (5, false) => Some(LinkLossChoice::Land { gcs_timeout_s }),
        _ => None,
    }
}

/// `NAV_DLL_ACT` 2 or 3; `COM_DLL_EXCEPT` bit0 continues the mission, bit1 and bit2 are not a
/// choice's.
fn decode_px4(action: i64, gcs_timeout_s: u32, bits: i64) -> Option<LinkLossChoice> {
    match (action, bits & PX4_DLL_CHOICE_BITS) {
        (2, 0) => Some(LinkLossChoice::Rtl { gcs_timeout_s }),
        (2, 0b001) => Some(LinkLossChoice::Continue { gcs_timeout_s }),
        (3, 0) => Some(LinkLossChoice::Land { gcs_timeout_s }),
        _ => None,
    }
}

/// A timeout the choices can carry: whole seconds within [`GCS_TIMEOUT_S`].
fn whole_seconds(value: ParamValue) -> Option<u32> {
    let seconds = match value {
        ParamValue::Int(seconds) => seconds as f64,
        ParamValue::Real(seconds) => f64::from(seconds),
    };
    (seconds.fract() == 0.0 && seconds >= 0.0 && seconds <= f64::from(u32::MAX))
        .then_some(seconds as u32)
        .filter(|seconds| GCS_TIMEOUT_S.contains(seconds))
}

/// The action, timeout and exception names of the GCS link loss.
pub(crate) fn link_loss_names(firmware: Firmware) -> [&'static str; 3] {
    match firmware {
        Firmware::ArduPilot => ["FS_GCS_ENABLE", "FS_GCS_TIMEOUT", "FS_OPTIONS"],
        Firmware::Px4 => ["NAV_DLL_ACT", "COM_DL_LOSS_T", "COM_DLL_EXCEPT"],
    }
}

/// ArduPilot `FS_OPTIONS` bit1: a lost GCS link continues the mission in Auto.
pub(crate) const AP_GCS_CONTINUE_AUTO: i64 = 0b1_0;
/// ArduPilot `FS_OPTIONS` bit4: a lost GCS link is ignored in the pilot modes.
pub(crate) const AP_GCS_PILOT_MODES: i64 = 0b1_0000;
/// PX4 `COM_DLL_EXCEPT` bit0 Mission, bit1 Auto modes, bit2 Offboard.
pub(crate) const PX4_DLL_CHOICE_BITS: i64 = 0b111;

/// A warning the upload request acknowledges in `ack_warnings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AckWarning {
    MissionEndIgnoresLinkLoss,
    RtlFenceNotJudged,
    RtlHoverForever,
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
    firmware: Firmware,
    effective: &LinkLossValues,
    end: &MissionItem,
    rtl_alt_final: Option<f64>,
) -> bool {
    if effective.action == 0 {
        return false;
    }
    match firmware {
        // A finished mission loiters in Auto (R-A6), and an RTL item with a final altitude above
        // zero hovers there in Auto (R-A18): bit1 ignores the lost link for good.
        Firmware::ArduPilot => {
            let lands = match end {
                MissionItem::Land => true,
                MissionItem::Rtl => rtl_alt_final.is_some_and(|m| m <= 0.0),
                _ => false,
            };
            effective.exceptions & AP_GCS_CONTINUE_AUTO != 0 && !lands
        }
        // A finished mission becomes AUTO_LOITER, bit1's (R-X14); an unlimited loiter stays in
        // the mission, bit0's.
        Firmware::Px4 => {
            effective.exceptions & 0b010 != 0
                || (effective.exceptions & 0b001 != 0
                    && matches!(end, MissionItem::LoiterUnlimited { .. }))
        }
    }
}
