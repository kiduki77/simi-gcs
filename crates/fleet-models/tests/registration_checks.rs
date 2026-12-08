//! `registration_checks_match_python`: the boards, refusals, inspections,
//! and release digests the old GCS recorded for 112 uploads
//! (`parity/fixtures/models/registration_checks.json`), except the zips
//! listed in [`STRICTER`]. The old GCS also ran a test inference this GCS
//! does not, so that cell is left out of both.

use base64::Engine as _;
use fleet_models::checks::{
    self, Board, CheckKey, Confirmation, Draft, Registration, SourceFormat,
};
use model_api::{OnnxInspection, Rejected};
use serde_json::{Value, json};
use simi_wire::release::{FileDigest, TrustedKeys};

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/models/registration_checks.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

fn trusted(keys: &Value) -> TrustedKeys {
    TrustedKeys::parse(keys.to_string().as_bytes()).expect("trusted keys")
}

fn board_json(board: &Board) -> Value {
    Value::Array(
        board
            .0
            .iter()
            .filter(|cell| cell.key != CheckKey::TestInference)
            .map(|cell| {
                json!({"key": cell.key, "state": cell.state, "value": cell.value, "detail": cell.detail})
            })
            .collect(),
    )
}

fn inspection_json(inspection: &OnnxInspection) -> Value {
    let mut value = serde_json::to_value(inspection).expect("serializes");
    value.as_object_mut().expect("object").remove("node_count");
    value
}

fn inspect(path: &std::path::Path) -> Result<OnnxInspection, Rejected> {
    model_api::inspect_onnx(&std::fs::read(path).expect("model file"))
}

#[derive(Default)]
struct Seen {
    rejected: Option<Rejected>,
    inspection: Option<OnnxInspection>,
    registration: Option<Registration>,
    draft: Option<Draft>,
}

fn run(case: &Value, dir: &std::path::Path) -> (Board, Seen) {
    let input = base64::engine::general_purpose::STANDARD
        .decode(case["input_b64"].as_str().expect("input"))
        .expect("base64");
    let upload = dir.join("upload");
    std::fs::write(&upload, &input).expect("write upload");
    let blob = FileDigest::of(&input);
    let mut seen = Seen::default();
    match case["flow"].as_str().expect("flow") {
        "dxmodel" => {
            let mut board = Board::new(SourceFormat::Dxmodel);
            match checks::prepare_dxmodel(
                &mut board,
                &upload,
                &dir.join("staging"),
                &trusted(&case["trusted_keys"]),
            ) {
                Err(rejected) => seen.rejected = Some(rejected),
                Ok(prepared) => {
                    let inspection = inspect(&prepared.extracted.onnx_path);
                    seen.inspection = inspection.clone().ok();
                    match checks::finish_dxmodel(&mut board, prepared, inspection) {
                        Ok(registration) => seen.registration = Some(registration),
                        Err(rejected) => seen.rejected = Some(rejected),
                    }
                }
            }
            (board, seen)
        }
        "onnx_draft" => {
            let mut board = Board::new(SourceFormat::Onnx);
            checks::start_onnx(&mut board);
            let inspection = inspect(&upload);
            seen.inspection = inspection.clone().ok();
            match checks::finish_onnx_draft(&mut board, inspection) {
                Ok(draft) => seen.draft = Some(draft),
                Err(rejected) => seen.rejected = Some(rejected),
            }
            (board, seen)
        }
        "onnx_confirm" => {
            let mut board = Board::new(SourceFormat::Onnx);
            checks::start_onnx(&mut board);
            let draft = checks::finish_onnx_draft(&mut board, inspect(&upload))
                .expect("the draft step passes");
            let confirmation: Confirmation =
                serde_json::from_value(case["confirmation"].clone()).expect("confirmation");
            match checks::prepare_onnx_confirm(&mut board, &draft, &confirmation, blob) {
                Err(rejected) => seen.rejected = Some(rejected),
                Ok(prepared) => {
                    let inspection = inspect(&upload);
                    seen.inspection = inspection.clone().ok();
                    match checks::finish_onnx_confirm(
                        &mut board,
                        prepared,
                        inspection,
                        blob,
                        input.len() as u64,
                    ) {
                        Ok(registration) => seen.registration = Some(registration),
                        Err(rejected) => seen.rejected = Some(rejected),
                    }
                }
            }
            (board, seen)
        }
        other => panic!("unknown flow {other}"),
    }
}

/// Zips this GCS refuses although the old GCS registered them, and the
/// package reason it gives. Only the refusal is compared.
const STRICTER: &[(&str, &str)] = &[
    // Python reads bzip2 and LZMA entries; this reader only stored and deflate.
    ("dxmodel_bzip2", "corrupt_entry"),
    ("dxmodel_lzma", "corrupt_entry"),
    // Python takes the name in a Unicode Path field (0x7075) over the
    // central directory's, so a package can smuggle in `labels.txt`.
    ("dxmodel_unicode_path_rename", "invalid_entry_name"),
    // Python compares only the local header's name with the directory.
    ("dxmodel_local_crc_differs", "corrupt_entry"),
    // Python checks only the Unix link mode, not the DOS reparse point.
    ("dxmodel_reparse_point", "symlink_entry"),
];

#[test]
fn registration_checks_match_python() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 112);
    let mut failures = Vec::new();
    for case in cases {
        let id = case["id"].as_str().expect("id");
        let dir = tempfile::tempdir().expect("tempdir");
        let (board, seen) = run(case, dir.path());
        if let Some(&(_, reason)) = STRICTER.iter().find(|(stricter, _)| *stricter == id) {
            let ours = seen.rejected.as_ref().map(|r| r.reason.as_str());
            if ours != Some(reason) || !case["rejected"].is_null() {
                failures.push(format!(
                    "{id}: expected our refusal {reason} where python registered, got {ours:?}, python {}",
                    case["rejected"]
                ));
            }
            continue;
        }
        if let Some(error) = case.get("python_error") {
            failures.push(format!(
                "{id}: python raised {error}; list the case in STRICTER"
            ));
            continue;
        }
        let mut check = |what: &str, ours: Value, theirs: &Value| {
            if &ours != theirs {
                failures.push(format!("{id} {what}:\n  ours   {ours}\n  python {theirs}"));
            }
        };
        check("board", board_json(&board), &case["board"]);
        check(
            "rejected",
            seen.rejected.as_ref().map_or(
                Value::Null,
                |r| json!({"stage": r.stage, "reason": r.reason}),
            ),
            &case["rejected"],
        );
        if !case["inspection"].is_null() {
            check(
                "inspection",
                seen.inspection
                    .as_ref()
                    .map_or(Value::Null, inspection_json),
                &case["inspection"],
            );
        }
        let manifest_check = seen
            .registration
            .as_ref()
            .map(|r| json!(r.manifest_check))
            .or_else(|| seen.draft.as_ref().map(|d| json!(d.manifest_check)));
        if let Some(ours) = manifest_check {
            check("manifest_check", ours, &case["manifest_check"]);
        }
        check(
            "release_digest",
            seen.registration
                .as_ref()
                .map_or(Value::Null, |r| json!(r.release_digest.to_string())),
            &case["release_digest"],
        );
        if let Some(draft) = &seen.draft {
            check(
                "suggested_adapter",
                json!(draft.suggested_adapter),
                &case["suggested_adapter"],
            );
            check(
                "manifest_draft",
                json!(draft.manifest_draft),
                &case["manifest_draft"],
            );
            check("labels", json!(draft.labels), &case["labels"]);
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
