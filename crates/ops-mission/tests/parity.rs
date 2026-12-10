//! `parity/fixtures/mission/plan_expand.json` and `plan_validate.json`: plans run through the old
//! GCS (its plan screen's expansion and check, then its backend's check, serializer and fence
//! check), compared with `ops_mission::expand` and `ops_mission::validate`.
//!
//! Where Simi checks more than the old screen did, the extra codes are listed in [`SIMI_ONLY`] and
//! each is tied back to the old plan.

use std::collections::{BTreeMap, BTreeSet};

use ops_api::{FenceKind, FenceName};
use ops_mission::plan::{MissionIntent, MissionItem, PlanPoint, StepRef, SurveyBasis};
use ops_mission::{
    Checks, MissionPlan, PlanFence, PlanFences, PlanIssue, PlanIssueCode, expand, validate,
};
use serde::Deserialize;
use serde_json::Value;
use simi_geo::{LonLat, ValidPolygon};
use simi_mavlink::Firmware;

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../../parity/fixtures/mission/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut file: Value = serde_json::from_str(&text).expect("fixture is JSON");
    assert_eq!(file["tolerance"], "exact");
    serde_json::from_value(file["cases"].take()).expect("cases is a list")
}

fn plan_of(case: &Value) -> MissionPlan {
    MissionPlan::deserialize(&case["plan"]).expect("the fixture plan parses as a v1 plan")
}

fn launch_of(case: &Value) -> PlanPoint {
    PlanPoint::deserialize(&case["launch"]).expect("launch")
}

fn step_ref(plan: &MissionPlan, id: &str) -> StepRef {
    plan.slots()
        .find_map(|(slot, steps)| {
            steps
                .iter()
                .position(|step| step.id == id)
                .map(|index| StepRef { slot, index })
        })
        .unwrap_or_else(|| panic!("no step {id}"))
}

fn place(issue: &PlanIssue) -> Option<StepRef> {
    Some(StepRef {
        slot: issue.slot.clone()?,
        index: issue.step_index?,
    })
}

fn old_code(key: &str, params: &Value) -> PlanIssueCode {
    match key {
        "issue.after_terminal" => PlanIssueCode::AfterEnd,
        "issue.end_missing" => PlanIssueCode::EndMissing,
        "issue.takeoff_missing" => PlanIssueCode::TakeoffMissing,
        "issue.takeoff_not_first" => PlanIssueCode::TakeoffNotFirst,
        "issue.needs_position" => PlanIssueCode::NeedsPosition,
        "issue.land_needs_nav" => PlanIssueCode::LandNeedsPosition,
        "issue.jump_out_of_range" => PlanIssueCode::JumpTargetMissing,
        "issue.jump_self" => PlanIssueCode::JumpSelf,
        "issue.jump_after_terminal" => PlanIssueCode::JumpAfterEnd,
        "issue.too_many_items" => PlanIssueCode::TooManyItems,
        // A jump names a step id now; a number past the list was a range error and a missing target.
        "issue.number_range" if params["label"]["key"] == "field.jump_target" => {
            PlanIssueCode::JumpTargetMissing
        }
        "issue.number_range" => PlanIssueCode::ValueOutOfRange,
        other => panic!("unmapped old issue {other}"),
    }
}

fn old_field(label: &str) -> &'static str {
    match label {
        "field.altitude" | "field.roi_altitude" => "alt",
        "field.hold_sec" => "hold_s",
        "field.accept_radius" => "accept_radius_m",
        "field.loiter_time" => "time_s",
        "field.turns" => "turns",
        "field.loiter_radius" => "radius_m",
        "field.yaw_angle" => "angle_deg",
        "field.yaw_rate" => "rate_deg_s",
        "field.gimbal_pitch" => "pitch_deg",
        "field.gimbal_yaw" => "yaw_deg",
        "field.speed" => "speed_mps",
        "field.delay_sec" => "delay_s",
        "field.jump_repeat" => "repeat",
        other => panic!("unmapped old field {other}"),
    }
}

/// What the old upload's rejection would be in Simi's check.
fn rejection_code(key: &str) -> PlanIssueCode {
    match key {
        "upload.altitude_home_relative" | "upload.takeoff_altitude" | "upload.survey_altitude" => {
            PlanIssueCode::ValueOutOfRange
        }
        "upload.no_position" => PlanIssueCode::NeedsPosition,
        "upload.survey_not_confirmed" => PlanIssueCode::SurveyNotPlanned,
        "upload.survey_photo_distance" => PlanIssueCode::SurveyPhotoDistance,
        "upload.jump_target_missing" => PlanIssueCode::JumpTargetMissing,
        other => panic!("unmapped old rejection {other}"),
    }
}

fn firmware(name: &str) -> Firmware {
    match name {
        "ardupilot" => Firmware::ArduPilot,
        "px4" => Firmware::Px4,
        other => panic!("{other}"),
    }
}

fn f32_or_nan(value: &Value) -> f32 {
    if value.is_null() {
        f32::NAN
    } else {
        value.as_f64().expect("number") as f32
    }
}

#[test]
fn expand_matches_python() {
    let cases = fixture("plan_expand.json");
    let mut compared = BTreeMap::<&str, usize>::new();
    for (n, case) in cases.iter().enumerate() {
        let plan = plan_of(case);
        let lane = case["lane"].as_str();
        let launch = launch_of(case);
        let rejected = case.get("rejected").and_then(Value::as_str);
        for name in ["ardupilot", "px4"] {
            let what = format!("case {n} ({}) {name}", case["category"]);
            let result = expand(&plan, firmware(name), lane, launch);
            let wire = &case["wire"][name];
            let old_ok =
                case["block"].is_null() && rejected.is_none() && wire.get("items").is_some();
            if !old_ok {
                let issues =
                    result.expect_err(&format!("{what}: the old upload refused, Simi expanded"));
                let codes: BTreeSet<_> = issues.iter().map(|issue| issue.code).collect();
                if let Some(key) = rejected {
                    assert!(
                        codes.contains(&rejection_code(key)),
                        "{what}: {key} not in {codes:?}"
                    );
                }
                for old in wire
                    .get("issues")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if old["code"] != "firmware_unsupported" {
                        continue;
                    }
                    let id = case["origins"][old["step"].as_u64().unwrap() as usize]
                        .as_str()
                        .unwrap();
                    let at = step_ref(&plan, id);
                    assert!(
                        issues
                            .iter()
                            .any(|issue| issue.code == PlanIssueCode::FirmwareUnsupported
                                && place(issue).as_ref() == Some(&at)
                                && issue.params["command"] == old["command"]),
                        "{what}: old refused MAV_CMD {} at {id}; Simi said {issues:?}",
                        old["command"]
                    );
                }
                *compared.entry("refused").or_default() += 1;
                continue;
            }
            if let Err(issues) = &result
                && issues
                    .iter()
                    .all(|issue| issue.code == PlanIssueCode::JumpTargetUnsupported)
            {
                *compared.entry("refused by simi only").or_default() += 1;
                continue;
            }
            let mission =
                result.unwrap_or_else(|issues| panic!("{what}: Simi refused: {issues:?}"));
            let expected = wire["items"].as_array().unwrap();
            assert_eq!(mission.items.len(), expected.len(), "{what}: item count");
            for (at, (got, want)) in mission.items.iter().zip(expected).enumerate() {
                let got = got.item;
                let params: Vec<f32> = want["params"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(f32_or_nan)
                    .collect();
                assert_eq!(
                    got.frame as u64,
                    want["frame"].as_u64().unwrap(),
                    "{what} item {at}: frame"
                );
                assert_eq!(
                    got.command as u64,
                    want["command"].as_u64().unwrap(),
                    "{what} item {at}: command"
                );
                assert_eq!(
                    u64::from(got.current),
                    want["current"].as_u64().unwrap(),
                    "{what} item {at}"
                );
                assert_eq!(
                    u64::from(got.autocontinue),
                    want["autocontinue"].as_u64().unwrap(),
                    "{what} item {at}"
                );
                for (p, (g, w)) in got.params.iter().zip(&params).enumerate() {
                    assert_eq!(
                        g.to_bits(),
                        w.to_bits(),
                        "{what} item {at}: param{} {g} vs {w}",
                        p + 1
                    );
                }
                assert_eq!(
                    i64::from(got.x),
                    want["x"].as_i64().unwrap(),
                    "{what} item {at}: x"
                );
                assert_eq!(
                    i64::from(got.y),
                    want["y"].as_i64().unwrap(),
                    "{what} item {at}: y"
                );
                assert_eq!(
                    got.z.to_bits(),
                    f32_or_nan(&want["z"]).to_bits(),
                    "{what} item {at}: z"
                );
            }
            let survey = (!case["survey"].is_null()).then(|| {
                SurveyBasis::deserialize(&case["survey"])
                    .expect("old survey intent reads as a basis")
            });
            assert_eq!(mission.survey, survey, "{what}: survey basis");
            *compared
                .entry(if survey.is_some() {
                    "expanded with basis"
                } else {
                    "expanded"
                })
                .or_default() += 1;
        }
    }
    eprintln!("{compared:?}");
    assert!(
        compared["expanded"] >= 150
            && compared["expanded with basis"] >= 5
            && compared["refused"] >= 100
    );
}

/// Codes the old screen's check did not have. Each is tied to the old plan below.
const SIMI_ONLY: &[PlanIssueCode] = &[
    PlanIssueCode::SurveyNotPlanned,
    PlanIssueCode::SurveyPhotoDistance,
    PlanIssueCode::JumpTargetUnsupported,
];
const FENCE_CODES: &[PlanIssueCode] = &[
    PlanIssueCode::InsideKeepOut,
    PlanIssueCode::OutsideKeepIn,
    PlanIssueCode::PathCrossesKeepOut,
    PlanIssueCode::PathLeavesKeepIn,
];

#[derive(Deserialize)]
struct OldFence {
    name: String,
    kind: String,
    vertices: Vec<OldVertex>,
}

#[derive(Deserialize)]
struct OldVertex {
    lat: f64,
    lon: f64,
}

fn plan_fence(old: &OldFence) -> PlanFence {
    let ring = old
        .vertices
        .iter()
        .map(|v| LonLat {
            lon: v.lon,
            lat: v.lat,
        })
        .collect();
    PlanFence {
        name: FenceName::new(&old.name).unwrap(),
        kind: if old.kind == "keep_in" {
            FenceKind::KeepIn
        } else {
            FenceKind::KeepOut
        },
        polygon: ValidPolygon::from_ring(ring).expect("fixture fences are valid"),
        for_all_vehicles: false,
    }
}

type Key = (Option<StepRef>, PlanIssueCode, String);

fn new_key(issue: &PlanIssue) -> Key {
    let detail = match issue.code {
        PlanIssueCode::ValueOutOfRange => issue.params["field"].as_str().unwrap().to_owned(),
        code if FENCE_CODES.contains(&code) => format!(
            "{}#{}",
            issue.params["fence"],
            issue.params.get("point").unwrap_or(&Value::Null)
        ),
        _ => String::new(),
    };
    (place(issue), issue.code, detail)
}

#[test]
fn validate_matches_python() {
    let cases = fixture("plan_validate.json");
    let (mut fence_cases, mut issue_count, mut fence_issues) = (0, 0, 0);
    for (n, case) in cases.iter().enumerate() {
        let what = format!("case {n} ({})", case["category"]);
        let plan = plan_of(case);
        let fences: Vec<OldFence> = serde_json::from_value(case["fences"].clone()).unwrap();
        let fences =
            PlanFences::Loaded(fences.into_iter().map(|fence| plan_fence(&fence)).collect());
        let checks = Checks {
            firmware: None,
            launch: Some(launch_of(case)),
            fences: Some(&fences),
        };
        let issues = validate(&plan, &checks);
        let got: BTreeSet<Key> = issues.iter().map(new_key).collect();

        let mut want: BTreeSet<Key> = BTreeSet::new();
        for old in case["issues"].as_array().unwrap() {
            let code = old_code(old["key"].as_str().unwrap(), &old["params"]);
            let at = old["commandId"].as_str().map(|id| step_ref(&plan, id));
            let detail = if code == PlanIssueCode::ValueOutOfRange {
                old_field(old["params"]["label"]["key"].as_str().unwrap()).to_owned()
            } else {
                String::new()
            };
            let at = if code == PlanIssueCode::TooManyItems {
                None
            } else {
                at
            };
            want.insert((at, code, detail));
        }
        let lanes = case["lanes"].as_object().unwrap();
        let fences_comparable = lanes.values().all(|lane| !lane["fence_issues"].is_null());
        if fences_comparable {
            fence_cases += 1;
            for lane in lanes.values() {
                let origins: Vec<&str> = lane["origins"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|o| o.as_str().unwrap())
                    .collect();
                let kinds: Vec<&str> = lane["step_kinds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|k| k.as_str().unwrap())
                    .collect();
                for old in lane["fence_issues"].as_array().unwrap() {
                    let step = old["step"].as_u64().unwrap() as usize;
                    let id = origins[step];
                    let at = step_ref(&plan, id);
                    let is_survey = matches!(
                        plan_step(&plan, &at),
                        MissionItem::Intent {
                            intent: MissionIntent::Survey(_)
                        }
                    );
                    let point = is_survey.then(|| {
                        (0..step)
                            .filter(|&i| origins[i] == id && kinds[i] == "waypoint")
                            .count()
                    });
                    let code = match old["code"].as_str().unwrap() {
                        "inside_keep_out" => PlanIssueCode::InsideKeepOut,
                        "outside_keep_in" => PlanIssueCode::OutsideKeepIn,
                        "path_crosses_keep_out" => PlanIssueCode::PathCrossesKeepOut,
                        "path_leaves_keep_in" => PlanIssueCode::PathLeavesKeepIn,
                        other => panic!("{other}"),
                    };
                    let point = point.map_or(Value::Null, Value::from);
                    want.insert((Some(at), code, format!("{}#{point}", old["fence"])));
                }
            }
        }

        let compared = |key: &Key| {
            !SIMI_ONLY.contains(&key.1) && (fences_comparable || !FENCE_CODES.contains(&key.1))
        };
        let got_compared: BTreeSet<&Key> = got.iter().filter(|key| compared(key)).collect();
        let want_compared: BTreeSet<&Key> = want.iter().filter(|key| compared(key)).collect();
        assert_eq!(got_compared, want_compared, "{what}");
        issue_count += want_compared.len();
        fence_issues += want_compared
            .iter()
            .filter(|key| FENCE_CODES.contains(&key.1))
            .count();

        for issue in issues
            .iter()
            .filter(|issue| SIMI_ONLY.contains(&issue.code))
        {
            let at = place(issue).expect("placed");
            if let MissionItem::Jump { target, .. } = plan_step(&plan, &at) {
                let target = plan_step(&plan, &step_ref(&plan, target));
                assert!(
                    issue.code == PlanIssueCode::JumpTargetUnsupported
                        && matches!(target, MissionItem::Rtl | MissionItem::Jump { .. }),
                    "{what}: {issue:?}"
                );
                continue;
            }
            let MissionItem::Intent {
                intent: MissionIntent::Survey(survey),
            } = plan_step(&plan, &at)
            else {
                panic!("{what}: {issue:?} on a step that is not a survey");
            };
            let old = old_command(&case["old_plan"], &plan, &at);
            match issue.code {
                PlanIssueCode::SurveyNotPlanned => {
                    assert!(
                        survey.path.is_none() && old["planStatus"] != "planned",
                        "{what}: {issue:?}"
                    );
                }
                _ => assert_eq!(
                    old["params"]["capture"]["photoDistanceM"], 0,
                    "{what}: {issue:?}"
                ),
            }
        }
    }
    eprintln!(
        "{fence_cases} cases with fences compared, {issue_count} old issues matched, {fence_issues} of them fence issues"
    );
    assert!(fence_cases >= 100 && issue_count >= 500 && fence_issues >= 100);
}

fn plan_step<'a>(plan: &'a MissionPlan, at: &StepRef) -> &'a MissionItem {
    let steps = plan
        .slots()
        .find(|(slot, _)| slot == &at.slot)
        .map(|(_, steps)| steps)
        .unwrap();
    &steps[at.index].item
}

fn old_command<'a>(old_plan: &'a Value, plan: &MissionPlan, at: &StepRef) -> &'a Value {
    let id = &plan.slots().find(|(slot, _)| slot == &at.slot).unwrap().1[at.index].id;
    let slots = std::iter::once(&old_plan["commonStart"])
        .chain(
            old_plan["lanes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|lane| &lane["commands"]),
        )
        .chain(std::iter::once(&old_plan["commonEnd"]));
    slots
        .flat_map(|commands| commands.as_array().unwrap())
        .find(|command| command["id"] == *id)
        .unwrap()
}
