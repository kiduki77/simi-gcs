//! `parity/fixtures/mission/qgc_plan.json`: the `.plan` files the old plan screen wrote, compared
//! with `ops_mission::qgc::export`, and each file read back with `ops_mission::qgc::import`.
//!
//! Simi writes the values the vehicle receives, so positions match the old file to the vehicle's
//! 1e-7 degree grid and parameters as 32-bit floats; everything else matches exactly.

use ops_api::{FenceKind, FenceName};
use ops_mission::MissionPlan;
use ops_mission::qgc::{self, ExportError, QgcError};
use ops_mission::validate::{PlanFence, PlanFences, PlanIssueCode};
use serde::Deserialize;
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};

fn cases() -> Vec<Value> {
    let path = format!(
        "{}/../../parity/fixtures/mission/qgc_plan.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut file: Value = serde_json::from_str(&text).expect("fixture is JSON");
    assert_eq!(file["tolerance"], "exact");
    serde_json::from_value(file["cases"].take()).expect("cases is a list")
}

fn fences_of(case: &Value) -> PlanFences {
    let fences = case["fences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fence| PlanFence {
            name: FenceName::new(fence["name"].as_str().unwrap()).unwrap(),
            kind: if fence["kind"] == "keep_in" {
                FenceKind::KeepIn
            } else {
                FenceKind::KeepOut
            },
            polygon: ValidPolygon::from_ring(
                fence["vertices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| LonLat {
                        lon: v["lon"].as_f64().unwrap(),
                        lat: v["lat"].as_f64().unwrap(),
                    })
                    .collect(),
            )
            .unwrap(),
            for_all_vehicles: false,
        })
        .collect();
    PlanFences::Loaded(fences)
}

/// Numbers as f64, so `0` and `0.0` compare equal.
fn numeric(value: &Value) -> Value {
    match value {
        Value::Number(n) => json!(n.as_f64().unwrap()),
        Value::Array(items) => Value::Array(items.iter().map(numeric).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), numeric(v))).collect())
        }
        other => other.clone(),
    }
}

fn f32_bits(value: &Value) -> u32 {
    value
        .as_f64()
        .map_or(f32::NAN.to_bits(), |v| (v as f32).to_bits())
}

fn same_item(case: usize, index: usize, ours: &Value, old: &Value) {
    let at = format!("case {case} item {index}: ours {ours} old {old}");
    for field in [
        "autoContinue",
        "command",
        "doJumpId",
        "frame",
        "type",
        "AltitudeMode",
        "AMSLAltAboveTerrain",
    ] {
        assert_eq!(
            ours.get(field).map(numeric),
            old.get(field).map(numeric),
            "{field} of {at}"
        );
    }
    let (p, q) = (
        ours["params"].as_array().unwrap(),
        old["params"].as_array().unwrap(),
    );
    assert_eq!(p.len(), 7, "{at}");
    for i in [0, 1, 2, 3, 6] {
        assert_eq!(f32_bits(&p[i]), f32_bits(&q[i]), "param{} of {at}", i + 1);
    }
    for i in [4, 5] {
        let (a, b) = (p[i].as_f64().unwrap(), q[i].as_f64().unwrap());
        assert!((a - b).abs() <= 0.5e-7 + 1e-12, "position of {at}");
    }
    assert_eq!(
        ours.get("Altitude").map(f32_bits),
        old.get("Altitude").map(f32_bits),
        "Altitude of {at}"
    );
}

/// The old screen wrote a `.plan` without running its plan check, so it wrote jumps that never
/// end. Simi exports only plans that pass the check.
const CHECKED_ONLY_BY_SIMI: [PlanIssueCode; 2] =
    [PlanIssueCode::JumpSelf, PlanIssueCode::JumpAfterEnd];

/// Survey capture commands a plan cannot hold as items.
const CAPTURE: [u64; 3] = [206, 2500, 2501];

#[test]
fn qgc_plan_roundtrip() {
    let (mut exported, mut read_back, mut refused_capture, mut simi_refused) = (0, 0, 0, 0);
    for (n, case) in cases().iter().enumerate() {
        let plan = MissionPlan::deserialize(&case["plan"]).expect("the fixture plan parses");
        let lane = case["lane"].as_str();
        let fences = fences_of(case);
        let result = qgc::export(&plan, lane, &fences);
        match case["rejected"].as_str() {
            Some("qgc.no_home") => {
                // Simi runs the plan check before it looks for a home; the old screen did not.
                assert!(
                    matches!(result, Err(ExportError::NoHome | ExportError::Issues(_))),
                    "case {n}: {result:?}"
                );
                continue;
            }
            Some("upload.jump_target_missing") => {
                let Err(ExportError::Issues(issues)) = result else {
                    panic!("case {n}: the old screen refused, Simi wrote {result:?}");
                };
                assert!(
                    issues
                        .iter()
                        .any(|i| i.code == PlanIssueCode::JumpTargetMissing),
                    "case {n}: {issues:?}"
                );
                continue;
            }
            Some(other) => panic!("case {n}: unexpected old refusal {other}"),
            None => {}
        }
        if let Err(ExportError::Issues(issues)) = &result
            && issues
                .iter()
                .all(|issue| CHECKED_ONLY_BY_SIMI.contains(&issue.code))
        {
            simi_refused += 1;
            continue;
        }
        let file = result.unwrap_or_else(|e| panic!("case {n}: {e:?}"));
        let ours = serde_json::to_value(&file).unwrap();
        let old = &case["file"];
        exported += 1;

        for field in [
            "fileType",
            "groundStation",
            "version",
            "rallyPoints",
            "geoFence",
        ] {
            assert_eq!(
                numeric(&ours[field]),
                numeric(&old[field]),
                "{field} of case {n}"
            );
        }
        for field in [
            "firmwareType",
            "globalPlanAltitudeMode",
            "plannedHomePosition",
            "vehicleType",
            "version",
        ] {
            assert_eq!(
                numeric(&ours["mission"][field]),
                numeric(&old["mission"][field]),
                "mission.{field} of case {n}"
            );
        }
        let (our_items, old_items) = (
            ours["mission"]["items"].as_array().unwrap(),
            old["mission"]["items"].as_array().unwrap(),
        );
        assert_eq!(our_items.len(), old_items.len(), "case {n}");
        for (index, (a, b)) in our_items.iter().zip(old_items).enumerate() {
            same_item(n, index, a, b);
        }

        let text = serde_json::to_string(&file).unwrap();
        let read = qgc::import(
            &serde_json::from_str(&text).unwrap(),
            "read back".to_owned(),
        );
        let capture = our_items
            .iter()
            .position(|item| CAPTURE.contains(&item["command"].as_u64().unwrap()));
        if let Some(at) = capture {
            let command = our_items[at]["command"].as_u64().unwrap();
            assert_eq!(
                read,
                Err(QgcError::CommandUnsupported {
                    item: at + 1,
                    command
                }),
                "case {n}"
            );
            refused_capture += 1;
            continue;
        }
        let read = read.unwrap_or_else(|e| panic!("case {n}: {e:?}"));
        assert_eq!(
            read.not_imported.fence_polygons,
            old["geoFence"]["polygons"].as_array().unwrap().len()
        );
        let again = qgc::export(&read.plan, None, &PlanFences::Loaded(Vec::new()))
            .unwrap_or_else(|e| panic!("case {n}: the read-back plan does not export: {e:?}"));
        assert_eq!(
            serde_json::to_value(&again.mission.items).unwrap(),
            ours["mission"]["items"],
            "case {n}: export, import, export is the same mission"
        );
        read_back += 1;
    }
    assert!(
        simi_refused <= 2,
        "{simi_refused} refused by the Simi check alone"
    );
    assert!(exported >= 110, "{exported} files compared");
    assert!(
        read_back >= 80 && refused_capture >= 20,
        "{read_back} read back, {refused_capture} refused"
    );
}

fn file_with(items: &Value) -> Value {
    json!({
        "fileType": "Plan", "groundStation": "QGroundControl", "version": 1,
        "geoFence": { "circles": [], "polygons": [], "version": 2 },
        "rallyPoints": { "points": [], "version": 2 },
        "mission": { "firmwareType": 12, "globalPlanAltitudeMode": 1, "items": items.clone(),
                     "plannedHomePosition": [36.35, 127.38, 0], "vehicleType": 2, "version": 2 },
    })
}

fn waypoint(id: u32, frame: u32, alt: f64) -> Value {
    json!({ "type": "SimpleItem", "autoContinue": true, "command": 16, "doJumpId": id, "frame": frame,
            "params": [0, 0, 0, null, 36.351, 127.381, alt] })
}

#[test]
fn qgc_frames_map_to_simi_frames_exactly() {
    for (frame, expected) in [
        (3, "relative"),
        (6, "relative"),
        (0, "amsl"),
        (5, "amsl"),
        (10, "terrain"),
        (11, "terrain"),
    ] {
        let read = qgc::import(
            &file_with(&json!([waypoint(1, frame, 30.0)])),
            "f".to_owned(),
        )
        .unwrap_or_else(|e| panic!("frame {frame}: {e:?}"));
        let item = serde_json::to_value(&read.plan.head[0].item).unwrap();
        assert_eq!(item["alt"]["frame"], expected, "frame {frame}");
    }
    for frame in [1, 2, 4, 7, 8, 9, 12, 21] {
        assert_eq!(
            qgc::import(
                &file_with(&json!([waypoint(1, frame, 30.0)])),
                "f".to_owned()
            ),
            Err(QgcError::FrameUnsupported {
                item: 1,
                frame: frame.into()
            }),
            "frame {frame}"
        );
    }
}

#[test]
fn malformed_qgc_files_are_refused_without_panicking() {
    let refusals = [
        (json!([]), QgcError::NotAPlan),
        (
            json!({ "fileType": "Plan", "version": 1 }),
            QgcError::Malformed {
                item: None,
                detail: String::new(),
            },
        ),
        (
            json!({ "fileType": "Plan", "version": 2, "mission": { "version": 2, "items": [] } }),
            QgcError::VersionUnsupported {
                file: 2,
                mission: 2,
            },
        ),
        (
            file_with(&json!([{ "type": "ComplexItem", "complexItemType": "survey" }])),
            QgcError::ComplexItem { item: 1 },
        ),
        (
            file_with(
                &json!([{ "type": "SimpleItem", "autoContinue": true, "command": 16, "doJumpId": 1, "frame": 3,
                            "params": [0, 0, 0] }]),
            ),
            QgcError::Malformed {
                item: Some(1),
                detail: String::new(),
            },
        ),
        (
            file_with(
                &json!([{ "type": "SimpleItem", "autoContinue": true, "command": 206, "doJumpId": 1, "frame": 2,
                            "params": [5, 0, 0, 0, 0, 0, 0] }]),
            ),
            QgcError::CommandUnsupported {
                item: 1,
                command: 206,
            },
        ),
        (
            file_with(
                &json!([{ "type": "SimpleItem", "autoContinue": false, "command": 16, "doJumpId": 1, "frame": 3,
                            "params": [0, 0, 0, null, 36.3, 127.3, 30] }]),
            ),
            QgcError::AutoContinueOff { item: 1 },
        ),
        (
            file_with(&json!([waypoint(1, 3, 30.0), waypoint(1, 3, 30.0)])),
            QgcError::DuplicateJumpId { item: 2, id: 1 },
        ),
        (
            file_with(
                &json!([{ "type": "SimpleItem", "autoContinue": true, "command": 16, "doJumpId": 1, "frame": 3,
                            "params": [null, 0, 0, null, 36.3, 127.3, 30] }]),
            ),
            QgcError::ValueMissing { item: 1, param: 1 },
        ),
        (
            file_with(
                &json!([{ "type": "SimpleItem", "autoContinue": true, "command": 16, "doJumpId": 1, "frame": 3,
                            "params": [0, 0, 0, 90, 36.3, 127.3, 30] }]),
            ),
            QgcError::NotRepresentable {
                item: 1,
                field: "param4",
            },
        ),
        (
            file_with(
                &json!([waypoint(1, 3, 30.0), { "type": "SimpleItem", "autoContinue": true, "command": 177,
                            "doJumpId": 2, "frame": 2, "params": [7, 1, 0, 0, 0, 0, 0] }]),
            ),
            QgcError::JumpTargetMissing {
                item: 2,
                target: 7.0,
            },
        ),
        (
            file_with(
                &json!([waypoint(1, 3, 30.0), { "type": "SimpleItem", "autoContinue": true, "command": 21,
                            "doJumpId": 2, "frame": 3, "params": [0, 0, 0, 0, 36.4, 127.4, 0] }]),
            ),
            QgcError::NotRepresentable {
                item: 2,
                field: "position",
            },
        ),
    ];
    for (file, expected) in refusals {
        let got = qgc::import(&file, "x".to_owned());
        match (&got, &expected) {
            (Err(QgcError::Malformed { item: a, .. }), QgcError::Malformed { item: b, .. }) => {
                assert_eq!(a, b, "{file}");
            }
            _ => assert_eq!(got, Err(expected), "{file}"),
        }
    }
    let many: Vec<Value> = (1..=751).map(|id| waypoint(id, 3, 30.0)).collect();
    assert_eq!(
        qgc::import(&file_with(&Value::Array(many)), "x".to_owned()),
        Err(QgcError::TooManyItems {
            count: 751,
            max: 750
        })
    );
}

#[test]
fn qgc_jumps_name_items_by_do_jump_id() {
    let file = file_with(&json!([
        { "type": "SimpleItem", "autoContinue": true, "command": 22, "doJumpId": 10, "frame": 3,
          "params": [15, 0, 0, 0, 0, 0, 20] },
        waypoint(11, 3, 30.0),
        { "type": "SimpleItem", "autoContinue": true, "command": 177, "doJumpId": 12, "frame": 2,
          "params": [11, 3, 0, 0, 0, 0, 0] },
        { "type": "SimpleItem", "autoContinue": true, "command": 20, "doJumpId": 13, "frame": 2,
          "params": [0, 0, 0, 0, 0, 0, 0] },
    ]));
    let read = qgc::import(&file, "loop".to_owned()).unwrap();
    let jump = serde_json::to_value(&read.plan.head[2].item).unwrap();
    assert_eq!(
        jump,
        json!({ "kind": "jump", "target": read.plan.head[1].id, "repeat": 3 })
    );
    let written = qgc::export(&read.plan, None, &PlanFences::Loaded(Vec::new())).unwrap();
    let jump = &written.mission.items[2];
    assert_eq!(
        jump.params[0],
        Some(2.0),
        "the written file numbers items from 1"
    );
}
