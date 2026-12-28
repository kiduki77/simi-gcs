//! `POST /api/fleet/v1/vehicles/{sysid}/setup-wizard/preview` and `.../setup-wizard/apply`
//! (spec FLT-34): the guided setup's questions, prefills, matching baselines and the exact change
//! list, and the administrator's apply of that list through the parameter batch (FLT-30).
//!
//! The question bank is the old GCS's, exported to `assets/setup-wizard.json`. Answers, the
//! vehicle's list and fresh telemetry, and a chosen baseline make the change list, as the old
//! `VehicleSetupWizardService.preview` did. Apply evaluates the same answers again on what the
//! vehicle shows then, so a prefill that went stale or a list that changed never reaches the
//! vehicle, and writes the rows through the batch with `ArmedGuard(SetupWizardApply)`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use design_api::{ParamBaseline, VehicleDesignRef};
use ops_api::{
    Clock, FixType, GuardSite, LinkState, ParamName, SensorState, Stamp, Sysid, VehicleSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params as ErrorParams,
    Role, RouteSpec, Routes,
};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use crate::baseline::{self, Baseline, BaselineSummary, BaselineView};
use crate::compare::{DesignUnavailable, LinkedDesigns};
use crate::params::metadata::{self, MetadataSupport, ParamMetadataSet};
use crate::params::write::{Source, as_f64, described, plan_on, run_to_end};
use crate::params::{
    Change, Current, ParamBatchView, ParamFirmware, ParamPlanRow, Plan, RowOutcome, WriteError,
    number,
};

const PREVIEW: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("reads the vehicle and changes nothing"),
    assistant: AssistantClass::Forbidden,
};

pub(crate) const APPLY: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the values read back"),
    assistant: AssistantClass::Forbidden,
};

const WIZARD_APPLY: EventKind = EventKind::setting("fleet.setup.wizard_apply");

/// The bank has 32 questions; more answers than this are not a wizard's.
const MAX_ANSWERS: usize = 64;
const MAX_ANSWER_CHARS: usize = 32;
/// Battery telemetry older than this fills nothing in (the old `_BATTERY_FRESH_S`).
const BATTERY_FRESH: Duration = Duration::from_secs(3);
const CELL_VOLTS_MIN: f64 = 3.3;
const CELL_VOLTS_MAX: f64 = 4.25;
const MAX_CELLS: u32 = 16;

/// The setup wizard, baseline apply, design comparison and design proposal routes.
#[derive(Clone)]
pub struct Setup {
    pub(crate) writes: crate::params::ParamWrites,
    pub(crate) designs: Arc<dyn LinkedDesigns>,
    clock: Arc<dyn Clock>,
}

impl Setup {
    /// `clock` judges how fresh the vehicle's telemetry is.
    pub fn new(
        writes: crate::params::ParamWrites,
        designs: Arc<dyn LinkedDesigns>,
        clock: Arc<dyn Clock>,
    ) -> Setup {
        Setup {
            writes,
            designs,
            clock,
        }
    }

    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(setup_wizard_preview), PREVIEW)
            .route(simi_http::handler!(setup_wizard_apply), APPLY)
            .route(
                simi_http::handler!(crate::baseline::baseline_apply),
                crate::baseline::APPLY,
            )
            .route(
                simi_http::handler!(crate::compare::param_compare),
                crate::compare::COMPARE,
            )
            .route(
                simi_http::handler!(crate::proposal::proposal_preview),
                PREVIEW,
            )
            .route(simi_http::handler!(crate::proposal::proposal_apply), APPLY)
            .with_state(self.clone())
    }

    /// The vehicle's list in the fleet's epoch and what the fleet shows of it now.
    pub(crate) fn vehicle(&self, sysid: u8) -> Result<Vehicle, SetupError> {
        let sysid = Sysid::new(sysid).ok_or(WriteError::UnknownVehicle)?;
        let params = self.writes.inner.params();
        let current = params.current(sysid).map_err(WriteError::from)?;
        let snapshot = params
            .states()
            .snapshot(sysid)
            .ok_or(WriteError::UnknownVehicle)?;
        Ok(Vehicle {
            sysid,
            current,
            snapshot,
            now: self.clock.now(),
        })
    }

    /// The design linked to the vehicle, through the registry's port.
    pub(crate) async fn linked(
        &self,
        sysid: Sysid,
    ) -> Result<Option<(VehicleDesignRef, ParamBaseline)>, SetupError> {
        self.designs
            .linked(sysid)
            .await
            .map_err(|DesignUnavailable| SetupError::DesignUnavailable)
    }

    /// Writes `changes` as one batch from `source` and answers the batch, or the error of its
    /// first row when that row was refused before anything was sent.
    pub(crate) async fn write(
        &self,
        vehicle: &Vehicle,
        source: Source,
        changes: Vec<Change>,
        digest: String,
        confirm_out_of_range: bool,
        actor: Actor,
    ) -> Result<Json<SetupApplied>, SetupError> {
        let inner = Arc::clone(&self.writes.inner);
        let sysid = vehicle.sysid;
        let batch = run_to_end(async move {
            inner
                .apply_at(
                    source,
                    sysid,
                    &changes,
                    &digest,
                    confirm_out_of_range,
                    actor,
                )
                .await
        })
        .await?;
        if let Some(RowOutcome::Failed(error)) = batch.rows.first().map(|row| &row.outcome) {
            return Err(error.clone().into());
        }
        let list = &vehicle.current.list;
        let reboot_required = batch.rows.iter().any(|row| {
            matches!(row.outcome, RowOutcome::Landed(_))
                && described(list, &row.name).is_some_and(|meta| meta.reboot)
        });
        Ok(Json(SetupApplied {
            batch: batch.into(),
            reboot_required,
        }))
    }
}

/// A vehicle with a list in the fleet's current epoch.
pub(crate) struct Vehicle {
    pub sysid: Sysid,
    pub current: Current,
    pub snapshot: Arc<VehicleSnapshot>,
    pub now: Stamp,
}

impl Vehicle {
    pub fn firmware(&self) -> Firmware {
        self.current.list.firmware
    }

    pub fn support(&self) -> MetadataSupport {
        self.choice().support
    }

    fn choice(&self) -> metadata::Choice {
        metadata::choose(self.current.list.firmware, self.current.list.version)
    }

    /// The firmware series as `major.minor`, `None` when the vehicle has not said its version.
    pub fn series(&self) -> Option<String> {
        self.current
            .list
            .version
            .map(|version| format!("{}.{}", version.major, version.minor))
    }

    pub fn value(&self, name: &str) -> Option<f64> {
        let name = ParamName::new(name)?;
        self.current
            .list
            .params
            .get(&name)
            .map(|param| as_f64(param.value))
    }

    pub fn has(&self, name: &str) -> bool {
        self.value(name).is_some()
    }

    /// The pack voltage, when the link is up and the battery was heard within
    /// [`BATTERY_FRESH`].
    fn voltage(&self) -> Option<f64> {
        if !matches!(self.snapshot.link, LinkState::Alive { .. }) {
            return None;
        }
        let fresh = self
            .snapshot
            .battery
            .age(self.now.mono)
            .is_some_and(|age| age < BATTERY_FRESH);
        fresh
            .then(|| self.snapshot.battery.value().and_then(|b| b.voltage_v))
            .flatten()
    }

    fn sensor(&self, pick: fn(&ops_api::SensorHealth) -> SensorState) -> Option<SensorState> {
        self.snapshot.sensors.value().map(pick)
    }

    pub fn is_sim(&self) -> bool {
        matches!(self.snapshot.origin, ops_api::VehicleOrigin::Sim { .. })
    }
}

pub(crate) fn firmware_name(firmware: Firmware) -> ParamFirmware {
    match firmware {
        Firmware::ArduPilot => ParamFirmware::Ardupilot,
        Firmware::Px4 => ParamFirmware::Px4,
    }
}

/// Parameters travel as float32, so two values the vehicle cannot tell apart are the same.
pub(crate) fn same_on_wire(a: f64, b: f64) -> bool {
    (a as f32).to_bits() == (b as f32).to_bits()
}

// The question bank.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Profile,
    Hardware,
    Power,
    Navigation,
    Control,
    Mission,
    Safety,
}

const SECTIONS: [Section; 7] = [
    Section::Profile,
    Section::Hardware,
    Section::Power,
    Section::Navigation,
    Section::Control,
    Section::Mission,
    Section::Safety,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BankFirmware {
    Ardupilot,
    Px4,
}

impl From<Firmware> for BankFirmware {
    fn from(firmware: Firmware) -> Self {
        match firmware {
            Firmware::ArduPilot => BankFirmware::Ardupilot,
            Firmware::Px4 => BankFirmware::Px4,
        }
    }
}

impl BankFirmware {
    pub(crate) fn is(self, firmware: Firmware) -> bool {
        self == firmware.into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrefillSource {
    Vehicle,
    Baseline,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bank {
    questions: Vec<Question>,
    battery_inputs: Vec<BatteryInput>,
    safety_rules: Vec<SafetyRule>,
    safety_parameters: SafetyNames,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    key: String,
    section: Section,
    options: Vec<String>,
    conditions: Vec<Condition>,
    firmware: Vec<BankFirmware>,
    managed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Condition {
    question: String,
    answers: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatteryInput {
    question: String,
    firmware: BankFirmware,
    parameter: String,
    min: f64,
    max: f64,
    unit: String,
    integer: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SafetyRule {
    question: String,
    firmware: BankFirmware,
    /// The first one the vehicle has is used: names and values change between firmware versions.
    candidates: Vec<RuleCandidate>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleCandidate {
    pub parameter: String,
    /// Option to parameter value, in the bank's order.
    pub values: Vec<(String, f64)>,
}

impl RuleCandidate {
    fn value_of(&self, option: &str) -> Option<f64> {
        self.values
            .iter()
            .find(|(candidate, _)| candidate == option)
            .map(|(_, value)| *value)
    }

    pub(crate) fn option_of(&self, value: f64) -> Option<&str> {
        self.values
            .iter()
            .find(|(_, mapped)| *mapped == value)
            .map(|(option, _)| option.as_str())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SafetyNames {
    prefixes: Vec<String>,
    names: Vec<String>,
}

pub(crate) fn bank() -> &'static Bank {
    static BANK: OnceLock<Bank> = OnceLock::new();
    BANK.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/setup-wizard.json"))
            .expect("the embedded setup wizard bank matches Bank")
    })
}

impl Bank {
    fn battery_input(&self, question: &str, firmware: Firmware) -> Option<&BatteryInput> {
        self.battery_inputs
            .iter()
            .find(|input| input.question == question && input.firmware.is(firmware))
    }

    /// Each safety question's rule for `firmware`, in the bank's order.
    pub(crate) fn rules(
        &self,
        firmware: Firmware,
    ) -> impl Iterator<Item = (&str, &[RuleCandidate])> {
        self.rules_of(firmware.into())
    }

    pub(crate) fn rules_of(
        &self,
        firmware: BankFirmware,
    ) -> impl Iterator<Item = (&str, &[RuleCandidate])> {
        self.safety_rules
            .iter()
            .filter(move |rule| rule.firmware == firmware)
            .map(|rule| (rule.question.as_str(), rule.candidates.as_slice()))
    }

    fn rule(&self, question: &str, firmware: Firmware) -> Option<&[RuleCandidate]> {
        self.rules(firmware)
            .find(|(key, _)| *key == question)
            .map(|(_, candidates)| candidates)
    }

    /// A value the wizard counts as a number answer to `question`: finite, inside the input's
    /// bounds, and whole when the input is.
    fn battery_number(&self, question: &str, firmware: Firmware, answer: &str) -> bool {
        let Some(input) = self.battery_input(question, firmware) else {
            return false;
        };
        answer.trim().parse::<f64>().is_ok_and(|value| {
            value.is_finite()
                && (input.min..=input.max).contains(&value)
                && (!input.integer || value.fract() == 0.0)
        })
    }
}

/// The rule's first parameter the vehicle has.
fn rule_candidate<'a>(
    rule: Option<&'a [RuleCandidate]>,
    vehicle: &Vehicle,
) -> Option<&'a RuleCandidate> {
    rule?
        .iter()
        .find(|candidate| vehicle.has(&candidate.parameter))
}

/// A failsafe, geofence, return, arming or battery-failsafe parameter: the old GCS's
/// `is_safety_parameter`, with its names and prefixes exported unchanged.
pub(crate) fn is_safety_param(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let names = &bank().safety_parameters;
    names.names.contains(&upper)
        || names
            .prefixes
            .iter()
            .any(|prefix| upper.starts_with(prefix.as_str()))
}

/// Whether the descriptions name `value` as one of the parameter's values.
fn named_value(set: &ParamMetadataSet, parameter: &str, value: f64) -> bool {
    set.parameters
        .get(parameter)
        .is_some_and(|meta| meta.values.iter().any(|named| named.value == value.trunc()))
}

// Prefills.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    Parameter,
    SysStatus,
    Telemetry,
    Baseline,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(untagged)]
pub enum EvidenceValue {
    Number(f64),
    Text(String),
}

/// What a prefill was read from.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Evidence {
    pub source: EvidenceSource,
    pub name: String,
    pub value: EvidenceValue,
}

impl Evidence {
    pub(crate) fn parameter(name: &str, value: f64) -> Evidence {
        Evidence {
            source: EvidenceSource::Parameter,
            name: name.to_owned(),
            value: EvidenceValue::Number(value),
        }
    }

    fn sys_status(name: &str, value: EvidenceValue) -> Evidence {
        Evidence {
            source: EvidenceSource::SysStatus,
            name: name.to_owned(),
            value,
        }
    }

    fn voltage(voltage: f64) -> Evidence {
        Evidence::sys_status("voltage_battery", EvidenceValue::Number(voltage))
    }

    pub(crate) fn baseline(name: &str, value: EvidenceValue) -> Evidence {
        Evidence {
            source: EvidenceSource::Baseline,
            name: name.to_owned(),
            value,
        }
    }
}

/// An answer the vehicle or a baseline gives before the operator does. With
/// `needs_confirmation` it only pre-selects and never counts as an answer.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Prefill {
    pub answer: String,
    pub source: PrefillSource,
    pub needs_confirmation: bool,
    pub evidence: Vec<Evidence>,
}

impl Prefill {
    pub(crate) fn vehicle(answer: &str, evidence: Vec<Evidence>) -> Prefill {
        Prefill {
            answer: answer.to_owned(),
            source: PrefillSource::Vehicle,
            needs_confirmation: false,
            evidence,
        }
    }

    pub(crate) fn baseline(answer: &str, evidence: Vec<Evidence>) -> Prefill {
        Prefill {
            answer: answer.to_owned(),
            source: PrefillSource::Baseline,
            needs_confirmation: false,
            evidence,
        }
    }

    fn needing_confirmation(self) -> Prefill {
        Prefill {
            needs_confirmation: true,
            ..self
        }
    }
}

fn sensor_name(state: SensorState) -> &'static str {
    match state {
        SensorState::Ok => "ok",
        SensorState::Fail => "fail",
        SensorState::Absent => "absent",
        SensorState::Disabled => "disabled",
    }
}

/// How many GNSS receivers the list configures, and the parameters that say so.
fn gps(vehicle: &Vehicle) -> Option<(usize, Vec<Evidence>)> {
    let read = |names: &[&str]| -> Option<(String, f64)> {
        names
            .iter()
            .find_map(|name| vehicle.value(name).map(|value| ((*name).to_owned(), value)))
    };
    let counted: Vec<(String, f64)> = match vehicle.firmware() {
        Firmware::ArduPilot => {
            let first = read(&["GPS1_TYPE", "GPS_TYPE"])?;
            std::iter::once(first)
                .chain(read(&["GPS2_TYPE", "GPS_TYPE2"]))
                .collect()
        }
        Firmware::Px4 if vehicle.has("GPS_1_CONFIG") => ["GPS_1_CONFIG", "GPS_2_CONFIG"]
            .iter()
            .filter_map(|name| read(&[name]))
            .collect(),
        Firmware::Px4 => {
            let state = vehicle
                .sensor(|health| health.gps)
                .filter(|state| matches!(state, SensorState::Ok | SensorState::Fail))?;
            if vehicle.value("SYS_HAS_GPS") != Some(1.0) {
                return None;
            }
            let evidence = vec![
                Evidence::parameter("SYS_HAS_GPS", 1.0),
                Evidence::sys_status("gps", EvidenceValue::Text(sensor_name(state).to_owned())),
            ];
            return Some((1, evidence));
        }
    };
    let configured = counted.iter().filter(|(_, value)| *value != 0.0).count();
    let evidence = counted
        .iter()
        .map(|(name, value)| Evidence::parameter(name, *value))
        .collect();
    (configured > 0).then_some((configured, evidence))
}

/// Whether an optical flow or vision source is configured. `None` when the list lacks the
/// parameters that tell.
fn other_position_aids(vehicle: &Vehicle) -> Option<(bool, Vec<Evidence>)> {
    type Aided = fn(f64, f64) -> bool;
    let (names, aided): ([&str; 2], Aided) = match vehicle.firmware() {
        Firmware::ArduPilot => (["FLOW_TYPE", "EK3_SRC1_POSXY"], |flow, source| {
            flow != 0.0 || source != 3.0
        }),
        // EKF2_OF_CTRL is on by default and says nothing about a sensor; the flow count does.
        Firmware::Px4 => (["EKF2_EV_CTRL", "SYS_HAS_NUM_OF"], |vision, flow| {
            vision != 0.0 || flow != 0.0
        }),
    };
    let first = vehicle.value(names[0])?;
    let second = vehicle.value(names[1])?;
    let evidence = vec![
        Evidence::parameter(names[0], first),
        Evidence::parameter(names[1], second),
    ];
    Some((aided(first, second), evidence))
}

fn navigation_source(vehicle: &Vehicle, gps: Option<&(usize, Vec<Evidence>)>) -> Option<Prefill> {
    let (_, gps_evidence) = gps?;
    let aids = other_position_aids(vehicle);
    let aided = aids.as_ref().map(|(aided, _)| *aided);
    let mut evidence = gps_evidence.clone();
    if let Some((_, aid_evidence)) = &aids {
        evidence.extend(aid_evidence.iter().cloned());
    }
    if aided == Some(true) {
        return Some(Prefill::vehicle("mixed", evidence).needing_confirmation());
    }
    let rtk = vehicle
        .snapshot
        .gps
        .value()
        .is_some_and(|fix| fix.fix == FixType::RtkFixed);
    if rtk {
        evidence.push(Evidence {
            source: EvidenceSource::Telemetry,
            name: "gps_fix_type".to_owned(),
            value: EvidenceValue::Number(6.0),
        });
        return Some(Prefill::vehicle("rtk", evidence));
    }
    (aided == Some(false)).then(|| Prefill::vehicle("gnss", evidence))
}

fn esc_protocol(vehicle: &Vehicle) -> Option<Prefill> {
    match vehicle.firmware() {
        Firmware::ArduPilot => {
            let value = vehicle.value("MOT_PWM_TYPE")?;
            let answer = match value.trunc() as i64 {
                0 => "pwm",
                1 | 2 => "oneshot",
                4..=7 => "dshot",
                _ => return None,
            };
            Some(Prefill::vehicle(
                answer,
                vec![Evidence::parameter("MOT_PWM_TYPE", value)],
            ))
        }
        Firmware::Px4 => {
            let value = vehicle
                .value("DSHOT_CONFIG")
                .filter(|value| *value != 0.0)?;
            Some(Prefill::vehicle(
                "dshot",
                vec![Evidence::parameter("DSHOT_CONFIG", value)],
            ))
        }
    }
}

fn battery_source(vehicle: &Vehicle, voltage: Option<f64>) -> Option<Prefill> {
    let voltage = voltage?;
    let candidate = bank().rule("battery_source", vehicle.firmware())?.first()?;
    let value = vehicle.value(&candidate.parameter)?;
    let answer = candidate.option_of(value)?;
    Some(Prefill::vehicle(
        answer,
        vec![
            Evidence::parameter(&candidate.parameter, value),
            Evidence::voltage(voltage),
        ],
    ))
}

/// The one cell count the pack voltage fits, on PX4 (ArduPilot sets no cell count).
fn cell_count(firmware: Firmware, voltage: Option<f64>) -> Option<u32> {
    let voltage = voltage.filter(|_| firmware == Firmware::Px4)?;
    let fits: Vec<u32> = (1..=MAX_CELLS)
        .filter(|cells| {
            let per_cell = voltage / f64::from(*cells);
            (CELL_VOLTS_MIN..=CELL_VOLTS_MAX).contains(&per_cell)
        })
        .collect();
    match fits.as_slice() {
        [cells] => Some(*cells),
        _ => None,
    }
}

/// The answers the vehicle itself reports. MAV_TYPE is not kept for a vehicle whose profile
/// resolved, so the frame layout is never filled in.
fn vehicle_prefills(vehicle: &Vehicle) -> BTreeMap<&'static str, Prefill> {
    let voltage = vehicle.voltage();
    let gps = gps(vehicle);
    let mut found = BTreeMap::new();
    if let Some((count, evidence)) = &gps {
        let answer = if *count == 1 { "one" } else { "two" };
        found.insert("gps_count", Prefill::vehicle(answer, evidence.clone()));
    }
    if vehicle.sensor(|health| health.rc) == Some(SensorState::Ok) {
        let evidence = vec![Evidence::sys_status(
            "rc",
            EvidenceValue::Text("ok".to_owned()),
        )];
        found.insert("rc_present", Prefill::vehicle("yes", evidence));
    }
    if let Some(prefill) = navigation_source(vehicle, gps.as_ref()) {
        found.insert("navigation_source", prefill);
    }
    if let Some(prefill) = esc_protocol(vehicle) {
        found.insert("esc_protocol", prefill);
    }
    if let Some(prefill) = battery_source(vehicle, voltage) {
        found.insert("battery_source", prefill);
    }
    if let (Some(cells), Some(voltage)) = (cell_count(vehicle.firmware(), voltage), voltage) {
        let prefill = Prefill::vehicle(&cells.to_string(), vec![Evidence::voltage(voltage)])
            .needing_confirmation();
        found.insert("battery_cells", prefill);
    }
    found
}

// Evaluation.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnswerOrigin {
    Operator,
    Vehicle,
    Baseline,
}

impl From<PrefillSource> for AnswerOrigin {
    fn from(source: PrefillSource) -> Self {
        match source {
            PrefillSource::Vehicle => AnswerOrigin::Vehicle,
            PrefillSource::Baseline => AnswerOrigin::Baseline,
        }
    }
}

/// A battery input answered with a number.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct NumberInput {
    pub min: f64,
    pub max: f64,
    pub unit: String,
    pub integer: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QuestionView {
    pub key: String,
    pub section: Section,
    /// The choices this vehicle's firmware can take. A number input takes `unknown` or a number.
    pub options: Vec<String>,
    pub number: Option<NumberInput>,
    /// The answer writes `parameter`.
    pub managed: bool,
    pub parameter: Option<String>,
    /// The option, or the number, the vehicle holds now.
    pub current_answer: Option<String>,
    pub prefill: Option<Prefill>,
    pub answer: Option<String>,
    pub answer_origin: Option<AnswerOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SectionView {
    pub key: Section,
    pub answered: usize,
    pub total: usize,
}

/// One parameter the answers or the chosen baseline change.
#[derive(Debug, Clone)]
pub(crate) struct SetupRow {
    name: ParamName,
    value: f64,
    question: Option<String>,
    answer: Option<String>,
    baseline_id: Option<String>,
}

pub(crate) type Answers = BTreeMap<String, String>;

/// The wizard answered on one vehicle.
struct Answered {
    questions: Vec<QuestionView>,
    sections: Vec<SectionView>,
    unanswered: Vec<String>,
    invalid: Vec<String>,
    rows: Vec<SetupRow>,
    candidates: Vec<&'static Baseline>,
    chosen: Option<&'static Baseline>,
    battery_issues: Vec<String>,
}

impl Answered {
    fn complete(&self) -> bool {
        self.unanswered.is_empty() && self.invalid.is_empty()
    }

    fn changes(&self) -> Vec<Change> {
        self.rows
            .iter()
            .map(|row| Change {
                name: row.name.clone(),
                value: row.value,
            })
            .collect()
    }
}

fn is_visible(question: &Question, effective: &Answers) -> bool {
    question.conditions.iter().all(|condition| {
        effective
            .get(&condition.question)
            .is_some_and(|answer| condition.answers.contains(answer))
    })
}

/// A question as this vehicle shows it, before prefills and answers.
fn shown(question: &Question, vehicle: &Vehicle, set: &ParamMetadataSet) -> QuestionView {
    let firmware = vehicle.firmware();
    let mut view = QuestionView {
        key: question.key.clone(),
        section: question.section,
        options: question.options.clone(),
        number: None,
        managed: false,
        parameter: None,
        current_answer: None,
        prefill: None,
        answer: None,
        answer_origin: None,
    };
    if let Some(input) = bank().battery_input(&question.key, firmware) {
        let current = vehicle.value(&input.parameter);
        view.options = vec!["unknown".to_owned()];
        view.managed = current.is_some();
        view.parameter = current.map(|_| input.parameter.clone());
        view.current_answer = current.map(|value| value.to_string());
        view.number = Some(NumberInput {
            min: input.min,
            max: input.max,
            unit: input.unit.clone(),
            integer: input.integer,
        });
        return view;
    }
    let Some(candidate) = rule_candidate(bank().rule(&question.key, firmware), vehicle) else {
        return view;
    };
    view.options.retain(|option| {
        option == "unknown"
            || candidate
                .value_of(option)
                .is_some_and(|value| named_value(set, &candidate.parameter, value))
    });
    let current = vehicle.value(&candidate.parameter);
    view.current_answer = current
        .and_then(|value| candidate.option_of(value))
        .map(str::to_owned);
    view.managed = question.managed;
    view.parameter = Some(candidate.parameter.clone());
    view
}

fn parameter_name(name: &str) -> ParamName {
    ParamName::new(name).expect("bank and baseline parameter names are MAVLink ids")
}

/// The old `VehicleSetupWizardService._evaluate`, on what the vehicle shows now.
fn evaluate(vehicle: &Vehicle, answers: &Answers) -> Answered {
    let bank = bank();
    let firmware = vehicle.firmware();
    let set = metadata::set(vehicle.choice().set);
    let candidates = baseline::candidates(vehicle);
    let mut prefills = vehicle_prefills(vehicle);
    if let [only] = candidates.as_slice() {
        prefills.insert("baseline", only.match_prefill());
    }
    let chosen = if answers.get("setup_mode").map(String::as_str) == Some("clone") {
        let wanted = answers
            .get("baseline")
            .or_else(|| prefills.get("baseline").map(|prefill| &prefill.answer));
        candidates
            .iter()
            .copied()
            .find(|baseline| Some(&baseline.id) == wanted)
    } else {
        None
    };
    if let Some(chosen) = chosen {
        for (question, prefill) in chosen.prefills() {
            prefills.entry(question).or_insert(prefill);
        }
    }
    let battery_mode = answers.get("setup_mode").map(String::as_str) == Some("battery");

    let mut effective = answers.clone();
    let mut visible: Vec<&Question> = Vec::new();
    let mut questions = Vec::new();
    for question in &bank.questions {
        if !question.firmware.iter().any(|fw| fw.is(firmware)) {
            continue;
        }
        let shows = if battery_mode {
            question.section == Section::Power
        } else {
            is_visible(question, &effective)
        };
        if !shows {
            continue;
        }
        let mut view = shown(question, vehicle, set);
        if question.key == "baseline" {
            view.options = candidates
                .iter()
                .map(|baseline| baseline.id.clone())
                .chain(["unknown".to_owned()])
                .collect();
        }
        let prefill = prefills
            .get(question.key.as_str())
            .filter(|prefill| {
                view.options.contains(&prefill.answer)
                    || bank.battery_number(&question.key, firmware, &prefill.answer)
            })
            .cloned();
        let operator = answers.contains_key(&question.key);
        if let Some(prefill) = &prefill
            && !prefill.needs_confirmation
            && !operator
        {
            effective.insert(question.key.clone(), prefill.answer.clone());
        }
        view.answer = effective.get(&question.key).cloned();
        view.answer_origin = if operator {
            Some(AnswerOrigin::Operator)
        } else {
            prefill
                .as_ref()
                .filter(|_| view.answer.is_some())
                .map(|prefill| prefill.source.into())
        };
        view.prefill = prefill;
        visible.push(question);
        questions.push(view);
    }

    let allowed: BTreeMap<&str, &[String]> = questions
        .iter()
        .map(|view| (view.key.as_str(), view.options.as_slice()))
        .collect();
    let mut invalid: BTreeSet<String> = answers
        .iter()
        .filter(|(key, answer)| !(key.as_str() == "setup_mode" && answer.as_str() == "battery"))
        .filter(|(key, answer)| match allowed.get(key.as_str()) {
            None => true,
            Some(options) => {
                !options.contains(answer) && !bank.battery_number(key, firmware, answer)
            }
        })
        .map(|(key, _)| key.clone())
        .collect();

    let mut rows = rule_rows(vehicle, set, &visible, &effective);
    if let Some(chosen) = chosen {
        let owned = owned_parameters(firmware, &visible);
        let (baseline_rows, missing) = chosen.rows(vehicle, &owned);
        rows.extend(baseline_rows);
        if !missing.is_empty() {
            invalid.insert("baseline".to_owned());
        }
    }
    let mut battery_issues = Vec::new();
    for input in bank
        .battery_inputs
        .iter()
        .filter(|input| input.firmware.is(firmware))
    {
        if !allowed.contains_key(input.question.as_str()) {
            continue;
        }
        let answer = effective
            .get(&input.question)
            .map_or("unknown", String::as_str);
        if answer == "unknown" {
            battery_issues.push(input.question.clone());
            continue;
        }
        if !bank.battery_number(&input.question, firmware, answer) {
            continue;
        }
        let Some(current) = vehicle.value(&input.parameter) else {
            battery_issues.push(input.parameter.clone());
            continue;
        };
        let value: f64 = answer.trim().parse().expect("a battery number parses");
        if !same_on_wire(value, current) {
            rows.push(SetupRow {
                name: parameter_name(&input.parameter),
                value,
                question: Some(input.question.clone()),
                answer: Some(answer.to_owned()),
                baseline_id: None,
            });
        }
    }
    match effective.get("battery_count").map(String::as_str) {
        None | Some("unknown") => battery_issues.push("battery_count".to_owned()),
        Some("one") => {}
        Some(_) => {
            invalid.insert("battery_count".to_owned());
        }
    }
    if firmware == Firmware::Px4 {
        if matches!(
            effective.get("battery_source").map(String::as_str),
            None | Some("unknown")
        ) {
            battery_issues.push("battery_source".to_owned());
        }
        let projected = |name: &str| {
            rows.iter()
                .find(|row| row.name.as_str() == name)
                .map(|row| row.value)
                .or_else(|| vehicle.value(name))
        };
        if let (Some(empty), Some(full)) = (projected("BAT1_V_EMPTY"), projected("BAT1_V_CHARGED"))
            && empty >= full
        {
            invalid.insert("battery_empty".to_owned());
        }
    }

    let unanswered: Vec<String> = questions
        .iter()
        .filter(|view| !effective.contains_key(&view.key))
        .map(|view| view.key.clone())
        .collect();
    let sections = SECTIONS
        .iter()
        .filter_map(|section| {
            let members: Vec<&QuestionView> = questions
                .iter()
                .filter(|view| view.section == *section)
                .collect();
            (!members.is_empty()).then(|| SectionView {
                key: *section,
                answered: members
                    .iter()
                    .filter(|view| effective.contains_key(&view.key))
                    .count(),
                total: members.len(),
            })
        })
        .collect();
    Answered {
        questions,
        sections,
        unanswered,
        invalid: invalid.into_iter().collect(),
        rows,
        candidates,
        chosen,
        battery_issues,
    }
}

/// The rows the safety answers make: each answer's value of the rule's first parameter the
/// vehicle has, when the descriptions name that value.
fn rule_rows(
    vehicle: &Vehicle,
    set: &ParamMetadataSet,
    visible: &[&Question],
    effective: &Answers,
) -> Vec<SetupRow> {
    let mut rows = Vec::new();
    for (question, rule) in bank().rules(vehicle.firmware()) {
        if !visible.iter().any(|shown| shown.key == question) {
            continue;
        }
        let Some(answer) = effective.get(question) else {
            continue;
        };
        let Some(candidate) = rule_candidate(Some(rule), vehicle) else {
            continue;
        };
        let Some(value) = candidate.value_of(answer) else {
            continue;
        };
        if !named_value(set, &candidate.parameter, value) {
            continue;
        }
        let current = vehicle.value(&candidate.parameter).unwrap_or(f64::NAN);
        if same_on_wire(current, value) {
            continue;
        }
        rows.push(SetupRow {
            name: parameter_name(&candidate.parameter),
            value,
            question: Some(question.to_owned()),
            answer: Some(answer.clone()),
            baseline_id: None,
        });
    }
    rows
}

/// Every parameter a visible safety question writes. A baseline leaves them to the question, so
/// a parameter has one row.
fn owned_parameters(firmware: Firmware, visible: &[&Question]) -> BTreeSet<String> {
    bank()
        .rules(firmware)
        .filter(|(question, _)| visible.iter().any(|shown| shown.key == *question))
        .flat_map(|(_, rule)| rule.iter().map(|candidate| candidate.parameter.clone()))
        .collect()
}

impl SetupRow {
    pub(crate) fn from_baseline(name: &str, value: f64, baseline_id: &str) -> SetupRow {
        SetupRow {
            name: parameter_name(name),
            value,
            question: None,
            answer: None,
            baseline_id: Some(baseline_id.to_owned()),
        }
    }

    pub(crate) fn name(&self) -> &str {
        self.name.as_str()
    }

    pub(crate) fn change(&self) -> Change {
        Change {
            name: self.name.clone(),
            value: self.value,
        }
    }
}

// Views.

/// A planned row of the parameter batch, and why the wizard plans it.
#[derive(Debug, Serialize, ToSchema)]
pub struct SetupPlanRow {
    #[serde(flatten)]
    pub row: ParamPlanRow,
    pub question: Option<String>,
    pub answer: Option<String>,
    pub baseline_id: Option<String>,
    /// A failsafe, geofence, return or arming parameter.
    pub safety: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SetupPlanView {
    /// Send it back with the same answers to apply exactly these rows.
    pub plan_digest: String,
    /// By name. Empty when the answers change nothing.
    pub rows: Vec<SetupPlanRow>,
    /// Parameters asked for that already hold the value.
    pub unchanged: Vec<String>,
}

pub(crate) fn plan_row(row: &crate::params::PlanRow) -> ParamPlanRow {
    ParamPlanRow {
        name: row.name.as_str().to_owned(),
        ty: row.ty.into(),
        previous: number(row.previous),
        value: number(row.value),
        range: row.range.into(),
    }
}

impl SetupPlanView {
    pub(crate) fn of(plan: &Plan, rows: &[SetupRow]) -> SetupPlanView {
        SetupPlanView {
            plan_digest: plan.digest.clone(),
            rows: plan
                .rows
                .iter()
                .map(|planned| {
                    let why = rows.iter().find(|row| row.name == planned.name);
                    SetupPlanRow {
                        row: plan_row(planned),
                        question: why.and_then(|row| row.question.clone()),
                        answer: why.and_then(|row| row.answer.clone()),
                        baseline_id: why.and_then(|row| row.baseline_id.clone()),
                        safety: is_safety_param(planned.name.as_str()),
                    }
                })
                .collect(),
            unchanged: plan
                .unchanged
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BatteryStatus {
    Receiving,
    Unavailable,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BatteryView {
    pub status: BatteryStatus,
    pub current_a: Option<f64>,
    pub voltage_v: Option<f64>,
    pub remaining_pct: Option<f64>,
    /// Battery inputs or parameters still missing: unanswered numbers, a parameter the vehicle
    /// lacks, the battery count or source.
    pub issues: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SensorView {
    pub name: String,
    /// `ok`, `fail` or `disabled`.
    pub state: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VehicleFacts {
    pub firmware: ParamFirmware,
    /// Such as `4.5.7`. `None` until the vehicle says its version.
    pub version: Option<String>,
    pub support: MetadataSupport,
    /// Always `None`: the GCS keeps no MAV_TYPE for a vehicle whose profile resolved.
    pub vehicle_type: Option<u8>,
    pub sensors: Vec<SensorView>,
    pub battery_voltage_v: Option<f64>,
    /// The one cell count the pack voltage fits, on PX4.
    pub battery_cells_suggestion: Option<u32>,
    /// Gyro, accelerometer, compass or RC sensors that report a failure.
    pub calibration_flags: Vec<String>,
}

/// The wizard as answered so far on this vehicle.
#[derive(Debug, Serialize, ToSchema)]
pub struct SetupWizardView {
    pub firmware: ParamFirmware,
    pub metadata_support: MetadataSupport,
    /// Apply needs the vehicle's own firmware series in the descriptions.
    pub editable: bool,
    pub questions: Vec<QuestionView>,
    pub sections: Vec<SectionView>,
    pub unanswered: Vec<String>,
    pub invalid_answers: Vec<String>,
    /// Every visible question answered and no answer invalid.
    pub complete: bool,
    /// Shipped baselines this vehicle matches, each with the rows that would make the vehicle
    /// match it.
    pub baselines: Vec<BaselineView>,
    /// The baseline the wizard clones.
    pub baseline: Option<BaselineSummary>,
    pub plan: SetupPlanView,
    pub battery: BatteryView,
    pub vehicle_facts: VehicleFacts,
}

fn battery_view(vehicle: &Vehicle, issues: Vec<String>) -> BatteryView {
    let alive = matches!(vehicle.snapshot.link, LinkState::Alive { .. });
    let battery = vehicle
        .snapshot
        .battery
        .value()
        .filter(|_| alive)
        .filter(|_| {
            vehicle
                .snapshot
                .battery
                .age(vehicle.now.mono)
                .is_some_and(|age| age < BATTERY_FRESH)
        });
    let receiving = battery.is_some_and(|b| b.voltage_v.is_some() && b.remaining_pct.is_some());
    BatteryView {
        status: if receiving {
            BatteryStatus::Receiving
        } else {
            BatteryStatus::Unavailable
        },
        current_a: battery.and_then(|b| b.current_a),
        voltage_v: battery.and_then(|b| b.voltage_v),
        remaining_pct: battery.and_then(|b| b.remaining_pct),
        issues,
    }
}

fn vehicle_facts(vehicle: &Vehicle) -> VehicleFacts {
    let sensors: Vec<SensorView> = vehicle
        .snapshot
        .sensors
        .value()
        .map(|health| {
            [
                ("gyro", health.gyro),
                ("accel", health.accel),
                ("mag", health.mag),
                ("baro", health.baro),
                ("gps", health.gps),
                ("ekf", health.ekf),
                ("rc", health.rc),
                ("prearm_check", health.prearm_check),
            ]
            .into_iter()
            .filter(|(_, state)| *state != SensorState::Absent)
            .map(|(name, state)| SensorView {
                name: name.to_owned(),
                state: sensor_name(state).to_owned(),
            })
            .collect()
        })
        .unwrap_or_default();
    let calibration_flags = sensors
        .iter()
        .filter(|sensor| {
            ["gyro", "accel", "mag", "rc"].contains(&sensor.name.as_str()) && sensor.state == "fail"
        })
        .map(|sensor| sensor.name.clone())
        .collect();
    let voltage = vehicle.voltage();
    VehicleFacts {
        firmware: firmware_name(vehicle.firmware()),
        version: vehicle
            .current
            .list
            .version
            .map(|v| format!("{}.{}.{}", v.major, v.minor, v.patch)),
        support: vehicle.support(),
        vehicle_type: None,
        sensors,
        battery_voltage_v: voltage,
        battery_cells_suggestion: cell_count(vehicle.firmware(), voltage),
        calibration_flags,
    }
}

fn checked_answers(answers: &Answers) -> Result<(), SetupError> {
    let too_long = answers.iter().any(|(key, answer)| {
        key.chars().count() > MAX_ANSWER_CHARS || answer.chars().count() > MAX_ANSWER_CHARS
    });
    if answers.len() > MAX_ANSWERS || too_long {
        return Err(SetupError::AnswersTooLarge);
    }
    Ok(())
}

// Routes.

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupWizardBody {
    /// Answers by question key, at most 64, each key and answer at most 32 characters.
    pub answers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupWizardApplyBody {
    pub answers: BTreeMap<String, String>,
    /// The `plan.plan_digest` of the preview being confirmed.
    pub plan_digest: String,
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

/// The batch an apply wrote.
#[derive(Debug, Serialize, ToSchema)]
pub struct SetupApplied {
    /// `applied`, or `stopped` at the first row that did not land as asked. Revert with
    /// `POST .../params/batch/{id}/revert`.
    pub batch: ParamBatchView,
    /// A row written takes effect only after the autopilot restarts.
    pub reboot_required: bool,
}

/// The wizard's questions for this vehicle, its prefills and matching baselines, and the change
/// list the answers make.
#[utoipa::path(post, path = "/vehicles/{sysid}/setup-wizard/preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = SetupWizardBody,
    responses((status = 200, body = SetupWizardView)))]
pub(crate) async fn setup_wizard_preview(
    State(setup): State<Setup>,
    Path(sysid): Path<u8>,
    Json(body): Json<SetupWizardBody>,
) -> Result<Json<SetupWizardView>, SetupError> {
    checked_answers(&body.answers)?;
    let vehicle = setup.vehicle(sysid)?;
    let answered = evaluate(&vehicle, &body.answers);
    let plan = plan_on(vehicle.sysid, &vehicle.current, &answered.changes())?;
    let baselines = answered
        .candidates
        .iter()
        .map(|baseline| baseline.view(&vehicle))
        .collect::<Result<Vec<_>, SetupError>>()?;
    let support = vehicle.support();
    Ok(Json(SetupWizardView {
        firmware: firmware_name(vehicle.firmware()),
        metadata_support: support,
        editable: support == MetadataSupport::Supported,
        plan: SetupPlanView::of(&plan, &answered.rows),
        complete: answered.complete(),
        battery: battery_view(&vehicle, answered.battery_issues),
        vehicle_facts: vehicle_facts(&vehicle),
        baseline: answered.chosen.map(Baseline::summary),
        baselines,
        questions: answered.questions,
        sections: answered.sections,
        unanswered: answered.unanswered,
        invalid_answers: answered.invalid,
    }))
}

/// Writes the previewed change list as one parameter batch, refused while the vehicle is armed or
/// its armed state is unknown. The answers are evaluated again on what the vehicle shows now; the
/// rows must have the preview's `plan_digest`.
#[utoipa::path(post, path = "/vehicles/{sysid}/setup-wizard/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = SetupWizardApplyBody,
    responses((status = 200, body = SetupApplied)))]
pub(crate) async fn setup_wizard_apply(
    actor: Actor,
    State(setup): State<Setup>,
    Path(sysid): Path<u8>,
    Json(body): Json<SetupWizardApplyBody>,
) -> Result<Json<SetupApplied>, SetupError> {
    checked_answers(&body.answers)?;
    let vehicle = setup.vehicle(sysid)?;
    let answered = evaluate(&vehicle, &body.answers);
    if !answered.complete() {
        return Err(SetupError::Incomplete {
            unanswered: answered.unanswered,
            invalid: answered.invalid,
        });
    }
    let changes = answered.changes();
    if changes.is_empty() {
        return Err(SetupError::NoChanges);
    }
    let mut context = Map::new();
    context.insert("answers".to_owned(), json!(body.answers));
    let source = Source {
        site: GuardSite::SetupWizardApply,
        kind: WIZARD_APPLY,
        context,
    };
    setup
        .write(
            &vehicle,
            source,
            changes,
            body.plan_digest,
            body.confirm_out_of_range,
            actor,
        )
        .await
}

// Errors.

/// Why a setup preview, apply or comparison did not happen.
#[derive(Debug, Clone, PartialEq)]
pub enum SetupError {
    Write(WriteError),
    AnswersTooLarge,
    /// A visible question is unanswered or an answer is not one of its options.
    Incomplete {
        unanswered: Vec<String>,
        invalid: Vec<String>,
    },
    /// The vehicle already holds every value.
    NoChanges,
    BaselineNotMatched(String),
    BaselineParametersMissing(Vec<String>),
    /// `baseline/apply` never writes a safety parameter.
    BaselineHasSafetyRows(Vec<String>),
    ProposalInvalid(String),
    ProposalDesignMismatch {
        linked: Option<Box<VehicleDesignRef>>,
        proposal: Box<VehicleDesignRef>,
    },
    ProposalFirmwareMismatch {
        vehicle: Firmware,
        proposal: Firmware,
    },
    ProposalRowNotSelectable {
        name: String,
        reason: crate::proposal::RowBlock,
    },
    ProposalRowUnknown(String),
    /// The registry could not say which design the vehicle is linked to.
    DesignUnavailable,
}

impl From<WriteError> for SetupError {
    fn from(error: WriteError) -> Self {
        SetupError::Write(error)
    }
}

fn firmware_text(firmware: Firmware) -> &'static str {
    match firmware {
        Firmware::ArduPilot => "ardupilot",
        Firmware::Px4 => "px4",
    }
}

impl DomainError for SetupError {
    fn code(&self) -> &'static str {
        match self {
            SetupError::Write(error) => error.code(),
            SetupError::AnswersTooLarge => "wizard_answers_too_large",
            SetupError::Incomplete { .. } => "wizard_incomplete",
            SetupError::NoChanges => "no_changes",
            SetupError::BaselineNotMatched(_) => "baseline_not_matched",
            SetupError::BaselineParametersMissing(_) => "baseline_parameters_missing",
            SetupError::BaselineHasSafetyRows(_) => "baseline_has_safety_rows",
            SetupError::ProposalInvalid(_) => "proposal_invalid",
            SetupError::ProposalDesignMismatch { .. } => "proposal_design_mismatch",
            SetupError::ProposalFirmwareMismatch { .. } => "proposal_firmware_mismatch",
            SetupError::ProposalRowNotSelectable { .. } => "proposal_row_not_selectable",
            SetupError::ProposalRowUnknown(_) => "proposal_row_unknown",
            SetupError::DesignUnavailable => "design_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            SetupError::Write(error) => error.status(),
            SetupError::BaselineNotMatched(_) => StatusCode::NOT_FOUND,
            SetupError::AnswersTooLarge
            | SetupError::Incomplete { .. }
            | SetupError::ProposalInvalid(_)
            | SetupError::ProposalRowNotSelectable { .. }
            | SetupError::ProposalRowUnknown(_) => StatusCode::UNPROCESSABLE_ENTITY,
            SetupError::NoChanges
            | SetupError::BaselineParametersMissing(_)
            | SetupError::BaselineHasSafetyRows(_)
            | SetupError::ProposalDesignMismatch { .. }
            | SetupError::ProposalFirmwareMismatch { .. } => StatusCode::CONFLICT,
            SetupError::DesignUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> ErrorParams {
        let mut params = ErrorParams::new();
        let mut put = |key: &str, value: Value| {
            params.insert(key.to_owned(), value);
        };
        match self {
            SetupError::Write(error) => return error.params(),
            SetupError::AnswersTooLarge => {
                put("max_answers", MAX_ANSWERS.into());
                put("max_chars", MAX_ANSWER_CHARS.into());
            }
            SetupError::Incomplete {
                unanswered,
                invalid,
            } => {
                put("unanswered", json!(unanswered));
                put("invalid", json!(invalid));
            }
            SetupError::BaselineNotMatched(id) => put("baseline_id", id.as_str().into()),
            SetupError::BaselineParametersMissing(names)
            | SetupError::BaselineHasSafetyRows(names) => put("names", json!(names)),
            SetupError::ProposalInvalid(problem) => put("problem", problem.as_str().into()),
            SetupError::ProposalDesignMismatch { linked, proposal } => {
                put("linked", json!(linked));
                put("proposal", json!(proposal));
            }
            SetupError::ProposalFirmwareMismatch { vehicle, proposal } => {
                put("vehicle", firmware_text(*vehicle).into());
                put("proposal", firmware_text(*proposal).into());
            }
            SetupError::ProposalRowNotSelectable { name, reason } => {
                put("name", name.as_str().into());
                put("reason", json!(reason));
            }
            SetupError::ProposalRowUnknown(name) => put("name", name.as_str().into()),
            SetupError::NoChanges | SetupError::DesignUnavailable => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_setup_wizard_baseline_has_safety_rows",
            "vehicle_setup_wizard_baseline_not_matched",
            "vehicle_setup_wizard_baseline_parameters_missing",
            "vehicle_setup_wizard_parameters_not_loaded",
            "vehicle_setup_wizard_vehicle_armed",
            "vehicle_setup_wizard_vehicle_state_unknown",
            "vehicle_setup_wizard_wizard_apply_in_flight",
            "vehicle_setup_wizard_wizard_apply_partial",
            "vehicle_setup_wizard_wizard_incomplete",
            "vehicle_setup_wizard_wizard_plan_stale",
            "vehicle_setup_wizard_wizard_read_only",
            "vehicle_setup_wizard_setup_catalog_unavailable",
        ]
    }
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for SetupError {}

impl IntoResponse for SetupError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_bank_has_the_old_question_bank() {
        let bank = bank();
        assert_eq!(bank.questions.len(), 32);
        assert!(
            bank.questions
                .iter()
                .all(|question| question.options.contains(&"unknown".to_owned()))
        );
        assert_eq!(bank.rules(Firmware::ArduPilot).count(), 6);
        assert_eq!(bank.rules(Firmware::Px4).count(), 6);
    }

    #[test]
    fn safety_parameters_are_the_old_families() {
        for name in [
            "FS_GCS_ENABLE",
            "RTL_ALT",
            "FENCE_ACTION",
            "GF_ACTION",
            "BATT_FS_LOW_ACT",
            "BATT2_LOW_VOLT",
            "ARMING_CHECK",
            "NAV_DLL_ACT",
            "COM_POS_LOW_ACT",
            "COM_POSCTL_NAVL",
            "BAT_CRIT_THR",
            "rtl_return_alt",
        ] {
            assert!(is_safety_param(name), "{name}");
        }
        for name in [
            "WPNAV_SPEED",
            "BATT_CAPACITY",
            "BAT1_SOURCE",
            "MPC_XY_CRUISE",
            "LAND_SPEED",
        ] {
            assert!(!is_safety_param(name), "{name}");
        }
    }

    #[test]
    fn setup_errors_are_fleet_rows_of_the_error_table() {
        let table = include_str!("../../../parity/error_semantics/table.tsv");
        let fleet: Vec<&str> = table
            .lines()
            .skip(1)
            .filter_map(|line| {
                let columns: Vec<&str> = line.split('\t').collect();
                (columns[3] == "fleet").then_some(columns[0])
            })
            .collect();
        for situation in SetupError::situations() {
            assert!(fleet.contains(situation), "{situation}");
        }
    }

    #[test]
    fn a_pack_voltage_suggests_a_cell_count_only_when_one_fits() {
        assert_eq!(cell_count(Firmware::Px4, Some(16.4)), Some(4));
        assert_eq!(cell_count(Firmware::ArduPilot, Some(16.4)), None);
        assert_eq!(cell_count(Firmware::Px4, None), None);
        // 8.0 V fits two cells at 4.0 V; 1 cell is over the maximum and 3 under the minimum.
        assert_eq!(cell_count(Firmware::Px4, Some(8.0)), Some(2));
    }
}
