//! `POST /vehicles/{sysid}/mission/resume` (MIS-26, G4-12): a PX4 vehicle that landed and
//! disarmed with its mission unfinished flies it again from the item the FC stopped at, rewound to
//! the start of a survey line. The mission on board is read and compared with the newest upload
//! first, the paths of flying neighbours are checked, and the item the operator saw must be the
//! item judged. The vehicle port runs the steps and the result is audited with the sysid.

use axum::http::StatusCode;
use ops_api::{Armed, ArmedBasis, MissionState, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, ApiError, Params};
use simi_mavlink::{ModeCategory, Profile};
use utoipa::ToSchema;

use super::http::UploadApi;
use crate::plan::PlanPoint;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeRequest {
    /// The item the operator saw as the resume item: the plan's `resume_item`.
    pub from_item: u16,
    /// The operator resumes a mission this GCS has no upload record of.
    #[serde(default)]
    pub confirm_unverified: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionResumed {
    pub plan: ResumePlan,
    /// The steps that went out, in order.
    pub steps: Vec<ResumeStep>,
}

/// Where the mission resumes. Item numbers are PX4 wire seqs.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ResumePlan {
    pub resume_item: u16,
    /// MISSION_CURRENT's item.
    pub fc_item: u16,
    /// `fc_item` when the resume item was rewound to a line start, `null` otherwise.
    pub rewound_from: Option<u16>,
    /// The survey line the resume item is on, from 1. `null` outside every line.
    pub line: Option<u32>,
    /// Lines that end at or after the resume item.
    pub lines_remaining: u32,
    pub total_lines: u32,
    pub verification: ResumeVerification,
    /// The upload row the vehicle's mission matched. `null` when `unverified`.
    pub upload_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeVerification {
    Match,
    Unverified,
}

/// One step of a resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeStep {
    SetCurrent,
    SetMode,
    Arm,
    MissionStart,
}

/// The vehicle and every other vehicle of the fleet, as one judgement reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeView {
    pub own: VehicleView,
    pub others: Vec<VehicleView>,
}

/// One vehicle at the caller's `now`. Every value is fresh at `now` but `armed_last` and `home`;
/// a vehicle whose observations are not trusted shows nothing but `trusted: false`.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleView {
    pub sysid: Sysid,
    pub profile: Profile,
    pub trusted: bool,
    pub armed_fresh: Option<Armed>,
    /// The last armed value however old.
    pub armed_last: Option<Armed>,
    pub armed_basis: Option<ArmedBasis>,
    pub mode: Option<ModeCategory>,
    /// MISSION_CURRENT's seq and mission state.
    pub mission: Option<(u16, MissionState)>,
    pub position: Option<PlanPoint>,
    pub alt_above_home_m: Option<f64>,
    /// The vehicle's HOME_POSITION as the snapshot keeps it.
    pub home: Option<PlanPoint>,
}

/// A step the vehicle port could not finish: the step's own error as the response carries it,
/// and the steps that went through before it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeStepFailure {
    pub step: ResumeStep,
    pub sent: Vec<ResumeStep>,
    pub code: &'static str,
    pub status: StatusCode,
    pub params: Params,
}

/// Every step from the vehicle's view to the audited result, in the order of the design (§3).
/// The caller holds the vehicle's upload slot and runs this to its end even when its own caller
/// leaves.
pub(crate) async fn resume(
    _api: &UploadApi,
    _sysid: Sysid,
    _actor: Actor,
    _request: ResumeRequest,
) -> Result<MissionResumed, ApiError> {
    todo!("G4-12: the resume judgement")
}
