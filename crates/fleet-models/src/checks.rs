//! Registration checks: the board of cells an import fills, in the old GCS's
//! order and with its values, and the steps that fill it.
//!
//! Each flow is split where the model must be inspected, since inspection
//! runs in a sandboxed child: a `prepare_*` step before it and a `finish_*`
//! step after it. Both are pure over their inputs and the board.

use std::collections::BTreeMap;
use std::path::Path;

use model_api::manifest::{self, Adapter, ModelManifest};
use model_api::onnx::{self, ManifestCheck, OnnxInspection};
use model_api::package::{self, ExtractedPackage, SignatureState};
use model_api::{Rejected, Stage, adapters};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use simi_wire::ContentHash;
use simi_wire::release::{FileDigest, ReleaseDocument, TrustedKeys};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckKey {
    FileFormat,
    PackageStructure,
    Metadata,
    ModelStructure,
    OutputFormat,
    TestInference,
    ClassNames,
    Signature,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Pending,
    Running,
    Passed,
    Warning,
    Failed,
    Skipped,
}

/// One cell. `value` is what the screen shows in it: a format name, an
/// opset, `"labels/classes"`. `detail` is a code such as `opset_old`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Check {
    pub key: CheckKey,
    pub state: CheckState,
    #[schema(value_type = Value)]
    pub value: Value,
    pub detail: Option<String>,
}

/// What was uploaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceFormat {
    Dxmodel,
    Onnx,
}

impl SourceFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceFormat::Dxmodel => "dxmodel",
            SourceFormat::Onnx => "onnx",
        }
    }
}

/// The cells of one import, in display order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Board(pub Vec<Check>);

/// The detail of a test inference cell. ONNX Runtime does not ship yet, so
/// the GCS runs no test inference.
pub const NO_GCS_TEST: &str = "no_gcs_test";

impl Board {
    pub fn new(format: SourceFormat) -> Board {
        use CheckKey::*;
        let keys: &[CheckKey] = match format {
            SourceFormat::Dxmodel => &[
                FileFormat,
                PackageStructure,
                Metadata,
                ModelStructure,
                TestInference,
                Signature,
            ],
            SourceFormat::Onnx => &[
                FileFormat,
                ModelStructure,
                OutputFormat,
                TestInference,
                ClassNames,
                Signature,
            ],
        };
        Board(
            keys.iter()
                .map(|&key| Check {
                    key,
                    state: CheckState::Pending,
                    value: Value::Null,
                    detail: None,
                })
                .collect(),
        )
    }

    fn cell(&mut self, key: CheckKey) -> Option<&mut Check> {
        self.0.iter_mut().find(|check| check.key == key)
    }

    pub fn get(&self, key: CheckKey) -> Option<&Check> {
        self.0.iter().find(|check| check.key == key)
    }

    pub fn set(&mut self, key: CheckKey, state: CheckState, value: Value, detail: Option<&str>) {
        if let Some(cell) = self.cell(key) {
            cell.state = state;
            cell.value = value;
            cell.detail = detail.map(str::to_owned);
        }
    }

    fn running(&mut self, key: CheckKey) {
        if let Some(cell) = self.cell(key)
            && cell.state == CheckState::Pending
        {
            cell.state = CheckState::Running;
        }
    }

    /// What was never looked at is skipped, never passed.
    pub fn skip_unfinished(&mut self) {
        for cell in &mut self.0 {
            if matches!(cell.state, CheckState::Pending | CheckState::Running) {
                cell.state = CheckState::Skipped;
            }
        }
    }

    /// `fail_rejected`: the cell the refusal belongs to fails, keeping its
    /// value, and the rest left open is skipped.
    pub fn fail(&mut self, format: SourceFormat, rejected: &Rejected) {
        let key = rejected_check(format, rejected);
        let value = self
            .get(key)
            .map(|cell| cell.value.clone())
            .unwrap_or(Value::Null);
        self.set(key, CheckState::Failed, value, Some(&rejected.reason));
        self.skip_unfinished();
    }

    /// A failed cell holds the version back; warnings alone let it wait for
    /// approval.
    pub fn has_failure(&self) -> bool {
        self.0.iter().any(|cell| cell.state == CheckState::Failed)
    }

    /// The details of warning cells.
    pub fn warnings(&self) -> Vec<String> {
        self.0
            .iter()
            .filter(|cell| cell.state == CheckState::Warning)
            .filter_map(|cell| cell.detail.clone())
            .collect()
    }

    /// The model step reported done: the cell passes for now and the next
    /// opens. The final report overwrites both.
    fn step(&mut self, format: SourceFormat, done: CheckKey) {
        use CheckKey::*;
        let order: &[CheckKey] = match format {
            SourceFormat::Dxmodel => &[ModelStructure, TestInference],
            SourceFormat::Onnx => &[ModelStructure, OutputFormat, TestInference],
        };
        let Some(at) = order.iter().position(|&key| key == done) else {
            return;
        };
        if self
            .get(done)
            .is_some_and(|cell| matches!(cell.state, CheckState::Pending | CheckState::Running))
        {
            self.set(done, CheckState::Passed, Value::Null, None);
        }
        if let Some(&next) = order.get(at + 1) {
            self.running(next);
        }
    }

    fn no_test(&mut self) {
        self.set(
            CheckKey::TestInference,
            CheckState::Skipped,
            Value::Null,
            Some(NO_GCS_TEST),
        );
    }
}

/// `rejected_check`: which cell a refusal fails.
pub fn rejected_check(format: SourceFormat, rejected: &Rejected) -> CheckKey {
    const ADAPTER_REASONS: [&str; 3] = [
        "adapter_outputs_mismatch",
        "unsupported_output_adapter",
        "output_adapter_required",
    ];
    let reason = rejected.reason.as_str();
    match (rejected.stage, format) {
        (Stage::Signature, _) => CheckKey::Signature,
        (Stage::Format, _) => CheckKey::FileFormat,
        (_, SourceFormat::Dxmodel) if reason == "not_a_zip" => CheckKey::FileFormat,
        (Stage::Package, SourceFormat::Dxmodel) => CheckKey::PackageStructure,
        (Stage::Manifest | Stage::Labels, SourceFormat::Dxmodel) => CheckKey::Metadata,
        (_, SourceFormat::Dxmodel) => CheckKey::ModelStructure,
        (Stage::Labels, SourceFormat::Onnx) => CheckKey::ClassNames,
        (Stage::Manifest, SourceFormat::Onnx) => CheckKey::OutputFormat,
        (_, SourceFormat::Onnx) if ADAPTER_REASONS.contains(&reason) => CheckKey::OutputFormat,
        (_, SourceFormat::Onnx) => CheckKey::ModelStructure,
    }
}

fn signature_cell(board: &mut Board, signature: &SignatureState) {
    match signature {
        SignatureState::Verified(_) => {
            board.set(
                CheckKey::Signature,
                CheckState::Passed,
                json!("verified"),
                None,
            );
        }
        SignatureState::UnknownKey(_) => board.set(
            CheckKey::Signature,
            CheckState::Warning,
            json!("unknown_key"),
            Some("unknown_signing_key"),
        ),
        SignatureState::Unsigned => board.set(
            CheckKey::Signature,
            CheckState::Warning,
            json!("unsigned"),
            Some("unsigned"),
        ),
    }
}

fn label_state(check: &ManifestCheck) -> (CheckState, Option<&'static str>) {
    if check.held.iter().any(|word| word == "class_count_mismatch") {
        return (CheckState::Failed, Some("class_count_mismatch"));
    }
    for word in ["labels_missing", "labels_partial"] {
        if check.warnings.iter().any(|w| w == word) {
            return (CheckState::Warning, Some(word));
        }
    }
    (CheckState::Passed, None)
}

fn structure_cell(board: &mut Board, inspection: &OnnxInspection, check: &ManifestCheck) {
    let opset = json!(inspection.opset);
    if check.warnings.iter().any(|w| w == "opset_old") {
        board.set(
            CheckKey::ModelStructure,
            CheckState::Warning,
            opset,
            Some("opset_old"),
        );
    } else {
        board.set(CheckKey::ModelStructure, CheckState::Passed, opset, None);
    }
}

/// `apply_check_report`.
fn apply_check_report(
    board: &mut Board,
    format: SourceFormat,
    inspection: &OnnxInspection,
    check: &ManifestCheck,
    label_count: usize,
    adapter: Adapter,
) {
    structure_cell(board, inspection, check);
    let (state, detail) = label_state(check);
    match format {
        SourceFormat::Dxmodel => match state {
            CheckState::Failed => board.set(
                CheckKey::ModelStructure,
                CheckState::Failed,
                json!(inspection.opset),
                Some("class_count_mismatch"),
            ),
            CheckState::Warning => {
                let value = board
                    .get(CheckKey::Metadata)
                    .map(|c| c.value.clone())
                    .unwrap_or_default();
                board.set(CheckKey::Metadata, CheckState::Warning, value, detail);
            }
            _ => {}
        },
        SourceFormat::Onnx => {
            board.set(
                CheckKey::OutputFormat,
                CheckState::Passed,
                json!(adapter.as_str()),
                None,
            );
            board.set(
                CheckKey::ClassNames,
                state,
                json!(format!("{label_count}/{}", check.classes)),
                detail,
            );
        }
    }
    board.no_test();
}

/// A model version every check has run on.
#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    pub manifest: ModelManifest,
    pub labels: Vec<String>,
    pub release_digest: ContentHash,
    pub blob_sha256: FileDigest,
    pub blob_size: u64,
    pub signature: SignatureState,
    pub inspection: OnnxInspection,
    pub manifest_check: ManifestCheck,
    /// Files a release bundle carries, everything but the model.
    pub release_files: BTreeMap<String, Vec<u8>>,
}

/// A `.dxmodel` checked up to the model's inspection.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedPackage {
    pub extracted: ExtractedPackage,
    pub manifest: ModelManifest,
    pub labels: Vec<String>,
    pub release_digest: ContentHash,
    pub signature: SignatureState,
}

/// `_prepare_package` up to the inspection. Unpacks the model into
/// `staging`.
pub fn prepare_dxmodel(
    board: &mut Board,
    upload: &Path,
    staging: &Path,
    trusted: &TrustedKeys,
) -> Result<PreparedPackage, Rejected> {
    let result = (|| {
        board.running(CheckKey::FileFormat);
        let extracted = package::read_package(upload, staging)?;
        board.set(
            CheckKey::FileFormat,
            CheckState::Passed,
            json!("dxmodel"),
            None,
        );
        board.running(CheckKey::Metadata);
        let (manifest, labels) = package::parse_metadata(&extracted)?;
        board.set(
            CheckKey::Metadata,
            CheckState::Passed,
            json!(format!("{} {}", manifest.model_id, manifest.version)),
            None,
        );
        let release_digest = package::release_digest(&extracted, &manifest, &labels);
        board.running(CheckKey::PackageStructure);
        let release_files = extracted.release_files();
        package::check_bundle_size(&release_files)?;
        board.set(
            CheckKey::PackageStructure,
            CheckState::Passed,
            json!(release_files.len() + 1),
            None,
        );
        let signature = package::check_signature(
            extracted.signature_bytes.as_deref(),
            &release_digest,
            trusted,
        )?;
        signature_cell(board, &signature);
        board.running(CheckKey::ModelStructure);
        Ok(PreparedPackage {
            extracted,
            manifest,
            labels,
            release_digest,
            signature,
        })
    })();
    result.inspect_err(|rejected| board.fail(SourceFormat::Dxmodel, rejected))
}

/// The rest of `_checked_release` once the model is inspected.
pub fn finish_dxmodel(
    board: &mut Board,
    prepared: PreparedPackage,
    inspection: Result<OnnxInspection, Rejected>,
) -> Result<Registration, Rejected> {
    let result = inspection.and_then(|inspection| {
        let check =
            onnx::check_against_manifest(&inspection, &prepared.manifest, prepared.labels.len())?;
        board.step(SourceFormat::Dxmodel, CheckKey::ModelStructure);
        apply_check_report(
            board,
            SourceFormat::Dxmodel,
            &inspection,
            &check,
            prepared.labels.len(),
            prepared.manifest.output_adapter,
        );
        Ok(Registration {
            release_files: prepared.extracted.release_files(),
            blob_sha256: prepared.extracted.blob_sha256,
            blob_size: prepared.extracted.blob_size,
            manifest: prepared.manifest,
            labels: prepared.labels,
            release_digest: prepared.release_digest,
            signature: prepared.signature,
            inspection,
            manifest_check: check,
        })
    });
    result.inspect_err(|rejected| board.fail(SourceFormat::Dxmodel, rejected))
}

/// What a bare `.onnx` upload yields before a person settles its output
/// format and labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Draft {
    #[schema(value_type = Object)]
    pub inspection: OnnxInspection,
    pub suggested_adapter: Option<String>,
    #[schema(value_type = Object)]
    pub manifest_draft: Map<String, Value>,
    /// Class names from the model's metadata.
    pub labels: Vec<String>,
    #[schema(value_type = Option<Object>)]
    pub manifest_check: Option<ManifestCheck>,
}

pub const DRAFT_MODEL_ID: &str = "import.draft";
pub const DRAFT_VERSION: &str = "0";
const INPUT_OVERRIDE_KEYS: [&str; 4] = ["color", "resize", "pad_value", "normalization"];

/// `draft_manifest`: what the graph decides. A person decides the rest.
pub fn draft_manifest(inspection: &OnnxInspection, adapter: Option<Adapter>) -> Map<String, Value> {
    let input = match inspection.inputs.as_slice() {
        [input] => Some(input),
        _ => None,
    };
    let shape: Vec<Value> = input
        .map(|input| {
            input
                .shape
                .iter()
                .map(|d| serde_json::to_value(d).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    let is_three = |v: &Value| v.as_i64() == Some(3);
    let layout = if shape.len() == 4 && is_three(&shape[3]) && !is_three(&shape[1]) {
        "NHWC"
    } else {
        "NCHW"
    };
    let dtype = input.and_then(|input| input.dtype.clone());
    let mut draft_input = json!({
        "modality": "rgb_camera",
        "tensor": input.map(|input| input.name.clone()),
        "shape": shape,
        "dtype": dtype,
        "layout": layout,
        "color": "RGB",
        "resize": "stretch",
    });
    if dtype.as_deref() != Some("uint8") {
        // Most exports (RF-DETR, Ultralytics) take 0..1 input.
        draft_input["normalization"] = json!({ "scale": 1.0 / 255.0 });
    }
    let precision = if dtype.as_deref() == Some("float16") {
        "fp16"
    } else {
        "fp32"
    };
    let Value::Object(manifest) = json!({
        "schema_version": "1.0",
        "capability": "camera.detection",
        "input": draft_input,
        "runtime_contract": "dx-detection-v1",
        "output_adapter": adapter.map(Adapter::as_str),
        "supported_backends": manifest::BACKENDS,
        "precision_hint": precision,
    }) else {
        unreachable!("a JSON object literal")
    };
    manifest
}

fn apply_settings(
    draft: &Map<String, Value>,
    adapter: Option<Adapter>,
    input_overrides: &Map<String, Value>,
    model_id: &str,
    version: &str,
) -> Map<String, Value> {
    let mut manifest = draft.clone();
    manifest.insert("model_id".to_owned(), json!(model_id));
    manifest.insert("version".to_owned(), json!(version));
    if let Some(adapter) = adapter {
        manifest.insert("output_adapter".to_owned(), json!(adapter.as_str()));
    }
    if let Some(Value::Object(input)) = manifest.get_mut("input") {
        for (key, value) in input_overrides {
            if INPUT_OVERRIDE_KEYS.contains(&key.as_str()) {
                input.insert(key.clone(), value.clone());
            }
        }
    }
    manifest
}

/// `onnx_upload_cells`, before the uploaded `.onnx` is inspected.
pub fn start_onnx(board: &mut Board) {
    board.set(
        CheckKey::FileFormat,
        CheckState::Passed,
        json!("onnx"),
        None,
    );
    board.set(
        CheckKey::Signature,
        CheckState::Warning,
        json!("unsigned"),
        Some("unsigned"),
    );
    board.running(CheckKey::ModelStructure);
}

/// The draft step of a bare `.onnx` (`_start_import` with no settings).
pub fn finish_onnx_draft(
    board: &mut Board,
    inspection: Result<OnnxInspection, Rejected>,
) -> Result<Draft, Rejected> {
    let result = inspection.and_then(|inspection| {
        let suggested = adapters::guess(&inspection.outputs);
        let manifest_draft = draft_manifest(&inspection, suggested);
        let labels = inspection.class_names.clone();
        onnx::check_graph_input(&inspection)?;
        board.step(SourceFormat::Onnx, CheckKey::ModelStructure);
        let mut manifest_check = None;
        match suggested {
            None => {
                if Adapter::ALL
                    .iter()
                    .all(|&adapter| adapters::classes(adapter, &inspection.outputs).is_err())
                {
                    return Err(Rejected {
                        stage: Stage::Onnx,
                        reason: "adapter_outputs_mismatch".to_owned(),
                    });
                }
            }
            Some(adapter) => {
                let manifest = manifest::parse_manifest(apply_settings(
                    &manifest_draft,
                    Some(adapter),
                    &Map::new(),
                    DRAFT_MODEL_ID,
                    DRAFT_VERSION,
                ))?;
                let check = onnx::check_against_manifest(&inspection, &manifest, labels.len())?;
                board.step(SourceFormat::Onnx, CheckKey::OutputFormat);
                manifest_check = Some(check);
            }
        }
        let draft = Draft {
            suggested_adapter: suggested.map(|a| a.as_str().to_owned()),
            manifest_draft,
            labels,
            manifest_check,
            inspection,
        };
        apply_draft_report(board, &draft, suggested);
        Ok(draft)
    });
    result.inspect_err(|rejected| board.fail(SourceFormat::Onnx, rejected))
}

/// `apply_draft_report` with no adapter error: settings come at confirm.
fn apply_draft_report(board: &mut Board, draft: &Draft, adapter: Option<Adapter>) {
    board.set(
        CheckKey::FileFormat,
        CheckState::Passed,
        json!("onnx"),
        None,
    );
    let opset = draft.inspection.opset;
    if opset.is_some_and(|opset| opset < onnx::OPSET_OLD_BELOW) {
        board.set(
            CheckKey::ModelStructure,
            CheckState::Warning,
            json!(opset),
            Some("opset_old"),
        );
    } else {
        board.set(
            CheckKey::ModelStructure,
            CheckState::Passed,
            json!(opset),
            None,
        );
    }
    board.set(
        CheckKey::Signature,
        CheckState::Warning,
        json!("unsigned"),
        Some("unsigned"),
    );
    let (Some(adapter), Some(check)) = (adapter, &draft.manifest_check) else {
        board.set(
            CheckKey::OutputFormat,
            CheckState::Warning,
            Value::Null,
            Some("adapter_unknown"),
        );
        board.set(
            CheckKey::TestInference,
            CheckState::Skipped,
            Value::Null,
            None,
        );
        board.set(CheckKey::ClassNames, CheckState::Skipped, Value::Null, None);
        return;
    };
    board.set(
        CheckKey::OutputFormat,
        CheckState::Passed,
        json!(adapter.as_str()),
        None,
    );
    let (state, detail) = label_state(check);
    board.set(
        CheckKey::ClassNames,
        state,
        json!(format!("{}/{}", draft.labels.len(), check.classes)),
        detail,
    );
    board.no_test();
}

/// What a person settles for a bare `.onnx` (`ImportConfirmation`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Confirmation {
    pub model_id: String,
    pub version: String,
    pub labels: Vec<String>,
    /// `rfdetr-v1` or `yolo-v8`. Absent: the suggested one.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub output_adapter: Option<Adapter>,
    #[serde(default)]
    #[schema(value_type = Object)]
    pub input_overrides: Map<String, Value>,
    #[serde(default)]
    pub display_name: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub precision_hint: Option<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub supported_backends: Option<Vec<String>>,
}

/// A confirmed `.onnx` checked up to its inspection.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedOnnx {
    pub manifest: ModelManifest,
    pub labels: Vec<String>,
    pub release_digest: ContentHash,
}

/// `confirm_import` up to the inspection. `blob_sha256` is the upload's.
pub fn prepare_onnx_confirm(
    board: &mut Board,
    draft: &Draft,
    confirmation: &Confirmation,
    blob_sha256: FileDigest,
) -> Result<PreparedOnnx, Rejected> {
    *board = Board::new(SourceFormat::Onnx);
    board.set(
        CheckKey::FileFormat,
        CheckState::Passed,
        json!("onnx"),
        None,
    );
    let result = (|| {
        let adapter = confirmation
            .output_adapter
            .or_else(|| draft.suggested_adapter.as_deref().and_then(Adapter::parse))
            .ok_or_else(|| Rejected {
                stage: Stage::Manifest,
                reason: "output_adapter_required".to_owned(),
            })?;
        let mut raw = apply_settings(
            &draft.manifest_draft,
            Some(adapter),
            &confirmation.input_overrides,
            &confirmation.model_id,
            &confirmation.version,
        );
        let optional = [
            (
                "display_name",
                confirmation.display_name.as_ref().map(|d| json!(d)),
            ),
            ("family", confirmation.family.as_ref().map(|v| json!(v))),
            (
                "precision_hint",
                confirmation.precision_hint.as_ref().map(|v| json!(v)),
            ),
            ("license", confirmation.license.as_ref().map(|v| json!(v))),
            ("notes", confirmation.notes.as_ref().map(|v| json!(v))),
            (
                "supported_backends",
                confirmation.supported_backends.as_ref().map(|v| json!(v)),
            ),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                raw.insert(key.to_owned(), value);
            }
        }
        let manifest = manifest::parse_manifest(raw)?;
        let labels = manifest::validate_labels(
            confirmation
                .labels
                .iter()
                .map(|label| label.trim().to_owned())
                .filter(|label| !label.is_empty())
                .collect(),
        )?;
        let release_digest = ReleaseDocument {
            blob_sha256,
            manifest: manifest.raw.clone(),
            labels: labels.clone(),
            test_assets: BTreeMap::new(),
        }
        .digest()
        .expect("a strict JSON manifest canonicalizes");
        signature_cell(board, &SignatureState::Unsigned);
        board.running(CheckKey::ModelStructure);
        Ok(PreparedOnnx {
            manifest,
            labels,
            release_digest,
        })
    })();
    result.inspect_err(|rejected| board.fail(SourceFormat::Onnx, rejected))
}

/// The rest of a confirm once the model is inspected again.
pub fn finish_onnx_confirm(
    board: &mut Board,
    prepared: PreparedOnnx,
    inspection: Result<OnnxInspection, Rejected>,
    blob_sha256: FileDigest,
    blob_size: u64,
) -> Result<Registration, Rejected> {
    let result = inspection.and_then(|inspection| {
        let check =
            onnx::check_against_manifest(&inspection, &prepared.manifest, prepared.labels.len())?;
        board.step(SourceFormat::Onnx, CheckKey::ModelStructure);
        board.step(SourceFormat::Onnx, CheckKey::OutputFormat);
        apply_check_report(
            board,
            SourceFormat::Onnx,
            &inspection,
            &check,
            prepared.labels.len(),
            prepared.manifest.output_adapter,
        );
        let mut release_files = BTreeMap::new();
        release_files.insert(
            package::MANIFEST_FILE.to_owned(),
            serde_json::to_vec_pretty(&prepared.manifest.raw).expect("a JSON object serializes"),
        );
        release_files.insert(
            package::LABELS_FILE.to_owned(),
            format!("{}\n", prepared.labels.join("\n")).into_bytes(),
        );
        Ok(Registration {
            manifest: prepared.manifest,
            labels: prepared.labels,
            release_digest: prepared.release_digest,
            blob_sha256,
            blob_size,
            signature: SignatureState::Unsigned,
            inspection,
            manifest_check: check,
            release_files,
        })
    });
    result.inspect_err(|rejected| board.fail(SourceFormat::Onnx, rejected))
}
