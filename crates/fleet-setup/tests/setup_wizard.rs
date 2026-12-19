//! The guided setup wizard and airframe baselines over HTTP (spec FLT-34, FLT-35): every apply
//! passes `ArmedGuard` at its appendix B site before each row, writes only the previewed plan,
//! stops at the first failure with a revertible batch, and is audited with the vehicle.

mod setup_support;

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use ops_api::{FixType, SensorState};
use serde_json::{Map, Value, json};
use setup_support::*;
use simi_mavlink::{Firmware, ParamType, ParamValue};

fn digest(preview: &Value) -> Value {
    let digest = preview["plan"]["plan_digest"].clone();
    assert!(digest.is_string(), "{preview}");
    digest
}

fn assert_refused(status: StatusCode, body: &Value, want: StatusCode, code: &str) {
    assert_eq!(status, want, "{body}");
    assert_eq!(body["code"], code, "{body}");
}

/// Every row-0 refusal left a `stopped` audit row naming the vehicle, and its batch is kept: a
/// revert of it answers with nothing to write.
async fn assert_refusals_kept(gcs: &Server, kind: &'static str, count: usize) {
    let audits = gcs.audits(kind).await;
    assert_eq!(audits.len(), count, "{audits:?}");
    for audit in &audits {
        assert_eq!(audit["sysid"], S1, "{audit}");
        assert_eq!(audit["outcome"], "stopped", "{audit}");
        let rows = audit["rows"].as_array().unwrap();
        assert_eq!(rows[0]["outcome"], "failed", "{audit}");
        assert_eq!(rows[0]["error"], "vehicle_armed", "{audit}");
        assert!(
            rows[1..]
                .iter()
                .all(|row| row["outcome"] == "not_attempted"),
            "{audit}"
        );
        let (status, reverted) = gcs.revert(&audit["batch_id"]).await;
        assert_eq!(status, StatusCode::OK, "{reverted}");
        assert_eq!(
            reverted["rows"],
            json!([]),
            "nothing was touched: {reverted}"
        );
    }
}

#[tokio::test]
async fn b_site_setup_wizard_apply() {
    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    assert_eq!(
        names(&preview["plan"]["rows"]),
        ["BATT_FS_LOW_ACT", "FENCE_ACTION", "FS_GCS_ENABLE"]
    );
    let digest = digest(&preview);

    let blocked = shape.blocked();
    for (blocked, reason) in &blocked {
        gcs.put(blocked);
        let (status, body) = gcs.apply(&answers, &digest).await;
        assert_refused(status, &body, StatusCode::CONFLICT, "vehicle_armed");
        assert_eq!(body["params"]["reason"], *reason, "{body}");
    }
    assert!(gcs.writes().is_empty(), "nothing reached the vehicle");
    assert_refusals_kept(&gcs, "fleet.setup.wizard_apply", blocked.len()).await;
    assert!(
        gcs.writes().is_empty(),
        "a revert of an untouched batch sends nothing"
    );

    gcs.put(&shape);
    let (status, body) = gcs.apply_as(OPERATOR, &answers, &digest).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.apply(&answers, &digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["batch"]["state"], "applied", "{body}");
    assert_eq!(
        gcs.writes(),
        ["BATT_FS_LOW_ACT=2", "FENCE_ACTION=2", "FS_GCS_ENABLE=1"]
    );
}

#[tokio::test]
async fn b_site_baseline_apply() {
    let gcs = Server::new(&ap_baseline_ready()).await;
    let shape = Shape::sim(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let candidate = baseline(&preview, AP_BASELINE);
    assert!(candidate["blocked"].is_null(), "{candidate}");
    assert_eq!(
        names(&candidate["rows"]),
        ["LAND_SPEED", "WPNAV_SPEED", "WPNAV_SPEED_UP"]
    );
    let digest = candidate["plan_digest"].clone();

    let blocked = shape.blocked();
    for (blocked, reason) in &blocked {
        gcs.put(blocked);
        let (status, body) = gcs.baseline_apply(AP_BASELINE, &digest).await;
        assert_refused(status, &body, StatusCode::CONFLICT, "vehicle_armed");
        assert_eq!(body["params"]["reason"], *reason, "{body}");
    }
    assert!(gcs.writes().is_empty(), "nothing reached the vehicle");
    assert_refusals_kept(&gcs, "fleet.setup.baseline_apply", blocked.len()).await;
    assert!(gcs.writes().is_empty());

    gcs.put(&shape);
    let (status, body) = gcs.baseline_apply_as(OPERATOR, AP_BASELINE, &digest).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.baseline_apply(AP_BASELINE, &digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["batch"]["state"], "applied", "{body}");
    assert_eq!(
        gcs.writes(),
        ["LAND_SPEED=50", "WPNAV_SPEED=800", "WPNAV_SPEED_UP=250"]
    );
}

fn assert_stopped_at_second_row(body: &Value, previous: [f64; 3], first_read: f64) {
    let batch = &body["batch"];
    assert_eq!(batch["state"], "stopped", "{body}");
    assert_eq!(
        outcomes(&batch["rows"]),
        ["written", "failed", "not_attempted"],
        "{body}"
    );
    assert_eq!(batch["rows"][0]["outcome"]["read"], first_read, "{body}");
    assert_eq!(
        batch["rows"][1]["outcome"]["code"], "vehicle_armed",
        "{body}"
    );
    for (row, previous) in batch["rows"].as_array().unwrap().iter().zip(previous) {
        assert_eq!(row["previous"], previous, "{body}");
    }
}

#[tokio::test]
async fn a_stopped_apply_shows_every_row() {
    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    gcs.when_written("BATT_FS_LOW_ACT", &shape.armed(ArmedSeen::Armed));
    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_stopped_at_second_row(&body, [0.0, 1.0, 0.0], 2.0);
    assert_eq!(gcs.writes(), ["BATT_FS_LOW_ACT=2"]);

    let gcs = Server::new(&ap_baseline_ready()).await;
    let shape = Shape::sim(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let baseline_digest = baseline(&preview, AP_BASELINE)["plan_digest"].clone();
    gcs.when_written("LAND_SPEED", &shape.armed(ArmedSeen::Armed));
    let (status, body) = gcs.baseline_apply(AP_BASELINE, &baseline_digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_stopped_at_second_row(&body, [60.0, 1000.0, 200.0], 50.0);
    assert_eq!(gcs.writes(), ["LAND_SPEED=50"]);

    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("WPNAV_SPEED", 800.0)], &[]),
    ))));
    let proposed = proposal(
        DESIGN_HASH,
        "ardupilot",
        &[
            ("WPNAV_SPEED", 800.0),
            ("PILOT_SPEED_UP", 300.0),
            ("LAND_SPEED", 70.0),
        ],
    );
    let selected = ["WPNAV_SPEED", "PILOT_SPEED_UP", "LAND_SPEED"];
    let (status, preview) = gcs.proposal_preview(&proposed, Some(&selected)).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    gcs.when_written("LAND_SPEED", &shape.armed(ArmedSeen::Armed));
    let (status, body) = gcs
        .proposal_apply(&proposed, &selected, &digest(&preview))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_stopped_at_second_row(&body, [50.0, 250.0, 1000.0], 70.0);
    assert_eq!(gcs.writes(), ["LAND_SPEED=70"]);
}

const FIXTURE: &str = include_str!("../../../parity/fixtures/fleet/setup_wizard/preview.json");

fn param_type(name: &str) -> ParamType {
    match name {
        "int8" => I8,
        "int16" => I16,
        "int32" => I32,
        "uint8" => U8,
        "real32" => REAL,
        other => panic!("fixture type {other}"),
    }
}

fn sensor(value: &Value) -> Option<SensorState> {
    match value.as_str() {
        None => None,
        Some("ok") => Some(SensorState::Ok),
        Some("fail") => Some(SensorState::Fail),
        Some(other) => panic!("fixture sensor state {other}"),
    }
}

/// Every number as an f64, so `4` and `4.0` compare equal.
fn numbers_as_f64(value: &Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64().unwrap()),
        Value::Array(items) => items.iter().map(numbers_as_f64).collect(),
        Value::Object(object) => object
            .iter()
            .map(|(key, value)| (key.clone(), numbers_as_f64(value)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// Every key `expected` has holds the same value in `actual`, a missing key reading as null.
/// Keys only `actual` has are not compared.
fn same_as_python(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected
            .iter()
            .all(|(key, value)| same_as_python(value, actual.get(key).unwrap_or(&Value::Null))),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| same_as_python(expected, actual))
        }
        (expected, actual) => numbers_as_f64(expected) == numbers_as_f64(actual),
    }
}

/// Parameter values travel as float32, so a row value matches when both are the same float32.
fn same_float32(expected: &Value, actual: &Value) -> bool {
    match (expected.as_f64(), actual.as_f64()) {
        (Some(expected), Some(actual)) => (expected as f32).to_bits() == (actual as f32).to_bits(),
        _ => false,
    }
}

fn by_name<'a>(rows: &'a Value, key: &str) -> BTreeMap<String, &'a Value> {
    rows.as_array()
        .unwrap_or_else(|| panic!("rows in {rows}"))
        .iter()
        .map(|row| (row[key].as_str().unwrap().to_owned(), row))
        .collect()
}

fn compare_question(case: &str, expected: &Value, actual: &Value) {
    let key = &expected["key"];
    for field in [
        "key",
        "section",
        "options",
        "managed",
        "parameter",
        "number",
        "prefill",
        "answer",
        "answer_origin",
    ] {
        let want = &expected[field];
        let got = actual.get(field).unwrap_or(&Value::Null);
        assert!(
            same_as_python(want, got),
            "{case}: question {key} {field}: python {want}, rust {got}"
        );
    }
    let want = &expected["current_answer"];
    let got = actual.get("current_answer").unwrap_or(&Value::Null);
    let same = if expected["number"].is_null() {
        want == got
    } else {
        let number = |value: &Value| value.as_str().map(|text| text.parse::<f64>().unwrap());
        number(want) == number(got)
    };
    assert!(
        same,
        "{case}: question {key} current_answer: python {want}, rust {got}"
    );
}

fn compare_case(case: &str, expected: &Value, actual: &Value) {
    for field in ["editable", "complete", "unanswered", "sections"] {
        assert!(
            same_as_python(&expected[field], &actual[field]),
            "{case}: {field}: python {}, rust {}",
            expected[field],
            actual[field]
        );
    }
    let set = |value: &Value| -> BTreeSet<String> {
        value
            .as_array()
            .unwrap_or_else(|| panic!("{case}: invalid_answers in {value}"))
            .iter()
            .map(|key| key.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        set(&expected["invalid_answers"]),
        set(&actual["invalid_answers"]),
        "{case}: invalid_answers"
    );

    let expected_questions = expected["questions"].as_array().unwrap();
    let actual_questions = actual["questions"]
        .as_array()
        .unwrap_or_else(|| panic!("{case}: questions in {actual}"));
    let keys = |questions: &[Value]| -> Vec<String> {
        questions
            .iter()
            .map(|question| question["key"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        keys(expected_questions),
        keys(actual_questions),
        "{case}: visible questions"
    );
    for (expected, actual) in expected_questions.iter().zip(actual_questions) {
        compare_question(case, expected, actual);
    }

    assert_eq!(
        expected["baselines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        baseline_ids(actual),
        "{case}: baselines"
    );
    let chosen = actual.get("baseline").unwrap_or(&Value::Null);
    assert_eq!(
        expected["baseline"],
        if chosen.is_null() {
            Value::Null
        } else {
            chosen["id"].clone()
        },
        "{case}: chosen baseline"
    );

    let want = by_name(&expected["rows"], "parameter");
    let got = by_name(&actual["plan"]["rows"], "name");
    assert_eq!(
        want.keys().collect::<Vec<_>>(),
        got.keys().collect::<Vec<_>>(),
        "{case}: plan rows"
    );
    for (name, expected) in &want {
        let actual = got[name];
        assert!(
            same_float32(&expected["previous_value"], &actual["previous"])
                && same_float32(&expected["next_value"], &actual["value"]),
            "{case}: row {name}: python {expected}, rust {actual}"
        );
        for field in ["question", "answer", "baseline_id", "safety"] {
            let got = actual.get(field).unwrap_or(&Value::Null);
            assert_eq!(
                &expected[field], got,
                "{case}: row {name} {field}: python {expected}, rust {actual}"
            );
        }
    }

    for plan in expected["baseline_plans"].as_array().unwrap() {
        let id = plan["id"].as_str().unwrap();
        let actual = baseline(actual, id);
        let blocked = actual.get("blocked").unwrap_or(&Value::Null);
        assert_eq!(&plan["blocked"], blocked, "{case}: baseline {id} blocked");
        let want = by_name(&plan["rows"], "parameter");
        let got = by_name(&actual["rows"], "name");
        assert_eq!(
            want.keys().collect::<Vec<_>>(),
            got.keys().collect::<Vec<_>>(),
            "{case}: baseline {id} rows"
        );
        for (name, expected) in &want {
            let actual = got[name];
            assert!(
                same_float32(&expected["before"], &actual["previous"])
                    && same_float32(&expected["after"], &actual["value"])
                    && expected["safety"] == actual["safety"],
                "{case}: baseline {id} row {name}: python {expected}, rust {actual}"
            );
        }
    }
}

#[tokio::test]
async fn wizard_matches_python() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 19, "{} cases", cases.len());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let input = &case["input"];
        let params: Vec<(String, f64, ParamType)> = input["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|param| {
                (
                    param["name"].as_str().unwrap().to_owned(),
                    param["value"].as_f64().unwrap(),
                    param_type(param["type"].as_str().unwrap()),
                )
            })
            .collect();
        let params: Vec<(&str, f64, ParamType)> = params
            .iter()
            .map(|(name, value, ty)| (name.as_str(), *value, *ty))
            .collect();
        let gcs = Server::new(&params).await;
        let firmware = match input["firmware"].as_str().unwrap() {
            "ardupilot" => Firmware::ArduPilot,
            "px4" => Firmware::Px4,
            other => panic!("fixture firmware {other}"),
        };
        let telemetry = &input["telemetry"];
        let mut shape = if input["sim"] == true {
            Shape::sim(firmware)
        } else {
            Shape::ready(firmware)
        };
        shape.telemetry = Telemetry {
            battery_voltage: telemetry["battery_voltage"].as_f64(),
            rc: sensor(&telemetry["rc"]),
            gps_sensor: sensor(&telemetry["gps"]),
            gps_fix: telemetry["gps_fix_type"]
                .as_u64()
                .map(|fix| FixType::from_mavlink(u8::try_from(fix).unwrap())),
        };
        let version = input["version"].as_array().map(|parts| {
            let part = |index: usize| u8::try_from(parts[index].as_u64().unwrap()).unwrap();
            (part(0), part(1), part(2))
        });
        gcs.ready(&shape, version).await;
        let answers = input["answers"].as_object().unwrap().clone();
        let actual = gcs.preview(&answers).await;
        compare_case(name, &case["expected"], &actual);
    }
}

#[tokio::test]
async fn apply_writes_only_the_previewed_plan() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;

    gcs.refetch().await;
    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_refused(status, &body, StatusCode::CONFLICT, "plan_digest_mismatch");
    assert!(
        gcs.writes().is_empty(),
        "a re-fetched list needs a new preview"
    );

    let preview = gcs.preview(&answers).await;
    gcs.single_write("FENCE_ACTION", 3.0).await;
    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_refused(status, &body, StatusCode::CONFLICT, "plan_digest_mismatch");
    assert_eq!(
        gcs.writes(),
        ["FENCE_ACTION=3"],
        "a row whose parameter changed in place since the preview is not written"
    );
}

#[tokio::test]
async fn an_incomplete_wizard_writes_nothing() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;

    let partial = answers(&[("setup_mode", "review"), ("fence_action", "land")]);
    let preview = gcs.preview(&partial).await;
    assert_eq!(preview["complete"], false, "{preview}");
    assert_ne!(preview["unanswered"], json!([]), "{preview}");
    let (status, body) = gcs.apply(&partial, &digest(&preview)).await;
    assert_refused(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "wizard_incomplete",
    );
    assert_eq!(
        body["params"]["unanswered"], preview["unanswered"],
        "{body}"
    );
    assert_eq!(body["params"]["invalid"], json!([]), "{body}");

    let (mut complete, _) = gcs.answer_everything(AP_WIZARD, true).await;
    complete.insert("fence_action".to_owned(), json!("explode"));
    let preview = gcs.preview(&complete).await;
    assert_eq!(preview["complete"], false, "{preview}");
    let (status, body) = gcs.apply(&complete, &digest(&preview)).await;
    assert_refused(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "wizard_incomplete",
    );
    assert_eq!(body["params"]["invalid"], json!(["fence_action"]), "{body}");

    assert!(gcs.writes().is_empty());
    assert!(gcs.audits("fleet.setup.wizard_apply").await.is_empty());
}

fn px4_x500() -> Params3 {
    vec![
        ("BAT1_CAPACITY", 5000.0, REAL),
        ("BAT1_N_CELLS", 4.0, I32),
        ("BAT1_SOURCE", 0.0, I32),
        ("BAT1_V_CHARGED", 4.0, REAL),
        ("BAT1_V_EMPTY", 3.5, REAL),
        ("COM_LOW_BAT_ACT", 0.0, I32),
        ("COM_POS_LOW_ACT", 0.0, I32),
        ("DSHOT_CONFIG", 0.0, I32),
        ("EKF2_EV_CTRL", 0.0, I32),
        ("GF_ACTION", 2.0, I32),
        ("GPS_1_CONFIG", 201.0, I32),
        ("GPS_2_CONFIG", 0.0, I32),
        ("NAV_DLL_ACT", 0.0, I32),
        ("NAV_RCL_ACT", 2.0, I32),
        ("SYS_AUTOSTART", 4001.0, I32),
        ("SYS_HAS_NUM_OF", 0.0, I32),
    ]
}

#[tokio::test]
async fn a_vanished_prefill_writes_nothing() {
    let vanished = ["wizard_incomplete", "plan_digest_mismatch"];

    let gcs = Server::new(&px4_x500()).await;
    let shape = Shape::ready(Firmware::Px4);
    gcs.ready(&shape, PX4_117).await;
    let (answers, preview) = gcs
        .answer_everything(
            &[("setup_mode", "review"), ("fence_action", "return")],
            false,
        )
        .await;
    let source = question(&preview, "battery_source");
    assert_eq!(source["answer"], "power_module", "{source}");
    assert_eq!(source["answer_origin"], "vehicle", "{source}");
    assert!(!answers.contains_key("battery_source"));
    gcs.put(&Shape {
        telemetry: Telemetry {
            battery_voltage: None,
            ..Telemetry::full()
        },
        ..shape
    });
    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert!(
        vanished.contains(&body["code"].as_str().unwrap_or_default()),
        "{status}: {body}"
    );
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(gcs.writes().is_empty(), "the battery prefill went stale");

    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, false).await;
    let navigation = question(&preview, "navigation_source");
    assert_eq!(navigation["answer"], "gnss", "{navigation}");
    assert_eq!(navigation["answer_origin"], "vehicle", "{navigation}");
    gcs.single_write("GPS_TYPE", 0.0).await;
    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert!(
        vanished.contains(&body["code"].as_str().unwrap_or_default()),
        "{status}: {body}"
    );
    assert!(status.is_client_error(), "{status}: {body}");
    assert_eq!(gcs.writes(), ["GPS_TYPE=0"], "the GPS prefill vanished");
}

#[tokio::test]
async fn a_rejected_row_reverts_the_rows_before_it() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    gcs.clamp("FENCE_ACTION", ParamValue::Int(4));

    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch = &body["batch"];
    assert_eq!(batch["state"], "stopped", "{body}");
    assert_eq!(
        outcomes(&batch["rows"]),
        ["written", "rejected", "not_attempted"]
    );
    assert_eq!(batch["rows"][1]["outcome"]["read"], 4, "{body}");
    assert_eq!(gcs.held("FS_GCS_ENABLE"), ParamValue::Int(0));

    gcs.vehicle.lock().unwrap().clamps.clear();
    let (status, reverted) = gcs.revert(&batch["id"]).await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(gcs.held("BATT_FS_LOW_ACT"), ParamValue::Int(0));
    assert_eq!(gcs.held("FENCE_ACTION"), ParamValue::Int(1));
    assert_eq!(gcs.held("FS_GCS_ENABLE"), ParamValue::Int(0));
    assert_eq!(reverted["complete"], true, "{reverted}");
}

#[tokio::test]
async fn an_unconfirmed_row_is_rewritten_on_revert() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    gcs.unreadable("FENCE_ACTION");

    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch = &body["batch"];
    assert_eq!(
        outcomes(&batch["rows"]),
        ["written", "unknown", "not_attempted"]
    );
    assert_eq!(gcs.held("FENCE_ACTION"), ParamValue::Int(2));

    gcs.vehicle.lock().unwrap().unreadable.clear();
    let before = gcs.writes().len();
    let (status, reverted) = gcs.revert(&batch["id"]).await;
    assert_eq!(status, StatusCode::OK, "{reverted}");
    assert_eq!(reverted["complete"], true, "{reverted}");
    let rewritten: BTreeSet<String> = gcs.writes()[before..].iter().cloned().collect();
    assert_eq!(
        rewritten,
        BTreeSet::from(["BATT_FS_LOW_ACT=0".to_owned(), "FENCE_ACTION=1".to_owned()])
    );
    assert_eq!(gcs.held("BATT_FS_LOW_ACT"), ParamValue::Int(0));
    assert_eq!(gcs.held("FENCE_ACTION"), ParamValue::Int(1));
}

#[tokio::test]
async fn a_batch_from_an_old_epoch_is_not_reverted() {
    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    let old = gcs.list().await["revision"].as_u64();
    gcs.when_written("FENCE_ACTION", &shape.reconnected());

    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch = &body["batch"];
    assert_eq!(batch["state"], "stopped", "{body}");
    assert_eq!(
        outcomes(&batch["rows"]),
        ["written", "unknown", "not_attempted"]
    );

    gcs.next_list(old).await;
    let writes = gcs.writes();
    let (status, body) = gcs.revert(&batch["id"]).await;
    assert_refused(status, &body, StatusCode::CONFLICT, "link_epoch_changed");
    assert_eq!(gcs.writes(), writes, "nothing sent to the new connection");
}

#[tokio::test]
async fn an_empty_plan_previews_and_applies_nothing() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    for base in [[("setup_mode", "review")], [("setup_mode", "battery")]] {
        let (answers, preview) = gcs.answer_everything(&base, true).await;
        assert_eq!(preview["complete"], true, "{preview}");
        assert_eq!(preview["plan"]["rows"], json!([]), "{preview}");
        let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
        assert_refused(status, &body, StatusCode::CONFLICT, "no_changes");
    }
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn an_unverified_series_previews_read_only() {
    for version in [AP_48, None] {
        let gcs = Server::new(&ap_copter()).await;
        gcs.ready(&Shape::ready(Firmware::ArduPilot), version).await;
        let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
        assert_eq!(preview["editable"], false, "{version:?}: {preview}");
        assert_eq!(
            names(&preview["plan"]["rows"]),
            ["BATT_FS_LOW_ACT", "FENCE_ACTION", "FS_GCS_ENABLE"],
            "{version:?}"
        );
        let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
        assert_refused(status, &body, StatusCode::CONFLICT, "metadata_unverified");
        assert!(gcs.writes().is_empty(), "{version:?}");
    }
}

fn sorted_names(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = value
        .as_array()
        .unwrap_or_else(|| panic!("names in {value}"))
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_baseline_with_safety_rows_writes_nothing() {
    let params = edited(
        ap_baseline_ready(),
        &[("RTL_ALT", Some(1500.0)), ("FS_GCS_ENABLE", Some(0.0))],
    );
    let gcs = Server::new(&params).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let candidate = baseline(&preview, AP_BASELINE);
    assert_eq!(candidate["blocked"], "safety_rows", "{candidate}");
    let safety: Vec<String> = candidate["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["safety"] == true)
        .map(|row| row["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(safety, ["FS_GCS_ENABLE", "RTL_ALT"], "{candidate}");

    let (status, body) = gcs
        .baseline_apply(AP_BASELINE, &candidate["plan_digest"])
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "baseline_has_safety_rows",
    );
    assert_eq!(
        sorted_names(&body["params"]["names"]),
        ["FS_GCS_ENABLE", "RTL_ALT"]
    );
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn a_safety_row_appearing_after_preview_is_refused_as_safety() {
    let gcs = Server::new(&ap_baseline_ready()).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let candidate = baseline(&preview, AP_BASELINE);
    assert!(candidate["blocked"].is_null(), "{candidate}");

    gcs.single_write("RTL_ALT", 2000.0).await;
    let (status, body) = gcs
        .baseline_apply(AP_BASELINE, &candidate["plan_digest"])
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "baseline_has_safety_rows",
    );
    assert_eq!(sorted_names(&body["params"]["names"]), ["RTL_ALT"]);
    assert_eq!(gcs.writes(), ["RTL_ALT=2000"]);
}

fn plan_row<'a>(preview: &'a Value, name: &str) -> Option<&'a Value> {
    preview["plan"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
}

#[tokio::test]
async fn clone_mode_writes_baseline_safety_rows_on_sim_only() {
    let plus = edited(ap_copter(), &[("FRAME_TYPE", Some(0.0))]);

    let gcs = Server::new(&plus).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    let (answers, preview) = gcs
        .answer_everything(&[("setup_mode", "clone")], true)
        .await;
    assert_eq!(answers["baseline"], AP_BASELINE, "{preview}");
    let rtl = plan_row(&preview, "RTL_ALT").expect("the baseline's RTL_ALT row");
    assert_eq!(rtl["safety"], true, "{rtl}");
    assert_eq!(rtl["baseline_id"], AP_BASELINE, "{rtl}");
    let gcs_loss = plan_row(&preview, "FS_GCS_ENABLE").expect("the baseline's failsafe row");
    assert_eq!(gcs_loss["safety"], true, "{gcs_loss}");
    assert_eq!(gcs_loss["question"], "gcs_loss_action", "{gcs_loss}");
    assert_eq!(
        plan_row(&preview, "WPNAV_SPEED").expect("a plain baseline row")["safety"],
        false
    );

    let (status, body) = gcs.apply(&answers, &digest(&preview)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["batch"]["state"], "applied", "{body}");
    assert_eq!(gcs.held("RTL_ALT"), ParamValue::Int(3000));
    assert_eq!(gcs.held("FS_GCS_ENABLE"), ParamValue::Int(1));
    assert_eq!(gcs.held("WPNAV_SPEED"), ParamValue::Real(800.0));

    let gcs = Server::new(&plus).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let (_, preview) = gcs
        .answer_everything(&[("setup_mode", "clone")], true)
        .await;
    assert_eq!(baseline_ids(&preview), Vec::<String>::new(), "{preview}");
    assert!(
        preview["plan"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("baseline_id").is_none_or(Value::is_null)),
        "no baseline row on a real vehicle: {preview}"
    );
    assert!(plan_row(&preview, "RTL_ALT").is_none(), "{preview}");
}

async fn assert_not_matched(gcs: &Server) {
    let preview = gcs.preview(&Map::new()).await;
    assert_eq!(baseline_ids(&preview), Vec::<String>::new(), "{preview}");
    let clone = gcs.preview(&answers(&[("setup_mode", "clone")])).await;
    assert!(clone.get("baseline").is_none_or(Value::is_null), "{clone}");
    assert_eq!(
        question(&clone, "baseline")["options"],
        json!(["unknown"]),
        "{clone}"
    );
    let (status, body) = gcs
        .baseline_apply(AP_BASELINE, &json!("0".repeat(64)))
        .await;
    assert_refused(status, &body, StatusCode::NOT_FOUND, "baseline_not_matched");
    assert_eq!(body["params"]["baseline_id"], AP_BASELINE, "{body}");
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn sitl_baselines_never_reach_real_vehicles() {
    let gcs = Server::new(&ap_baseline_ready()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    assert_not_matched(&gcs).await;
}

#[tokio::test]
async fn a_baseline_for_another_series_is_not_matched() {
    for version in [AP_46, None] {
        let gcs = Server::new(&ap_baseline_ready()).await;
        gcs.ready(&Shape::sim(Firmware::ArduPilot), version).await;
        assert_not_matched(&gcs).await;
    }
}

#[tokio::test]
async fn a_baseline_with_missing_parameters_writes_nothing() {
    let gcs = Server::new(&edited(ap_baseline_ready(), &[("LAND_SPEED", None)])).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let candidate = baseline(&preview, AP_BASELINE);
    assert_eq!(candidate["blocked"], "missing_parameters", "{candidate}");

    let (status, body) = gcs
        .baseline_apply(AP_BASELINE, &candidate["plan_digest"])
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "baseline_parameters_missing",
    );
    assert_eq!(sorted_names(&body["params"]["names"]), ["LAND_SPEED"]);
    assert!(gcs.writes().is_empty());
}

fn assert_audited(
    target: &str,
    audit: &Value,
    body: &Value,
    digest: &Value,
    rows: &[&str],
    outcome: &str,
) {
    assert_eq!(target, format!("/vehicles/{S1}/params"), "{audit}");
    assert_eq!(audit["sysid"], S1, "{audit}");
    assert_eq!(audit["batch_id"], body["batch"]["id"], "{audit}");
    assert_eq!(&audit["plan_digest"], digest, "{audit}");
    assert_eq!(audit["outcome"], outcome, "{audit}");
    assert_eq!(names(&audit["rows"]), rows, "{audit}");
}

#[tokio::test]
async fn every_apply_is_audited_with_sysid() {
    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    let wizard_digest = digest(&preview);
    let (status, body) = gcs.apply(&answers, &wizard_digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = gcs.audit_rows("fleet.setup.wizard_apply").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (target, audit) = &rows[0];
    assert_audited(
        target,
        audit,
        &body,
        &wizard_digest,
        &["BATT_FS_LOW_ACT", "FENCE_ACTION", "FS_GCS_ENABLE"],
        "applied",
    );
    assert_eq!(audit["answers"], Value::Object(answers), "{audit}");
    assert!(
        audit["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["outcome"] == "written"),
        "{audit}"
    );

    let (refused_answers, preview) = gcs
        .answer_everything(
            &[("setup_mode", "review"), ("fence_action", "brake_land")],
            true,
        )
        .await;
    gcs.put(&shape.armed(ArmedSeen::Armed));
    let (status, body) = gcs.apply(&refused_answers, &digest(&preview)).await;
    assert_refused(status, &body, StatusCode::CONFLICT, "vehicle_armed");
    let audits = gcs.audits("fleet.setup.wizard_apply").await;
    assert_eq!(
        audits.len(),
        2,
        "a refused first row is audited too: {audits:?}"
    );
    assert_eq!(audits[1]["sysid"], S1, "{}", audits[1]);
    assert_eq!(audits[1]["outcome"], "stopped", "{}", audits[1]);
    assert_eq!(audits[1]["rows"][0]["outcome"], "failed", "{}", audits[1]);

    let gcs = Server::new(&ap_baseline_ready()).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    let preview = gcs.preview(&Map::new()).await;
    let baseline_digest = baseline(&preview, AP_BASELINE)["plan_digest"].clone();
    let (status, body) = gcs.baseline_apply(AP_BASELINE, &baseline_digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = gcs.audit_rows("fleet.setup.baseline_apply").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (target, audit) = &rows[0];
    assert_audited(
        target,
        audit,
        &body,
        &baseline_digest,
        &["LAND_SPEED", "WPNAV_SPEED", "WPNAV_SPEED_UP"],
        "applied",
    );
    assert_eq!(audit["baseline_id"], AP_BASELINE, "{audit}");
    let baseline_digest_text = audit["baseline_digest"].as_str().unwrap_or_default();
    assert!(
        baseline_digest_text.len() == 64
            && baseline_digest_text
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "{audit}"
    );

    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("WPNAV_SPEED", 800.0)], &[]),
    ))));
    let proposed = proposal(DESIGN_HASH, "ardupilot", &[("WPNAV_SPEED", 800.0)]);
    let (status, preview) = gcs
        .proposal_preview(&proposed, Some(&["WPNAV_SPEED"]))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let proposal_digest = digest(&preview);
    let (status, body) = gcs
        .proposal_apply(&proposed, &["WPNAV_SPEED"], &proposal_digest)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = gcs.audit_rows("fleet.params.proposal_apply").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (target, audit) = &rows[0];
    assert_audited(
        target,
        audit,
        &body,
        &proposal_digest,
        &["WPNAV_SPEED"],
        "applied",
    );
    assert_eq!(audit["design"]["id"], "x500-survey", "{audit}");
    assert_eq!(audit["design"]["revision"], 3, "{audit}");
    assert_eq!(audit["design"]["content_hash"], DESIGN_HASH, "{audit}");
    assert_eq!(audit["firmware"], "ardupilot", "{audit}");
}

/// `ap_baseline_ready` with two parameters no plan touches, for the holding writes.
fn shared_vehicle() -> Params3 {
    let mut params = ap_baseline_ready();
    params.push(("SCR_USER1", 0.0, REAL));
    params.push(("SCR_USER2", 0.0, REAL));
    params
}

#[tokio::test]
async fn two_applies_never_overlap() {
    let gcs = Server::new(&shared_vehicle()).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("PILOT_SPEED_UP", 300.0)], &[]),
    ))));
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    let wizard_digest = digest(&preview);
    let baseline_digest =
        baseline(&gcs.preview(&Map::new()).await, AP_BASELINE)["plan_digest"].clone();
    let proposed = proposal(DESIGN_HASH, "ardupilot", &[("PILOT_SPEED_UP", 300.0)]);
    let (status, preview) = gcs
        .proposal_preview(&proposed, Some(&["PILOT_SPEED_UP"]))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let proposal_digest = digest(&preview);
    let list = gcs.list().await;

    let (status, body) = gcs
        .call(
            ADMIN,
            "POST",
            &format!("/vehicles/{S1}/params/batch"),
            json!({ "changes": [{ "name": "SCR_USER2", "value": 1.0 }] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch_body = json!({
        "changes": [{ "name": "SCR_USER2", "value": 1.0 }],
        "plan_digest": body["plan_digest"],
    });

    let wizard = json!({ "answers": answers, "plan_digest": wizard_digest });
    let baseline_body = json!({ "baseline_id": AP_BASELINE, "plan_digest": baseline_digest });
    let proposal_body = json!({
        "proposal": proposed,
        "selected": ["PILOT_SPEED_UP"],
        "plan_digest": proposal_digest,
    });
    let wizard_path = format!("/vehicles/{S1}/setup-wizard/apply");
    let baseline_path = format!("/vehicles/{S1}/baseline/apply");
    let proposal_path = format!("/vehicles/{S1}/param-proposal/apply");
    let applies = [
        (wizard_path.as_str(), &wizard),
        (baseline_path.as_str(), &baseline_body),
        (proposal_path.as_str(), &proposal_body),
    ];

    let holders: Vec<(&str, String, &str, Value)> = vec![
        (
            "G5-16 write",
            format!("/vehicles/{S1}/params"),
            "PUT",
            json!({ "name": "SCR_USER1", "value": 1.0, "list_revision": list["revision"] }),
        ),
        (
            "G5-16 batch",
            format!("/vehicles/{S1}/params/batch"),
            "POST",
            batch_body,
        ),
        (
            "ESC calibration",
            format!("/vehicles/{S1}/esc-calibration"),
            "POST",
            json!({ "props_removed": true }),
        ),
    ];
    let mut batch_id = Value::Null;
    for (what, path, method, body) in holders {
        let (entered, release) = gcs.hold_next_write();
        let held = gcs.spawn_call(ADMIN, method, &path, &body);
        entered.notified().await;
        let writes = gcs.writes();
        for (apply, body) in applies {
            let (status, refused) = gcs.call(ADMIN, "POST", apply, body.clone()).await;
            assert_refused(status, &refused, StatusCode::CONFLICT, "param_write_busy");
            assert_eq!(gcs.writes(), writes, "{apply} during {what} sent nothing");
        }
        release.notify_one();
        let (status, done) = held.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{what}: {done}");
        if what == "G5-16 batch" {
            batch_id = done["id"].clone();
        }
    }

    let (entered, release) = gcs.hold_next_write();
    let held = gcs.spawn_call(
        ADMIN,
        "POST",
        &format!("/vehicles/{S1}/params/batch/{batch_id}/revert"),
        &Value::Null,
    );
    entered.notified().await;
    let writes = gcs.writes();
    for (apply, body) in applies {
        let (status, refused) = gcs.call(ADMIN, "POST", apply, body.clone()).await;
        assert_refused(status, &refused, StatusCode::CONFLICT, "param_write_busy");
        assert_eq!(gcs.writes(), writes, "{apply} during a revert sent nothing");
    }
    release.notify_one();
    let (status, done) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK, "revert: {done}");

    let (entered, release) = gcs.hold_next_write();
    let held = gcs.spawn_call(ADMIN, "POST", &wizard_path, &wizard);
    entered.notified().await;
    let writes = gcs.writes();
    for (apply, body) in applies {
        let (status, refused) = gcs.call(ADMIN, "POST", apply, body.clone()).await;
        assert_refused(status, &refused, StatusCode::CONFLICT, "param_write_busy");
        assert_eq!(
            gcs.writes(),
            writes,
            "{apply} during a wizard apply sent nothing"
        );
    }
    release.notify_one();
    let (status, done) = held.await.unwrap();
    assert_eq!(status, StatusCode::OK, "wizard apply: {done}");
    assert_eq!(done["batch"]["state"], "applied", "{done}");
}

#[tokio::test]
async fn apply_bodies_refuse_unknown_fields() {
    let gcs = Server::new(&ap_baseline_ready()).await;
    gcs.ready(&Shape::sim(Firmware::ArduPilot), AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("PILOT_SPEED_UP", 300.0)], &[]),
    ))));
    let (answers, preview) = gcs.answer_everything(AP_WIZARD, true).await;
    let wizard_digest = digest(&preview);
    let baseline_digest =
        baseline(&gcs.preview(&Map::new()).await, AP_BASELINE)["plan_digest"].clone();
    let proposed = proposal(DESIGN_HASH, "ardupilot", &[("PILOT_SPEED_UP", 300.0)]);
    let (_, preview) = gcs
        .proposal_preview(&proposed, Some(&["PILOT_SPEED_UP"]))
        .await;
    let proposal_digest = digest(&preview);

    let wizard_path = format!("/vehicles/{S1}/setup-wizard/apply");
    let baseline_path = format!("/vehicles/{S1}/baseline/apply");
    let proposal_path = format!("/vehicles/{S1}/param-proposal/apply");
    let misspelled = [
        (
            wizard_path.as_str(),
            json!({ "answers": answers, "plan_diges": wizard_digest }),
        ),
        (
            wizard_path.as_str(),
            json!({ "answers": answers, "plan_digest": wizard_digest, "confirm_out_of_rang": true }),
        ),
        (
            baseline_path.as_str(),
            json!({ "baseline_id": AP_BASELINE, "plan_digest": baseline_digest, "confirm": true }),
        ),
        (
            baseline_path.as_str(),
            json!({ "baseline_i": AP_BASELINE, "plan_digest": baseline_digest }),
        ),
        (
            proposal_path.as_str(),
            json!({
                "proposal": proposed,
                "selected": ["PILOT_SPEED_UP"],
                "plan_digest": proposal_digest,
                "confirm_out_of_rang": true,
            }),
        ),
        (
            proposal_path.as_str(),
            json!({ "proposal": proposed, "selectd": ["PILOT_SPEED_UP"], "plan_digest": proposal_digest }),
        ),
    ];
    for (path, body) in misspelled {
        let (status, refused) = gcs.call(ADMIN, "POST", path, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {body}: {refused}"
        );
    }
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs
        .call(
            ADMIN,
            "POST",
            &wizard_path,
            json!({ "answers": answers, "plan_digest": wizard_digest, "confirm_out_of_range": false }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the same body spelled right applies: {body}"
    );
}
