//! Plan check rules beyond the old GCS fixtures, and the document's own shape.

use ops_api::{FenceKind, FenceName};
use ops_mission::plan::SlotRef;
use ops_mission::{
    Checks, MissionPlan, PlanFence, PlanFences, PlanIssue, PlanIssueCode, expand, validate,
};
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};
use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;

const LAUNCH: ops_mission::plan::PlanPoint = ops_mission::plan::PlanPoint {
    lat_deg: 36.35,
    lon_deg: 127.38,
};

fn alt(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

fn at(lat: f64, lon: f64) -> Value {
    json!({ "lat_deg": lat, "lon_deg": lon })
}

fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

fn takeoff(id: &str) -> Value {
    step(id, json!({ "kind": "takeoff", "alt": alt(20.0) }))
}

fn waypoint(id: &str, lat: f64, lon: f64) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": at(lat, lon), "alt": alt(30.0), "hold_s": 0, "accept_radius_m": 0 }),
    )
}

fn plan(head: Vec<Value>, lanes: Vec<Value>, tail: Vec<Value>) -> MissionPlan {
    let mut plan = json!({ "version": 1, "name": "rules", "fences": [], "safety": {} });
    plan["head"] = Value::Array(head);
    plan["lanes"] = Value::Array(lanes);
    plan["tail"] = Value::Array(tail);
    serde_json::from_value(plan).expect("a v1 plan")
}

fn codes(issues: &[PlanIssue]) -> Vec<(PlanIssueCode, Option<SlotRef>, Option<usize>)> {
    issues
        .iter()
        .map(|issue| (issue.code, issue.slot.clone(), issue.step_index))
        .collect()
}

fn check(plan: &MissionPlan) -> Vec<PlanIssue> {
    validate(
        plan,
        &Checks {
            launch: Some(LAUNCH),
            ..Checks::default()
        },
    )
}

#[test]
fn takeoff_first_rule() {
    let rtl = || step("end", json!({ "kind": "rtl" }));
    let speed = step(
        "speed",
        json!({ "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": 5 }),
    );

    let settings_first = plan(
        vec![speed.clone(), takeoff("t"), waypoint("w", 36.351, 127.381)],
        vec![],
        vec![rtl()],
    );
    assert_eq!(
        check(&settings_first),
        [],
        "settings may come before the takeoff"
    );

    let missing = plan(vec![waypoint("w", 36.351, 127.381)], vec![], vec![rtl()]);
    assert_eq!(
        codes(&check(&missing)),
        [(PlanIssueCode::TakeoffMissing, Some(SlotRef::Head), Some(0))]
    );

    let late = plan(
        vec![waypoint("w", 36.351, 127.381), takeoff("t")],
        vec![],
        vec![rtl()],
    );
    assert_eq!(
        codes(&check(&late)),
        [(PlanIssueCode::TakeoffNotFirst, Some(SlotRef::Head), Some(1))]
    );

    // Each lane flies head, lane, tail: a takeoff in one lane does not cover another.
    let lane = |id: &str, steps: Vec<Value>| json!({ "id": id, "name": id, "steps": steps });
    let lanes = plan(
        vec![],
        vec![
            lane("a", vec![takeoff("ta"), waypoint("wa", 36.351, 127.381)]),
            lane("b", vec![waypoint("wb", 36.352, 127.382)]),
        ],
        vec![rtl()],
    );
    let lane_b = SlotRef::Lane {
        lane: "b".to_owned(),
    };
    assert_eq!(
        codes(&check(&lanes)),
        [(PlanIssueCode::TakeoffMissing, Some(lane_b.clone()), Some(0))]
    );
    assert!(expand(&lanes, Firmware::ArduPilot, Some("a"), LAUNCH).is_ok());
    let refused = expand(&lanes, Firmware::ArduPilot, Some("b"), LAUNCH).unwrap_err();
    assert_eq!(
        codes(&refused),
        [(PlanIssueCode::TakeoffMissing, Some(lane_b), Some(0))]
    );
}

#[test]
fn a_mission_ends_with_return_land_or_unlimited_loiter() {
    let open_ended = plan(
        vec![takeoff("t"), waypoint("w", 36.351, 127.381)],
        vec![],
        vec![],
    );
    assert_eq!(
        codes(&check(&open_ended)),
        [(PlanIssueCode::EndMissing, Some(SlotRef::Head), Some(1))]
    );
    let refused = expand(&open_ended, Firmware::Px4, None, LAUNCH).unwrap_err();
    assert_eq!(refused[0].code, PlanIssueCode::EndMissing);
}

#[test]
fn a_jump_goes_to_a_step_that_flies_or_sets() {
    let rtl = || step("end", json!({ "kind": "rtl" }));
    let jump =
        |id: &str, target: &str| step(id, json!({ "kind": "jump", "target": target, "repeat": 2 }));
    let speed = step(
        "speed",
        json!({ "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": 5 }),
    );
    let loops = plan(
        vec![
            takeoff("t"),
            speed,
            waypoint("w", 36.351, 127.381),
            jump("to_takeoff", "t"),
            jump("to_setting", "speed"),
        ],
        vec![],
        vec![rtl()],
    );
    assert_eq!(
        check(&loops),
        [],
        "a loop may start at a takeoff or a setting"
    );

    let unsupported = plan(
        vec![
            takeoff("t"),
            waypoint("w", 36.351, 127.381),
            jump("inner", "w"),
            jump("to_jump", "inner"),
            jump("to_return", "end"),
        ],
        vec![],
        vec![rtl()],
    );
    assert_eq!(
        codes(&check(&unsupported)),
        [
            (
                PlanIssueCode::JumpTargetUnsupported,
                Some(SlotRef::Head),
                Some(3)
            ),
            (
                PlanIssueCode::JumpTargetUnsupported,
                Some(SlotRef::Head),
                Some(4)
            ),
        ]
    );
}

#[test]
fn firmware_table_is_checked_per_item() {
    let turns = step(
        "turns",
        json!({ "kind": "loiter_turns", "at": at(36.351, 127.381), "alt": alt(30.0), "turns": 2, "radius_m": 10 }),
    );
    let mission = plan(
        vec![takeoff("t"), turns],
        vec![],
        vec![step("end", json!({ "kind": "rtl" }))],
    );
    assert!(expand(&mission, Firmware::ArduPilot, None, LAUNCH).is_ok());
    let refused = expand(&mission, Firmware::Px4, None, LAUNCH).unwrap_err();
    assert_eq!(
        codes(&refused),
        [(
            PlanIssueCode::FirmwareUnsupported,
            Some(SlotRef::Head),
            Some(1)
        )]
    );
    assert_eq!(refused[0].params["firmware"], "px4");
    assert_eq!(
        refused[0].params["command"],
        MavCmd::MAV_CMD_NAV_LOITER_TURNS as u32
    );
}

#[test]
fn every_altitude_frame_passes_the_check_and_only_above_home_or_ground_is_capped() {
    let at_alt = |m: f64, frame: &str| {
        step(
            "w",
            json!({ "kind": "waypoint", "at": at(36.351, 127.381), "alt": { "m": m, "frame": frame },
                    "hold_s": 0, "accept_radius_m": 0 }),
        )
    };
    let mission = |waypoint: Value| {
        plan(
            vec![takeoff("t"), waypoint],
            vec![],
            vec![step("end", json!({ "kind": "rtl" }))],
        )
    };
    for frame in ["relative", "amsl", "terrain"] {
        assert_eq!(check(&mission(at_alt(80.0, frame))), [], "{frame}");
    }
    assert_eq!(check(&mission(at_alt(1_200.0, "amsl"))), []);
    for frame in ["relative", "terrain"] {
        let issues = check(&mission(at_alt(1_200.0, frame)));
        assert_eq!(
            codes(&issues),
            [(PlanIssueCode::ValueOutOfRange, Some(SlotRef::Head), Some(1))],
            "{frame}"
        );
    }
}

#[test]
fn a_survey_path_planned_for_other_geometry_is_stale() {
    let area = json!([at(36.35, 127.38), at(36.35, 127.381), at(36.351, 127.381)]);
    let geometry = json!({ "area": area, "alt": alt(60.0), "line_spacing_m": 20, "angle_deg": 0 });
    let mut moved = geometry.clone();
    moved["line_spacing_m"] = json!(25);
    let survey = |planned_for: &Value| {
        step(
            "s",
            json!({ "kind": "intent", "intent": {
                "kind": "survey", "geometry": geometry, "capture": { "photo": { "kind": "off" }, "video": false },
                "path": { "planned_for": planned_for, "waypoints": [at(36.3502, 127.3802), at(36.3508, 127.3808)] },
                "basis": null,
            }}),
        )
    };
    let end = || step("end", json!({ "kind": "rtl" }));
    let current = plan(vec![takeoff("t"), survey(&geometry)], vec![], vec![end()]);
    assert_eq!(check(&current), []);
    let mission = expand(&current, Firmware::Px4, None, LAUNCH).unwrap();
    assert_eq!(mission.items.len(), 4, "takeoff, two survey waypoints, rtl");
    let stale = plan(vec![takeoff("t"), survey(&moved)], vec![], vec![end()]);
    assert_eq!(
        codes(&check(&stale)),
        [(
            PlanIssueCode::SurveyNotPlanned,
            Some(SlotRef::Head),
            Some(1)
        )]
    );
}

#[test]
fn fences_the_plan_names_must_exist_and_must_be_read() {
    let mut mission = plan(
        vec![takeoff("t"), waypoint("w", 36.351, 127.381)],
        vec![],
        vec![step("end", json!({ "kind": "rtl" }))],
    );
    mission.fences = vec!["river".to_owned()];
    let unread = validate(
        &mission,
        &Checks {
            fences: Some(&PlanFences::NotLoaded),
            ..Checks::default()
        },
    );
    assert_eq!(codes(&unread), [(PlanIssueCode::FencesUnknown, None, None)]);

    let square = |half: f64| {
        let ring = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(x, y)| LonLat {
            lon: 127.381 + x * half,
            lat: 36.351 + y * half,
        });
        ValidPolygon::from_ring(ring.to_vec()).unwrap()
    };
    let keep_out = |name: &str, for_all_vehicles| PlanFence {
        name: FenceName::new(name).unwrap(),
        kind: FenceKind::KeepOut,
        polygon: square(0.0002),
        for_all_vehicles,
    };
    let none_named = PlanFences::Loaded(vec![keep_out("pond", false)]);
    let issues = validate(
        &mission,
        &Checks {
            fences: Some(&none_named),
            ..Checks::default()
        },
    );
    assert_eq!(
        codes(&issues),
        [(PlanIssueCode::FenceUnknown, None, None)],
        "an unnamed fence for some vehicles does not apply"
    );

    let named = PlanFences::Loaded(vec![keep_out("river", false)]);
    let issues = validate(
        &mission,
        &Checks {
            fences: Some(&named),
            ..Checks::default()
        },
    );
    assert_eq!(
        codes(&issues),
        [(PlanIssueCode::InsideKeepOut, Some(SlotRef::Head), Some(1))]
    );
    assert_eq!(issues[0].params["fence"], "river");

    mission.fences.clear();
    let everyone = PlanFences::Loaded(vec![keep_out("airport", true)]);
    let issues = validate(
        &mission,
        &Checks {
            fences: Some(&everyone),
            ..Checks::default()
        },
    );
    assert_eq!(
        codes(&issues),
        [(PlanIssueCode::InsideKeepOut, Some(SlotRef::Head), Some(1))]
    );
}

#[test]
fn ids_are_unique_and_expansion_names_a_real_lane() {
    let mission = plan(
        vec![takeoff("x"), waypoint("x", 36.351, 127.381)],
        vec![],
        vec![step("end", json!({ "kind": "rtl" }))],
    );
    assert_eq!(
        codes(&check(&mission)),
        [(PlanIssueCode::DuplicateStepId, Some(SlotRef::Head), Some(1))]
    );
    let refused = expand(&mission, Firmware::ArduPilot, Some("nope"), LAUNCH).unwrap_err();
    assert!(
        refused
            .iter()
            .any(|issue| issue.code == PlanIssueCode::UnknownLane)
    );
}

#[test]
fn the_document_is_version_1_and_round_trips() {
    let mission = plan(
        vec![takeoff("t")],
        vec![],
        vec![step("end", json!({ "kind": "land" }))],
    );
    let text = serde_json::to_value(&mission).unwrap();
    assert_eq!(text["version"], 1);
    assert_eq!(
        serde_json::from_value::<MissionPlan>(text.clone()).unwrap(),
        mission
    );
    let mut future = text.clone();
    future["version"] = json!(2);
    assert!(serde_json::from_value::<MissionPlan>(future).is_err());
    let mut implicit = text;
    implicit["head"][0]["item"]["alt"] = json!({ "m": 20 });
    assert!(
        serde_json::from_value::<MissionPlan>(implicit).is_err(),
        "an altitude names its frame"
    );
}
