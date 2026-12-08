//! The ONNX inspection against the old backend's `inspect_onnx`, one model
//! per rule of `onnx.checker.check_model` (`parity/fixtures/models/onnx_checker.json`).

use base64::Engine as _;
use model_api::{OnnxInspection, Rejected, inspect_onnx, inspect_onnx_path};
use serde_json::{Value, json};

/// Models the old backend accepts and this one refuses on purpose, with the
/// reason given. Every other case must match the old verdict.
const STRICTER: [(&str, &str); 6] = [
    // Groups appear in no ONNX field.
    ("wire_unknown_group", "not_onnx"),
    // The checker only requires a non-zero IR version.
    ("model_ir_version_negative", "onnx_invalid"),
    // protobuf merges a singular message given twice.
    ("model_graph_given_twice", "onnx_invalid"),
    ("subgraph_given_twice_in_one_attribute", "onnx_invalid"),
    // The model-local function checks are not ported.
    ("model_functions_at_ir_8", "onnx_invalid"),
    // The checker lets a `#` location through. No external tensor passes here.
    ("external_constant_value_location_hash", "onnx_invalid"),
];

fn fixture() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/models/onnx_checker.json"
    );
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    fixture["cases"].as_array().unwrap().clone()
}

/// A verdict in the fixture's shape: `{rejected, inspection}`.
fn verdict(result: Result<OnnxInspection, Rejected>) -> Value {
    match result {
        Ok(inspection) => {
            let mut inspection = serde_json::to_value(inspection).unwrap();
            // The old inspection does not count nodes.
            inspection.as_object_mut().unwrap().remove("node_count");
            json!({ "rejected": null, "inspection": inspection })
        }
        Err(rejected) => json!({
            "rejected": { "stage": rejected.stage.as_str(), "reason": rejected.reason },
            "inspection": null,
        }),
    }
}

/// The verdict on `data`, read from memory and from a file. Both must agree.
fn inspect(data: &[u8], id: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.onnx");
    std::fs::write(&path, data).unwrap();
    let from_memory = verdict(inspect_onnx(data));
    let from_file = verdict(inspect_onnx_path(&path));
    assert_eq!(from_memory, from_file, "{id}: memory and file disagree");
    from_memory
}

#[test]
fn verdicts_match_the_old_inspection() {
    let cases = fixture();
    assert!(cases.len() > 250, "{} cases", cases.len());
    let mut stricter_seen = 0;
    for case in &cases {
        let id = case["id"].as_str().unwrap();
        let data = base64::engine::general_purpose::STANDARD
            .decode(case["input_b64"].as_str().unwrap())
            .unwrap();
        let ours = inspect(&data, id);
        let old = json!({ "rejected": case["rejected"], "inspection": case["inspection"] });
        match STRICTER.iter().find(|(stricter, _)| *stricter == id) {
            Some((_, reason)) => {
                stricter_seen += 1;
                assert!(old["rejected"].is_null(), "{id}: the old backend accepts");
                assert_eq!(ours["rejected"]["reason"], *reason, "{id}");
            }
            None => assert_eq!(ours, old, "{id}"),
        }
    }
    assert_eq!(stricter_seen, STRICTER.len());
}
