//! G4-22 rows added after verification 1: the fence altitude cap (L4b, L4c), the bits
//! `keep_vehicle` records (P38) and whole-metre rally altitudes (D9a).

mod safety_support;

use ops_api::UnverifiedCause;
use ops_mission::plan::{AltitudeFrame, MissionItem, PlanAltitude};
use ops_mission::safety::{ReturnModel, Reuse, SafetyWarning};
use ops_mission::{Checks, MissionPlan, PlanIssue, validate};
use safety_support::*;
use serde_json::{Value, json};

fn fence_cap(model: &ReturnModel) -> Option<f64> {
    match model {
        ReturnModel::ArduPilot {
            fence_alt_max_m, ..
        } => *fence_alt_max_m,
        ReturnModel::Px4 { .. } => panic!("an ArduPilot model"),
    }
}

fn differs(text: &str) -> Result<(), UnverifiedCause> {
    Err(UnverifiedCause::Differs { name: name(text) })
}

/// L4b. With the fence off and no auto enable, the return is judged without the fence cap. A
/// fence turned on after that lowers the return below what was judged, so neither the read-back
/// nor the start check passes.
#[tokio::test]
async fn fence_enabled_after_push_is_not_verified() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("FENCE_AUTOENABLE", int(0), I8);
    let plan = rig
        .prepare(&with_rtl_alt(150.0), rtl(10))
        .await
        .expect("prepare passes");
    assert_eq!(fence_cap(&plan.effective.returns), None, "the fence is off");
    rig.push_plan(plan, &[]).await.expect("the push lands");
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));

    rig.lock().put("FENCE_ENABLE", int(1));
    assert_eq!(rig.verify(Reuse::Fresh).await, differs("FENCE_ENABLE"));
    rig.lock().put("FENCE_ENABLE", int(0));
    rig.lock().put("FENCE_AUTOENABLE", int(1));
    assert_eq!(rig.verify(Reuse::Fresh).await, differs("FENCE_AUTOENABLE"));

    // Turned on while the push runs: the read-back refuses.
    let rig = Rig::ardupilot().await;
    rig.lock().set("FENCE_AUTOENABLE", int(0), I8);
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.put("FENCE_ENABLE", int(1));
    });
    let Err(error) = rig.push(&with_rtl_alt(150.0), rtl(10)).await else {
        panic!("the read-back refuses")
    };
    assert_eq!(code(&error), "safety_not_verified", "{error:?}");
    assert_eq!(params(&error)["item"], json!("FENCE_ENABLE"));
    assert!(rig.record().await.is_none());
}

/// L4c. A fence that turns itself on at arming or takeoff, or one already on, caps the return at
/// `FENCE_ALT_MAX - FENCE_MARGIN`, as the firmware does.
#[tokio::test]
async fn fence_autoenable_applies_the_cap() {
    for (enable, autoenable) in [(0, 1), (0, 3), (1, 0)] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FENCE_ENABLE", int(enable));
        rig.lock().set("FENCE_AUTOENABLE", int(autoenable), I8);
        rig.lock().set("FENCE_MARGIN", real(5.0), REAL);
        let plan = rig
            .prepare(&with_rtl_alt(150.0), rtl(10))
            .await
            .expect("prepare passes");
        assert_eq!(
            fence_cap(&plan.effective.returns),
            Some(95.0),
            "FENCE_ENABLE {enable}, FENCE_AUTOENABLE {autoenable}"
        );
    }

    // A vehicle that does not list FENCE_AUTOENABLE (4.5) is judged by FENCE_ENABLE alone.
    let rig = Rig::ardupilot().await;
    let plan = rig
        .prepare(&with_rtl_alt(150.0), rtl(10))
        .await
        .expect("prepare passes");
    assert_eq!(fence_cap(&plan.effective.returns), None);
}

fn above_home(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Relative,
    }
}

fn ends_at_waypoint() -> Vec<MissionItem> {
    vec![
        MissionItem::Takeoff {
            alt: above_home(20.0),
        },
        MissionItem::Waypoint {
            at: Some(point(36.351, 127.381)),
            alt: above_home(30.0),
            hold_s: 0.0,
            accept_radius_m: 0.0,
        },
    ]
}

/// P38. `keep_vehicle` keeps the vehicle's `FS_OPTIONS` bit1 and bit4 as prepare judged them. A
/// write between prepare and the parameter stage that turns them on would make the vehicle
/// ignore a lost link at the mission end without the U12 warning, so the push refuses and the
/// operator prepares again.
#[tokio::test]
async fn recorded_bits_changed_before_param_stage_refused() {
    let rig = Rig::ardupilot().await;
    {
        let mut vehicle = rig.lock();
        vehicle.put("FS_GCS_ENABLE", int(1));
        vehicle.put("FS_GCS_TIMEOUT", real(10.0));
        vehicle.put("FS_OPTIONS", int(0));
    }
    let mission = ends_at_waypoint();
    let plan = rig
        .prepare_for(&empty(), keep(), Some(&mission), &[])
        .await
        .expect("prepare passes");
    assert!(
        !plan
            .warnings
            .iter()
            .any(|warning| matches!(warning, SafetyWarning::MissionEndIgnoresLinkLoss { .. })),
        "bit1 is off when prepare judges: {:?}",
        plan.warnings
    );

    rig.lock().put("FS_OPTIONS", int(0b1_0010));
    let Err(error) = rig.push_plan(plan, &[]).await else {
        panic!("the changed bits refuse the push")
    };
    assert_eq!(code(&error), "safety_not_verified", "{error:?}");
    assert_eq!(params(&error)["item"], json!("FS_OPTIONS"));
    assert!(rig.record().await.is_none(), "nothing is verified");
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::NeverPushed)
    );
}

fn plan_with(safety: &Value) -> MissionPlan {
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
    .expect("a v1 plan")
}

fn rally_issues(alt_m: f64) -> Vec<PlanIssue> {
    let plan = plan_with(&json!({ "rally": [
        { "at": { "lat_deg": 36.35, "lon_deg": 127.38 }, "alt_m": alt_m },
    ] }));
    let checks = Checks {
        launch: Some(point(36.35, 127.38)),
        ..Checks::default()
    };
    validate(&plan, &checks)
        .into_iter()
        .filter(|issue| {
            issue.params.get("field").and_then(Value::as_str) == Some("safety.rally[0].alt_m")
        })
        .collect()
}

/// D9a. ArduPilot stores a rally altitude in whole metres, so every plan takes whole metres only:
/// what the operator sees is what flies, and the read-back stays exact.
#[test]
fn rally_altitude_in_whole_metres() {
    for alt_m in [1.0, 30.0, 3000.0] {
        assert!(rally_issues(alt_m).is_empty(), "alt_m {alt_m}");
    }
    for alt_m in [30.5, 0.1, 2999.9] {
        let found = rally_issues(alt_m);
        assert_eq!(found.len(), 1, "alt_m {alt_m}: {found:?}");
        assert_eq!(
            serde_json::to_value(found[0].code).unwrap(),
            json!("rally_alt_not_whole"),
            "alt_m {alt_m}"
        );
        assert_eq!(found[0].params["value"], json!(alt_m));
    }
}
