//! Mission safety settings (spec MIS-38, appendix C-8). [`prepare_safety`] reads the vehicle and
//! judges the operator's choice and the plan's profile against it without writing anything;
//! [`push_safety`] writes what differs, reads everything back, and keeps the last verified push
//! for [`verify_safety`], which every GCS mission entry runs before it goes out.
//!
//! - [`link_loss`]: the operator's link-loss choice, its request boundary, and the vehicle's
//!   current values decoded.
//! - [`table`]: the judged-premise table of each release.
//! - [`params`]: the writes, and which names the vehicle lists.
//! - [`read`]: reads with retries.
//! - [`turns`]: one fair turn per vehicle for previews, pushes, checks and readiness reads.
//! - [`push`]: the write phase and what it records.
//! - [`verify`]: the stored verification and the check before a mission entry.
//! - [`rtl`]: the straight returns against the terrain.
//! - [`fence_rtl`]: the straight returns against the fences.
//! - [`http`]: the preview and safety-only push routes.

pub mod fence_rtl;
pub mod http;
mod judge;
pub mod link_loss;
pub mod params;
pub mod push;
pub mod read;
pub mod rtl;
pub mod table;
pub mod turns;
pub mod verify;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use ops_api::link::BoxFuture;
use ops_api::{
    Blocker, FenceName, LinkEpoch, LinkUnavailable, MissionError, ParamError, ParamName,
    ParamReading, Sysid,
};
use serde::{Deserialize, Serialize};
use simi_http::{DomainError, Params};
use simi_mavlink::{
    CodecError, Firmware, FirmwareBuild, FirmwareVersion, ParamEncodeError, ParamType, ParamValue,
};
use utoipa::ToSchema;

use crate::plan::{FenceAction, MissionItem, PlanAltitude, PlanPoint, RallyPoint, SafetyProfile};

pub use fence_rtl::{FenceHash, FenceSet, FenceShape, UnknownFenceItems};
pub use link_loss::{
    AckWarning, BUILTIN_SUGGESTION, ConfirmLinkLoss, CurrentLinkLoss, LinkLossChoice,
    LinkLossValues, OperatorChoice, Suggested, SuggestedFrom, decode_link_loss,
    mission_end_ignores_link_loss, require_link_loss,
};
pub use params::{ParamWrite, RowOutcome, SafetyField, Wanted};
pub use push::{
    AppliedBuild, AppliedFence, AppliedLinkLoss, AppliedParam, AppliedRally, Compared, ExactValue,
    HeldPush, ItemOutcome, ItemState, OnboardChange, SafetyApplied, SafetyFailure, SafetyPushed,
    push_safety,
};
pub use read::{IN_FLIGHT_PAUSE, PARAM_TRIES, READ_BURST, ReadCause, ReadFailure, read_names};
pub use rtl::px4_return_amsl;
pub use turns::{Busy, Holder, TURN_WAIT, Turn, VehicleTurns};
pub use verify::{PASS_REUSE, PassCache, Reuse, VERIFY_DEADLINE, verify_safety};

/// The margin a straight return keeps over the highest ground under it: GLO-30's vertical error
/// and the trees and buildings over a DSM (coordinator decision C4).
pub const RTL_CLEARANCE_M: f64 = 10.0;

/// The read side of a vehicle. The start check needs nothing more.
pub trait SafetyReader: Send + Sync {
    /// The firmware of the current link epoch and, once AUTOPILOT_VERSION came, its version.
    /// `None` for a vehicle the fleet does not know.
    fn identity(&self, sysid: Sysid) -> Option<VehicleIdentity>;

    /// One read of one parameter, by name. Retries belong to [`read_names`].
    fn read_param(
        &self,
        sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>>;

    /// Whether the vehicle's latest fresh battery report carries a remaining percentage. `false`
    /// when it carries none or no fresh report came (Q32, Q33).
    fn battery_remaining_reported(&self, sysid: Sysid) -> bool;

    fn download_rally(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>>;

    /// The onboard fence item set as the vehicle stores it (G4-37).
    fn download_fence(&self, sysid: Sysid) -> BoxFuture<'_, Result<FenceSet, MissionError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleIdentity {
    pub firmware: Firmware,
    pub version: Option<FirmwareVersion>,
    pub epoch: LinkEpoch,
    /// From the same AUTOPILOT_VERSION frame as `version`: present whenever `version` is.
    pub build: Option<FirmwareBuild>,
}

/// Everything a push touches on a vehicle. The assembly implements it over `fleet-setup`,
/// `ops-link` and `ops-vehicle`.
pub trait SafetyVehicle: SafetyReader {
    /// The names and types of the vehicle's parameter list in the current epoch.
    fn param_index(&self, sysid: Sysid) -> Result<ParamIndex, IndexRefusal>;

    /// `fleet-setup`'s safety write: one write turn, each row read fresh, passed through
    /// `GuardSite::MissionSafetyPush` before every send, and resent while the vehicle still holds
    /// the old value, three sends at most. Stops at the first row that does not land.
    fn write_params(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        writes: Vec<ParamWrite>,
    ) -> BoxFuture<'_, Result<Vec<RowOutcome>, PortError>>;

    fn upload_rally(
        &self,
        sysid: Sysid,
        points: Vec<RallyPoint>,
    ) -> BoxFuture<'_, Result<(), RallyFault>>;

    /// The fence item set an upload of `names` would leave, from the registry (G4-37).
    fn planned_fence(&self, sysid: Sysid, names: Vec<FenceName>) -> Result<FenceSet, FenceFault>;

    /// Whether the vehicle holds the fence item set hashing `expected`, on, with this breach
    /// action.
    fn fence_holds(
        &self,
        sysid: Sysid,
        expected: FenceHash,
        action: FenceAction,
    ) -> BoxFuture<'_, Result<bool, FenceFault>>;

    fn upload_fence(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
        action: FenceAction,
        actor: simi_http::Actor,
    ) -> BoxFuture<'_, Result<(), FenceFault>>;

    /// Whether the vehicle holds a mission now. A safety-only push warns when it does, since that
    /// mission was not judged against the values pushed.
    fn mission_on_vehicle(&self, sysid: Sysid) -> BoxFuture<'_, Result<bool, MissionError>>;

    /// The vehicle's home, once it reported one. Only names the home return target.
    fn home(&self, _sysid: Sysid) -> Option<PlanPoint> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamIndex {
    pub identity: VehicleIdentity,
    pub types: BTreeMap<ParamName, ParamType>,
}

/// Why there is no parameter list to plan on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexRefusal {
    NotLoaded,
    ListBusy,
    ProfileUnresolved,
    VehicleUnsupported { mav_type: u8 },
}

/// Why a write call refused, as a whole or for one row.
#[derive(Debug, Clone, PartialEq)]
pub enum PortError {
    /// Spec appendix B.
    Blocked(Vec<Blocker>),
    EpochChanged,
    NotLoaded,
    ListBusy,
    /// A G5-16 write or batch holds the vehicle's write turn.
    WriteBusy,
    Link(LinkUnavailable),
    Invalid {
        name: ParamName,
        reason: ParamEncodeError,
    },
    /// The read right before the row never answered. Nothing was sent.
    Unread(ParamName),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RallyFault {
    Transfer(MissionError),
    /// The download arrived and could not be decoded (spec A-24).
    Decode(CodecError),
    /// The points went up and what was read back is not what was sent.
    NotVerified,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FenceFault {
    Transfer(MissionError),
    /// The vehicle would breach a fence once it holds it.
    WouldBreach,
    /// The fence went up and what was read back is not what was sent.
    NotVerified,
    /// The fence registry is unread.
    RegistryUnread,
    Blocked(Vec<Blocker>),
}

/// Values read from the vehicle, by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadSet(pub BTreeMap<ParamName, ParamValue>);

impl ReadSet {
    pub fn value(&self, name: &str) -> Option<ParamValue> {
        self.0.get(&ParamName::new(name)?).copied()
    }
}

/// One parameter as read, for responses and records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RawParam {
    pub name: String,
    pub value: ExactValue,
}

impl RawParam {
    pub(crate) fn of(name: &str, value: ParamValue) -> RawParam {
        RawParam {
            name: name.to_owned(),
            value: ExactValue::of(value),
        }
    }
}

/// The firmware a record or response names: `"ardupilot"` or `"px4"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum FirmwareName {
    #[serde(rename = "ardupilot")]
    ArduPilot,
    #[serde(rename = "px4")]
    Px4,
}

impl FirmwareName {
    pub fn of(firmware: Firmware) -> FirmwareName {
        match firmware {
            Firmware::ArduPilot => FirmwareName::ArduPilot,
            Firmware::Px4 => FirmwareName::Px4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            FirmwareName::ArduPilot => "ardupilot",
            FirmwareName::Px4 => "px4",
        }
    }
}

/// `"4.6.3"`.
pub(crate) fn version_text(version: FirmwareVersion) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

/// What [`prepare_safety`] judged: everything a push writes, compares and records. Dropping it
/// gives up the vehicle's turn.
pub struct SafetyPlan {
    pub effective: EffectiveSafety,
    pub warnings: Vec<SafetyWarning>,
    /// What can cut a return of the mission, for [`fence_rtl::judge_return_fences`].
    pub(crate) fences: fence_rtl::ReturnFences,
    /// The judgment found every return inside every acting fence and dropped
    /// `rtl_fence_not_judged`, so an acknowledgement of it is not unexpected (I6).
    pub(crate) fences_settled: bool,
    pub(crate) staged: Staged,
    pub(crate) choice: OperatorChoice,
    pub(crate) turn: Turn,
}

/// What prepare read and planned, for the push to write and compare.
pub(crate) struct Staged {
    pub sysid: Sysid,
    pub firmware: Firmware,
    pub version: FirmwareVersion,
    pub build: FirmwareBuild,
    pub epoch: LinkEpoch,
    pub types: BTreeMap<ParamName, ParamType>,
    /// Every table row, in write order, including those the vehicle already holds.
    pub rows: Vec<ParamWrite>,
    /// The values the judgment used.
    pub judged: ReadSet,
    pub premises: Vec<ParamName>,
    pub recorded: BTreeMap<ParamName, judge::Recorded>,
    pub sealed: BTreeMap<ParamName, judge::Recorded>,
    pub vehicle_link_loss: CurrentLinkLoss,
    pub rally_previous: Vec<RallyPoint>,
    pub fence: Option<FenceStage>,
    /// Without a stage, the hash of the vehicle's fence items as prepare downloaded and judged
    /// them. The read-back requires the vehicle to still hold them.
    pub fence_judged: Option<FenceHash>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FenceStage {
    pub names: Vec<FenceName>,
    pub action: FenceAction,
    /// The vehicle already held them when prepare asked.
    pub held: bool,
    /// The hash of the planned fence items prepare judged. The read-back requires the vehicle to
    /// hold these, never the registry's fences as they are by then.
    pub judged: FenceHash,
}

impl Staged {
    /// The value `row` leaves on the vehicle when it lands on `current`.
    pub(crate) fn landed(
        &self,
        row: &ParamWrite,
        current: ParamValue,
    ) -> Result<ParamValue, SafetyError> {
        landed(self.firmware, &self.types, row, current)
    }

    /// The bits of `name` compared: what its row owns and what is recorded.
    pub(crate) fn compared(&self, row: Option<&ParamWrite>, name: &ParamName) -> Compared {
        let recorded = self.recorded.get(name).copied();
        match (row.map(|row| row.wanted), recorded) {
            (Some(Wanted::Value(_)), _) | (None, Some(judge::Recorded::Whole) | None) => {
                Compared::Whole
            }
            (Some(Wanted::Bits { mask, .. }), Some(judge::Recorded::Bits(bits))) => {
                Compared::Bits {
                    owned: mask,
                    recorded: bits,
                }
            }
            (Some(Wanted::Bits { mask, .. }), _) => Compared::Bits {
                owned: mask,
                recorded: 0,
            },
            (None, Some(judge::Recorded::Bits(bits))) => Compared::Bits {
                owned: 0,
                recorded: bits,
            },
        }
    }
}

/// The safety values the vehicle will fly with once the push lands.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveSafety {
    pub returns: ReturnModel,
    pub rally: Vec<RallyPoint>,
    pub targets: ReturnTargets,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReturnModel {
    ArduPilot {
        rtl_alt_m: f64,
        cone_slope: Option<f64>,
        fence_alt_max_m: Option<f64>,
        /// `RTL_CLIMB_MIN` in metres, 0 or more: the least a return climbs above its start.
        climb_min_m: f64,
    },
    Px4 {
        return_alt_m: f64,
        /// `None` when `RTL_CONE_ANG` is 0 or below.
        cone: Option<Px4Cone>,
        rtl_type: i32,
    },
}

/// The inputs of PX4 1.18's return cone (`navigator/rtl.cpp:601-640`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Px4Cone {
    /// `RTL_CONE_ANG` bound to 1..=89.
    pub half_angle_deg: f64,
    /// `RTL_MIN_DIST`.
    pub min_dist_m: f64,
    /// `NAV_ACC_RAD`.
    pub acc_rad_m: f64,
}

/// Every place the firmware may return to. A superset: which one it picks is not modelled.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReturnTargets {
    pub candidates: Vec<ReturnTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct ReturnTarget {
    pub kind: TargetKind,
    pub at: PlanPoint,
    pub return_alt_m: f64,
    /// The altitude and frame of a mission landing (L10a). `None` for every other target.
    #[serde(skip)]
    pub landing: Option<PlanAltitude>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetKind {
    Home,
    Rally { index: usize },
    MissionLanding { step: usize },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum SafetyWarning {
    /// The mission ends where the link-loss settings ignore a lost GCS link for good. Needs the
    /// operator's acknowledgement.
    MissionEndIgnoresLinkLoss {
        end_step: String,
    },
    NoGcsFailsafe,
    GcsFailsafeInert,
    RcReceiverFailsafeFlagIgnored,
    /// A safety-only push while the vehicle holds a mission: that mission was not judged against
    /// these values.
    MissionOnVehicle,
    /// A fence that can turn on may cut a return this check does not judge (H1 to H5). Needs the
    /// operator's acknowledgement.
    RtlFenceNotJudged,
    /// A return hovers instead of landing until a battery failsafe lands it (M1 to M8). Needs the
    /// operator's acknowledgement.
    RtlHoverForever {
        param: String,
        value: f64,
    },
}

impl SafetyWarning {
    pub fn ack(&self) -> Option<AckWarning> {
        match self {
            Self::MissionEndIgnoresLinkLoss { .. } => Some(AckWarning::MissionEndIgnoresLinkLoss),
            Self::RtlFenceNotJudged => Some(AckWarning::RtlFenceNotJudged),
            Self::RtlHoverForever { .. } => Some(AckWarning::RtlHoverForever),
            _ => None,
        }
    }
}

/// What the preview route answers.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SafetyPreview {
    pub firmware: FirmwareName,
    pub current: CurrentSafety,
    pub suggested: Suggested,
    /// The choice `writes` were planned for: the request's, or the suggestion when it gave none.
    pub choice: LinkLossChoice,
    pub writes: Vec<PlannedWrite>,
    pub warnings: Vec<PreviewWarning>,
    pub targets: ReturnTargets,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CurrentSafety {
    pub link_loss: CurrentLinkLoss,
    pub rc: RcState,
    pub rtl_alt_m: Option<f64>,
    pub battery: Vec<RawParam>,
    pub rally: Vec<RallyPoint>,
    pub fence_action: Option<RawParam>,
    pub gcs_sysid: Option<RawParam>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RcState {
    Enforced,
    NotEnforced { params: Vec<RawParam> },
    Unavailable { param: String, value: i64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlannedWrite {
    pub name: String,
    pub fields: BTreeSet<SafetyField>,
    pub current: ExactValue,
    pub wanted: ExactValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PreviewWarning {
    pub warning: SafetyWarning,
    pub ack_required: bool,
}

/// Why a preview or prepare refused, or a push stopped. Each maps to one code (design 4.5).
#[derive(Debug, Clone, PartialEq)]
pub enum SafetyError {
    LinkLossRequired,
    LinkLossInvalid {
        field: &'static str,
        min: u32,
        max: u32,
    },
    LinkLossConfirmRequired {
        choice: LinkLossChoice,
        warnings: Vec<SafetyWarning>,
    },
    LinkLossConfirmUnexpected {
        choice: LinkLossChoice,
    },
    WarningAckRequired {
        warnings: Vec<AckWarning>,
    },
    WarningAckUnexpected {
        warnings: Vec<AckWarning>,
    },
    FirmwareVersionUnknown {
        firmware: Firmware,
    },
    FirmwareUnsupported {
        firmware: Firmware,
        version: FirmwareVersion,
    },
    ParamMissing {
        field: &'static str,
        names: Vec<ParamName>,
    },
    ParamAmbiguous {
        names: Vec<ParamName>,
    },
    BatteryCapacityUnknown,
    BatteryMonitorUnsuitable {
        monitor: i64,
    },
    BatteryReserveOrder {
        low: f64,
        critical: f64,
        emergency: Option<f64>,
    },
    GcsSysidMismatch {
        vehicle_gcs_sysid: i64,
    },
    RtlAltTypeUnsupported {
        value: i64,
    },
    RcFailsafeUnavailable {
        param: ParamName,
        value: i64,
    },
    RtlTypeUnsupported {
        value: i64,
    },
    /// A premise outside its allowlist (design 4.12).
    ParamUnsupported {
        param: ParamName,
        value: f64,
    },
    /// A return that hovers with no battery failsafe sure to land it (M3, M4).
    RtlHoverUnbounded {
        param: ParamName,
        value: f64,
        cause: HoverCause,
    },
    FenceActionWithoutFences,
    ParamsNotLoaded,
    ParamListBusy,
    ProfileUnresolved,
    VehicleUnsupported {
        mav_type: u8,
    },
    Busy {
        holder: Option<Holder>,
    },
    ReadFailed(ReadFailure),
    RallyUnreadable(RallyFault),
    ValueInvalid {
        name: ParamName,
        reason: ParamEncodeError,
    },
    MaintenanceBlocked {
        blockers: Vec<Blocker>,
    },
    NotVerified {
        item: String,
        wanted: ExactValue,
        read: Option<ExactValue>,
    },
    Unconfirmed {
        item: String,
    },
    RallyFailed(RallyFault),
    FenceFailed(FenceFault),
    EpochChanged,
    WriteBusy,
    MissionBusy,
    Link(LinkUnavailable),
    /// The verification record could not be read or replaced.
    Storage,
}

impl DomainError for SafetyError {
    fn code(&self) -> &'static str {
        match self {
            Self::LinkLossRequired => "link_loss_required",
            Self::LinkLossInvalid { .. } => "link_loss_invalid",
            Self::LinkLossConfirmRequired { .. } => "link_loss_confirm_required",
            Self::LinkLossConfirmUnexpected { .. } => "link_loss_confirm_unexpected",
            Self::WarningAckRequired { .. } => "warning_ack_required",
            Self::WarningAckUnexpected { .. } => "warning_ack_unexpected",
            Self::FirmwareVersionUnknown { .. } => "firmware_version_unknown",
            Self::FirmwareUnsupported { .. } => "safety_firmware_unsupported",
            Self::ParamMissing { .. } => "safety_param_missing",
            Self::ParamAmbiguous { .. } => "safety_param_ambiguous",
            Self::BatteryCapacityUnknown => "battery_capacity_unknown",
            Self::BatteryMonitorUnsuitable { .. } => "battery_monitor_unsuitable",
            Self::BatteryReserveOrder { .. } => "battery_reserve_order",
            Self::GcsSysidMismatch { .. } => "gcs_sysid_mismatch",
            Self::RtlAltTypeUnsupported { .. } => "rtl_alt_type_unsupported",
            Self::RcFailsafeUnavailable { .. } => "rc_failsafe_unavailable",
            Self::RtlTypeUnsupported { .. } => "rtl_type_unsupported",
            Self::ParamUnsupported { .. } => "safety_param_unsupported",
            Self::RtlHoverUnbounded { .. } => "rtl_hover_unbounded",
            Self::FenceActionWithoutFences => "fence_action_without_fences",
            Self::ParamsNotLoaded => "params_not_loaded",
            Self::ParamListBusy => "param_list_busy",
            Self::ProfileUnresolved => "profile_unresolved",
            Self::VehicleUnsupported { .. } => "vehicle_unsupported",
            Self::Busy { .. } => "safety_busy",
            Self::ReadFailed(_) => "safety_read_failed",
            Self::RallyUnreadable(_) => "safety_rally_unreadable",
            Self::ValueInvalid { .. } => "param_value_invalid",
            Self::MaintenanceBlocked { .. } => "maintenance_blocked",
            Self::NotVerified { .. } => "safety_not_verified",
            Self::Unconfirmed { .. } => "safety_unconfirmed",
            Self::RallyFailed(RallyFault::Transfer(MissionError::Busy))
            | Self::FenceFailed(FenceFault::Transfer(MissionError::Busy))
            | Self::MissionBusy => "mission_busy",
            Self::RallyFailed(_) => "safety_rally_failed",
            Self::FenceFailed(_) => "safety_fence_failed",
            Self::EpochChanged => "link_epoch_changed",
            Self::WriteBusy => "param_write_busy",
            Self::Link(reason) => link_code(*reason),
            Self::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Self::LinkLossRequired
            | Self::LinkLossInvalid { .. }
            | Self::LinkLossConfirmUnexpected { .. }
            | Self::WarningAckRequired { .. }
            | Self::WarningAckUnexpected { .. }
            | Self::ValueInvalid { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::FirmwareVersionUnknown { .. }
            | Self::ReadFailed(_)
            | Self::RallyUnreadable(_)
            | Self::Unconfirmed { .. }
            | Self::Storage
            | Self::Link(LinkUnavailable::NoRoute | LinkUnavailable::Congested) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::CONFLICT,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            Self::LinkLossInvalid { field, min, max } => {
                json!({ "field": field, "min": min, "max": max })
            }
            Self::LinkLossConfirmRequired { choice, warnings } => {
                json!({ "choice": choice, "warnings": warnings })
            }
            Self::LinkLossConfirmUnexpected { choice } => json!({ "choice": choice }),
            Self::WarningAckRequired { warnings } | Self::WarningAckUnexpected { warnings } => {
                json!({ "warnings": warnings })
            }
            Self::FirmwareVersionUnknown { firmware } => {
                json!({ "firmware": FirmwareName::of(*firmware) })
            }
            Self::FirmwareUnsupported { firmware, version } => {
                json!({ "firmware": FirmwareName::of(*firmware), "version": version_text(*version) })
            }
            Self::ParamMissing { field, names } => json!({ "field": field, "names": texts(names) }),
            Self::ParamAmbiguous { names } => json!({ "names": texts(names) }),
            Self::BatteryMonitorUnsuitable { monitor } => json!({ "monitor": monitor }),
            Self::BatteryReserveOrder {
                low,
                critical,
                emergency,
            } => match emergency {
                Some(emergency) => {
                    json!({ "low": low, "critical": critical, "emergency": emergency })
                }
                None => json!({ "low": low, "critical": critical }),
            },
            Self::GcsSysidMismatch { vehicle_gcs_sysid } => {
                json!({ "vehicle_gcs_sysid": vehicle_gcs_sysid, "ours": judge::OURS })
            }
            Self::RtlAltTypeUnsupported { value } | Self::RtlTypeUnsupported { value } => {
                json!({ "value": value })
            }
            Self::RcFailsafeUnavailable { param, value } => {
                json!({ "param": param.as_str(), "value": value })
            }
            Self::ParamUnsupported { param, value } => {
                json!({ "param": param.as_str(), "value": value })
            }
            Self::RtlHoverUnbounded {
                param,
                value,
                cause,
            } => json!({ "param": param.as_str(), "value": value, "cause": cause.as_str() }),
            Self::VehicleUnsupported { mav_type } => json!({ "mav_type": mav_type }),
            Self::Busy { holder } => json!({ "holder": holder }),
            Self::ReadFailed(failure) => {
                json!({ "name": failure.name.as_str(), "cause": read_cause(failure.cause) })
            }
            Self::RallyUnreadable(fault) | Self::RallyFailed(fault) => {
                json!({ "cause": rally_cause(fault) })
            }
            Self::FenceFailed(fault) => json!({ "cause": fence_cause(fault) }),
            Self::ValueInvalid { name, reason } => {
                json!({ "name": name.as_str(), "reason": encode_reason(*reason) })
            }
            Self::MaintenanceBlocked { blockers } => json!({
                "blockers": blockers
                    .iter()
                    .map(|blocker| json!({ "sysid": blocker.sysid.get(), "reason": blocker.reason.as_str() }))
                    .collect::<Vec<_>>(),
            }),
            Self::NotVerified { item, wanted, read } => {
                json!({ "item": item, "wanted": wanted, "read": read })
            }
            Self::Unconfirmed { item } => json!({ "item": item }),
            _ => json!({}),
        };
        match value {
            serde_json::Value::Object(map) => map,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// Why a hovering return has no landing (M3, M4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverCause {
    NoBatteryReserve,
    BatteryActionNeverLands,
}

impl HoverCause {
    pub fn as_str(self) -> &'static str {
        match self {
            HoverCause::NoBatteryReserve => "no_battery_reserve",
            HoverCause::BatteryActionNeverLands => "battery_action_never_lands",
        }
    }
}

fn texts(names: &[ParamName]) -> Vec<&str> {
    names.iter().map(ParamName::as_str).collect()
}

pub(crate) fn link_code(reason: LinkUnavailable) -> &'static str {
    match reason {
        LinkUnavailable::NoRoute => "link_down",
        LinkUnavailable::IdentityConflict => "vehicle_identity_conflict",
        LinkUnavailable::IdentityRestricted => "vehicle_identity_restricted",
        LinkUnavailable::SigningPending => "link_signing_pending",
        LinkUnavailable::Congested => "link_congested",
    }
}

fn read_cause(cause: ReadCause) -> &'static str {
    match cause {
        ReadCause::NoResponse => "no_response",
        ReadCause::Link(reason) => link_code(reason),
        ReadCause::Deadline => "deadline",
    }
}

fn mission_cause(error: &MissionError) -> &'static str {
    match error {
        MissionError::LinkUnavailable { reason, .. } => link_code(*reason),
        MissionError::Busy => "mission_busy",
        MissionError::Codec(_) => "codec",
        MissionError::NoResponse { .. } => "no_response",
        MissionError::Rejected { .. } => "rejected",
        MissionError::IncompleteAck { .. } => "incomplete_ack",
    }
}

fn rally_cause(fault: &RallyFault) -> &'static str {
    match fault {
        RallyFault::Transfer(error) => mission_cause(error),
        RallyFault::Decode(_) => "decode",
        RallyFault::NotVerified => "not_verified",
    }
}

fn fence_cause(fault: &FenceFault) -> &'static str {
    match fault {
        FenceFault::Transfer(error) => mission_cause(error),
        FenceFault::WouldBreach => "would_breach",
        FenceFault::NotVerified => "not_verified",
        FenceFault::RegistryUnread => "registry_unread",
        FenceFault::Blocked(_) => "blocked",
    }
}

fn encode_reason(reason: ParamEncodeError) -> &'static str {
    match reason {
        ParamEncodeError::NotFinite => "not_finite",
        ParamEncodeError::NotInteger => "not_integer",
        ParamEncodeError::OutOfRange => "out_of_range",
        ParamEncodeError::NotRepresentable => "not_representable",
    }
}

impl From<IndexRefusal> for SafetyError {
    fn from(refusal: IndexRefusal) -> SafetyError {
        match refusal {
            IndexRefusal::NotLoaded => SafetyError::ParamsNotLoaded,
            IndexRefusal::ListBusy => SafetyError::ParamListBusy,
            IndexRefusal::ProfileUnresolved => SafetyError::ProfileUnresolved,
            IndexRefusal::VehicleUnsupported { mav_type } => {
                SafetyError::VehicleUnsupported { mav_type }
            }
        }
    }
}

impl From<PortError> for SafetyError {
    fn from(error: PortError) -> SafetyError {
        match error {
            PortError::Blocked(blockers) => SafetyError::MaintenanceBlocked { blockers },
            PortError::EpochChanged => SafetyError::EpochChanged,
            PortError::NotLoaded => SafetyError::ParamsNotLoaded,
            PortError::ListBusy => SafetyError::ParamListBusy,
            PortError::WriteBusy => SafetyError::WriteBusy,
            PortError::Link(reason) => SafetyError::Link(reason),
            PortError::Invalid { name, reason } => SafetyError::ValueInvalid { name, reason },
            PortError::Unread(name) => SafetyError::ReadFailed(ReadFailure {
                name,
                cause: ReadCause::NoResponse,
            }),
        }
    }
}

/// The value `row` leaves on the vehicle when it lands on `current`, as the vehicle stores it.
fn landed(
    firmware: Firmware,
    types: &BTreeMap<ParamName, ParamType>,
    row: &ParamWrite,
    current: ParamValue,
) -> Result<ParamValue, SafetyError> {
    let invalid = |reason| SafetyError::ValueInvalid {
        name: row.name.clone(),
        reason,
    };
    let value = match (row.wanted, current) {
        (Wanted::Value(value), _) => value,
        (Wanted::Bits { mask, set }, ParamValue::Int(bits)) => {
            ((bits & !i64::from(mask)) | i64::from(set)) as f64
        }
        (Wanted::Bits { .. }, ParamValue::Real(_)) => {
            return Err(invalid(ParamEncodeError::NotInteger));
        }
    };
    let ty = types
        .get(&row.name)
        .copied()
        .ok_or(invalid(ParamEncodeError::OutOfRange))?;
    params::encodable(firmware, value, ty).map_err(invalid)
}

/// The release whose table judges the vehicle, and its version (Q1, Q2, T15, T16).
pub(crate) fn release_of(
    identity: &VehicleIdentity,
) -> Result<(table::Release, FirmwareVersion), SafetyError> {
    let firmware = identity.firmware;
    let version = identity
        .version
        .ok_or(SafetyError::FirmwareVersionUnknown { firmware })?;
    let release = table::Release::of(firmware, version)
        .ok_or(SafetyError::FirmwareUnsupported { firmware, version })?;
    Ok((release, version))
}

/// Everything prepare and the preview read and judged.
struct Survey {
    identity: VehicleIdentity,
    version: FirmwareVersion,
    build: FirmwareBuild,
    types: BTreeMap<ParamName, ParamType>,
    layout: params::Layout,
    read: ReadSet,
    rows: Vec<ParamWrite>,
    link_loss: LinkLossValues,
    warnings: Vec<SafetyWarning>,
    rally_previous: Vec<RallyPoint>,
    fence: Option<FenceStage>,
    fences: fence_rtl::ReturnFences,
    fence_judged: Option<FenceHash>,
    effective: EffectiveSafety,
}

/// The reads and the judgment prepare and the preview share. `rc_refuses` is false for the
/// preview, which shows an RC failsafe that cannot fire instead of refusing.
async fn survey(
    vehicle: &dyn SafetyVehicle,
    sysid: Sysid,
    profile: &SafetyProfile,
    choice: LinkLossChoice,
    mission: Option<&[MissionItem]>,
    fences: &[FenceName],
    rc_refuses: bool,
) -> Result<Survey, SafetyError> {
    let identity = vehicle
        .identity(sysid)
        .ok_or(SafetyError::Link(LinkUnavailable::NoRoute))?;
    let (_, version) = release_of(&identity)?;
    // The build comes in the version's frame (R20).
    let build = identity.build.ok_or(SafetyError::FirmwareVersionUnknown {
        firmware: identity.firmware,
    })?;
    if profile.fence_action.is_some() && fences.is_empty() {
        return Err(SafetyError::FenceActionWithoutFences);
    }
    let index = vehicle.param_index(sysid)?;
    let layout = params::Layout::of(&index, profile)?;
    let mut read = read_names(vehicle, sysid, &layout.reads(), None)
        .await
        .map_err(SafetyError::ReadFailed)?;
    let second = read_names(vehicle, sysid, &layout.second_reads(&read, profile), None)
        .await
        .map_err(SafetyError::ReadFailed)?;
    read.0.extend(second.0);
    let rows = params::rows(&index, &read, profile, choice)?;
    let link_loss = judge::effective_link_loss(identity.firmware, &rows, &read);
    let mut warnings = judge::judge(&layout, &read, profile, choice, link_loss, rc_refuses)?;
    warnings.extend(judge::hover_bound(&layout, &read, profile)?);
    // Without a remaining percentage the vehicle's battery failsafe never fires (Q32).
    if profile.battery.is_some() && !vehicle.battery_remaining_reported(sysid) {
        return Err(SafetyError::BatteryMonitorUnsuitable {
            monitor: judge::battery_monitor(identity.firmware, &read),
        });
    }
    let rally_previous = vehicle
        .download_rally(sysid)
        .await
        .map_err(SafetyError::RallyUnreadable)?;
    let (fence, planned) = match profile.fence_action {
        Some(action) => {
            let planned = vehicle
                .planned_fence(sysid, fences.to_vec())
                .map_err(SafetyError::FenceFailed)?;
            let held = vehicle
                .fence_holds(sysid, planned.hash.clone(), action)
                .await
                .map_err(SafetyError::FenceFailed)?;
            let stage = FenceStage {
                names: fences.to_vec(),
                action,
                held,
                judged: planned.hash.clone(),
            };
            (Some(stage), Some(planned))
        }
        None => (None, None),
    };
    let (return_fences, fence_judged) = match mission {
        Some(items) => {
            if let Some(warning) = judge::mission_end_warning(&layout, &read, link_loss, items) {
                warnings.insert(0, warning);
            }
            let inputs = fence_rtl::FenceInputs {
                firmware: identity.firmware,
                version,
                layout: &layout,
                read: &read,
                profile,
            };
            let judged = fence_rtl::return_fences(vehicle, sysid, &inputs, planned.as_ref()).await;
            if judged.0 != fence_rtl::ReturnFences::Never {
                warnings.push(SafetyWarning::RtlFenceNotJudged);
            }
            judged
        }
        None => {
            if vehicle.mission_on_vehicle(sysid).await.unwrap_or(true) {
                warnings.push(SafetyWarning::MissionOnVehicle);
            }
            (fence_rtl::ReturnFences::Never, None)
        }
    };
    let rally = if profile.rally.is_empty() {
        rally_previous.clone()
    } else {
        profile.rally.clone()
    };
    let returns = judge::return_model(&layout, &read, profile)?;
    let targets = judge::return_targets(&returns, &rally, mission, vehicle.home(sysid));
    Ok(Survey {
        identity,
        version,
        build,
        types: index.types,
        layout,
        read,
        rows,
        link_loss,
        warnings,
        rally_previous,
        fence,
        fences: return_fences,
        fence_judged,
        effective: EffectiveSafety {
            returns,
            rally,
            targets,
        },
    })
}

/// Reads the vehicle and judges `profile` and the operator's `choice` against it. Writes nothing.
/// `mission` is what the vehicle will fly, head, lane and tail, when the push goes with a mission
/// upload; `fences` the fences the onboard fence carries. Holds the vehicle's turn, which the plan
/// keeps until it is pushed or dropped.
pub async fn prepare_safety(
    vehicle: &dyn SafetyVehicle,
    turns: &VehicleTurns,
    sysid: Sysid,
    profile: &SafetyProfile,
    choice: OperatorChoice,
    mission: Option<&[MissionItem]>,
    fences: &[FenceName],
) -> Result<SafetyPlan, SafetyError> {
    let turn = turns
        .take(sysid, Holder::Push, TURN_WAIT)
        .await
        .map_err(|busy| SafetyError::Busy {
            holder: busy.holder,
        })?;
    let survey = survey(
        vehicle,
        sysid,
        profile,
        choice.choice(),
        mission,
        fences,
        true,
    )
    .await?;
    let comparisons = judge::comparisons(&survey.layout, &survey.read, profile, choice.choice());
    Ok(SafetyPlan {
        effective: survey.effective,
        warnings: survey.warnings,
        fences: survey.fences,
        fences_settled: false,
        staged: Staged {
            sysid,
            firmware: survey.identity.firmware,
            version: survey.version,
            build: survey.build,
            epoch: survey.identity.epoch,
            types: survey.types,
            rows: survey.rows,
            vehicle_link_loss: decode_link_loss(survey.identity.firmware, &survey.read),
            judged: survey.read,
            premises: comparisons.premises,
            recorded: comparisons.recorded,
            sealed: comparisons.sealed,
            rally_previous: survey.rally_previous,
            fence: survey.fence,
            fence_judged: survey.fence_judged,
        },
        choice,
        turn,
    })
}

/// Every value an upload's push of `profile` would leave on the vehicle, read and judged as its
/// prepare does, on a preview turn and without a write. A rehearsal flies with these (G4-27).
pub(crate) struct LeftByPush {
    /// Each row's value as it lands on what the vehicle holds, then each name the push records
    /// without writing, as the vehicle holds it.
    pub params: Vec<(ParamName, ParamValue)>,
    /// The rally points the vehicle holds once the push lands.
    pub rally: Vec<RallyPoint>,
    /// Every place the vehicle may return to once the push lands.
    pub targets: ReturnTargets,
    /// The fences the upload puts on board. Empty when the plan sets no breach action.
    pub onboard_fences: Vec<FenceName>,
}

/// [`LeftByPush`] of an upload of `mission` with the plan's own link-loss suggestion.
pub(crate) async fn left_by_push(
    vehicle: &dyn SafetyVehicle,
    turns: &VehicleTurns,
    sysid: Sysid,
    profile: &SafetyProfile,
    mission: &[MissionItem],
    fences: &[FenceName],
) -> Result<LeftByPush, SafetyError> {
    let _turn = turns
        .take(sysid, Holder::Preview, TURN_WAIT)
        .await
        .map_err(|busy| SafetyError::Busy {
            holder: busy.holder,
        })?;
    let choice = LinkLossChoice::from_prefill(profile.link_loss.unwrap_or(BUILTIN_SUGGESTION));
    let survey = survey(vehicle, sysid, profile, choice, Some(mission), fences, true).await?;
    let comparisons = judge::comparisons(&survey.layout, &survey.read, profile, choice);
    let firmware = survey.identity.firmware;
    let mut params = Vec::new();
    for row in &survey.rows {
        let Some(current) = survey.read.value(row.name.as_str()) else {
            continue;
        };
        params.push((
            row.name.clone(),
            landed(firmware, &survey.types, row, current)?,
        ));
    }
    for name in comparisons.recorded.keys() {
        if survey.rows.iter().any(|row| &row.name == name) {
            continue;
        }
        if let Some(value) = survey.read.value(name.as_str()) {
            params.push((name.clone(), value));
        }
    }
    Ok(LeftByPush {
        params,
        rally: survey.effective.rally,
        targets: survey.effective.targets,
        onboard_fences: survey.fence.map(|stage| stage.names).unwrap_or_default(),
    })
}

/// The same reads and judgment as [`prepare_safety`], as a response. `choice` is the request's;
/// without one the suggestion is planned.
#[expect(
    clippy::too_many_arguments,
    reason = "the preview takes what prepare takes"
)]
pub async fn preview_safety(
    vehicle: &dyn SafetyVehicle,
    turns: &VehicleTurns,
    sysid: Sysid,
    profile: &SafetyProfile,
    choice: Option<LinkLossChoice>,
    suggested: Suggested,
    mission: Option<&[MissionItem]>,
    fences: &[FenceName],
) -> Result<SafetyPreview, SafetyError> {
    let lanes: Vec<&[MissionItem]> = mission.into_iter().collect();
    preview_lanes(
        vehicle, turns, sysid, profile, choice, suggested, &lanes, fences,
    )
    .await
}

/// The preview of a plan whose lanes end differently: one read, the mission-end warning judged
/// for each lane's flight order. The first lane's landings name the return targets.
#[expect(
    clippy::too_many_arguments,
    reason = "the preview takes what prepare takes"
)]
pub(crate) async fn preview_lanes(
    vehicle: &dyn SafetyVehicle,
    turns: &VehicleTurns,
    sysid: Sysid,
    profile: &SafetyProfile,
    choice: Option<LinkLossChoice>,
    suggested: Suggested,
    lanes: &[&[MissionItem]],
    fences: &[FenceName],
) -> Result<SafetyPreview, SafetyError> {
    let _turn = turns
        .take(sysid, Holder::Preview, TURN_WAIT)
        .await
        .map_err(|busy| SafetyError::Busy {
            holder: busy.holder,
        })?;
    let choice = choice.unwrap_or_else(|| LinkLossChoice::from_prefill(suggested.choice));
    let mut survey = survey(
        vehicle,
        sysid,
        profile,
        choice,
        lanes.first().copied(),
        fences,
        false,
    )
    .await?;
    for lane in lanes.iter().skip(1) {
        if let Some(warning) =
            judge::mission_end_warning(&survey.layout, &survey.read, survey.link_loss, lane)
            && !survey.warnings.contains(&warning)
        {
            survey.warnings.insert(0, warning);
        }
    }
    let firmware = survey.identity.firmware;
    let read = &survey.read;
    let raw = |name: &str| Some(RawParam::of(name, read.value(name)?));
    let mut writes = Vec::new();
    for row in &survey.rows {
        let Some(current) = read.value(row.name.as_str()) else {
            continue;
        };
        let wanted = landed(firmware, &survey.types, row, current)?;
        if !push::same(wanted, current) {
            writes.push(PlannedWrite {
                name: row.name.as_str().to_owned(),
                fields: row.fields.clone(),
                current: ExactValue::of(current),
                wanted: ExactValue::of(wanted),
            });
        }
    }
    let gcs_sysid = match &survey.layout.gcs_sysid {
        Some(params::GcsSysid::One(name) | params::GcsSysid::Range { low: name, .. }) => {
            raw(name.as_str())
        }
        None => None,
    };
    let fence_action = match firmware {
        Firmware::ArduPilot => raw("FENCE_ACTION"),
        Firmware::Px4 => raw("GF_ACTION"),
    };
    Ok(SafetyPreview {
        firmware: FirmwareName::of(firmware),
        current: CurrentSafety {
            link_loss: decode_link_loss(firmware, read),
            rc: judge::rc_state(firmware, read),
            rtl_alt_m: judge::vehicle_rtl_alt_m(&survey.layout, read),
            battery: judge::battery_names(firmware)
                .iter()
                .filter_map(|name| raw(name))
                .collect(),
            rally: survey.rally_previous.clone(),
            fence_action,
            gcs_sysid,
        },
        suggested,
        choice,
        writes,
        warnings: survey
            .warnings
            .into_iter()
            .map(|warning| PreviewWarning {
                ack_required: warning.ack().is_some(),
                warning,
            })
            .collect(),
        targets: survey.effective.targets,
    })
}
