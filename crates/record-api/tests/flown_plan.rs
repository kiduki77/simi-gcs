//! `flown_plan.json` keeps a mission item's "leave as is" floats through an export and an import.

use record_api::archive::{Firmware, FlownPlan, MissionItem};

#[test]
fn a_not_a_number_parameter_reads_back_as_not_a_number() {
    let plan = FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: 1,
        source: None,
        items: vec![MissionItem {
            seq: 1,
            frame: 6,
            command: 16,
            current: 0,
            autocontinue: 1,
            param1: 2.0,
            param2: 0.0,
            param3: 0.0,
            param4: f64::NAN,
            x: 375_000_000,
            y: 1_270_000_000,
            z: f64::NAN,
            mission_type: 0,
        }],
    };

    let text = serde_json::to_string(&plan).unwrap();
    let item: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(item["items"][0]["param4"].is_null(), "{text}");

    let read: FlownPlan = serde_json::from_str(&text).expect("the plan reads back");
    let item = &read.items[0];
    assert!(item.param4.is_nan() && item.z.is_nan(), "{item:?}");
    assert_eq!(item.param1, 2.0);
}
