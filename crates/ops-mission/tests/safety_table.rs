//! G4-22 sections 2.2 to 2.4: the firmware tables, the always-on RC rows and the link-loss choice
//! table, as the vehicle sees them after a push, or as the refusal before any write.

mod safety_support;

use std::collections::{BTreeMap, BTreeSet};

use ops_mission::plan::{ReserveAction, SafetyProfile};
use ops_mission::safety::{
    BUILTIN_SUGGESTION, CurrentLinkLoss, LinkLossChoice, ReadSet, SafetyField, SafetyWarning,
    Suggested, SuggestedFrom, Wanted, decode_link_loss, params, preview_safety,
};
use safety_support::*;
use serde_json::{Value, json};
use simi_http::ApiError;
use simi_mavlink::{Firmware, ParamValue};

async fn pushed(rig: &Rig, profile: &SafetyProfile, choice: LinkLossChoice) {
    if let Err(error) = rig.push(profile, choice).await {
        panic!("the push lands: {error:?}");
    }
}

/// A refusal before any write: nothing was sent.
async fn refused(rig: &Rig, profile: &SafetyProfile, choice: LinkLossChoice) -> ApiError {
    let Err(error) = rig.prepare(profile, choice).await else {
        panic!("prepare refuses")
    };
    assert!(
        rig.sent().is_empty(),
        "nothing was written: {:?}",
        rig.sent()
    );
    error
}

fn assert_refusal(error: &ApiError, status: u16, code_: &str, expected: &Value) {
    assert_eq!(code(error), code_, "{error:?}");
    assert_eq!(error.status().as_u16(), status, "{error:?}");
    let got = params(error);
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&got[key], value, "params.{key} of {error:?}");
    }
}

fn bits(value: ParamValue) -> i64 {
    match value {
        ParamValue::Int(bits) => bits,
        ParamValue::Real(value) => panic!("a bitmask read as real {value}"),
    }
}

/// T1.
#[tokio::test]
async fn ardupilot_rtl_alt_in_cm() {
    let rig = Rig::ardupilot().await;
    pushed(&rig, &with_rtl_alt(45.37), rtl(10)).await;
    assert!(
        same(rig.held("RTL_ALT"), int(4537)),
        "{:?}",
        rig.held("RTL_ALT")
    );
    assert!(rig.sent().contains(&"RTL_ALT".to_owned()));
}

/// T2.
#[tokio::test]
async fn ardupilot_rtl_alt_m_in_metres() {
    let rig = Rig::ardupilot_47().await;
    pushed(&rig, &with_rtl_alt(45.37), rtl(10)).await;
    assert!(
        same(rig.held("RTL_ALT_M"), real(45.37)),
        "{:?}",
        rig.held("RTL_ALT_M")
    );
}

/// T3.
#[tokio::test]
async fn rtl_alt_both_names_refused() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("RTL_ALT_M", real(15.0), REAL);
    let error = refused(&rig, &with_rtl_alt(40.0), rtl(10)).await;
    assert_eq!(code(&error), "safety_param_ambiguous");
    assert_eq!(error.status().as_u16(), 409);
    let names: BTreeSet<String> = serde_json::from_value(params(&error)["names"].clone()).unwrap();
    assert_eq!(
        names,
        BTreeSet::from(["RTL_ALT".to_owned(), "RTL_ALT_M".to_owned()])
    );
}

/// T4.
#[tokio::test]
async fn missing_param_refuses_before_any_write() {
    let rig = Rig::ardupilot().await;
    rig.lock().params.remove("RTL_ALT");
    let error = refused(&rig, &with_rtl_alt(40.0), rtl(10)).await;
    assert_refusal(
        &error,
        409,
        "safety_param_missing",
        &json!({ "field": "rtl_alt", "names": ["RTL_ALT_M", "RTL_ALT"] }),
    );
    assert_eq!(rig.lock().write_calls, 0, "the write port was never called");
}

/// T7, K7.
#[tokio::test]
async fn bitmask_write_keeps_other_bits() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_OPTIONS", int(0b11_0001));
    pushed(&rig, &empty(), rtl(10)).await;
    assert_eq!(
        bits(rig.held("FS_OPTIONS")),
        0b10_0100,
        "bit0 and bit4 off, bit2 on, bit3 and bit5 kept"
    );

    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_OPTIONS", int(0b10_1000));
    pushed(&rig, &empty(), rtl(10)).await;
    assert_eq!(
        bits(rig.held("FS_OPTIONS")),
        0b10_1100,
        "bit3 (landing) and bit5 (gripper) stay"
    );

    let rig = Rig::px4().await;
    rig.lock().put("COM_DLL_EXCEPT", int(0b1_1101));
    rig.lock().put("COM_RCL_EXCEPT", int(0b10_0001));
    pushed(&rig, &empty(), rtl(10)).await;
    assert_eq!(
        bits(rig.held("COM_DLL_EXCEPT")),
        0b1_1000,
        "bit3 and bit4 stay"
    );
    assert_eq!(
        bits(rig.held("COM_RCL_EXCEPT")),
        0b10_0110,
        "only bit5 is outside the mask"
    );
}

/// T8.
#[tokio::test]
async fn bitmask_already_set_not_written() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_OPTIONS", int(0b0_0100));
    pushed(&rig, &empty(), rtl(10)).await;
    assert!(
        !rig.sent().contains(&"FS_OPTIONS".to_owned()),
        "{:?}",
        rig.sent()
    );

    let rig = Rig::px4().await;
    rig.lock().put("COM_RCL_EXCEPT", int(0b0_0110));
    rig.lock().put("COM_DLL_EXCEPT", int(0b1_1000));
    pushed(&rig, &empty(), rtl(10)).await;
    let sent = rig.sent();
    assert!(!sent.contains(&"COM_RCL_EXCEPT".to_owned()), "{sent:?}");
    assert!(!sent.contains(&"COM_DLL_EXCEPT".to_owned()), "{sent:?}");
}

/// T9.
#[tokio::test]
async fn ardupilot_battery_reserve_in_mah() {
    let rig = Rig::ardupilot().await;
    pushed(&rig, &with_battery(25, ReserveAction::Rtl), rtl(10)).await;
    assert!(
        same(rig.held("BATT_LOW_MAH"), real(1300.0)),
        "{:?}",
        rig.held("BATT_LOW_MAH")
    );
    assert!(same(rig.held("BATT_FS_LOW_ACT"), int(2)));

    let rig = Rig::ardupilot().await;
    pushed(&rig, &with_battery(25, ReserveAction::Land), rtl(10)).await;
    assert!(same(rig.held("BATT_FS_LOW_ACT"), int(1)));
}

/// T10.
#[tokio::test]
async fn battery_capacity_unknown_refuses() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("BATT_CAPACITY", int(0));
    let error = refused(&rig, &with_battery(25, ReserveAction::Rtl), rtl(10)).await;
    assert_refusal(&error, 409, "battery_capacity_unknown", &json!({}));
}

/// T11.
#[tokio::test]
async fn battery_monitor_without_current_refused() {
    for monitor in [0, 3] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("BATT_MONITOR", int(monitor));
        let error = refused(&rig, &with_battery(25, ReserveAction::Rtl), rtl(10)).await;
        assert_refusal(
            &error,
            409,
            "battery_monitor_unsuitable",
            &json!({ "monitor": monitor }),
        );
    }
    // Without a battery reserve the monitor is not a premise.
    let rig = Rig::ardupilot().await;
    rig.lock().put("BATT_MONITOR", int(0));
    pushed(&rig, &empty(), rtl(10)).await;
}

/// T12.
#[tokio::test]
async fn battery_low_must_exceed_critical() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("BATT_CRT_MAH", real(1300.0));
    let error = refused(&rig, &with_battery(25, ReserveAction::Rtl), rtl(10)).await;
    assert_eq!(code(&error), "battery_reserve_order");
    assert_eq!(params(&error)["low"].as_f64(), Some(1300.0));
    assert_eq!(params(&error)["critical"].as_f64(), Some(1300.0));

    let rig = Rig::ardupilot().await;
    rig.lock().put("BATT_CRT_MAH", real(1299.0));
    pushed(&rig, &with_battery(25, ReserveAction::Rtl), rtl(10)).await;
}

/// T13, T14.
#[tokio::test]
async fn px4_battery_reserve_is_critical_threshold() {
    let rig = Rig::px4().await;
    pushed(&rig, &with_battery(10, ReserveAction::Land), rtl(10)).await;
    assert!(
        same(rig.held("BAT_CRIT_THR"), real(0.10)),
        "{:?}",
        rig.held("BAT_CRIT_THR")
    );
    assert!(same(rig.held("COM_LOW_BAT_ACT"), int(2)));
    assert!(
        same(rig.held("BAT_LOW_THR"), real(0.15)),
        "BAT_LOW_THR is only read"
    );

    let rig = Rig::px4().await;
    pushed(&rig, &with_battery(10, ReserveAction::Rtl), rtl(10)).await;
    assert!(same(rig.held("COM_LOW_BAT_ACT"), int(5)));

    // T14: the reserve must sit strictly between emergency (0.05) and low (0.15).
    for percent in [5, 15, 20] {
        let rig = Rig::px4().await;
        let error = refused(&rig, &with_battery(percent, ReserveAction::Land), rtl(10)).await;
        assert_eq!(
            code(&error),
            "battery_reserve_order",
            "min_percent {percent}"
        );
        let got = params(&error);
        assert!((got["low"].as_f64().unwrap() - 0.15).abs() < 1e-6, "{got}");
        assert!(
            (got["critical"].as_f64().unwrap() - f64::from(percent) / 100.0).abs() < 1e-6,
            "{got}"
        );
        assert!(
            (got["emergency"].as_f64().unwrap() - 0.05).abs() < 1e-6,
            "{got}"
        );
    }
    let rig = Rig::px4().await;
    rig.lock().put("BAT_LOW_THR", real(0.30));
    pushed(&rig, &with_battery(20, ReserveAction::Land), rtl(10)).await;
    assert!(same(rig.held("BAT_CRIT_THR"), real(0.20)));
}

/// T14a.
#[tokio::test]
async fn px4_min_percent_fifty_always_refused() {
    let rig = Rig::px4().await;
    rig.lock().put("BAT_LOW_THR", real(0.5));
    let error = refused(&rig, &with_battery(50, ReserveAction::Rtl), rtl(10)).await;
    assert_eq!(code(&error), "battery_reserve_order");
    assert!((params(&error)["low"].as_f64().unwrap() - 0.5).abs() < 1e-6);

    let rig = Rig::ardupilot().await;
    pushed(&rig, &with_battery(50, ReserveAction::Rtl), rtl(10)).await;
    assert!(same(rig.held("BATT_LOW_MAH"), real(2600.0)));
}

/// T15.
#[tokio::test]
async fn px4_unverified_release_refused() {
    for release in [version(1, 16, 2), version(1, 17, 0)] {
        let rig = Rig::px4().await;
        rig.lock().version = Some(release);
        let error = refused(&rig, &empty(), rtl(10)).await;
        assert_eq!(code(&error), "safety_firmware_unsupported");
        assert_eq!(error.status().as_u16(), 409);
        let got = params(&error);
        assert_eq!(got["firmware"], json!("px4"), "{got}");
        assert_eq!(
            got["version"],
            json!(format!(
                "{}.{}.{}",
                release.major, release.minor, release.patch
            )),
            "{got}"
        );
    }
}

/// T16, R19.
#[tokio::test]
async fn push_refused_without_firmware_version() {
    for rig in [Rig::ardupilot().await, Rig::px4().await] {
        rig.lock().version = None;
        let error = refused(&rig, &with_rtl_alt(40.0), rtl(10)).await;
        assert_eq!(code(&error), "firmware_version_unknown");
        assert_eq!(error.status().as_u16(), 503);
        assert!(
            rig.lock().reads.is_empty(),
            "only the identity was asked: {:?}",
            rig.lock().reads
        );
        assert!(rig.record().await.is_none(), "no record without a version");
    }
}

/// T16: ArduPilot's names follow the list, whatever the release says.
#[tokio::test]
async fn ardupilot_table_follows_param_presence() {
    let rig = Rig::ardupilot().await;
    rig.lock().version = Some(version(4, 7, 3));
    pushed(&rig, &with_rtl_alt(45.37), rtl(10)).await;
    assert!(
        same(rig.held("RTL_ALT"), int(4537)),
        "4.7 with the old name writes cm"
    );

    let rig = Rig::ardupilot_47().await;
    rig.lock().version = Some(version(4, 6, 3));
    pushed(&rig, &with_rtl_alt(45.37), rtl(10)).await;
    assert!(
        same(rig.held("RTL_ALT_M"), real(45.37)),
        "4.6 with the new name writes metres"
    );
}

/// T17. The preview shows the value encoded with the type the vehicle reports.
#[tokio::test]
async fn writes_use_vehicle_param_type() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("RTL_ALT", real(1500.0), REAL);
    let preview = preview_safety(
        rig.vehicle.as_ref(),
        &rig.turns,
        sysid(S1),
        &with_rtl_alt(45.37),
        Some(rtl(10)),
        Suggested {
            choice: BUILTIN_SUGGESTION,
            source: SuggestedFrom::Builtin,
        },
        None,
        &[],
    )
    .await
    .unwrap();
    let write = preview
        .writes
        .iter()
        .find(|write| write.name == "RTL_ALT")
        .expect("RTL_ALT is written");
    assert_eq!(write.wanted.exact, format!("f{:08x}", 4537.0_f32.to_bits()));
    assert_eq!(
        write.current.exact,
        format!("f{:08x}", 1500.0_f32.to_bits())
    );

    pushed(&rig, &with_rtl_alt(45.37), rtl(10)).await;
    assert!(
        same(rig.held("RTL_ALT"), real(4537.0)),
        "{:?}",
        rig.held("RTL_ALT")
    );
}

/// T18.
#[tokio::test]
async fn unrepresentable_value_refused_before_any_write() {
    let rig = Rig::ardupilot().await;
    // round(0.5 * 33_554_434) = 2^24 + 1, which float32 cannot hold.
    rig.lock().put("BATT_CAPACITY", int(33_554_434));
    let error = refused(&rig, &with_battery(50, ReserveAction::Rtl), rtl(10)).await;
    assert_refusal(
        &error,
        422,
        "param_value_invalid",
        &json!({ "name": "BATT_LOW_MAH", "reason": "not_representable" }),
    );
    assert_eq!(rig.lock().write_calls, 0);
}

/// T21.
#[tokio::test]
async fn gcs_sysid_must_be_ours() {
    for choice in [rtl(10), land(10), continues(10)] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("SYSID_MYGCS", int(254));
        let error = refused(&rig, &empty(), choice).await;
        assert_refusal(
            &error,
            409,
            "gcs_sysid_mismatch",
            &json!({ "vehicle_gcs_sysid": 254, "ours": 255 }),
        );
    }
    let rig = Rig::ardupilot_47().await;
    rig.lock().put("MAV_GCS_SYSID", int(1));
    rig.lock().put("MAV_GCS_SYSID_HI", int(10));
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_eq!(code(&error), "gcs_sysid_mismatch");

    let rig = Rig::ardupilot_47().await;
    rig.lock().put("MAV_GCS_SYSID", int(250));
    rig.lock().put("MAV_GCS_SYSID_HI", int(255));
    pushed(&rig, &empty(), rtl(10)).await;
}

/// T22.
#[tokio::test]
async fn rtl_alt_type_outside_allowlist_refused() {
    for value in [1, 7] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("RTL_ALT_TYPE", int(value));
        let error = refused(&rig, &empty(), rtl(10)).await;
        assert_refusal(
            &error,
            409,
            "rtl_alt_type_unsupported",
            &json!({ "value": value }),
        );
    }
}

/// T23.
#[tokio::test]
async fn gcs_sysid_both_names_refused() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("MAV_GCS_SYSID", int(255), I16);
    rig.lock().set("MAV_GCS_SYSID_HI", int(255), I16);
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_eq!(code(&error), "safety_param_ambiguous");
    let names: BTreeSet<String> = serde_json::from_value(params(&error)["names"].clone()).unwrap();
    assert!(
        names.contains("SYSID_MYGCS") && names.contains("MAV_GCS_SYSID"),
        "{names:?}"
    );
}

/// T24.
#[tokio::test]
async fn gcs_sysid_missing_refused() {
    let rig = Rig::ardupilot().await;
    rig.lock().params.remove("SYSID_MYGCS");
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_refusal(
        &error,
        409,
        "safety_param_missing",
        &json!({ "field": "gcs_sysid", "names": ["MAV_GCS_SYSID", "SYSID_MYGCS"] }),
    );

    let rig = Rig::ardupilot_47().await;
    rig.lock().params.remove("MAV_GCS_SYSID_HI");
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_eq!(code(&error), "safety_param_missing");
    assert_eq!(params(&error)["field"], json!("gcs_sysid"));
}

/// T25.
#[tokio::test]
async fn px4_rtl_type_outside_allowlist_refused() {
    // A21 (decision V3-B2): 5 lands where the vehicle is when no rally point is found.
    for value in [2, 4, 5, 9] {
        let rig = Rig::px4().await;
        rig.lock().put("RTL_TYPE", int(value));
        let error = refused(&rig, &empty(), rtl(10)).await;
        assert_refusal(
            &error,
            409,
            "rtl_type_unsupported",
            &json!({ "value": value }),
        );
    }
    for value in [0, 1, 3] {
        let rig = Rig::px4().await;
        rig.lock().put("RTL_TYPE", int(value));
        pushed(&rig, &empty(), rtl(10)).await;
    }
}

/// T26.
#[tokio::test]
async fn px4_battery_source_disabled_refused() {
    let rig = Rig::px4().await;
    rig.lock().put("BAT1_SOURCE", int(-1));
    let error = refused(&rig, &with_battery(10, ReserveAction::Rtl), rtl(10)).await;
    assert_refusal(
        &error,
        409,
        "battery_monitor_unsuitable",
        &json!({ "monitor": -1 }),
    );

    let rig = Rig::px4().await;
    rig.lock().put("BAT1_SOURCE", int(2));
    pushed(&rig, &with_battery(10, ReserveAction::Rtl), rtl(10)).await;
}

/// T27.
#[tokio::test]
async fn rtl_alt_final_name_follows_presence() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("RTL_ALT_FINAL_M", real(0.0), REAL);
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_eq!(code(&error), "safety_param_ambiguous");

    let rig = Rig::ardupilot().await;
    rig.lock().params.remove("RTL_ALT_FINAL");
    let error = refused(&rig, &empty(), rtl(10)).await;
    assert_refusal(
        &error,
        409,
        "safety_param_missing",
        &json!({ "field": "rtl_alt_final", "names": ["RTL_ALT_FINAL_M", "RTL_ALT_FINAL"] }),
    );

    let rig = Rig::ardupilot_47().await;
    let pushed_ = rig.push(&empty(), rtl(10)).await.unwrap();
    let premises: Vec<&str> = pushed_
        .applied()
        .premises
        .iter()
        .map(|premise| premise.name.as_str())
        .collect();
    assert!(premises.contains(&"RTL_ALT_FINAL_M"), "{premises:?}");
    assert!(
        !rig.sent().contains(&"RTL_ALT_FINAL_M".to_owned()),
        "only read"
    );
}

/// K1.
#[tokio::test]
async fn rc_failsafe_always_enforced() {
    for choice in [rtl(10), land(10), continues(10), off(), keep()] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FS_OPTIONS", int(0b0_0001));
        pushed(&rig, &empty(), choice).await;
        assert!(same(rig.held("FS_THR_ENABLE"), int(1)), "{choice:?}");
        let options = bits(rig.held("FS_OPTIONS"));
        assert_eq!(options & 0b001, 0, "{choice:?}: bit0 off");
        assert_eq!(options & 0b100, 0b100, "{choice:?}: bit2 on");

        let rig = Rig::px4().await;
        rig.lock().put("NAV_RCL_ACT", int(0));
        rig.lock().put("COM_RCL_EXCEPT", int(0b1_1001));
        pushed(&rig, &empty(), choice).await;
        assert!(same(rig.held("NAV_RCL_ACT"), int(2)), "{choice:?}");
        assert_eq!(
            bits(rig.held("COM_RCL_EXCEPT")) & 0b1_1111,
            0b0_0110,
            "{choice:?}"
        );
    }
}

/// K2.
#[tokio::test]
async fn rc_input_mode_without_rc_refused() {
    for value in [1, 4] {
        let rig = Rig::px4().await;
        rig.lock().put("COM_RC_IN_MODE", int(value));
        let error = refused(&rig, &empty(), off()).await;
        assert_refusal(
            &error,
            409,
            "rc_failsafe_unavailable",
            &json!({ "param": "COM_RC_IN_MODE", "value": value }),
        );
    }
    for value in [0, 2, 3, 5, 6, 7, 8] {
        let rig = Rig::px4().await;
        rig.lock().put("COM_RC_IN_MODE", int(value));
        pushed(&rig, &empty(), rtl(10)).await;
    }
}

/// K3.
#[tokio::test]
async fn rc_receiver_ignored_refused() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("RC_OPTIONS", int(0b101));
    let error = refused(&rig, &empty(), keep()).await;
    assert_refusal(
        &error,
        409,
        "rc_failsafe_unavailable",
        &json!({ "param": "RC_OPTIONS", "value": 5 }),
    );
}

/// K4.
#[tokio::test]
async fn rc_failsafe_flag_ignored_warns() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("RC_OPTIONS", int(0b100));
    let plan = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert!(
        plan.warnings
            .contains(&SafetyWarning::RcReceiverFailsafeFlagIgnored),
        "{:?}",
        plan.warnings
    );
    let pushed_ = rig.push_plan(plan, &[]).await.unwrap();
    assert!(
        pushed_
            .applied()
            .warnings
            .contains(&SafetyWarning::RcReceiverFailsafeFlagIgnored)
    );
}

/// K5. Each name is one row; the rows serving one name own disjoint bits.
#[tokio::test]
async fn no_two_fields_own_one_bit() {
    let profile = SafetyProfile {
        rtl_alt_m: Some(40.0),
        ..with_battery(10, ReserveAction::Rtl)
    };
    for vehicle in [
        Vehicle::ardupilot(),
        Vehicle::ardupilot_47(),
        Vehicle::px4(),
    ] {
        let rig = Rig::new(vehicle).await;
        let index = {
            use ops_mission::safety::SafetyVehicle;
            rig.vehicle.param_index(sysid(S1)).unwrap()
        };
        let read = ReadSet(
            rig.lock()
                .params
                .iter()
                .map(|(n, (value, _))| (name(n), *value))
                .collect(),
        );
        for choice in [rtl(10), land(10), continues(10), off(), keep()] {
            let rows = params::rows(&index, &read, &profile, choice).unwrap();
            let mut seen = BTreeMap::new();
            for row in &rows {
                assert!(
                    seen.insert(row.name.as_str().to_owned(), row.fields.clone())
                        .is_none(),
                    "{} appears twice for {choice:?}",
                    row.name.as_str()
                );
            }
            let options = ["FS_OPTIONS", "COM_RCL_EXCEPT", "COM_DLL_EXCEPT"];
            for row in rows
                .iter()
                .filter(|row| options.contains(&row.name.as_str()))
            {
                assert!(matches!(row.wanted, Wanted::Bits { .. }), "{row:?}");
            }
            if let Some(row) = rows.iter().find(|row| row.name.as_str() == "FS_OPTIONS") {
                let Wanted::Bits { mask, set } = row.wanted else {
                    unreachable!()
                };
                let active = matches!(
                    choice,
                    LinkLossChoice::Rtl { .. }
                        | LinkLossChoice::Land { .. }
                        | LinkLossChoice::Continue { .. }
                );
                assert_eq!(mask, if active { 0b1_0111 } else { 0b0_0101 }, "{choice:?}");
                assert_eq!(set & !mask, 0, "set stays inside the mask");
                assert!(row.fields.contains(&SafetyField::RcLoss));
                assert_eq!(
                    row.fields.contains(&SafetyField::GcsLinkLoss),
                    active,
                    "{choice:?}"
                );
            }
        }
    }
}

/// K8, K9, K11. The active choices own and clear bit4, so a BRAKE pause and the pilot modes act
/// on a lost GCS link on every release; off and keep_vehicle leave it.
#[tokio::test]
async fn pause_in_brake_follows_link_loss_choice() {
    for build in [Vehicle::ardupilot as fn() -> Vehicle, Vehicle::ardupilot_47] {
        for choice in [rtl(10), land(10), continues(10)] {
            let rig = Rig::new(build()).await;
            rig.lock().put("FS_OPTIONS", int(0b1_0000));
            pushed(&rig, &empty(), choice).await;
            assert_eq!(
                bits(rig.held("FS_OPTIONS")) & 0b1_0000,
                0,
                "{choice:?}: bit4 cleared"
            );
        }
        for choice in [off(), keep()] {
            let rig = Rig::new(build()).await;
            rig.lock().put("FS_OPTIONS", int(0b1_0000));
            pushed(&rig, &empty(), choice).await;
            assert_eq!(
                bits(rig.held("FS_OPTIONS")) & 0b1_0000,
                0b1_0000,
                "{choice:?}: bit4 kept"
            );
        }
    }
}

/// D12.
#[tokio::test]
async fn empty_profile_still_enforces_rc_and_link_loss() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_OPTIONS", int(0b1_0001));
    pushed(&rig, &empty(), rtl(10)).await;
    let allowed = BTreeSet::from([
        "FS_THR_ENABLE",
        "FS_OPTIONS",
        "FS_GCS_ENABLE",
        "FS_GCS_TIMEOUT",
    ]);
    let sent = rig.sent();
    assert!(names(&sent).is_subset(&allowed), "{sent:?}");
    assert!(names(&sent).contains("FS_THR_ENABLE") && names(&sent).contains("FS_GCS_ENABLE"));
    assert!(rig.lock().rally_uploads.is_empty());
    assert!(rig.lock().fence_uploads.is_empty());

    let rig = Rig::px4().await;
    rig.lock().put("COM_RCL_EXCEPT", int(0b1));
    pushed(&rig, &empty(), rtl(10)).await;
    let allowed = BTreeSet::from([
        "NAV_RCL_ACT",
        "COM_RCL_EXCEPT",
        "NAV_DLL_ACT",
        "COM_DL_LOSS_T",
        "COM_DLL_EXCEPT",
    ]);
    let sent = rig.sent();
    assert!(names(&sent).is_subset(&allowed), "{sent:?}");
    assert!(names(&sent).contains("NAV_DLL_ACT"));
}

/// U2, U3, U4, U5.
#[tokio::test]
async fn link_loss_choice_table() {
    // (choice, FS_GCS_ENABLE, FS_GCS_TIMEOUT, FS_OPTIONS after from 0b11011)
    let ardupilot = [
        (rtl(10), 1, Some(10.0), 0b0_1100),
        (land(20), 5, Some(20.0), 0b0_1100),
        (continues(30), 1, Some(30.0), 0b0_1110),
        (off(), 0, None, 0b1_1110),
    ];
    for (choice, enable, timeout, options) in ardupilot {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FS_OPTIONS", int(0b1_1011));
        rig.lock().put("FS_GCS_ENABLE", int(3));
        rig.lock().put("FS_GCS_TIMEOUT", real(7.0));
        pushed(&rig, &empty(), choice).await;
        assert!(same(rig.held("FS_GCS_ENABLE"), int(enable)), "{choice:?}");
        let expected_timeout = timeout.unwrap_or(7.0);
        assert!(
            same(rig.held("FS_GCS_TIMEOUT"), real(expected_timeout)),
            "{choice:?}"
        );
        assert_eq!(bits(rig.held("FS_OPTIONS")), options, "{choice:?}");
        if timeout.is_none() {
            assert!(
                !rig.sent().contains(&"FS_GCS_TIMEOUT".to_owned()),
                "off leaves the timeout"
            );
        }
    }
    // (choice, NAV_DLL_ACT, COM_DL_LOSS_T, COM_DLL_EXCEPT after from 0b11111)
    let px4 = [
        (rtl(10), 2, Some(10), 0b1_1000),
        (land(20), 3, Some(20), 0b1_1000),
        (continues(30), 2, Some(30), 0b1_1001),
        (off(), 0, None, 0b1_1111),
    ];
    for (choice, action, timeout, except) in px4 {
        let rig = Rig::px4().await;
        rig.lock().put("COM_DLL_EXCEPT", int(0b1_1111));
        rig.lock().put("NAV_DLL_ACT", int(1));
        rig.lock().put("COM_DL_LOSS_T", int(7));
        pushed(&rig, &empty(), choice).await;
        assert!(same(rig.held("NAV_DLL_ACT"), int(action)), "{choice:?}");
        assert!(
            same(rig.held("COM_DL_LOSS_T"), int(timeout.unwrap_or(7))),
            "{choice:?}"
        );
        assert_eq!(bits(rig.held("COM_DLL_EXCEPT")), except, "{choice:?}");
    }
}

fn read_set(values: &[(&str, ParamValue)]) -> ReadSet {
    ReadSet(values.iter().map(|(n, v)| (name(n), *v)).collect())
}

fn ardupilot_values(enable: i64, timeout: f32, options: i64) -> ReadSet {
    read_set(&[
        ("FS_GCS_ENABLE", int(enable)),
        ("FS_GCS_TIMEOUT", real(timeout)),
        ("FS_OPTIONS", int(options)),
    ])
}

fn px4_values(action: i64, timeout: i64, except: i64) -> ReadSet {
    read_set(&[
        ("NAV_DLL_ACT", int(action)),
        ("COM_DL_LOSS_T", int(timeout)),
        ("COM_DLL_EXCEPT", int(except)),
    ])
}

fn specific(current: &CurrentLinkLoss) -> bool {
    matches!(current, CurrentLinkLoss::VehicleSpecific { .. })
}

/// U14.
#[test]
fn current_link_loss_decode_is_total() {
    let ap = |e, t, o| decode_link_loss(Firmware::ArduPilot, &ardupilot_values(e, t, o));
    assert_eq!(ap(1, 10.0, 0), CurrentLinkLoss::Choice(rtl(10)));
    assert_eq!(ap(5, 20.0, 0), CurrentLinkLoss::Choice(land(20)));
    assert_eq!(ap(1, 30.0, 0b10), CurrentLinkLoss::Choice(continues(30)));
    assert_eq!(
        ap(1, 10.0, 0b1000),
        CurrentLinkLoss::Choice(rtl(10)),
        "bit3 is not the GCS's"
    );
    for options in [0, 0b10, 0b1_0000, 0b1_0010] {
        assert_eq!(
            ap(0, 3.0, options),
            CurrentLinkLoss::Choice(off()),
            "off whatever the rest"
        );
    }
    for (enable, timeout, options) in [
        (2, 10.0, 0),
        (3, 10.0, 0),
        (4, 10.0, 0),
        (6, 10.0, 0),
        (7, 10.0, 0),
        (5, 10.0, 0b10),
        (1, 10.0, 0b1_0000),
        (1, 10.0, 0b1_0010),
        (1, 4.0, 0),
        (1, 121.0, 0),
        (1, 10.5, 0),
    ] {
        let current = ap(enable, timeout, options);
        assert!(
            specific(&current),
            "({enable}, {timeout}, {options:#b}) -> {current:?}"
        );
    }

    let px = |a, t, e| decode_link_loss(Firmware::Px4, &px4_values(a, t, e));
    assert_eq!(px(2, 10, 0), CurrentLinkLoss::Choice(rtl(10)));
    assert_eq!(px(3, 20, 0), CurrentLinkLoss::Choice(land(20)));
    assert_eq!(px(2, 30, 0b001), CurrentLinkLoss::Choice(continues(30)));
    assert_eq!(
        px(2, 10, 0b1_1000),
        CurrentLinkLoss::Choice(rtl(10)),
        "bit3 and bit4 are not the choice's"
    );
    assert_eq!(px(0, 300, 0b111), CurrentLinkLoss::Choice(off()));
    for (action, timeout, except) in [
        (1, 10, 0),
        (5, 10, 0),
        (6, 10, 0),
        (3, 10, 0b001),
        (2, 10, 0b010),
        (2, 10, 0b100),
        (2, 10, 0b011),
        (2, 121, 0),
        (2, 300, 0),
    ] {
        let current = px(action, timeout, except);
        assert!(
            specific(&current),
            "({action}, {timeout}, {except:#b}) -> {current:?}"
        );
    }
}
