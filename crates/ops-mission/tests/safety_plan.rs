//! G4-22 section 2.1: the plan's safety profile, its shape and its plan checks, and the request's
//! link-loss shape (U18).

use ops_mission::plan::{
    BatteryReserve, FenceAction, LinkLossPrefill, MAX_RALLY_POINTS, PrefillAction, RallyPoint,
    ReserveAction, SafetyProfile,
};
use ops_mission::safety::LinkLossChoice;
use ops_mission::{Checks, MissionPlan, PlanIssue, PlanIssueCode, qgc, validate};
use serde_json::{Value, json};

fn plan_with(safety: &Value) -> Result<MissionPlan, serde_json::Error> {
    serde_json::from_value(json!({
        "version": 1, "name": "safety", "fences": [], "safety": safety,
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": { "m": 20.0, "frame": "relative" } } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": { "m": 30.0, "frame": "relative" }, "hold_s": 0, "accept_radius_m": 0 } },
        ],
        "lanes": [],
        "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    }))
}

fn issues(safety: &Value) -> Vec<PlanIssue> {
    let plan = plan_with(safety).expect("a v1 plan");
    validate(
        &plan,
        &Checks {
            launch: Some(ops_mission::plan::PlanPoint {
                lat_deg: 36.35,
                lon_deg: 127.38,
            }),
            ..Checks::default()
        },
    )
}

/// The issues naming `field`, as `(code, params)`.
fn on_field(issues: &[PlanIssue], field: &str) -> Vec<(PlanIssueCode, Value)> {
    issues
        .iter()
        .filter(|issue| issue.params.get("field").and_then(Value::as_str) == Some(field))
        .map(|issue| (issue.code, Value::Object(issue.params.clone())))
        .collect()
}

fn full() -> SafetyProfile {
    SafetyProfile {
        rtl_alt_m: Some(40.0),
        rally: vec![RallyPoint {
            at: ops_mission::plan::PlanPoint {
                lat_deg: 36.35,
                lon_deg: 127.38,
            },
            alt_m: 30.0,
        }],
        link_loss: Some(LinkLossPrefill {
            action: PrefillAction::Continue,
            gcs_timeout_s: 10,
        }),
        battery: Some(BatteryReserve {
            min_percent: 25,
            action: ReserveAction::Rtl,
        }),
        fence_action: Some(FenceAction::Rtl),
    }
}

/// D1.
#[test]
fn v1_empty_safety_reads_as_unset() {
    let plan = plan_with(&json!({})).expect("a v1 document with empty safety");
    assert_eq!(plan.safety, SafetyProfile::default());
    assert_eq!(plan.safety.rtl_alt_m, None);
    assert!(plan.safety.rally.is_empty());
    assert_eq!(plan.safety.link_loss, None);
    assert_eq!(plan.safety.battery, None);
    assert_eq!(plan.safety.fence_action, None);

    let written = serde_json::to_value(&plan).unwrap();
    let safety = written["safety"].as_object().expect("safety is an object");
    for field in ["rtl_alt_m", "rally", "link_loss", "battery", "fence_action"] {
        assert!(
            safety.contains_key(field),
            "{field} is written back: {safety:?}"
        );
    }
}

/// D2.
#[test]
fn safety_unknown_field_refused() {
    assert!(plan_with(&json!({ "rtl": 1 })).is_err());
    assert!(
        plan_with(&json!({ "battery": { "min_percent": 25, "action": "rtl", "x": 1 } })).is_err()
    );
}

/// D3.
#[test]
fn safety_profile_round_trips() {
    let profile = SafetyProfile {
        rtl_alt_m: Some(45.37),
        ..full()
    };
    let text = serde_json::to_string(&profile).unwrap();
    let back: SafetyProfile = serde_json::from_str(&text).unwrap();
    assert_eq!(back, profile);
    assert_eq!(
        back.rtl_alt_m.unwrap().to_bits(),
        45.37_f64.to_bits(),
        "the altitude survives bit for bit"
    );
    assert_eq!(
        back.rally[0].at.lat_deg.to_bits(),
        profile.rally[0].at.lat_deg.to_bits()
    );
}

/// D4. A QGC import has no site to choose for, so it leaves the prefill empty.
#[test]
fn new_plan_leaves_link_loss_unset() {
    let file = json!({
        "fileType": "Plan", "groundStation": "QGroundControl", "version": 1,
        "geoFence": { "circles": [], "polygons": [], "version": 2 },
        "rallyPoints": { "points": [], "version": 2 },
        "mission": { "firmwareType": 12, "globalPlanAltitudeMode": 1, "items": [
            { "type": "SimpleItem", "autoContinue": true, "command": 16, "doJumpId": 1, "frame": 3,
              "params": [0, 0, 0, null, 36.351, 127.381, 30.0] }
        ], "plannedHomePosition": [36.35, 127.38, 0], "vehicleType": 2, "version": 2 },
    });
    let read = qgc::import(&file, "imported".to_owned()).unwrap();
    assert_eq!(read.plan.safety.link_loss, None);
    assert_eq!(read.plan.safety, SafetyProfile::default());
}

/// D5, D6, D7.
#[test]
fn safety_values_out_of_range() {
    for (rtl_alt_m, refused) in [(1.9, true), (2.0, false), (3000.0, false), (3000.1, true)] {
        let found = on_field(
            &issues(&json!({ "rtl_alt_m": rtl_alt_m })),
            "safety.rtl_alt_m",
        );
        if refused {
            assert_eq!(found.len(), 1, "rtl_alt_m {rtl_alt_m}: {found:?}");
            assert_eq!(found[0].0, PlanIssueCode::ValueOutOfRange);
            assert_eq!(found[0].1["min"].as_f64(), Some(2.0));
            assert_eq!(found[0].1["max"].as_f64(), Some(3000.0));
        } else {
            assert!(found.is_empty(), "rtl_alt_m {rtl_alt_m}: {found:?}");
        }
    }
    for (timeout, refused) in [(4, true), (5, false), (120, false), (121, true)] {
        let found = on_field(
            &issues(&json!({ "link_loss": { "action": "rtl", "gcs_timeout_s": timeout } })),
            "safety.link_loss.gcs_timeout_s",
        );
        assert_eq!(
            found.len(),
            usize::from(refused),
            "timeout {timeout}: {found:?}"
        );
        if refused {
            assert_eq!(found[0].0, PlanIssueCode::ValueOutOfRange);
            assert_eq!(found[0].1["min"].as_f64(), Some(5.0));
            assert_eq!(found[0].1["max"].as_f64(), Some(120.0));
        }
    }
    for (percent, refused) in [(4, true), (5, false), (50, false), (51, true)] {
        let found = on_field(
            &issues(&json!({ "battery": { "min_percent": percent, "action": "land" } })),
            "safety.battery.min_percent",
        );
        assert_eq!(
            found.len(),
            usize::from(refused),
            "min_percent {percent}: {found:?}"
        );
        if refused {
            assert_eq!(found[0].0, PlanIssueCode::ValueOutOfRange);
            assert_eq!(found[0].1["min"].as_f64(), Some(5.0));
            assert_eq!(found[0].1["max"].as_f64(), Some(50.0));
        }
    }
}

/// D6a.
#[test]
fn prefill_never_holds_off_or_keep() {
    for action in ["off", "keep_vehicle"] {
        assert!(
            plan_with(&json!({ "link_loss": { "action": action, "gcs_timeout_s": 10 } })).is_err(),
            "a prefill of {action} is not a document"
        );
        assert!(plan_with(&json!({ "link_loss": { "action": action } })).is_err());
    }
    for action in ["rtl", "land", "continue"] {
        assert!(
            plan_with(&json!({ "link_loss": { "action": action, "gcs_timeout_s": 10 } })).is_ok()
        );
    }
}

/// D8, D9.
#[test]
fn rally_point_checked() {
    let found = issues(&json!({ "rally": [
        { "at": { "lat_deg": 36.35, "lon_deg": 127.38 }, "alt_m": 30.0 },
        { "at": { "lat_deg": 91.0, "lon_deg": 127.38 }, "alt_m": 30.0 },
    ] }));
    let position = on_field(&found, "safety.rally[1].at");
    assert_eq!(position.len(), 1, "{found:?}");
    assert_eq!(position[0].0, PlanIssueCode::InvalidPosition);
    assert!(on_field(&found, "safety.rally[0].at").is_empty());

    for (alt_m, refused) in [(0.0, true), (1.0, false), (3000.0, false), (3000.5, true)] {
        let found = issues(&json!({ "rally": [
            { "at": { "lat_deg": 36.35, "lon_deg": 127.38 }, "alt_m": alt_m },
        ] }));
        let altitude = on_field(&found, "safety.rally[0].alt_m");
        assert_eq!(
            altitude.len(),
            usize::from(refused),
            "alt_m {alt_m}: {found:?}"
        );
        if refused {
            assert_eq!(altitude[0].0, PlanIssueCode::ValueOutOfRange);
        }
    }
}

/// D10.
#[test]
fn too_many_rally_points() {
    let points = |count: usize| {
        (0..count)
            .map(|i| json!({ "at": { "lat_deg": 36.35 + 0.001 * i as f64, "lon_deg": 127.38 }, "alt_m": 30.0 }))
            .collect::<Vec<_>>()
    };
    let at_most = issues(&json!({ "rally": points(MAX_RALLY_POINTS) }));
    assert!(
        at_most
            .iter()
            .all(|issue| issue.code != PlanIssueCode::TooManyRallyPoints),
        "{at_most:?}"
    );
    let over = issues(&json!({ "rally": points(MAX_RALLY_POINTS + 1) }));
    let found: Vec<_> = over
        .iter()
        .filter(|issue| issue.code == PlanIssueCode::TooManyRallyPoints)
        .collect();
    assert_eq!(found.len(), 1, "{over:?}");
    assert_eq!(
        Value::Object(found[0].params.clone()),
        json!({ "count": MAX_RALLY_POINTS + 1, "max": MAX_RALLY_POINTS })
    );
    assert_eq!(
        found[0].severity,
        ops_mission::validate::IssueSeverity::Error
    );
}

/// U18.
#[test]
fn link_loss_shape_is_strict() {
    for body in [
        json!({ "action": "rtl", "gcs_timeout_s": 10, "x": 1 }),
        json!({ "action": "off", "gcs_timeout_s": 10 }),
        json!({ "action": "keep_vehicle", "x": 1 }),
        json!({ "action": "rtl" }),
        json!({ "action": "hover", "gcs_timeout_s": 10 }),
    ] {
        assert!(
            serde_json::from_value::<LinkLossChoice>(body.clone()).is_err(),
            "{body} is refused"
        );
    }
    assert_eq!(
        serde_json::from_value::<LinkLossChoice>(json!({ "action": "off" })).unwrap(),
        LinkLossChoice::Off {}
    );
    assert_eq!(
        serde_json::from_value::<LinkLossChoice>(json!({ "action": "keep_vehicle" })).unwrap(),
        LinkLossChoice::KeepVehicle {}
    );
    assert_eq!(
        serde_json::from_value::<LinkLossChoice>(
            json!({ "action": "continue", "gcs_timeout_s": 30 })
        )
        .unwrap(),
        LinkLossChoice::Continue { gcs_timeout_s: 30 }
    );
}
