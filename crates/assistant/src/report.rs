//! One held sortie's flight report (PLT-36): the sortie detail and its judgment, read through the
//! server's own router as the caller by the two `Read` tools, copied into typed sections, and a
//! short summary whose every number is a fact card citing the report's own rows. Nothing is
//! stored.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::evidence::{DroppedPart, EvidenceGuess, EvidenceRow};
use crate::facts::FactCard;
use crate::turn::{AnsweredBy, ScreenRef};
use crate::{Assistant, AssistantError, Caller};

/// The most bytes read of either answer: the judgment service stores bodies up to 16 MiB.
pub const REPORT_READ_MAX: usize = 16 * 1024 * 1024;
/// How long either read may take.
pub const REPORT_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// What the summary provider is asked, in Korean.
pub const REPORT_ASK: &str = "";

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FlightReportRequest {
    pub device_id: ScreenRef,
    pub sortie_id: ScreenRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FlightReport {
    pub generated_at_ms: i64,
    pub sortie: ReportSortie,
    pub events: ReportEvents,
    pub judgment: ReportJudgment,
    pub summary: ReportSummary,
    /// The rows the summary was asked from: the sections, serialized.
    pub evidence: Vec<EvidenceRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReportSortie {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub origin: String,
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    pub flight_s: Option<u64>,
    pub end_reason: String,
    pub holding: String,
    pub archive_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReportEvents {
    Listed {
        /// In time order.
        events: Vec<ReportEvent>,
        routine_total: usize,
        left_out_total: usize,
    },
    NotReady,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Vehicle,
    Gcs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReportEvent {
    pub at_ms: i64,
    pub source: EventSource,
    pub name: String,
    pub label: Option<String>,
    pub severity: Option<i64>,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportVerdict {
    Pass,
    Warn,
    CannotJudge,
    Incomplete,
    Reshoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportGrade {
    Pass,
    Warn,
    Reshoot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AreaVerdict {
    Pass,
    Warn,
    CannotJudge,
    Reshoot,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReportJudgment {
    Judged(Box<JudgedReport>),
    Pending { started_at_ms: i64 },
    Failed { failed_at_ms: i64 },
    Unavailable { code: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JudgedReport {
    pub computed_at_ms: i64,
    pub root_device_id: String,
    pub root_sortie_id: String,
    pub group_sortie_ids: Vec<String>,
    pub verdict: ReportVerdict,
    pub judged_grade: Option<ReportGrade>,
    pub blocked_capabilities: Vec<String>,
    pub camera_source: String,
    pub target_gsd_cm: Option<f64>,
    pub photo_total: u64,
    pub usable_photo_total: u64,
    pub excluded_photo_total: u64,
    pub photo_issue_total: u64,
    pub shutters_planned: Option<u64>,
    pub missed_shutter_total: Option<u64>,
    pub shutter_seq_gap_total: Option<u64>,
    pub judged_area_m2: u64,
    pub pass_area_m2: u64,
    pub warn_area_m2: u64,
    pub cannot_judge_area_m2: u64,
    pub reshoot_area_m2: u64,
    pub not_flown_area_m2: u64,
    pub area_total: u64,
    pub reshoot_area_total: u64,
    pub reshoot_est_flight_min_total: Option<f64>,
    pub reinspection_flight_total: u64,
    pub remaining_reshoot_area_total: Option<u64>,
    pub remaining_reshoot_area_m2: Option<u64>,
    pub areas: Vec<ReportArea>,
    pub not_flown: Vec<ReportNotFlown>,
    pub checks: Vec<ReportCheck>,
}

/// The cost fields are set only on a reshoot area.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReportArea {
    pub sortie_id: String,
    pub evidence_id: String,
    pub verdict: AreaVerdict,
    pub area_m2: u64,
    pub at_ms: Option<i64>,
    pub finding_total: u64,
    /// The lead finding's metric.
    pub metric: Option<String>,
    pub missed_shutter_total: Option<u64>,
    pub est_flight_min: Option<f64>,
    pub est_batteries: Option<u32>,
    pub remaining_m2: Option<u64>,
    pub closed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReportNotFlown {
    pub evidence_id: String,
    pub area_m2: u64,
    pub line_first: i64,
    pub line_last: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReportCheck {
    pub check: String,
    pub state: String,
    /// The row's `reason`, or the input it is missing.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SummaryUnavailable {
    NoProvider,
    Unreachable,
    RateLimited,
    OutputRejected,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReportSummary {
    Written {
        answered_by: AnsweredBy,
        /// Plain text, shown verbatim and never rendered as Markdown or HTML.
        reply: Option<String>,
        withheld: Option<crate::EvidenceProblem>,
        facts: Vec<FactCard>,
        guesses: Vec<EvidenceGuess>,
        next_checks: Vec<String>,
        dropped: Vec<DroppedPart>,
    },
    Unavailable {
        reason: SummaryUnavailable,
    },
}

impl Assistant {
    /// The report of one held sortie, read as `caller`.
    pub async fn flight_report(
        &self,
        caller: Caller,
        request: FlightReportRequest,
    ) -> Result<FlightReport, AssistantError> {
        let _ = (caller, request);
        todo!("G7-06: read the view and the judgment, build the sections, ask for the summary")
    }
}
