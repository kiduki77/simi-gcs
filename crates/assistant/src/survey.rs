//! The survey assistant (spec MIS-14). The auto-survey screen sends its form with each turn. The
//! model may change only the fields in [`SurveyField`], only to numbers the operator said this
//! turn, and may run the planner. A finished plan becomes a pending card that saves it to the
//! library; nothing is saved until the operator approves it.
//!
//! The model never sees a coordinate or a run id: every survey tool result is built from an
//! allowlist. This module sends only the planner's start, with the turn's draft as the body, and
//! the cancel of a run this conversation started, both through the router as the operator.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::tools::{CallError, Grant, ToolRows};
use crate::{Assistant, cards, now_ms};

pub(crate) const SET_TOOL: &str = "assistant_survey_set";
pub(crate) const PLAN_TOOL: &str = "assistant_survey_plan";
const RUNS: &str = "/api/ops/v1/missions/survey/runs";
/// The card tool a finished plan is saved through.
const SAVE_TOOL: &str = "ops_create_mission";
/// Changes one `assistant_survey_set` call may make.
const MAX_CHANGES: usize = 10;
const MAX_NAME_CHARS: usize = 60;
/// The longest a plan call waits for its run.
const SURVEY_WAIT: Duration = Duration::from_secs(40);
/// Left of the turn for the provider to answer after a plan call's wait.
const ANSWER_RESERVE: Duration = Duration::from_secs(20);
const POLL_EVERY: Duration = Duration::from_millis(250);
/// The most of a run's body read. A 4-vehicle plan at 750 items each is about 0.35 MiB; the
/// body never reaches a provider, so it is not held to the tool cap.
const SURVEY_READ_MAX: usize = 2 * 1024 * 1024;
/// Rejection params kept for the model: the fleet planner's keys without any coordinate.
const PARAM_KEYS: &[&str] = &[
    "field",
    "value",
    "min",
    "max",
    "count",
    "zone",
    "a",
    "b",
    "vehicle",
    "vehicles",
    "distance_m",
    "needed_m",
    "distance_km",
    "max_km",
    "required_m",
    "min_m",
    "max_m",
    "needed",
    "available",
    "altitude_m",
    "longest_min",
    "limit_min",
    "max_items",
    "reason",
    "checked",
    "splits",
    "boundary_ordered",
    "line_spacing_m",
    "clash_a",
    "clash_a_kind",
    "clash_b",
    "clash_b_kind",
    "clash_horizontal_m",
    "clash_vertical_m",
    "needed_horizontal_m",
    "needed_vertical_m",
    "covered_pct",
    "needed_pct",
];
/// The request fields a rejection's `field` may name; `value`, `min` and `max` go with it.
const PARAM_FIELDS: &[&str] = &[
    "area",
    "avoid_zones",
    "name",
    "cruise_speed_ms",
    "gimbal_pitch_deg",
    "battery_minutes",
    "target_gsd_m_per_px",
    "min_alt_m",
    "max_alt_m",
];

/// A mission name: 1 to 60 characters, no control character.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "String", into = "String")]
#[schema(value_type = String)]
pub struct MissionName(String);

impl TryFrom<String> for MissionName {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let chars = text.chars().count();
        if text.trim().is_empty() || chars > MAX_NAME_CHARS || text.chars().any(char::is_control) {
            return Err("a mission name is 1 to 60 characters, none a control character");
        }
        Ok(MissionName(text))
    }
}

impl From<MissionName> for String {
    fn from(name: MissionName) -> String {
        name.0
    }
}

/// The auto-survey form the screen sends with a turn.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyDraft {
    /// The screen's `FleetSurveyRequest`. Only the fields [`SurveyField`] names change.
    #[schema(value_type = Object)]
    pub request: Map<String, Value>,
    /// Absent: "자동 측량" and the local date and time.
    pub mission_name: Option<MissionName>,
}

/// A form field the model may change, in the operator's units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurveyField {
    /// `target_gsd_m_per_px` × 100.
    GsdCm,
    /// `overlap.front` × 100.
    FrontOverlapPct,
    /// `overlap.side` × 100.
    SideOverlapPct,
    MinAltitudeM,
    MaxAltitudeM,
    SpeedMs,
    BatteryMinutes,
    GimbalPitchDeg,
    /// `fastest` or `max_separation`.
    Objective,
    /// `ortho`, `model3d` or `search`.
    Purpose,
    MissionName,
}

/// How a field's value reaches the request.
enum Target {
    /// A number at `pointer`, the operator's value divided by `divisor`.
    Number {
        pointer: &'static [&'static str],
        divisor: f64,
    },
    Choice {
        pointer: &'static str,
        values: &'static [&'static str],
    },
    Name,
}

impl SurveyField {
    const ALL: [SurveyField; 11] = [
        SurveyField::GsdCm,
        SurveyField::FrontOverlapPct,
        SurveyField::SideOverlapPct,
        SurveyField::MinAltitudeM,
        SurveyField::MaxAltitudeM,
        SurveyField::SpeedMs,
        SurveyField::BatteryMinutes,
        SurveyField::GimbalPitchDeg,
        SurveyField::Objective,
        SurveyField::Purpose,
        SurveyField::MissionName,
    ];

    fn name(self) -> &'static str {
        match self {
            SurveyField::GsdCm => "gsd_cm",
            SurveyField::FrontOverlapPct => "front_overlap_pct",
            SurveyField::SideOverlapPct => "side_overlap_pct",
            SurveyField::MinAltitudeM => "min_altitude_m",
            SurveyField::MaxAltitudeM => "max_altitude_m",
            SurveyField::SpeedMs => "speed_ms",
            SurveyField::BatteryMinutes => "battery_minutes",
            SurveyField::GimbalPitchDeg => "gimbal_pitch_deg",
            SurveyField::Objective => "objective",
            SurveyField::Purpose => "purpose",
            SurveyField::MissionName => "mission_name",
        }
    }

    fn parse(text: &str) -> Option<SurveyField> {
        SurveyField::ALL
            .into_iter()
            .find(|field| field.name() == text)
    }

    fn target(self) -> Target {
        let number = |pointer, divisor| Target::Number { pointer, divisor };
        match self {
            SurveyField::GsdCm => number(&["target_gsd_m_per_px"], 100.0),
            SurveyField::FrontOverlapPct => number(&["overlap", "front"], 100.0),
            SurveyField::SideOverlapPct => number(&["overlap", "side"], 100.0),
            SurveyField::MinAltitudeM => number(&["min_alt_m"], 1.0),
            SurveyField::MaxAltitudeM => number(&["max_alt_m"], 1.0),
            SurveyField::SpeedMs => number(&["cruise_speed_ms"], 1.0),
            SurveyField::BatteryMinutes => number(&["battery_minutes"], 1.0),
            SurveyField::GimbalPitchDeg => number(&["gimbal_pitch_deg"], 1.0),
            SurveyField::Objective => Target::Choice {
                pointer: "objective",
                values: &["fastest", "max_separation"],
            },
            SurveyField::Purpose => Target::Choice {
                pointer: "purpose",
                values: &["ortho", "model3d", "search"],
            },
            SurveyField::MissionName => Target::Name,
        }
    }
}

/// One change the model made this turn, in the operator's units.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SurveyChange {
    pub field: SurveyField,
    /// A number, or the text of `objective`, `purpose` or `mission_name`.
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurveyTurnRunStatus {
    Running,
    Done,
    Rejected,
    Failed,
    Cancelled,
}

/// The planner run this turn used. Only the screen gets its id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SurveyTurnRun {
    pub id: String,
    pub status: SurveyTurnRunStatus,
}

/// The form after this turn: the request the planner got when a plan call posted one, else the
/// draft with this turn's changes.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SurveyTurn {
    #[schema(value_type = Object)]
    pub request: Map<String, Value>,
    pub changes: Vec<SurveyChange>,
    pub run: Option<SurveyTurnRun>,
}

impl SurveyTurn {
    /// The draft as it came, for a turn with no survey tools.
    pub(crate) fn echo(draft: &SurveyDraft) -> SurveyTurn {
        SurveyTurn {
            request: draft.request.clone(),
            changes: Vec::new(),
            run: None,
        }
    }
}

/// The last run a conversation started, and the SHA-256 of the request it was started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RememberedRun {
    id: String,
    hash: [u8; 32],
}

/// A survey turn's state, held by its grant.
pub(crate) struct TurnSurvey {
    state: Mutex<State>,
    /// One plan call at a time, so a turn posts one snapshot.
    planning: tokio::sync::Mutex<()>,
    /// Every number the operator wrote in this turn's utterance.
    said: Vec<f64>,
    default_name: String,
    deadline: Instant,
}

struct State {
    request: Map<String, Value>,
    mission_name: Option<String>,
    changes: Vec<SurveyChange>,
    /// A plan call took the snapshot; no change applies after it.
    frozen: bool,
    remembered: Option<RememberedRun>,
    /// The run this turn's plan call started.
    started: Option<String>,
    shown: Option<SurveyTurnRun>,
    /// A finished plan call's result, which a second plan call returns.
    result: Option<Value>,
    /// The turn has ended; a start that answers now is cancelled.
    ended: bool,
}

impl TurnSurvey {
    pub(crate) fn new(
        draft: &SurveyDraft,
        utterance: &str,
        remembered: Option<RememberedRun>,
        default_name: String,
        deadline: Instant,
    ) -> TurnSurvey {
        TurnSurvey {
            state: Mutex::new(State {
                request: draft.request.clone(),
                mission_name: draft.mission_name.clone().map(String::from),
                changes: Vec::new(),
                frozen: false,
                remembered,
                started: None,
                shown: None,
                result: None,
                ended: false,
            }),
            planning: tokio::sync::Mutex::new(()),
            said: said_numbers(utterance),
            default_name,
            deadline,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("survey lock")
    }
}

/// How a turn ended, for its survey.
pub(crate) struct Finished {
    pub(crate) turn: SurveyTurn,
    /// What the conversation keeps, when the turn succeeded.
    pub(crate) remember: Option<RememberedRun>,
}

fn said_numbers(utterance: &str) -> Vec<f64> {
    static NUMBER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    NUMBER
        .get_or_init(|| regex::Regex::new(r"\d+(?:\.\d+)?").expect("a valid pattern"))
        .find_iter(utterance)
        .filter_map(|found| found.as_str().parse().ok())
        .collect()
}

fn hash_of(request: &Map<String, Value>) -> [u8; 32] {
    Sha256::digest(Value::Object(request.clone()).to_string().as_bytes()).into()
}

/// The survey tools, for a turn with a draft.
pub(crate) fn tools() -> [Value; 2] {
    let fields: Vec<&str> = SurveyField::ALL.iter().map(|f| f.name()).collect();
    [
        json!({
            "name": SET_TOOL,
            "description": concat!(
                "Changes fields of the operator's auto-survey form. Set a number only when the ",
                "operator wrote that number in this message, in their own units: gsd_cm (cm per ",
                "pixel), front_overlap_pct and side_overlap_pct (%), min_altitude_m and ",
                "max_altitude_m (m), speed_ms (m/s), battery_minutes (minutes), gimbal_pitch_deg ",
                "(-90 looks down). objective is fastest or max_separation; purpose is ortho, ",
                "model3d or search; mission_name is 1 to 60 characters. The area, the vehicles ",
                "and the camera are the operator's alone. Changes apply until a plan call."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "changes": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_CHANGES,
                        "items": {
                            "type": "object",
                            "properties": {
                                "field": { "type": "string", "enum": fields },
                                "value": { "type": ["number", "string"] },
                            },
                            "required": ["field", "value"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["changes"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": PLAN_TOOL,
            "description": concat!(
                "Runs the automatic survey planner on the form as it is now. A finished plan ",
                "answers its summary and the id of a card that saves it to the mission library ",
                "once the operator approves it. Nothing is saved before that. A refusal answers ",
                "its code and params; a plan still running answers its stage."
            ),
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        }),
    ]
}

/// A survey tool call. `None` when `name` is not a survey tool.
pub(crate) async fn call(
    assistant: &Assistant,
    grant: &Grant,
    name: &str,
    arguments: &Map<String, Value>,
) -> Option<Result<Value, CallError>> {
    let survey = grant.survey.as_ref()?;
    let answer = match name {
        SET_TOOL => match grant.start_call() {
            Ok(_) => set(survey, arguments),
            Err(failure) => Err(failure),
        },
        PLAN_TOOL => match grant.start_call() {
            Ok(_) if !arguments.is_empty() => Err(CallError::InvalidArguments),
            Ok(call) => plan(assistant, grant, survey, call).await,
            Err(failure) => Err(failure),
        },
        _ => return None,
    };
    Some(answer)
}

fn set(survey: &TurnSurvey, arguments: &Map<String, Value>) -> Result<Value, CallError> {
    let changes = match (arguments.len(), arguments.get("changes")) {
        (1, Some(Value::Array(changes))) if (1..=MAX_CHANGES).contains(&changes.len()) => changes,
        _ => return Err(CallError::InvalidArguments),
    };
    let mut parsed = Vec::with_capacity(changes.len());
    for change in changes {
        let change = change.as_object().ok_or(CallError::InvalidArguments)?;
        let (Some(field), Some(value), 2) =
            (change.get("field"), change.get("value"), change.len())
        else {
            return Err(CallError::InvalidArguments);
        };
        let field = field
            .as_str()
            .and_then(SurveyField::parse)
            .ok_or(CallError::SurveyFieldNotSettable)?;
        parsed.push((field, checked(survey, field, value)?));
    }
    let mut state = survey.state();
    if state.frozen {
        return Err(CallError::SurveyDraftFrozen);
    }
    for (field, value) in &parsed {
        apply(&mut state, *field, value);
        state.changes.retain(|change| change.field != *field);
        state.changes.push(SurveyChange {
            field: *field,
            value: value.clone(),
        });
    }
    let changed: Vec<Value> = parsed
        .iter()
        .map(|(field, value)| json!({ "field": field.name(), "value": value }))
        .collect();
    Ok(json!({ "changed": changed }))
}

/// The value a change may set, in the operator's units.
fn checked(survey: &TurnSurvey, field: SurveyField, value: &Value) -> Result<Value, CallError> {
    match field.target() {
        Target::Number { .. } => {
            let number = match value {
                Value::Null if field == SurveyField::BatteryMinutes => {
                    return Err(CallError::SurveyValueNotSaid);
                }
                Value::Number(number) => number.as_f64().ok_or(CallError::InvalidArguments)?,
                _ => return Err(CallError::InvalidArguments),
            };
            let said = |n: f64| survey.said.iter().any(|said| (said - n).abs() < 1e-9);
            let pitch_said = field == SurveyField::GimbalPitchDeg && said(-number);
            if said(number) || pitch_said {
                Ok(json!(number))
            } else {
                Err(CallError::SurveyValueNotSaid)
            }
        }
        Target::Choice { values, .. } => match value.as_str() {
            Some(choice) if values.contains(&choice) => Ok(value.clone()),
            _ => Err(CallError::InvalidArguments),
        },
        Target::Name => value
            .as_str()
            .and_then(|name| MissionName::try_from(name.to_owned()).ok())
            .map(|name| Value::String(name.into()))
            .ok_or(CallError::InvalidArguments),
    }
}

fn apply(state: &mut State, field: SurveyField, value: &Value) {
    match field.target() {
        Target::Number { pointer, divisor } => {
            let number = value.as_f64().expect("a checked number") / divisor;
            let (last, parents) = pointer.split_last().expect("a pointer has a field");
            let mut object = &mut state.request;
            for parent in parents {
                let slot = object
                    .entry((*parent).to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !slot.is_object() {
                    *slot = Value::Object(Map::new());
                }
                object = slot.as_object_mut().expect("just made an object");
            }
            object.insert((*last).to_owned(), json!(number));
        }
        Target::Choice { pointer, .. } => {
            state.request.insert(pointer.to_owned(), value.clone());
        }
        Target::Name => state.mission_name = value.as_str().map(str::to_owned),
    }
}

/// What the router answered one of this module's requests.
struct Answer {
    status: u16,
    body: Value,
}

/// One request through the router as the operator. A 401 ends the turn's session.
async fn exchange(
    assistant: &Assistant,
    grant: &Grant,
    method: &Method,
    uri: &str,
    body: Option<&Map<String, Value>>,
) -> Result<Answer, CallError> {
    let toolbox = assistant
        .inner
        .toolbox
        .get()
        .ok_or(CallError::UnknownTool)?;
    let sent = toolbox
        .exchange(method, uri, body, grant.session(), SURVEY_READ_MAX)
        .await;
    let status = sent.status.ok_or(CallError::InvalidArguments)?;
    if status == 401 {
        grant.end_session();
    }
    let body = sent.body;
    if (200..300).contains(&status) {
        let body = body.ok_or(CallError::ResultTooLarge)?;
        return Ok(Answer { status, body });
    }
    let code = body
        .as_ref()
        .and_then(|body| body["code"].as_str())
        .unwrap_or("error")
        .to_owned();
    Err(CallError::Refused { status, code })
}

fn run_path(id: &str) -> String {
    let escaped =
        percent_encoding::utf8_percent_encode(id, percent_encoding::NON_ALPHANUMERIC).to_string();
    format!("{RUNS}/{escaped}")
}

fn status_of(run: &Value) -> Option<SurveyTurnRunStatus> {
    serde_json::from_value(run["status"].clone()).ok()
}

async fn get_run(assistant: &Assistant, grant: &Grant, id: &str) -> Result<Value, CallError> {
    exchange(assistant, grant, &Method::GET, &run_path(id), None)
        .await
        .map(|answer| answer.body)
}

/// Asks the planner to stop run `id`. Its answer changes nothing here: a session that ended
/// cannot cancel, and a run that finished stays as it was.
async fn cancel_run(assistant: &Assistant, grant: &Grant, id: &str) {
    let _ = exchange(assistant, grant, &Method::DELETE, &run_path(id), None).await;
}

/// The turn's wait for a run, `min(40 s, deadline - 20 s)`, through the hook when one is set.
fn wait(assistant: &Assistant, survey: &TurnSurvey) -> crate::BoxFuture<'static, ()> {
    let left = survey
        .deadline
        .saturating_duration_since(Instant::now())
        .saturating_sub(ANSWER_RESERVE)
        .min(SURVEY_WAIT);
    match assistant.inner.survey_wait.get() {
        Some(hook) => hook(left),
        None => Box::pin(tokio::time::sleep(left)),
    }
}

/// Polls run `id`, last seen as `run`, until it leaves `running` or the wait ends.
async fn follow(
    assistant: &Assistant,
    grant: &Grant,
    survey: &TurnSurvey,
    id: &str,
    mut run: Value,
) -> Result<Value, CallError> {
    if status_of(&run) != Some(SurveyTurnRunStatus::Running) {
        return Ok(run);
    }
    let mut waited = wait(assistant, survey);
    loop {
        tokio::select! {
            () = &mut waited => return Ok(run),
            () = tokio::time::sleep(POLL_EVERY) => {
                if survey.state().ended {
                    return Err(CallError::TurnEnded);
                }
                run = get_run(assistant, grant, id).await?;
                if status_of(&run) != Some(SurveyTurnRunStatus::Running) {
                    return Ok(run);
                }
            }
        }
    }
}

fn is_gone(failure: &CallError) -> bool {
    matches!(failure, CallError::Refused { code, .. } if code == "survey_run_not_found")
}

/// The run for `snapshot`: the conversation's own when it was started with the same request and
/// can still answer, else a new one. A different request first stops the conversation's run.
async fn run_for(
    assistant: &Assistant,
    grant: &Grant,
    survey: &TurnSurvey,
    snapshot: &Map<String, Value>,
) -> Result<(String, Value), CallError> {
    let hash = hash_of(snapshot);
    let remembered = survey.state().remembered.clone();
    if let Some(own) = remembered {
        match get_run(assistant, grant, &own.id).await {
            Ok(run) if own.hash == hash => {
                let reusable = matches!(
                    status_of(&run),
                    Some(
                        SurveyTurnRunStatus::Running
                            | SurveyTurnRunStatus::Done
                            | SurveyTurnRunStatus::Rejected
                    )
                );
                if reusable {
                    let run = follow(assistant, grant, survey, &own.id, run).await?;
                    return Ok((own.id, run));
                }
            }
            Ok(run) if status_of(&run) == Some(SurveyTurnRunStatus::Running) => {
                cancel_run(assistant, grant, &own.id).await;
                let run = follow(assistant, grant, survey, &own.id, run).await?;
                if status_of(&run) == Some(SurveyTurnRunStatus::Running) {
                    return Err(CallError::SurveyRunBusy);
                }
            }
            Ok(_) => {}
            Err(failure) if is_gone(&failure) => {}
            Err(failure) => return Err(failure),
        }
    }
    let started = exchange(assistant, grant, &Method::POST, RUNS, Some(snapshot)).await;
    let run = match started {
        Ok(answer) if answer.status == 202 || answer.status == 200 => answer.body,
        Ok(_) => return Err(CallError::NotJson),
        Err(CallError::Refused { code, .. }) if code == "survey_run_busy" => {
            return Err(CallError::SurveyRunBusy);
        }
        Err(failure) => return Err(failure),
    };
    let id = run["id"].as_str().ok_or(CallError::NotJson)?.to_owned();
    let ended = {
        let mut state = survey.state();
        if !state.ended {
            state.started = Some(id.clone());
            state.remembered = Some(RememberedRun {
                id: id.clone(),
                hash,
            });
        }
        state.ended
    };
    if ended {
        cancel_run(assistant, grant, &id).await;
        return Err(CallError::TurnEnded);
    }
    let run = follow(assistant, grant, survey, &id, run).await?;
    Ok((id, run))
}

async fn plan(
    assistant: &Assistant,
    grant: &Grant,
    survey: &TurnSurvey,
    call: usize,
) -> Result<Value, CallError> {
    let _one_at_a_time = survey.planning.lock().await;
    let (snapshot, name) = {
        let mut state = survey.state();
        if let Some(result) = &state.result {
            return Ok(result.clone());
        }
        state.frozen = true;
        let name = state
            .mission_name
            .clone()
            .unwrap_or_else(|| survey.default_name.clone());
        (state.request.clone(), name)
    };
    let (id, run) = run_for(assistant, grant, survey, &snapshot).await?;
    let status = status_of(&run).ok_or(CallError::NotJson)?;
    survey.state().shown = Some(SurveyTurnRun {
        id: id.clone(),
        status,
    });
    let result = match status {
        SurveyTurnRunStatus::Done => {
            let done: DonePlan =
                serde_json::from_value(run["plan"].clone()).map_err(|_| CallError::NotJson)?;
            let card = draft_card(assistant, grant, &snapshot, &name, &done)?;
            summary(&done, &card)
        }
        SurveyTurnRunStatus::Rejected => json!({
            "status": "rejected",
            "code": run["rejection"]["code"],
            "params": allowed_params(&run["rejection"]["params"]),
        }),
        SurveyTurnRunStatus::Running => json!({
            "status": "running",
            "stage": run["stage"],
            "done": run["done"],
            "total": run["total"],
        }),
        SurveyTurnRunStatus::Failed => json!({ "status": "failed" }),
        SurveyTurnRunStatus::Cancelled => json!({ "status": "cancelled" }),
    };
    let now = now_ms((assistant.inner.clock)());
    let rows = ToolRows::of(PLAN_TOOL, call, Map::new(), now, result);
    grant.keep(rows.clone());
    let answer = json!({ "rows": rows.rows });
    if status != SurveyTurnRunStatus::Running {
        survey.state().result = Some(answer.clone());
    }
    Ok(answer)
}

/// A rejection's params, keeping only allowlisted scalar keys. A `field` that is not one of the
/// request's own takes `value`, `min` and `max` with it, since those may be a position.
fn allowed_params(params: &Value) -> Value {
    let Some(params) = params.as_object() else {
        return json!({});
    };
    let field = params.get("field");
    let field_kept = field
        .and_then(Value::as_str)
        .is_some_and(|field| PARAM_FIELDS.contains(&field));
    let kept: Map<String, Value> = params
        .iter()
        .filter(|(key, value)| {
            let with_field = matches!(key.as_str(), "field" | "value" | "min" | "max");
            PARAM_KEYS.contains(&key.as_str())
                && !value.is_object()
                && !value.is_array()
                && (!with_field || field.is_none() || field_kept)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Value::Object(kept)
}

/// The plan's numbers the model may cite: no coordinate, no run id.
fn summary(plan: &DonePlan, card: &str) -> Value {
    let vehicles: Vec<Value> = plan
        .vehicles
        .iter()
        .map(|vehicle| {
            json!({
                "index": vehicle.index,
                "flight_s": vehicle.flight_s,
                "survey_length_m": vehicle.survey_length_m,
                "cells": vehicle.cells,
            })
        })
        .collect();
    json!({
        "status": "done",
        "card": card,
        "alt_m": plan.alt_m,
        "line_spacing_m": plan.line_spacing_m,
        "gsd_m_per_px": plan.gsd_m_per_px,
        "line_count": plan.line_count,
        "makespan_s": plan.makespan_s,
        "cruise_speed_ms": plan.cruise_speed_ms,
        "coverage": {
            "seen_once_pct": plan.checks.coverage.seen_once_pct,
            "multi_view_pct": plan.checks.coverage.multi_view_pct,
            "photos": plan.checks.coverage.photos,
        },
        "terrain": plan.terrain.kind,
        "vehicles": vehicles,
    })
}

/// The fields of a done `FleetSurveyPlan` this module reads.
#[derive(Deserialize)]
struct DonePlan {
    sweep_deg: f64,
    alt_m: f64,
    line_spacing_m: f64,
    trigger_distance_m: f64,
    gsd_m_per_px: f64,
    line_count: u64,
    makespan_s: f64,
    cruise_speed_ms: f64,
    terrain: DoneTerrain,
    vehicles: Vec<VehiclePlan>,
    checks: DoneChecks,
}

#[derive(Deserialize)]
struct DoneTerrain {
    kind: String,
}

#[derive(Deserialize)]
struct DoneChecks {
    coverage: DoneCoverage,
}

#[derive(Deserialize)]
struct DoneCoverage {
    seen_once_pct: f64,
    multi_view_pct: f64,
    photos: u64,
}

#[derive(Deserialize)]
struct VehiclePlan {
    index: usize,
    name: String,
    cells: u64,
    layer_m: f64,
    flight_s: f64,
    survey_length_m: f64,
    survey_route: Vec<Value>,
    flight_path: Vec<FlightPoint>,
    home_offset_m: f64,
    basis: Option<Value>,
}

#[derive(Deserialize)]
struct FlightPoint {
    lat_deg: f64,
    lon_deg: f64,
    alt_m: f64,
}

fn centimetres(m: f64) -> f64 {
    (m * 100.0).round() / 100.0
}

fn relative(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

/// The `MissionPlan` of a done fleet plan: one lane per vehicle, each in its own vehicle's frame.
/// Takeoff to its transit layer, the plan's speed, the legs out, the survey, the legs back, RTL.
fn mission_plan(plan: &DonePlan, area: &Value, name: &str) -> Value {
    let lanes: Vec<Value> = plan
        .vehicles
        .iter()
        .map(|vehicle| {
            let n = vehicle.index + 1;
            let survey_alt = centimetres(plan.alt_m - vehicle.home_offset_m);
            // The planner rounds transit points and `layer_m` the same way, so they compare equal;
            // the survey points' rounding can differ from `survey_alt` by a centimetre.
            let at_survey =
                |point: &FlightPoint| point.alt_m > 0.0 && point.alt_m != vehicle.layer_m;
            let path = &vehicle.flight_path;
            let first = path.iter().position(at_survey).unwrap_or(path.len());
            let last = path.iter().rposition(at_survey).unwrap_or(first);
            let waypoint = |(k, point): (usize, &FlightPoint), leg: &str| {
                json!({
                    "id": format!("v{n}-{leg}-{}", k + 1),
                    "item": {
                        "kind": "waypoint",
                        "at": { "lat_deg": point.lat_deg, "lon_deg": point.lon_deg },
                        "alt": relative(point.alt_m),
                        "hold_s": 0.0,
                        "accept_radius_m": 0.0,
                    },
                })
            };
            let airborne = |point: &&FlightPoint| point.alt_m > 0.0;
            let out = path
                .get(1..first)
                .unwrap_or_default()
                .iter()
                .filter(airborne);
            let back = path
                .get(last + 1..)
                .unwrap_or_default()
                .iter()
                .filter(airborne);
            let geometry = json!({
                "area": area,
                "alt": relative(survey_alt),
                "line_spacing_m": plan.line_spacing_m,
                "angle_deg": plan.sweep_deg,
            });
            let survey = json!({
                "id": format!("v{n}-survey"),
                "item": { "kind": "intent", "intent": {
                    "kind": "survey",
                    "geometry": geometry,
                    "capture": {
                        "photo": { "kind": "distance", "m": plan.trigger_distance_m },
                        "video": false,
                    },
                    "path": { "planned_for": geometry, "waypoints": vehicle.survey_route },
                    "basis": vehicle.basis,
                } },
            });
            let mut steps = vec![
                json!({
                    "id": format!("v{n}-takeoff"),
                    "item": { "kind": "takeoff", "alt": relative(vehicle.layer_m) },
                }),
                json!({
                    "id": format!("v{n}-speed"),
                    "item": {
                        "kind": "change_speed",
                        "speed_type": "groundspeed",
                        "speed_mps": plan.cruise_speed_ms,
                    },
                }),
            ];
            steps.extend(out.enumerate().map(|step| waypoint(step, "out")));
            steps.push(survey);
            steps.extend(back.enumerate().map(|step| waypoint(step, "back")));
            steps.push(json!({ "id": format!("v{n}-rtl"), "item": { "kind": "rtl" } }));
            json!({ "id": format!("lane-{n}"), "name": vehicle.name, "steps": steps })
        })
        .collect();
    json!({
        "version": 1,
        "name": name,
        "head": [],
        "lanes": lanes,
        "tail": [],
        "fences": [],
        "safety": {},
    })
}

/// Drafts the card that saves a done plan to the library, from the request that was posted.
fn draft_card(
    assistant: &Assistant,
    grant: &Grant,
    snapshot: &Map<String, Value>,
    name: &str,
    plan: &DonePlan,
) -> Result<String, CallError> {
    let toolbox = assistant
        .inner
        .toolbox
        .get()
        .ok_or(CallError::UnknownTool)?;
    let tool = toolbox
        .registry
        .get(SAVE_TOOL)
        .ok_or(CallError::UnknownTool)?;
    let area = snapshot.get("area").cloned().unwrap_or(Value::Null);
    let mut body = Map::new();
    body.insert("folder".to_owned(), Value::Null);
    body.insert("plan".to_owned(), mission_plan(plan, &area, name));
    let now = now_ms((assistant.inner.clock)());
    cards::draft_built(grant, tool, body, now)
}

/// Ends the turn's survey. A failed turn cancels the run it started; a start still on its way
/// is cancelled when it answers.
pub(crate) async fn finish(
    assistant: &Assistant,
    grant: &Grant,
    succeeded: bool,
) -> Option<Finished> {
    let survey = grant.survey.as_ref()?;
    let (turn, started, remembered) = {
        let mut state = survey.state();
        state.ended = true;
        let turn = SurveyTurn {
            request: state.request.clone(),
            changes: state.changes.clone(),
            run: state.shown.clone(),
        };
        (turn, state.started.clone(), state.remembered.clone())
    };
    if succeeded {
        return Some(Finished {
            turn,
            remember: remembered,
        });
    }
    if let Some(id) = started {
        cancel_run(assistant, grant, &id).await;
    }
    Some(Finished {
        turn,
        remember: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_read_from_the_utterance() {
        assert_eq!(said_numbers("고도 상한 120으로, GSD 2.5센티"), [120.0, 2.5]);
        assert!(said_numbers("고도 올려 줘").is_empty());
    }

    #[test]
    fn a_position_rejection_keeps_nothing_of_its_field() {
        let params = json!({
            "field": "position", "value": 36.1, "min": -90.0, "max": 90.0, "lat_deg": 36.1,
        });
        assert_eq!(allowed_params(&params), json!({}));
        let count = json!({ "count": 5, "max": 4, "vehicles": ["a", "b"] });
        assert_eq!(allowed_params(&count), json!({ "count": 5, "max": 4 }));
    }

    #[test]
    fn percentages_scale_by_division() {
        let mut state = State {
            request: Map::new(),
            mission_name: None,
            changes: Vec::new(),
            frozen: false,
            remembered: None,
            started: None,
            shown: None,
            result: None,
            ended: false,
        };
        apply(&mut state, SurveyField::FrontOverlapPct, &json!(70.0));
        apply(&mut state, SurveyField::GsdCm, &json!(2.0));
        assert_eq!(state.request["overlap"]["front"], json!(0.7));
        assert_eq!(state.request["target_gsd_m_per_px"], json!(0.02));
    }

    /// The planner rounds the survey points' altitude as one difference, 87.346 - 12.344 to 75.0,
    /// while the plan rounds the altitude and the offset apart, 87.35 - 12.34 = 75.01. The lane
    /// still flies out and back on its transit layer.
    #[test]
    fn legs_stay_on_the_transit_layer_when_roundings_differ() {
        let point = |lat: f64, alt: f64| json!({ "lat_deg": lat, "lon_deg": 127.0, "alt_m": alt });
        let plan: DonePlan = serde_json::from_value(json!({
            "sweep_deg": 0.0,
            "alt_m": 87.35,
            "line_spacing_m": 20.0,
            "trigger_distance_m": 14.5,
            "gsd_m_per_px": 0.03,
            "line_count": 2,
            "makespan_s": 600.0,
            "cruise_speed_ms": 8.0,
            "terrain": { "kind": "checked" },
            "checks": { "coverage": { "seen_once_pct": 100.0, "multi_view_pct": 90.0, "photos": 40 } },
            "vehicles": [{
                "index": 0,
                "name": "v1",
                "cells": 2,
                "layer_m": 40.0,
                "flight_s": 600.0,
                "survey_length_m": 500.0,
                "survey_route": [],
                "flight_path": [
                    point(36.0, 40.0),
                    point(36.001, 40.0),
                    point(36.002, 75.0),
                    point(36.003, 75.0),
                    point(36.004, 40.0),
                    point(36.0, 40.0),
                ],
                "home_offset_m": 12.34,
                "basis": null,
            }],
        }))
        .unwrap();
        let mission = mission_plan(&plan, &Value::Null, "측량");
        let steps: Vec<(&str, Option<f64>)> = mission["lanes"][0]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| {
                (
                    step["id"].as_str().unwrap(),
                    step["item"]["alt"]["m"].as_f64(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("v1-takeoff", Some(40.0)),
                ("v1-speed", None),
                ("v1-out-1", Some(40.0)),
                ("v1-survey", None),
                ("v1-back-1", Some(40.0)),
                ("v1-back-2", Some(40.0)),
                ("v1-rtl", None),
            ]
        );
    }

    #[test]
    fn mission_names_are_short_plain_text() {
        assert!(MissionName::try_from("자동 측량 시험".to_owned()).is_ok());
        assert!(MissionName::try_from(" ".to_owned()).is_err());
        assert!(MissionName::try_from("a\nb".to_owned()).is_err());
        assert!(MissionName::try_from("가".repeat(61)).is_err());
    }
}
