//! One held sortie's flight report (PLT-36): the sortie detail and its judgment, read through the
//! server's own router as the caller by the two `Read` tools, copied into typed sections, and a
//! short summary whose every number is a fact card citing the report's own rows. Nothing is
//! stored.
//!
//! The sections are the allowlist: the provider gets their serialization as rows and nothing
//! else, so a coordinate, a file path, a GCS event's params or an event's detail never reaches
//! it, and it gets no tools.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_http::Role;
use simi_secrets::Secret;
use utoipa::ToSchema;

use crate::evidence::{self, DroppedPart, EvidenceGuess, EvidenceRow};
use crate::facts::{FactCard, FactSource};
use crate::provider::{INSTRUCTIONS, ProviderFailure, ProviderRequest};
use crate::settings::TaskKind;
use crate::tools::{Sent, ToolKind, Toolbox};
use crate::turn::{self, AnsweredBy, ScreenRef};
use crate::{Assistant, AssistantError, Caller, Fleet, TURN_TIMEOUT, now_ms};

/// The most bytes read of either answer: the judgment service stores bodies up to 16 MiB.
pub const REPORT_READ_MAX: usize = 16 * 1024 * 1024;
/// How long either read may take.
pub const REPORT_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// What the summary provider is asked, in Korean.
pub const REPORT_ASK: &str = concat!(
    "이 행들은 소티 하나의 비행 보고서다. report/sortie는 소티, report/vehicle은 그 기체, ",
    "report/events는 눈에 띄는 사건, report/judgment는 촬영 판정이다. 표와 값은 보고서가 이미 ",
    "보여 준다. 당신은 요약 문단(reply), 추정(guesses), 후속 확인(next_checks)만 쓴다.\n",
    "- 요약 문단은 짧게 쓴다. 소티(기체, 끝난 방식), 눈에 띄는 사건(경고 이상의 기체 메시지, ",
    "페일세이프, 거부된 명령, 모드 변경, GCS가 보낸 명령), 촬영 판정(종합 판정, 재촬영 구역과 ",
    "비용, 날지 않은 줄, 판정을 막은 능력) 순서로 쓴다.\n",
    "- 값은 글에 쓰지 않는다. 핵심 값만 골라 facts에 단다. 글에 칸 이름(reshoot_area_m2 같은 ",
    "값 낱말)을 쓰지 않고 운용자 말로 쓴다. 기체는 report/vehicle의 sysid로 {{vehicle:N}}이라 ",
    "쓴다.\n",
    "- report/events의 state가 not_ready면 사건을 아직 읽지 못했다고 쓴다. left_out_total이 ",
    "있으면 사건을 다 싣지 못했다고 쓴다.\n",
    "- 촬영 판정은 report/judgment의 state부터 본다. judged면 verdict가 종합 판정이다(pass 통과, ",
    "warn 주의, cannot_judge 판정 불가, incomplete 날지 않은 줄이 남음, reshoot 재촬영). pass일 ",
    "때만 잘 찍혔다고 쓴다. 판정 불가는 통과가 아니고 확인하지 못했다는 뜻이다. judged_grade는 ",
    "판정한 곳만 본 등급이고 blocked_capabilities는 판정을 막은 기체 능력이다. 둘을 같이 쓰고 ",
    "통과로 쓰지 않는다. pending이면 판정을 계산하는 중이니 잠시 뒤 보고서를 다시 만들라고 쓰고, ",
    "failed면 계산에 실패했다고, unavailable이면 판정을 읽지 못했다고 쓴다. 셋 다 통과나 문제 ",
    "없음으로 쓰지 않는다. report/judgment/checks 행의 state가 partial이나 not_available이면 ",
    "문제 없음으로 쓰지 않는다.\n",
    "- 재촬영 구역(verdict가 reshoot인 report/judgment/areas 행)은 이유(metric)와 비용",
    "(missed_shutter_total, est_flight_min, est_batteries)을 같이 든다. 합계는 ",
    "reshoot_area_total, reshoot_est_flight_min_total이다. 날지 않은 줄(report/judgment/",
    "not_flown, not_flown_area_m2)은 재촬영이 아니라 임무를 이어 날 일이라고 쓴다.\n",
    "- group_sortie_ids에 소티가 둘 이상이면 판정은 이어 난 소티 묶음 전체를 본 것이다. 판정의 ",
    "합계와 구역은 이 소티만의 것이 아니라 묶음의 것이라고 쓴다. 구역 행의 sortie_id가 그 구역의 ",
    "소티다.\n",
    "- 기록에 없는 일(착륙 사유, 날씨, 바람, 임무 목적, 카메라 고장)은 지어내지 않는다. 원인 ",
    "해석은 추정(guesses)에만 쓰고 근거 facts를 단다.",
);

const VIEW_TOOL: &str = "ops_sortie_view";
const JUDGMENT_TOOL: &str = "ops_sortie_judgment";
/// Events listed at most (the old report's `MAX_SHOWN_EVENTS`).
const MAX_LISTED_EVENTS: usize = 40;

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

/// The view's `sortie`, its enums as their words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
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
    /// Over 40 listable events, the 40 of the highest tiers, earliest first within a tier.
    Listed {
        /// In time order.
        events: Vec<ReportEvent>,
        /// `fc.command_seen`, captures and every other unlisted name.
        routine_total: usize,
        /// Listable events not kept.
        left_out_total: usize,
    },
    /// The sortie's files are not derived yet.
    NotReady,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Vehicle,
    Gcs,
}

/// A vehicle event, or a GCS event by its kind alone.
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

/// Only a `judged` answer for the asked sortie whose fields parse is `judged`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReportJudgment {
    Judged(Box<JudgedReport>),
    Pending {
        started_at_ms: i64,
    },
    Failed {
        failed_at_ms: i64,
    },
    /// `tool_missing`, `timeout`, `bad_response`, or the judgment route's own error code.
    Unavailable {
        code: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JudgedReport {
    pub computed_at_ms: i64,
    #[serde(flatten)]
    pub header: JudgedHeader,
    pub areas: Vec<ReportArea>,
    pub not_flown: Vec<ReportNotFlown>,
    pub checks: Vec<ReportCheck>,
}

/// The judgment's header fields, copied as they are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct JudgedHeader {
    pub root_device_id: String,
    pub root_sortie_id: String,
    /// More than one when the judgment covers a resume chain; its totals are then the chain's.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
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

/// A summary that did not come never fails the report.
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

/// Why no report could be made, as `flight_report_unavailable`'s `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportUnavailable {
    ToolsNotConnected,
    /// No `Read` tool the caller reaches reads the view.
    ToolMissing,
    /// The view answered an error of its own other than those passed on, a body that is empty,
    /// not JSON, over the cap or not a view, or nothing within its deadline.
    Unreadable,
}

impl ReportUnavailable {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ReportUnavailable::ToolsNotConnected => "tools_not_connected",
            ReportUnavailable::ToolMissing => "tool_missing",
            ReportUnavailable::Unreadable => "unreadable",
        }
    }
}

/// A refusal of the view the report answers as the view did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortieRefusal {
    NotHeld,
    InvalidKey,
    RecordsUnavailable,
}

impl SortieRefusal {
    fn of(status: u16, code: &str) -> Option<SortieRefusal> {
        [
            SortieRefusal::NotHeld,
            SortieRefusal::InvalidKey,
            SortieRefusal::RecordsUnavailable,
        ]
        .into_iter()
        .find(|refusal| refusal.status().as_u16() == status && refusal.code() == code)
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            SortieRefusal::NotHeld => "sortie_not_held",
            SortieRefusal::InvalidKey => "invalid_sortie_key",
            SortieRefusal::RecordsUnavailable => "records_unavailable",
        }
    }

    pub(crate) fn status(self) -> StatusCode {
        match self {
            SortieRefusal::NotHeld => StatusCode::NOT_FOUND,
            SortieRefusal::InvalidKey => StatusCode::UNPROCESSABLE_ENTITY,
            SortieRefusal::RecordsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

// --- the reads ----------------------------------------------------------------------------------

/// What one read answered.
enum Answered {
    /// A 2xx answer with a JSON body within the cap.
    Body(Value),
    /// A 2xx answer whose body is empty, not JSON or over the cap.
    Unreadable,
    /// 401: the gate admitted the report, so the session ended while it ran.
    SessionEnded,
    /// 403.
    Forbidden,
    /// Any other status, with the error body's `code`.
    Refused { status: u16, code: Option<String> },
    /// Nothing within [`REPORT_READ_TIMEOUT`].
    Late,
}

/// The path of the `Read` tool `name` for the asked sortie, when `role` reaches it.
fn read_uri(
    toolbox: &Toolbox,
    name: &str,
    role: Role,
    arguments: &Map<String, Value>,
) -> Option<String> {
    let tool = toolbox
        .registry
        .get(name)
        .filter(|tool| tool.kind == ToolKind::Read && tool.reached_by(role))?;
    tool.uri(arguments).ok()
}

async fn read(toolbox: &Toolbox, uri: &str, session: &Secret) -> Answered {
    let sent = tokio::time::timeout(
        REPORT_READ_TIMEOUT,
        toolbox.exchange(&Method::GET, uri, None, session, REPORT_READ_MAX),
    )
    .await;
    let Ok(Sent { status, body }) = sent else {
        return Answered::Late;
    };
    match status {
        None => Answered::Unreadable,
        Some(200..=299) => body.map_or(Answered::Unreadable, Answered::Body),
        Some(401) => Answered::SessionEnded,
        Some(403) => Answered::Forbidden,
        Some(status) => Answered::Refused {
            status,
            code: body.and_then(|body| body["code"].as_str().map(str::to_owned)),
        },
    }
}

// --- the bodies ---------------------------------------------------------------------------------

/// The parts of `GET /sorties/{device_id}/{sortie_id}` a report shows.
#[derive(Deserialize)]
struct ViewBody {
    sortie: ReportSortie,
    facts: FactsBody,
    gcs_events: GcsEventsBody,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum FactsBody {
    Ready { events: Vec<VehicleEventBody> },
    NotReady,
}

#[derive(Deserialize)]
struct VehicleEventBody {
    at_ms: i64,
    name: String,
    label: String,
    severity: Option<i64>,
    error_code: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum GcsEventsBody {
    Listed { events: Vec<GcsEventBody> },
    NoWindow,
    NotIncluded,
}

#[derive(Deserialize)]
struct GcsEventBody {
    at_ms: i64,
    kind: String,
}

/// `GET /sorties/{device_id}/{sortie_id}/judgment`.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum JudgmentAnswer {
    Judged {
        computed_at_ms: i64,
        judgment: Box<JudgmentBody>,
    },
    Pending {
        started_at_ms: i64,
    },
    Failed {
        failed_at_ms: i64,
    },
}

#[derive(Deserialize)]
struct JudgmentBody {
    device_id: String,
    sortie_id: String,
    #[serde(flatten)]
    header: JudgedHeader,
    areas: Vec<AreaBody>,
    findings: Vec<FindingBody>,
    not_flown: Vec<ReportNotFlown>,
    checks: Vec<CheckBody>,
}

#[derive(Deserialize)]
struct AreaBody {
    sortie_id: String,
    evidence_id: String,
    verdict: AreaVerdict,
    area_m2: u64,
    at_ms: Option<i64>,
    lead_finding_id: String,
    finding_total: u64,
    missed_shutter_total: Option<u64>,
    est_flight_min: Option<f64>,
    est_batteries: Option<u32>,
    remaining_m2: Option<u64>,
    closed: Option<bool>,
}

#[derive(Deserialize)]
struct FindingBody {
    evidence_id: String,
    metric: String,
}

#[derive(Deserialize)]
struct CheckBody {
    check: String,
    state: String,
    reason: Option<String>,
    input: Option<String>,
}

fn unavailable(code: &str) -> ReportJudgment {
    ReportJudgment::Unavailable {
        code: code.to_owned(),
    }
}

/// The judgment section of a 2xx body.
fn judgment_of(body: Value, request: &FlightReportRequest) -> ReportJudgment {
    let Ok(answer) = serde_json::from_value::<JudgmentAnswer>(body) else {
        return unavailable("bad_response");
    };
    match answer {
        JudgmentAnswer::Pending { started_at_ms } => ReportJudgment::Pending { started_at_ms },
        JudgmentAnswer::Failed { failed_at_ms } => ReportJudgment::Failed { failed_at_ms },
        JudgmentAnswer::Judged {
            computed_at_ms,
            judgment,
        } => {
            if judgment.device_id != request.device_id.as_str()
                || judgment.sortie_id != request.sortie_id.as_str()
            {
                return unavailable("bad_response");
            }
            ReportJudgment::Judged(Box::new(judged(computed_at_ms, *judgment)))
        }
    }
}

fn judged(computed_at_ms: i64, judgment: JudgmentBody) -> JudgedReport {
    let JudgmentBody {
        header,
        areas,
        findings,
        not_flown,
        checks,
        ..
    } = judgment;
    let areas = areas
        .into_iter()
        .map(|area| {
            let metric = findings
                .iter()
                .find(|finding| finding.evidence_id == area.lead_finding_id)
                .map(|finding| finding.metric.clone());
            let reshoot = area.verdict == AreaVerdict::Reshoot;
            ReportArea {
                sortie_id: area.sortie_id,
                evidence_id: area.evidence_id,
                verdict: area.verdict,
                area_m2: area.area_m2,
                at_ms: area.at_ms,
                finding_total: area.finding_total,
                metric,
                missed_shutter_total: area.missed_shutter_total.filter(|_| reshoot),
                est_flight_min: area.est_flight_min.filter(|_| reshoot),
                est_batteries: area.est_batteries.filter(|_| reshoot),
                remaining_m2: area.remaining_m2.filter(|_| reshoot),
                closed: area.closed.filter(|_| reshoot),
            }
        })
        .collect();
    let checks = checks
        .into_iter()
        .map(|check| ReportCheck {
            check: check.check,
            state: check.state,
            reason: check.reason.or(check.input),
        })
        .collect();
    JudgedReport {
        computed_at_ms,
        header,
        areas,
        not_flown,
        checks,
    }
}

// --- the events ---------------------------------------------------------------------------------

/// Lower tiers are never kept over higher ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    /// A warning or worse, a failsafe, or a refused command.
    Notable,
    /// A mode change, or anything the GCS recorded.
    Context,
    /// Any other vehicle message.
    Info,
}

/// `None` for a routine event, which is only counted.
fn tier(event: &VehicleEventBody) -> Option<Tier> {
    if event.error_code.is_some() {
        return Some(Tier::Notable);
    }
    match (event.name.as_str(), event.severity) {
        ("fc.failsafe", _) => Some(Tier::Notable),
        ("fc.message", Some(severity)) if severity <= 4 => Some(Tier::Notable),
        ("fc.mode_changed", _) => Some(Tier::Context),
        ("fc.message", _) => Some(Tier::Info),
        _ => None,
    }
}

fn events_of(facts: FactsBody, gcs_events: GcsEventsBody) -> ReportEvents {
    let FactsBody::Ready { events } = facts else {
        return ReportEvents::NotReady;
    };
    let mut routine_total = 0;
    let mut listable = Vec::new();
    for event in events {
        match tier(&event) {
            None => routine_total += 1,
            Some(tier) => listable.push((
                tier,
                ReportEvent {
                    at_ms: event.at_ms,
                    source: EventSource::Vehicle,
                    name: event.name,
                    label: Some(event.label),
                    severity: event.severity,
                    error_code: event.error_code,
                },
            )),
        }
    }
    if let GcsEventsBody::Listed { events } = gcs_events {
        listable.extend(events.into_iter().map(|event| {
            (
                Tier::Context,
                ReportEvent {
                    at_ms: event.at_ms,
                    source: EventSource::Gcs,
                    name: event.kind,
                    label: None,
                    severity: None,
                    error_code: None,
                },
            )
        }));
    }
    let listable_total = listable.len();
    listable.sort_by_key(|(tier, event)| (*tier, event.at_ms));
    listable.truncate(MAX_LISTED_EVENTS);
    let mut events: Vec<ReportEvent> = listable.into_iter().map(|(_, event)| event).collect();
    events.sort_by_key(|event| event.at_ms);
    ReportEvents::Listed {
        left_out_total: listable_total - events.len(),
        routine_total,
        events,
    }
}

// --- the rows -----------------------------------------------------------------------------------

fn fields_of(section: &impl Serialize) -> Map<String, Value> {
    match serde_json::to_value(section).expect("a report section serializes") {
        Value::Object(fields) => fields,
        other => unreachable!("a report section is an object, not {other}"),
    }
}

/// `fields` as the row `base`, with each list field in `lists` taken out into one row per item,
/// `<base>/<list>/<i>`.
fn push_rows(
    rows: &mut Vec<EvidenceRow>,
    base: &str,
    mut fields: Map<String, Value>,
    lists: &[&str],
) {
    let mut items = Vec::new();
    for &list in lists {
        if let Some(Value::Array(values)) = fields.remove(list) {
            for (i, value) in values.into_iter().enumerate() {
                if let Value::Object(item) = value {
                    items.push(EvidenceRow {
                        source_id: format!("{base}/{list}/{i}"),
                        fields: item,
                    });
                }
            }
        }
    }
    rows.push(EvidenceRow {
        source_id: base.to_owned(),
        fields,
    });
    rows.extend(items);
}

/// The sections as the rows the summary cites. The sortie's sysid has its own row, so a card
/// from the sortie row names no vehicle.
fn rows_of(
    sortie: &ReportSortie,
    events: &ReportEvents,
    judgment: &ReportJudgment,
) -> Vec<EvidenceRow> {
    let mut rows = Vec::new();
    let mut fields = fields_of(sortie);
    fields.remove("sysid");
    push_rows(&mut rows, "report/sortie", fields, &[]);
    if let Some(sysid) = sortie.sysid {
        push_rows(
            &mut rows,
            "report/vehicle",
            Map::from_iter([("sysid".to_owned(), Value::from(sysid))]),
            &[],
        );
    }
    push_rows(&mut rows, "report/events", fields_of(events), &["events"]);
    push_rows(
        &mut rows,
        "report/judgment",
        fields_of(judgment),
        &["areas", "not_flown", "checks"],
    );
    rows
}

// --- the report ---------------------------------------------------------------------------------

impl Assistant {
    /// The report of one held sortie, read as `caller`: the view, then the judgment, each by its
    /// `Read` tool through the router with the caller's session. Either read's 401 or 403 fails
    /// the whole report; a judgment that is not a judgment for this sortie is never `judged`.
    pub async fn flight_report(
        &self,
        caller: Caller,
        request: FlightReportRequest,
    ) -> Result<FlightReport, AssistantError> {
        let generated_at_ms = now_ms((self.inner.clock)());
        let fleet = self.known_vehicles();
        let toolbox = self
            .inner
            .toolbox
            .get()
            .ok_or(AssistantError::FlightReportUnavailable(
                ReportUnavailable::ToolsNotConnected,
            ))?;
        let session = caller
            .session
            .as_ref()
            .ok_or(AssistantError::SessionEnded)?;
        let arguments = Map::from_iter([
            (
                "device_id".to_owned(),
                Value::from(request.device_id.as_str()),
            ),
            (
                "sortie_id".to_owned(),
                Value::from(request.sortie_id.as_str()),
            ),
        ]);
        let unreadable = AssistantError::FlightReportUnavailable(ReportUnavailable::Unreadable);

        let uri = read_uri(toolbox, VIEW_TOOL, caller.role, &arguments).ok_or(
            AssistantError::FlightReportUnavailable(ReportUnavailable::ToolMissing),
        )?;
        let view: ViewBody = match read(toolbox, &uri, session).await {
            Answered::Body(body) => serde_json::from_value(body).map_err(|_| unreadable)?,
            Answered::SessionEnded => return Err(AssistantError::SessionEnded),
            Answered::Forbidden => return Err(AssistantError::Forbidden),
            Answered::Refused { status, code } => {
                return Err(code
                    .and_then(|code| SortieRefusal::of(status, &code))
                    .map_or(unreadable, AssistantError::SortieRefused));
            }
            Answered::Unreadable | Answered::Late => return Err(unreadable),
        };

        let judgment = match read_uri(toolbox, JUDGMENT_TOOL, caller.role, &arguments) {
            None => unavailable("tool_missing"),
            Some(uri) => match read(toolbox, &uri, session).await {
                Answered::Body(body) => judgment_of(body, &request),
                Answered::SessionEnded => return Err(AssistantError::SessionEnded),
                Answered::Forbidden => return Err(AssistantError::Forbidden),
                Answered::Refused { code, .. } => {
                    unavailable(code.as_deref().unwrap_or("bad_response"))
                }
                Answered::Unreadable => unavailable("bad_response"),
                Answered::Late => unavailable("timeout"),
            },
        };

        let events = events_of(view.facts, view.gcs_events);
        let evidence = rows_of(&view.sortie, &events, &judgment);
        let summary = self.summary(&evidence, generated_at_ms, &fleet).await;
        Ok(FlightReport {
            generated_at_ms,
            sortie: view.sortie,
            events,
            judgment,
            summary,
            evidence,
        })
    }

    /// The summary provider's prose and cards over `rows` alone: no tools, no history, no image.
    async fn summary(&self, rows: &[EvidenceRow], at_ms: i64, fleet: &Fleet) -> ReportSummary {
        let unwritten = |reason| ReportSummary::Unavailable { reason };
        let Ok(settings) = self.settings().await else {
            return unwritten(SummaryUnavailable::NoProvider);
        };
        let statuses = self.statuses().await;
        let Some((provider, model, _)) =
            turn::route_for(TaskKind::Summary, &settings, |provider| statuses[&provider])
        else {
            return unwritten(SummaryUnavailable::NoProvider);
        };
        let request = ProviderRequest {
            instructions: INSTRUCTIONS,
            task: TaskKind::Summary,
            model,
            tools: None,
            history: Vec::new(),
            utterance: REPORT_ASK.to_owned(),
            evidence: rows.to_vec(),
            image: None,
        };
        let key = self.key(provider).await;
        let answered = tokio::time::timeout(
            TURN_TIMEOUT,
            self.inner.providers.get(provider).answer(request, key),
        )
        .await;
        let answer = match answered {
            Ok(Ok(answer)) => answer,
            Ok(Err(failure)) => {
                return unwritten(match failure {
                    ProviderFailure::Unreachable => SummaryUnavailable::Unreachable,
                    ProviderFailure::RateLimited => SummaryUnavailable::RateLimited,
                    ProviderFailure::BadAnswer => SummaryUnavailable::OutputRejected,
                });
            }
            Err(_) => return unwritten(SummaryUnavailable::Timeout),
        };
        let checked = evidence::check(
            answer.answer,
            &FactSource {
                turn_rows: rows,
                turn_at_ms: at_ms,
                calls: &[],
                fleet,
            },
        );
        ReportSummary::Written {
            answered_by: AnsweredBy::Provider {
                provider,
                model: answer.model,
            },
            reply: checked.reply,
            withheld: checked.withheld,
            facts: checked.facts,
            guesses: checked.guesses,
            next_checks: checked.next_checks,
            dropped: checked.dropped,
        }
    }
}
