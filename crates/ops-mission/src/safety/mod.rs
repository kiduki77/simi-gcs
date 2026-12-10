//! Mission safety settings (spec MIS-38, appendix C-8). [`prepare_safety`] reads the vehicle and
//! judges the operator's choice and the plan's profile against it without writing anything;
//! [`push_safety`] writes what differs, reads everything back, and keeps the last verified push
//! for [`verify_safety`], which every GCS mission entry runs before it goes out.
//!
//! - [`link_loss`]: the operator's link-loss choice, its request boundary, and the vehicle's
//!   current values decoded.
//! - [`params`]: the firmware tables, one row per parameter name.
//! - [`read`]: reads with retries.
//! - [`turns`]: one fair turn per vehicle for previews, pushes, checks and readiness reads.
//! - [`push`]: the write phase and what it records.
//! - [`verify`]: the stored verification and the check before a mission entry.
//! - [`rtl`]: the straight returns against the terrain.
//! - [`http`]: the preview and safety-only push routes.

pub mod http;
pub mod link_loss;
pub mod params;
pub mod push;
pub mod read;
pub mod rtl;
pub mod turns;
pub mod verify;

use std::collections::{BTreeMap, BTreeSet};

use ops_api::link::BoxFuture;
use ops_api::{
    Blocker, FenceName, LinkEpoch, LinkUnavailable, MissionError, ParamError, ParamName,
    ParamReading, Sysid,
};
use serde::{Deserialize, Serialize};
use simi_http::{DomainError, Params};
use simi_mavlink::{CodecError, Firmware, FirmwareVersion, ParamEncodeError, ParamType, ParamValue};
use utoipa::ToSchema;

use crate::plan::{FenceAction, MissionItem, PlanPoint, RallyPoint, SafetyProfile};

pub use link_loss::{
    AckWarning, BUILTIN_SUGGESTION, ConfirmLinkLoss, CurrentLinkLoss, LinkLossChoice,
    LinkLossValues, OperatorChoice, Suggested, SuggestedFrom, decode_link_loss,
    mission_end_ignores_link_loss, require_link_loss,
};
pub use params::{ParamWrite, RowOutcome, SafetyField, Wanted};
pub use push::{
    AppliedFence, AppliedLinkLoss, AppliedParam, AppliedRally, Compared, ExactValue, ItemOutcome,
    ItemState, OnboardChange, SafetyApplied, SafetyFailure, SafetyPushed, push_safety,
};
pub use read::{IN_FLIGHT_PAUSE, PARAM_TRIES, ReadCause, ReadFailure, read_names};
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleIdentity {
    pub firmware: Firmware,
    pub version: Option<FirmwareVersion>,
    pub epoch: LinkEpoch,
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

    fn download_rally(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>>;

    fn upload_rally(
        &self,
        sysid: Sysid,
        points: Vec<RallyPoint>,
    ) -> BoxFuture<'_, Result<(), RallyFault>>;

    /// Whether the vehicle already holds these fences with this breach action.
    fn fence_holds(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum RallyFault {
    Transfer(MissionError),
    /// The download arrived and could not be decoded (spec A-24).
    Decode(CodecError),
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

/// One parameter as read, for responses and records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RawParam {
    pub name: String,
    pub value: ExactValue,
}

/// The firmware a record or response names: `"ardupilot"` or `"px4"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum FirmwareName {
    #[serde(rename = "ardupilot")]
    ArduPilot,
    #[serde(rename = "px4")]
    Px4,
}

/// What [`prepare_safety`] judged: everything a push writes, compares and records. Dropping it
/// gives up the vehicle's turn.
pub struct SafetyPlan {
    pub effective: EffectiveSafety,
    pub warnings: Vec<SafetyWarning>,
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
    },
    Px4 {
        return_alt_m: f64,
        descend_alt_m: f64,
        cone_deg: u8,
        rtl_type: i32,
    },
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetKind {
    Home,
    Rally { index: usize },
    MissionLanding { step: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum SafetyWarning {
    /// The mission ends where the link-loss settings ignore a lost GCS link for good. Needs the
    /// operator's acknowledgement.
    MissionEndIgnoresLinkLoss { end_step: String },
    NoGcsFailsafe,
    GcsFailsafeInert,
    RcReceiverFailsafeFlagIgnored,
    /// A safety-only push while the vehicle holds a mission: that mission was not judged against
    /// these values.
    MissionOnVehicle,
}

impl SafetyWarning {
    pub fn ack(&self) -> Option<AckWarning> {
        todo!()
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
}

impl DomainError for SafetyError {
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

/// Reads the vehicle and judges `profile` and the operator's `choice` against it. Writes nothing.
/// `mission` is what the vehicle will fly, head, lane and tail, when the push goes with a mission
/// upload; `fences` the fences the onboard fence carries. Holds the vehicle's turn, which the plan
/// keeps until it is pushed or dropped.
pub async fn prepare_safety(
    _vehicle: &dyn SafetyVehicle,
    _turns: &VehicleTurns,
    _sysid: Sysid,
    _profile: &SafetyProfile,
    _choice: OperatorChoice,
    _mission: Option<&[MissionItem]>,
    _fences: &[FenceName],
) -> Result<SafetyPlan, SafetyError> {
    todo!()
}

/// The same reads and judgment as [`prepare_safety`], as a response. `choice` is the request's;
/// without one the suggestion is planned.
#[expect(clippy::too_many_arguments, reason = "the preview takes what prepare takes")]
pub async fn preview_safety(
    _vehicle: &dyn SafetyVehicle,
    _turns: &VehicleTurns,
    _sysid: Sysid,
    _profile: &SafetyProfile,
    _choice: Option<LinkLossChoice>,
    _suggested: Suggested,
    _mission: Option<&[MissionItem]>,
    _fences: &[FenceName],
) -> Result<SafetyPreview, SafetyError> {
    todo!()
}
