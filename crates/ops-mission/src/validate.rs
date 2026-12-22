//! The plan check (spec MIS-04): one server function the screen, the library and upload all call.
//! Each lane is checked as the vehicle flies it (head, lane, tail); an issue a step has in several
//! lanes is reported once.
//!
//! Rules come from the old screen's check (`mission_command_validation.ts`), its upload gate
//! (`plan_upload.ts`), the old backend's check and fence check, and #649: a mission starts with a
//! takeoff and ends with a return, a landing or an unlimited loiter.

use std::collections::{BTreeMap, BTreeSet};

use ops_api::{FenceKind, FenceName};
use serde::Serialize;
use serde_json::{Map, Value, json};
use simi_geo::polygon::TOUCH_M;
use simi_geo::{LonLat, Utmk, ValidPolygon, in_area, to_utmk};
use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use utoipa::ToSchema;

use crate::expand::expansion;
use crate::patrol::{PatrolAction, PatrolIntent, Repeat};
use crate::plan::{
    AltitudeFrame, MAX_RALLY_POINTS, MissionIntent, MissionItem, MissionPlan, PhotoTrigger,
    PlanAltitude, PlanLane, PlanPoint, PlanStep, SafetyProfile, SlotRef, StepRef,
};
use crate::support;

/// Items one mission may hold, as the old GCS allowed (MAVLink counts plus a safety margin).
pub const MAX_MISSION_ITEMS: usize = 750;

/// Why a plan cannot fly as it is. Closed: a new check adds a code here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanIssueCode {
    /// Two steps share an id. `params.id`.
    DuplicateStepId,
    /// Two lanes share an id. `params.id`.
    DuplicateLaneId,
    /// Expansion named a lane the plan does not have, or no lane of a plan that has lanes.
    UnknownLane,
    /// A lane, or the plan without lanes, expands to no items.
    EmptyMission,
    /// `params.count` items, over `params.max`.
    TooManyItems,
    /// The step follows the step that ends the mission, `params.end`.
    AfterEnd,
    /// The mission has no step that ends it (#649).
    EndMissing,
    /// No takeoff before the first step that flies somewhere.
    TakeoffMissing,
    /// A takeoff exists but another flying step comes first.
    TakeoffNotFirst,
    NeedsPosition,
    /// A latitude outside ±90 or a longitude outside ±180.
    InvalidPosition,
    /// `params.field` is `params.value`, outside `params.min`..=`params.max`.
    ValueOutOfRange,
    /// A landing with no positioned step before it, so no place to land.
    LandNeedsPosition,
    /// The jump's target is not in this lane's flight. `params.target`.
    JumpTargetMissing,
    JumpSelf,
    /// The jump goes past the step that ends the mission.
    JumpAfterEnd,
    /// The jump goes to a return to launch or to another jump, `params.target`. The steps between
    /// a jump and a return never fly, and a jump to a jump runs that jump's own count, so neither
    /// is a loop an operator means.
    JumpTargetUnsupported,
    /// The survey's path is missing or was planned for other geometry.
    SurveyNotPlanned,
    /// Distance photos need a distance above 0.
    SurveyPhotoDistance,
    /// Timed photos need an interval above 0.
    SurveyPhotoInterval,
    /// A terrain-following altitude needs the ground at `params.point`, and the terrain has none
    /// there. `params.reason` is why (`void`, `no_coverage`, `offline`, ...). Never read as 0 m.
    TerrainUnknown,
    /// The ground under home is not known, so no altitude can be made relative to it.
    /// `params.reason`.
    HomeUnknown,
    /// The straight path from this point to the next comes within `params.clearance_m` of the
    /// highest ground under it, below zero: it runs into the surface. `params.point`.
    TerrainClearance,
    /// Warning. The home altitude the vehicle reports is `params.vehicle_amsl_m`, more than
    /// `params.tolerance_m` from the home the terrain gives (`params.home_amsl_m`). Only the
    /// terrain's is used.
    HomeAmslDisagrees,
    /// `params.firmware` does not accept MAV_CMD `params.command`, or with `params.param`
    /// `yaw`, does not fly a waypoint's heading.
    FirmwareUnsupported,
    /// The plan names a fence that is not registered. `params.fence`.
    FenceUnknown,
    /// The fence registry is not read yet, so fences were not judged.
    FencesUnknown,
    /// A point outside the area fences are judged in (UTM-K around Korea).
    OutsideFenceArea,
    /// `params.fence`. `params.point` numbers the survey waypoint.
    OutsideKeepIn,
    InsideKeepOut,
    /// The straight path from this point to the next leaves the keep-in zone.
    PathLeavesKeepIn,
    /// The straight path from this point to the next crosses the keep-out zone.
    PathCrossesKeepOut,
    /// The survey area is not a polygon the planner can use. `params.reason` names the rule
    /// (`self_intersecting`, `area_too_small`, `out_of_range`, ...); `params.share` the split piece.
    SurveyAreaInvalid,
    /// The survey needs `params.count` items, over `params.max`. A wider spacing needs fewer.
    SurveyTooLarge,
    /// No sweep line crosses the area: the spacing is wider than the area.
    SurveyZeroCoverage,
    /// The corridor's centreline is not a line the planner can use. `params.reason` names the
    /// rule (`too_few_points`, `out_of_range`, `too_short`, `self_intersecting`).
    CorridorCenterlineInvalid,
    /// The pass `params.offset_m` from the centreline cannot be built: it falls apart in pieces
    /// (`split`), crosses itself (`self_intersecting`), leaves the corridor (`escape`), or does
    /// not reach both ends of the line (`partial`). A narrower corridor or a gentler line is
    /// needed.
    CorridorOffsetCollapsed,
    /// The survey would take about `params.count` photos, over `params.max`.
    SurveyTooManyPhotos,
    /// The target GSD needs altitude `params.alt_m`, outside `params.min`..=`params.max`.
    SurveyAltitudeOutOfRange,
    /// A world capture names no capture profile (`params.count` 0).
    CaptureProfilesUnsupported,
    /// A world capture's quality guided revisit names `params.request`, a reshoot request the
    /// operator has not approved (G4-34). Only approved reshoots fly.
    ReshootNotApproved,
    /// A part of a world capture that cannot be split, one grid line or one building's rings or
    /// facade, needs `params.needed_s` of flight, over the `params.usable_s` its battery gives
    /// above the reserve, or `params.items` mission items, over `params.max`.
    SortieOverBattery,
    /// The pass `params.pass` needs a photo every `params.photo_distance_m`, closer than the
    /// camera's `params.min_distance_m`.
    CaptureTriggerTooFast,
    /// A building ring, facade pass or transit of the building profile `params.capture` comes
    /// too close (MIS-39). `params.reason`: `target` (`params.target`) or `neighbour`
    /// (`params.neighbour`, its source) inside `params.standoff_m` of the outline below its roof
    /// plus 10 m at `params.point`; `neighbour_height_unknown`, the same for a building the data
    /// gives no height; `terrain`, `params.clearance_m` over the terrain ceiling at
    /// `params.point`, under `params.min_m`; or `buildings_unknown`, the building data cannot
    /// name every building around the capture (`params.source`).
    StructureClearanceViolation,
    /// `params.count` vehicles cannot form a grid with at least two rows and two columns.
    ShareGridInvalid,
    /// A split piece is `params.width_m` wide, under the minimum.
    ShareTooThin,
    /// A split piece falls apart in two, because the area is concave.
    ShareDisjoint,
    /// The path meets a blocking airspace zone (spec appendix C-6). `params.layer`,
    /// `params.zone_name`, `params.feature_id`, `params.limits`. Upload needs an approval number.
    AirspaceProhibited,
    /// Warning. The path meets an advisory airspace zone. Params as for `AirspaceProhibited`.
    AirspaceAdvisory,
    /// The airspace along the path could not be checked. `params.reason` (`no_data`,
    /// `missing_layer`, `stale`, `partial`, `clock_untrusted`, `unreadable_zone`,
    /// `home_unknown`, `loiter_radius_unknown`, `unknown_command`) and its fields. Upload needs
    /// the operator's acknowledgement.
    AirspaceUnverified,
    /// The straight return from `params.point` toward `params.target` (`home`, `rally[i]`) comes
    /// within `params.clearance_m` of the highest ground under it, under the 10 m margin, at the
    /// return altitude `params.return_alt_m` (G4-22).
    RtlBelowTerrain,
    /// The straight returns from `params.point` toward `params.target` (`home`, `rally[i]`,
    /// `landing[i]`) leave the fence `params.fence` or come within its 3 m margin: `area`
    /// (inclusion and exclusion polygons and circle items), `circle` (ArduPilot `FENCE_RADIUS`),
    /// `max_distance` (PX4 `GF_MAX_HOR_DIST`), `floor` (ArduPilot `FENCE_ALT_MIN`, no step), or
    /// `max_height` (PX4 `GF_MAX_VER_DIST`). The fence stops the return (G4-37).
    RtlLeavesFence,
    /// `params.count` rally points, over `params.max`.
    TooManyRallyPoints,
    /// The rally altitude `params.value` at `params.field` is not a whole number of metres.
    /// ArduPilot stores rally altitudes in whole metres, so every plan takes whole metres only.
    RallyAltNotWhole,
    /// The flown path at `params.point`, or the straight return from it toward `params.target`,
    /// is `params.agl_m` above the ground, over the limit `params.limit_m` (spec C-9). Upload
    /// needs an approval number.
    AboveAltitudeLimit,
    /// The altitude limit setting could not be read, so the plan's heights were not judged
    /// against it (spec C-9). Upload refuses until it can be read.
    AltitudeLimitUnknown,
    /// Warning. The flight has a world capture and the vehicle's GPS fix is `params.fix`
    /// (`unknown` when never observed or stale), not RTK fixed. The photos get metre-level
    /// positions, so the world built from them is less accurate (MIS-34).
    WorldAccuracyLow,
    /// Warning. The flight has a world capture, and the vehicle's camera and gimbal were not
    /// checked against it: this build decodes neither CAMERA_INFORMATION nor the gimbal manager.
    CaptureCapabilityUnchecked,
    /// A patrol that laps until stopped needs the safety profile's battery reserve, the one thing
    /// that ends it when nobody does (MIS-40).
    PatrolLoopNeedsBatteryAction,
    /// A patrol that laps until stopped needs `DO_JUMP`, which `params.firmware` does not take.
    PatrolLoopFirmwareUnsupported,
    /// Two patrol points of the plan share the id `params.id`. Laps are compared by it.
    DuplicatePatrolPointId,
}

/// Whether an issue stops the plan. Each code has one severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    /// The plan cannot be uploaded.
    Error,
    /// The operator is told; the plan can still be uploaded.
    Warning,
}

impl PlanIssueCode {
    pub fn severity(self) -> IssueSeverity {
        match self {
            Self::HomeAmslDisagrees
            | Self::AirspaceAdvisory
            | Self::WorldAccuracyLow
            | Self::CaptureCapabilityUnchecked => IssueSeverity::Warning,
            _ => IssueSeverity::Error,
        }
    }
}

/// One issue. `slot` and `step_index` place it; an issue of a whole lane has a slot and no index,
/// one of the whole plan neither.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlanIssue {
    pub code: PlanIssueCode,
    pub severity: IssueSeverity,
    pub slot: Option<SlotRef>,
    pub step_index: Option<usize>,
    #[schema(value_type = Object)]
    pub params: Map<String, Value>,
}

impl PlanIssue {
    /// `params` other than an object reads as no params.
    pub fn new(
        code: PlanIssueCode,
        slot: Option<SlotRef>,
        step_index: Option<usize>,
        params: Value,
    ) -> PlanIssue {
        PlanIssue {
            code,
            severity: code.severity(),
            slot,
            step_index,
            params: match params {
                Value::Object(map) => map,
                _ => Map::new(),
            },
        }
    }

    pub(crate) fn at(code: PlanIssueCode, step: &StepRef, params: Value) -> PlanIssue {
        PlanIssue::new(code, Some(step.slot.clone()), Some(step.index), params)
    }
}

/// A registered fence as the check sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanFence {
    pub name: FenceName,
    pub kind: FenceKind,
    pub polygon: ValidPolygon,
    /// Applies to every vehicle, so to every plan, named or not.
    pub for_all_vehicles: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanFences {
    NotLoaded,
    Loaded(Vec<PlanFence>),
}

/// What the check may judge beyond the plan itself. A check whose input is absent does not run.
#[derive(Debug, Clone, Copy, Default)]
pub struct Checks<'a> {
    pub firmware: Option<Firmware>,
    /// Where the vehicle takes off. Fences judge the path from there.
    pub launch: Option<PlanPoint>,
    pub fences: Option<&'a PlanFences>,
}

/// Every issue of the plan, each lane as it flies.
pub fn validate(plan: &MissionPlan, checks: &Checks<'_>) -> Vec<PlanIssue> {
    let mut issues = Issues::default();
    plan_issues(plan, checks, &mut issues);
    let fences = applicable_fences(plan, checks.fences);
    if plan.lanes.is_empty() {
        lane_issues(plan, None, checks, &fences, &mut issues);
    } else {
        for lane in &plan.lanes {
            lane_issues(plan, Some(lane), checks, &fences, &mut issues);
        }
    }
    issues.into_vec()
}

/// The issues that stop `lane` from expanding: the plan's own and that lane's.
pub(crate) fn for_lane(
    plan: &MissionPlan,
    lane: Option<&str>,
    checks: &Checks<'_>,
) -> Vec<PlanIssue> {
    let mut issues = Issues::default();
    plan_issues(plan, checks, &mut issues);
    let fences = applicable_fences(plan, checks.fences);
    match (lane, plan.lanes.is_empty()) {
        (None, true) => lane_issues(plan, None, checks, &fences, &mut issues),
        (Some(id), false) if plan.lane(id).is_some() => {
            lane_issues(plan, plan.lane(id), checks, &fences, &mut issues);
        }
        _ => issues.push(
            PlanIssueCode::UnknownLane,
            None,
            None,
            json!({ "lane": lane }),
        ),
    }
    issues.into_vec()
}

/// Issues in report order, each (place, code, params) once.
#[derive(Default)]
struct Issues {
    seen: BTreeSet<(Option<SlotRef>, Option<usize>, PlanIssueCode, String)>,
    list: Vec<PlanIssue>,
}

impl Issues {
    fn push(
        &mut self,
        code: PlanIssueCode,
        slot: Option<SlotRef>,
        step_index: Option<usize>,
        params: Value,
    ) {
        let issue = PlanIssue::new(code, slot, step_index, params);
        let key = (
            issue.slot.clone(),
            issue.step_index,
            code,
            Value::Object(issue.params.clone()).to_string(),
        );
        if self.seen.insert(key) {
            self.list.push(issue);
        }
    }

    fn at(&mut self, code: PlanIssueCode, step: &StepRef, params: Value) {
        self.push(code, Some(step.slot.clone()), Some(step.index), params);
    }

    fn into_vec(self) -> Vec<PlanIssue> {
        self.list
    }
}

fn plan_issues(plan: &MissionPlan, checks: &Checks<'_>, issues: &mut Issues) {
    let mut ids = BTreeSet::new();
    for (slot, steps) in plan.slots() {
        for (index, step) in steps.iter().enumerate() {
            if !ids.insert(step.id.as_str()) {
                let at = StepRef {
                    slot: slot.clone(),
                    index,
                };
                issues.at(
                    PlanIssueCode::DuplicateStepId,
                    &at,
                    json!({ "id": step.id }),
                );
            }
        }
    }
    let mut point_ids = BTreeSet::new();
    for (slot, steps) in plan.slots() {
        for (index, step) in steps.iter().enumerate() {
            let Some(patrol) = step.item.patrol() else {
                continue;
            };
            for point in &patrol.points {
                if !point_ids.insert(point.id.as_str()) {
                    let at = StepRef {
                        slot: slot.clone(),
                        index,
                    };
                    issues.at(
                        PlanIssueCode::DuplicatePatrolPointId,
                        &at,
                        json!({ "id": point.id }),
                    );
                }
            }
        }
    }
    let mut lanes = BTreeSet::new();
    for lane in &plan.lanes {
        if !lanes.insert(lane.id.as_str()) {
            let slot = SlotRef::Lane {
                lane: lane.id.clone(),
            };
            issues.push(
                PlanIssueCode::DuplicateLaneId,
                Some(slot),
                None,
                json!({ "id": lane.id }),
            );
        }
    }
    push_safety_issues(&plan.safety, issues);
    match checks.fences {
        None => {}
        Some(PlanFences::NotLoaded) => {
            issues.push(PlanIssueCode::FencesUnknown, None, None, json!({}));
        }
        Some(PlanFences::Loaded(registered)) => {
            for name in &plan.fences {
                if !registered.iter().any(|fence| fence.name.as_str() == name) {
                    issues.push(
                        PlanIssueCode::FenceUnknown,
                        None,
                        None,
                        json!({ "fence": name }),
                    );
                }
            }
        }
    }
}

pub(crate) fn applicable_fences<'a>(
    plan: &MissionPlan,
    fences: Option<&'a PlanFences>,
) -> Vec<&'a PlanFence> {
    match fences {
        Some(PlanFences::Loaded(registered)) => registered
            .iter()
            .filter(|fence| {
                fence.for_all_vehicles || plan.fences.iter().any(|name| name == fence.name.as_str())
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The safety profile's own bounds (G4-22 D5 to D10), for a profile pushed without a plan.
pub(crate) fn safety_issues(safety: &SafetyProfile) -> Vec<PlanIssue> {
    let mut issues = Issues::default();
    push_safety_issues(safety, &mut issues);
    issues.into_vec()
}

/// The safety profile's own bounds (G4-22 D5 to D10). The firmware judges the rest at upload.
fn push_safety_issues(safety: &SafetyProfile, issues: &mut Issues) {
    let mut out_of_range = |field: String, min: f64, max: f64, value: f64| {
        issues.push(
            PlanIssueCode::ValueOutOfRange,
            None,
            None,
            json!({ "field": field, "min": min, "max": max, "value": value }),
        );
    };
    if let Some(m) = safety.rtl_alt_m
        && !(SAFETY_RTL_ALT.min..=SAFETY_RTL_ALT.max).contains(&m)
    {
        out_of_range(
            SAFETY_RTL_ALT.field.to_owned(),
            SAFETY_RTL_ALT.min,
            SAFETY_RTL_ALT.max,
            m,
        );
    }
    if let Some(prefill) = safety.link_loss {
        let seconds = f64::from(prefill.gcs_timeout_s);
        if !(SAFETY_GCS_TIMEOUT.min..=SAFETY_GCS_TIMEOUT.max).contains(&seconds) {
            out_of_range(
                SAFETY_GCS_TIMEOUT.field.to_owned(),
                SAFETY_GCS_TIMEOUT.min,
                SAFETY_GCS_TIMEOUT.max,
                seconds,
            );
        }
    }
    if let Some(battery) = safety.battery {
        let percent = f64::from(battery.min_percent);
        if !(SAFETY_MIN_PERCENT.min..=SAFETY_MIN_PERCENT.max).contains(&percent) {
            out_of_range(
                SAFETY_MIN_PERCENT.field.to_owned(),
                SAFETY_MIN_PERCENT.min,
                SAFETY_MIN_PERCENT.max,
                percent,
            );
        }
    }
    for (index, point) in safety.rally.iter().enumerate() {
        if !(point.alt_m > 0.0 && point.alt_m <= RALLY_ALT_MAX_M) {
            out_of_range(
                format!("safety.rally[{index}].alt_m"),
                0.0,
                RALLY_ALT_MAX_M,
                point.alt_m,
            );
        }
    }
    for (index, point) in safety.rally.iter().enumerate() {
        let in_range = point.alt_m > 0.0 && point.alt_m <= RALLY_ALT_MAX_M;
        if in_range && point.alt_m.fract() != 0.0 {
            issues.push(
                PlanIssueCode::RallyAltNotWhole,
                None,
                None,
                json!({ "field": format!("safety.rally[{index}].alt_m"), "value": point.alt_m }),
            );
        }
    }
    for (index, point) in safety.rally.iter().enumerate() {
        if !valid_point(point.at) {
            issues.push(
                PlanIssueCode::InvalidPosition,
                None,
                None,
                json!({ "field": format!("safety.rally[{index}].at") }),
            );
        }
    }
    if safety.rally.len() > MAX_RALLY_POINTS {
        issues.push(
            PlanIssueCode::TooManyRallyPoints,
            None,
            None,
            json!({ "count": safety.rally.len(), "max": MAX_RALLY_POINTS }),
        );
    }
}

/// ArduPilot 4.5's `RTL_ALT`, 200..300000 cm, is the narrowest of the supported firmware.
const SAFETY_RTL_ALT: Range = range("safety.rtl_alt_m", 2.0, 3000.0);
/// Where ArduPilot's 2..120 s and PX4's 5..300 s overlap.
const SAFETY_GCS_TIMEOUT: Range = range("safety.link_loss.gcs_timeout_s", 5.0, 120.0);
const SAFETY_MIN_PERCENT: Range = range("safety.battery.min_percent", 5.0, 50.0);
/// Above home; zero and below is refused.
const RALLY_ALT_MAX_M: f64 = 3000.0;

/// Inclusive bounds of one numeric field, as the old command catalog had them.
struct Range {
    field: &'static str,
    min: f64,
    max: f64,
}

const fn range(field: &'static str, min: f64, max: f64) -> Range {
    Range { field, min, max }
}

/// Above home or above the ground, as the old command catalog had it.
const ALT: Range = range("alt", 1.0, 500.0);
/// Above sea level: the ground decides what is high, and the flight ceiling is the mission safety
/// profile's (G4-22). These bounds only keep the value a number the wire's f32 carries to the
/// centimetre, from below the Dead Sea shore to far above any multirotor.
const ALT_AMSL: Range = range("alt", -1_000.0, 50_000.0);

/// A corridor has no ceiling of its own: the flight ceiling is the mission safety profile's
/// (G4-22). Above home or the ground it only keeps the value a number the wire's f32 carries.
const ALT_CORRIDOR: Range = range("alt", 1.0, 50_000.0);

fn corridor_alt_range(alt: &PlanAltitude) -> (Range, f64) {
    match alt.frame {
        AltitudeFrame::Relative | AltitudeFrame::Terrain => (ALT_CORRIDOR, alt.m),
        AltitudeFrame::Amsl => (ALT_AMSL, alt.m),
    }
}

/// The corridor altitude bounds [`validate`] applies, for the planner to refuse the same values.
pub(crate) fn check_corridor_alt(alt: &PlanAltitude) -> Result<(), PlanIssue> {
    let (bounds, value) = corridor_alt_range(alt);
    if (bounds.min..=bounds.max).contains(&value) {
        return Ok(());
    }
    Err(PlanIssue::new(
        PlanIssueCode::ValueOutOfRange,
        None,
        None,
        json!({ "field": bounds.field, "min": bounds.min, "max": bounds.max, "value": value }),
    ))
}

fn alt_range(alt: &PlanAltitude) -> (Range, f64) {
    match alt.frame {
        AltitudeFrame::Relative | AltitudeFrame::Terrain => (ALT, alt.m),
        AltitudeFrame::Amsl => (ALT_AMSL, alt.m),
    }
}

fn ranged_values(item: &MissionItem) -> Vec<(Range, f64)> {
    match item {
        MissionItem::Takeoff { alt }
        | MissionItem::LoiterUnlimited { alt, .. }
        | MissionItem::LoiterToAlt { alt, .. } => {
            vec![alt_range(alt)]
        }
        MissionItem::Waypoint {
            alt,
            hold_s,
            accept_radius_m,
            ..
        } => vec![
            alt_range(alt),
            (range("hold_s", 0.0, 3600.0), *hold_s),
            (range("accept_radius_m", 0.0, 1000.0), *accept_radius_m),
        ],
        MissionItem::LoiterTime { alt, time_s, .. } => {
            vec![alt_range(alt), (range("time_s", 1.0, 3600.0), *time_s)]
        }
        MissionItem::LoiterTurns {
            alt,
            turns,
            radius_m,
            ..
        } => vec![
            alt_range(alt),
            (range("turns", 0.1, 100.0), *turns),
            (range("radius_m", 1.0, 1000.0), *radius_m),
        ],
        MissionItem::Delay { delay_s } => vec![(range("delay_s", 1.0, 3600.0), *delay_s)],
        MissionItem::ChangeSpeed { speed_mps, .. } => {
            vec![(range("speed_mps", 0.1, 50.0), *speed_mps)]
        }
        MissionItem::ConditionYaw {
            angle_deg,
            rate_deg_s,
            ..
        } => vec![
            (range("angle_deg", 0.0, 359.9), *angle_deg),
            (range("rate_deg_s", 0.0, 180.0), *rate_deg_s),
        ],
        MissionItem::SetRoi { alt, .. } => match alt.frame {
            AltitudeFrame::Amsl => vec![(ALT_AMSL, alt.m)],
            _ => vec![(range("alt", 0.0, 500.0), alt.m)],
        },
        MissionItem::Jump { repeat, .. } => vec![(range("repeat", 1.0, 999.0), f64::from(*repeat))],
        MissionItem::Gimbal { pitch_deg, yaw_deg } => vec![
            (range("pitch_deg", -90.0, 45.0), *pitch_deg),
            (range("yaw_deg", -180.0, 180.0), *yaw_deg),
        ],
        MissionItem::Intent {
            intent: MissionIntent::Survey(survey),
        } => vec![alt_range(&survey.geometry.alt)],
        MissionItem::Intent {
            intent: MissionIntent::Corridor(corridor),
        } => vec![corridor_alt_range(&corridor.geometry.alt)],
        MissionItem::Intent {
            intent: MissionIntent::WorldCapture(capture),
        } => capture
            .current_passes()
            .unwrap_or_default()
            .iter()
            .flat_map(|pass| {
                [
                    alt_range(&pass.alt),
                    (range("pitch_deg", -90.0, 45.0), pass.gimbal_pitch_deg),
                ]
                .into_iter()
                .chain(
                    pass.lines
                        .iter()
                        .map(|line| (range("yaw_deg", -180.0, 180.0), line.gimbal_yaw_deg)),
                )
                .chain(
                    pass.speed_mps
                        .map(|speed| (range("speed_mps", 0.1, 50.0), speed)),
                )
            })
            .collect(),
        MissionItem::Intent {
            intent: MissionIntent::Patrol(patrol),
        } => patrol_values(patrol),
        MissionItem::Land | MissionItem::Rtl | MissionItem::ClearRoi => Vec::new(),
    }
}

fn patrol_values(patrol: &PatrolIntent) -> Vec<(Range, f64)> {
    let mut values = Vec::new();
    if let Repeat::Times { laps } = patrol.repeat {
        values.push((range("repeat.laps", 1.0, 999.0), f64::from(laps)));
    }
    if let Some(speed) = patrol.speed_mps {
        values.push((range("speed_mps", 0.1, 50.0), speed));
    }
    for point in &patrol.points {
        values.push(alt_range(&point.alt));
        values.push((range("dwell_s", 0.0, 3600.0), point.dwell_s));
        for action in &point.actions {
            match *action {
                PatrolAction::Gimbal { pitch_deg, yaw_deg } => {
                    values.push((range("pitch_deg", -90.0, 45.0), pitch_deg));
                    values.push((range("yaw_deg", -180.0, 180.0), yaw_deg));
                }
                PatrolAction::Yaw { deg } => values.push((range("angle_deg", 0.0, 359.9), deg)),
                PatrolAction::Photo | PatrolAction::VideoStart | PatrolAction::VideoStop => {}
            }
        }
    }
    values
}

pub(crate) fn position_of(item: &MissionItem) -> Option<Option<PlanPoint>> {
    match item {
        MissionItem::Waypoint { at, .. }
        | MissionItem::LoiterTime { at, .. }
        | MissionItem::LoiterTurns { at, .. }
        | MissionItem::LoiterUnlimited { at, .. }
        | MissionItem::LoiterToAlt { at, .. }
        | MissionItem::SetRoi { at, .. } => Some(*at),
        _ => None,
    }
}

fn valid_point(p: PlanPoint) -> bool {
    (-90.0..=90.0).contains(&p.lat_deg) && (-180.0..=180.0).contains(&p.lon_deg)
}

fn lane_issues(
    plan: &MissionPlan,
    lane: Option<&PlanLane>,
    checks: &Checks<'_>,
    fences: &[&PlanFence],
    issues: &mut Issues,
) {
    let order = plan.flight_order(lane);
    let lane_slot = lane.map(|lane| SlotRef::Lane {
        lane: lane.id.clone(),
    });
    let expansion = expansion(&order, checks.launch, checks.firmware);
    let expanded = expansion.items;
    if expanded.is_empty() {
        issues.push(
            PlanIssueCode::EmptyMission,
            lane_slot.clone(),
            None,
            json!({}),
        );
    }
    if expansion.needed > MAX_MISSION_ITEMS {
        issues.push(
            PlanIssueCode::TooManyItems,
            lane_slot,
            None,
            json!({ "count": expansion.needed, "max": MAX_MISSION_ITEMS }),
        );
    }

    let mut end: Option<usize> = None;
    let mut positioned_before = false;
    for (index, (at, step)) in order.iter().enumerate() {
        let item = &step.item;
        if let Some(end) = end {
            issues.at(
                PlanIssueCode::AfterEnd,
                at,
                json!({ "end": order[end].1.id }),
            );
        }
        if item.ends_mission() && end.is_none() {
            end = Some(index);
        }
        match position_of(item) {
            Some(None) => issues.at(PlanIssueCode::NeedsPosition, at, json!({})),
            Some(Some(p)) if !valid_point(p) => {
                issues.at(PlanIssueCode::InvalidPosition, at, json!({}));
            }
            _ => {}
        }
        for (bounds, value) in ranged_values(item) {
            if !(bounds.min..=bounds.max).contains(&value) {
                issues.at(
                    PlanIssueCode::ValueOutOfRange,
                    at,
                    json!({ "field": bounds.field, "min": bounds.min, "max": bounds.max, "value": value }),
                );
            }
        }
        match item {
            MissionItem::Land if !positioned_before => {
                issues.at(PlanIssueCode::LandNeedsPosition, at, json!({}));
            }
            MissionItem::Jump { target, .. } => jump_issues(&order, index, target, end, issues),
            MissionItem::Intent { intent } => {
                match intent.flown_points() {
                    None => issues.at(PlanIssueCode::SurveyNotPlanned, at, json!({})),
                    Some(path) if !path.iter().all(|(p, _)| valid_point(*p)) => {
                        issues.at(PlanIssueCode::InvalidPosition, at, json!({}));
                    }
                    Some(_) => {}
                }
                if let MissionIntent::Patrol(patrol) = intent {
                    patrol_loop_issues(patrol, &plan.safety, checks.firmware, at, issues);
                }
                for trigger in intent.photo_triggers() {
                    match trigger {
                        PhotoTrigger::Distance { m } if m <= 0.0 => {
                            issues.at(PlanIssueCode::SurveyPhotoDistance, at, json!({}));
                        }
                        PhotoTrigger::Time { s } if s <= 0.0 => {
                            issues.at(PlanIssueCode::SurveyPhotoInterval, at, json!({}));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if item.is_positioned_nav() {
            positioned_before = true;
        }
    }
    takeoff_issues(&order, issues);
    if end.is_none()
        && order.iter().any(|(_, step)| step.item.is_positioned_nav())
        && let Some((last, _)) = order.last()
    {
        issues.at(PlanIssueCode::EndMissing, last, json!({}));
    }
    if let Some(firmware) = checks.firmware {
        for expanded in &expanded {
            if !support::supports(firmware, expanded.item.command) {
                issues.at(
                    PlanIssueCode::FirmwareUnsupported,
                    &expanded.from,
                    json!({ "firmware": firmware_name(firmware), "command": expanded.item.command as u32 }),
                );
            } else if expanded.item.command == MavCmd::MAV_CMD_NAV_WAYPOINT
                && expanded.item.params[3].is_finite()
                && !support::flies_waypoint_yaw(firmware)
            {
                issues.at(
                    PlanIssueCode::FirmwareUnsupported,
                    &expanded.from,
                    json!({
                        "firmware": firmware_name(firmware),
                        "command": expanded.item.command as u32,
                        "param": "yaw",
                    }),
                );
            }
        }
    }
    if !fences.is_empty() {
        fence_issues(&order, checks.launch, fences, issues);
    }
}

fn patrol_loop_issues(
    patrol: &PatrolIntent,
    safety: &SafetyProfile,
    firmware: Option<Firmware>,
    at: &StepRef,
    issues: &mut Issues,
) {
    if patrol.repeat != Repeat::UntilStopped {
        return;
    }
    if safety.battery.is_none() {
        issues.at(PlanIssueCode::PatrolLoopNeedsBatteryAction, at, json!({}));
    }
    if let Some(firmware) = firmware
        && !support::supports(firmware, MavCmd::MAV_CMD_DO_JUMP)
    {
        issues.at(
            PlanIssueCode::PatrolLoopFirmwareUnsupported,
            at,
            json!({ "firmware": firmware_name(firmware) }),
        );
    }
}

pub(crate) fn firmware_name(firmware: Firmware) -> &'static str {
    match firmware {
        Firmware::ArduPilot => "ardupilot",
        Firmware::Px4 => "px4",
    }
}

fn jump_issues(
    order: &[(StepRef, &PlanStep)],
    index: usize,
    target: &str,
    end: Option<usize>,
    issues: &mut Issues,
) {
    let at = &order[index].0;
    match order.iter().position(|(_, step)| step.id == target) {
        None => issues.at(
            PlanIssueCode::JumpTargetMissing,
            at,
            json!({ "target": target }),
        ),
        Some(to) => {
            if to == index {
                issues.at(PlanIssueCode::JumpSelf, at, json!({}));
            }
            if end.is_some_and(|end| to > end) {
                issues.at(PlanIssueCode::JumpAfterEnd, at, json!({ "target": target }));
            }
            if to != index
                && matches!(
                    order[to].1.item,
                    MissionItem::Rtl | MissionItem::Jump { .. }
                )
            {
                issues.at(
                    PlanIssueCode::JumpTargetUnsupported,
                    at,
                    json!({ "target": target }),
                );
            }
        }
    }
}

/// A mission starts on the ground, so its first flying step is a takeoff. Settings (speed, gimbal)
/// may come before it.
fn takeoff_issues(order: &[(StepRef, &PlanStep)], issues: &mut Issues) {
    let flying = |item: &MissionItem| {
        item.is_positioned_nav() || matches!(item, MissionItem::Land | MissionItem::Rtl)
    };
    let Some((first, step)) = order.iter().find(|(_, step)| flying(&step.item)) else {
        return;
    };
    if matches!(step.item, MissionItem::Takeoff { .. }) {
        return;
    }
    match order
        .iter()
        .find(|(_, step)| matches!(step.item, MissionItem::Takeoff { .. }))
    {
        None => issues.at(PlanIssueCode::TakeoffMissing, first, json!({})),
        Some((takeoff, _)) => issues.at(PlanIssueCode::TakeoffNotFirst, takeoff, json!({})),
    }
}

/// One point of the flown path: the step it belongs to, and for a survey which waypoint.
struct PathPoint<'a> {
    step: &'a StepRef,
    survey_point: Option<usize>,
    at: Utmk,
}

/// Judges every point of the path and every straight stretch between two points against the
/// fences, as the old backend's fence check did: a point on a keep-in boundary is inside, a
/// stretch touching a keep-out zone at one point does not cross it.
fn fence_issues(
    order: &[(StepRef, &PlanStep)],
    launch: Option<PlanPoint>,
    fences: &[&PlanFence],
    issues: &mut Issues,
) {
    let mut path = Vec::new();
    for (step, plan_step) in order {
        let points: Vec<(Option<usize>, PlanPoint)> = match &plan_step.item {
            MissionItem::Takeoff { .. } => launch.map(|p| (None, p)).into_iter().collect(),
            MissionItem::Intent { intent } => intent
                .flown_points()
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(n, (p, _))| (Some(n), p))
                .collect(),
            item if item.is_positioned_nav() => position_of(item)
                .flatten()
                .map(|p| (None, p))
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        for (survey_point, p) in points {
            let lonlat = LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            };
            if !valid_point(p) || !in_area(lonlat) {
                issues.at(
                    PlanIssueCode::OutsideFenceArea,
                    step,
                    point_params(survey_point, None),
                );
                continue;
            }
            path.push(PathPoint {
                step,
                survey_point,
                at: to_utmk(lonlat),
            });
        }
    }
    for fence in fences {
        let name = fence.name.as_str();
        for p in &path {
            let inside = fence.polygon.covers(p.at);
            let code = match fence.kind {
                FenceKind::KeepOut if inside => PlanIssueCode::InsideKeepOut,
                FenceKind::KeepIn if !inside => PlanIssueCode::OutsideKeepIn,
                _ => continue,
            };
            issues.at(code, p.step, point_params(p.survey_point, Some(name)));
        }
        for pair in path.windows(2) {
            let [a, b] = pair else { continue };
            let code = match fence.kind {
                FenceKind::KeepOut if crosses(&fence.polygon, a.at, b.at) => {
                    PlanIssueCode::PathCrossesKeepOut
                }
                FenceKind::KeepIn if leaves(&fence.polygon, a.at, b.at) => {
                    PlanIssueCode::PathLeavesKeepIn
                }
                _ => continue,
            };
            issues.at(code, a.step, point_params(a.survey_point, Some(name)));
        }
    }
}

fn point_params(survey_point: Option<usize>, fence: Option<&str>) -> Value {
    let mut params = BTreeMap::new();
    if let Some(fence) = fence {
        params.insert("fence", json!(fence));
    }
    if let Some(n) = survey_point {
        params.insert("point", json!(n));
    }
    json!(params)
}

/// Runs inside or along the zone for some length; touching it at one point is not crossing.
fn crosses(polygon: &ValidPolygon, a: Utmk, b: Utmk) -> bool {
    a != b && !polygon.inside_spans(a, b).is_empty()
}

fn leaves(polygon: &ValidPolygon, a: Utmk, b: Utmk) -> bool {
    let len = (b.x - a.x).hypot(b.y - a.y);
    if len == 0.0 {
        return !polygon.covers(a);
    }
    !polygon
        .inside_spans(a, b)
        .complement()
        .without_shorter_than(TOUCH_M / len)
        .is_empty()
}
