//! #136. ArduCopter's MIS_RESTART is a judged premise of the safety push (G4-22 4.12): only 0, so
//! an entry into AUTO resumes the stopped mission, is pushed and recorded, and the start check
//! (spec C-8) refuses a vehicle whose value changed after the push. PX4 has no such name.

mod safety_support;

use std::collections::BTreeMap;

use ops_api::UnverifiedCause;
use ops_mission::plan::SafetyProfile;
use ops_mission::safety::{
    BUILTIN_SUGGESTION, Reuse, SafetyPreview, Suggested, SuggestedFrom, preview_safety,
};
use safety_support::*;
use serde_json::{Value, json};
use simi_http::ApiError;

const NAME: &str = "MIS_RESTART";

/// ArduCopter 4.5.7, 4.6.3 and 4.7.3 as each fresh vehicle reports itself.
fn copters() -> [(&'static str, Vehicle); 3] {
    let mut copter_45 = Vehicle::ardupilot();
    copter_45.version = Some(version(4, 5, 7));
    [
        ("copter-4.5", copter_45),
        ("copter-4.6", Vehicle::ardupilot()),
        ("copter-4.7", Vehicle::ardupilot_47()),
    ]
}

fn profile() -> SafetyProfile {
    with_rtl_alt(40.0)
}

async fn preview(rig: &Rig, profile: &SafetyProfile) -> Result<SafetyPreview, ApiError> {
    preview_safety(
        rig.vehicle.as_ref(),
        &rig.turns,
        sysid(S1),
        profile,
        Some(rtl(10)),
        Suggested {
            choice: BUILTIN_SUGGESTION,
            source: SuggestedFrom::Builtin,
        },
        None,
        &[],
    )
    .await
    .map_err(ApiError::from)
}

/// The record's `premises` by name.
fn premises(applied: &Value) -> BTreeMap<String, Value> {
    applied["premises"]
        .as_array()
        .unwrap_or_else(|| panic!("premises in {applied}"))
        .iter()
        .map(|entry| (entry["name"].as_str().unwrap().to_owned(), entry.clone()))
        .collect()
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("a number: {value}"))
}

/// R1.
#[tokio::test]
async fn mis_restart_one_refuses_push() {
    for (release, vehicle) in copters() {
        let rig = Rig::new(vehicle).await;
        rig.lock().put(NAME, int(1));

        let error = preview(&rig, &profile())
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: the preview refuses MIS_RESTART 1"));
        assert_eq!(code(&error), "safety_param_unsupported", "{release}");

        let error = rig
            .push(&profile(), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: the push refuses MIS_RESTART 1"));
        assert_eq!(code(&error), "safety_param_unsupported", "{release}");
        assert_eq!(error.status().as_u16(), 409, "{release}");
        assert_eq!(params(&error)["param"], json!(NAME), "{release}");
        assert_eq!(number(&params(&error)["value"]), 1.0, "{release}");
        assert!(rig.sent().is_empty(), "{release}: nothing written");
        assert!(rig.record().await.is_none(), "{release}: nothing recorded");
    }
}

/// R2. A board that lists no MIS_RESTART is refused, never skipped: skipping would push a vehicle
/// whose AUTO entry may restart the mission.
#[tokio::test]
async fn mis_restart_missing_refuses_push() {
    for (release, mut vehicle) in copters() {
        vehicle.params.remove(NAME);
        let rig = Rig::new(vehicle).await;

        let error = rig
            .push(&profile(), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: a missing MIS_RESTART refuses"));
        assert_eq!(code(&error), "safety_param_missing", "{release}");
        assert_eq!(error.status().as_u16(), 409, "{release}");
        assert_eq!(
            params(&error)["field"],
            json!("mission_restart"),
            "{release}"
        );
        assert_eq!(params(&error)["names"], json!([NAME]), "{release}");
        assert!(rig.sent().is_empty(), "{release}: nothing written");
        assert!(rig.record().await.is_none(), "{release}: nothing recorded");
    }
}

/// R3.
#[tokio::test]
async fn mis_restart_is_a_recorded_premise() {
    for (release, vehicle) in copters() {
        let rig = Rig::new(vehicle).await;
        let pushed = rig
            .push(&profile(), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: MIS_RESTART 0 pushes: {error:?}"));
        assert!(
            !rig.sent().iter().any(|name| name == NAME),
            "{release}: a premise is never written"
        );
        let applied = serde_json::to_value(pushed.applied()).unwrap();
        let premise = premises(&applied)
            .remove(NAME)
            .unwrap_or_else(|| panic!("{release}: MIS_RESTART in the premises of {applied}"));
        assert_eq!(number(&premise["value"]["value"]), 0.0, "{release}");

        let (_, _, _, stored) = rig.record().await.expect("recorded");
        let premise = premises(&stored)
            .remove(NAME)
            .unwrap_or_else(|| panic!("{release}: MIS_RESTART in the stored record {stored}"));
        assert_eq!(number(&premise["value"]["value"]), 0.0, "{release}");
    }
}

/// R4.
#[tokio::test]
async fn mis_restart_change_fails_the_start_check() {
    for (release, vehicle) in copters() {
        let rig = Rig::new(vehicle).await;
        rig.push(&profile(), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: pushes: {error:?}"));
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");

        rig.lock().put(NAME, int(1));
        assert_eq!(
            rig.verify(Reuse::Fresh).await,
            Err(UnverifiedCause::Differs { name: name(NAME) }),
            "{release}"
        );
        rig.lock().put(NAME, int(0));
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
    }
}

/// R5. Regression guard: PX4 has no MIS_RESTART, so the push neither reads nor records one, even
/// from a board that lists the name.
#[tokio::test]
async fn px4_reads_no_mis_restart() {
    let mut vehicle = Vehicle::px4();
    vehicle.set(NAME, int(1), I32);
    let rig = Rig::new(vehicle).await;
    let pushed = rig
        .push(&profile(), rtl(10))
        .await
        .unwrap_or_else(|error| panic!("PX4 pushes: {error:?}"));
    assert!(
        !rig.lock().reads.iter().any(|read| read == NAME),
        "MIS_RESTART is not read"
    );
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    assert!(!premises(&applied).contains_key(NAME), "{applied}");
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
}
