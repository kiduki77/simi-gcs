//! `manifest.json` v1 and `labels.txt`, checked in the drone's order so the
//! first problem found is the one reported.
//!
//! The parsed manifest keeps the original object: unknown top-level keys
//! stay, since the release digest covers the manifest as written.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pystr;
use crate::{Rejected, Stage};

pub const WORKLOADS: &[&str] = &["camera.detection"];
pub const RUNTIME_CONTRACTS: &[&str] = &["dx-detection-v1"];
pub const OUTPUT_ADAPTERS: &[&str] = &["rfdetr-v1", "yolo-v8"];
pub const BACKENDS: &[&str] = &["onnxruntime", "tensorrt"];
pub const PRECISIONS: &[&str] = &["fp32", "fp16", "int8"];
pub const INPUT_DTYPES: &[&str] = &["float32", "float16", "uint8"];
pub const LAYOUTS: &[&str] = &["NCHW", "NHWC"];
pub const COLORS: &[&str] = &["RGB", "BGR"];
pub const RESIZES: &[&str] = &["stretch", "letterbox"];
pub const DEFAULT_PAD_VALUE: u8 = 114;
pub const MAX_NAME_LENGTH: usize = 255;
pub const MAX_LABEL_LENGTH: usize = 128;

/// How a detector's output tensors become boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Adapter {
    #[serde(rename = "rfdetr-v1")]
    RfdetrV1,
    #[serde(rename = "yolo-v8")]
    YoloV8,
}

impl Adapter {
    pub const ALL: [Adapter; 2] = [Adapter::RfdetrV1, Adapter::YoloV8];

    pub fn as_str(self) -> &'static str {
        match self {
            Adapter::RfdetrV1 => "rfdetr-v1",
            Adapter::YoloV8 => "yolo-v8",
        }
    }

    pub fn parse(text: &str) -> Option<Adapter> {
        Adapter::ALL
            .into_iter()
            .find(|adapter| adapter.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layout {
    #[serde(rename = "NCHW")]
    Nchw,
    #[serde(rename = "NHWC")]
    Nhwc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Normalization {
    pub scale: f64,
    pub mean: Option<[f64; 3]>,
    pub std: Option<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputSpec {
    pub tensor: String,
    pub shape: [i64; 4],
    pub dtype: String,
    pub layout: Layout,
    pub color: String,
    pub resize: String,
    pub pad_value: u8,
    pub normalization: Normalization,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelManifest {
    /// The object as written, unknown keys included.
    pub raw: Map<String, Value>,
    pub schema_version: String,
    pub model_id: String,
    pub version: String,
    pub capability: String,
    pub input: InputSpec,
    pub runtime_contract: String,
    pub output_adapter: Adapter,
    pub supported_backends: Vec<String>,
    pub family: Option<String>,
    pub precision_hint: Option<String>,
    pub min_memory_mb: Option<u64>,
    pub min_storage_mb: Option<u64>,
    pub test_input: Option<String>,
    pub test_expected: Option<String>,
}

fn reject(reason: &str) -> Rejected {
    Rejected::new(Stage::Manifest, reason)
}

/// Strict JSON (`simi_wire::strict_text`) whose top level is an object.
pub fn load_manifest_json(data: &[u8]) -> Result<Map<String, Value>, Rejected> {
    simi_wire::strict_text::parse_object(data).map_err(|_| reject("invalid_json"))
}

fn is_int(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

/// `None` for an absent key and for `null`: the contract reads them alike.
fn get<'a>(raw: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    raw.get(key).filter(|value| !value.is_null())
}

fn required_string(raw: &Map<String, Value>, key: &str) -> Result<String, Rejected> {
    match get(raw, key) {
        None => Err(reject("missing_field")),
        Some(Value::String(text)) if !pystr::strip(text).is_empty() => Ok(text.clone()),
        Some(_) => Err(reject("invalid_field")),
    }
}

fn optional_string(raw: &Map<String, Value>, key: &str) -> Result<Option<String>, Rejected> {
    match get(raw, key) {
        None => Ok(None),
        Some(Value::String(text)) if pystr::strip(text).is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(reject("invalid_field")),
    }
}

fn choice(raw: &Map<String, Value>, key: &str, allowed: &[&str]) -> Result<String, Rejected> {
    match raw.get(key) {
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => Ok(text.clone()),
        _ => Err(reject(&format!("unsupported_{key}"))),
    }
}

fn triple(value: Option<&Value>) -> Result<Option<[f64; 3]>, Rejected> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.as_array().map(Vec::as_slice) {
        Some([a, b, c]) => match (number(a), number(b), number(c)) {
            (Some(a), Some(b), Some(c)) => Ok(Some([a, b, c])),
            _ => Err(reject("invalid_input")),
        },
        _ => Err(reject("invalid_input")),
    }
}

fn input_spec(value: Option<&Value>) -> Result<InputSpec, Rejected> {
    let Some(Value::Object(input)) = value else {
        return Err(reject("missing_field"));
    };
    choice(input, "modality", &["rgb_camera"])?;
    let tensor = match input.get("tensor") {
        Some(Value::String(text)) if !pystr::strip(text).is_empty() => text.clone(),
        _ => return Err(reject("invalid_input")),
    };
    let layout = match choice(input, "layout", LAYOUTS)?.as_str() {
        "NCHW" => Layout::Nchw,
        _ => Layout::Nhwc,
    };
    let shape: [i64; 4] = input
        .get("shape")
        .and_then(Value::as_array)
        .filter(|dims| dims.iter().all(is_int))
        .and_then(|dims| {
            let dims: Vec<i64> = dims.iter().map(Value::as_i64).collect::<Option<_>>()?;
            <[i64; 4]>::try_from(dims).ok()
        })
        .filter(|dims| dims.iter().all(|&d| d > 0))
        .ok_or_else(|| reject("invalid_input"))?;
    let channels = match layout {
        Layout::Nchw => shape[1],
        Layout::Nhwc => shape[3],
    };
    if shape[0] != 1 || channels != 3 {
        return Err(reject("invalid_input"));
    }
    let dtype = choice(input, "dtype", INPUT_DTYPES)?;
    let color = choice(input, "color", COLORS)?;
    let resize = choice(input, "resize", RESIZES)?;
    let pad_value = match get(input, "pad_value") {
        None => DEFAULT_PAD_VALUE,
        Some(value) => value
            .as_u64()
            .filter(|_| is_int(value))
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| reject("invalid_input"))?,
    };
    let normalization = match get(input, "normalization") {
        None => Normalization {
            scale: 1.0,
            mean: None,
            std: None,
        },
        Some(Value::Object(norm)) => {
            let scale = match get(norm, "scale") {
                None => 1.0,
                Some(value) => number(value)
                    .filter(|&scale| scale > 0.0)
                    .ok_or_else(|| reject("invalid_input"))?,
            };
            let std = triple(get(norm, "std"))?;
            if std.is_some_and(|std| std.contains(&0.0)) {
                return Err(reject("invalid_input"));
            }
            let mean = triple(get(norm, "mean"))?;
            Normalization { scale, mean, std }
        }
        Some(_) => return Err(reject("invalid_input")),
    };
    Ok(InputSpec {
        tensor,
        shape,
        dtype,
        layout,
        color,
        resize,
        pad_value,
        normalization,
    })
}

fn optional_mb(requirements: &Map<String, Value>, key: &str) -> Result<Option<u64>, Rejected> {
    match get(requirements, key) {
        None => Ok(None),
        Some(value) if is_int(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| reject("invalid_field")),
        Some(_) => Err(reject("invalid_field")),
    }
}

/// `dxsky_ai.manifest.is_test_segment`: a name Windows stores unchanged.
pub fn is_test_segment(segment: &str) -> bool {
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let numbered = ["com", "lpt"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'))
    });
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && segment != "."
        && segment != ".."
        && !segment.ends_with('.')
        && !RESERVED.contains(&stem.as_str())
        && !numbered
}

/// `is_test_path`: `test/` then plain segments, 255 bytes at most.
pub fn is_test_path(path: &str, directory: bool) -> bool {
    if path.len() > MAX_NAME_LENGTH {
        return false;
    }
    let body = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    let mut parts = body.split('/');
    if parts.next() != Some("test") {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return directory;
    }
    rest.iter().all(|segment| is_test_segment(segment))
}

fn test_paths(test: Option<&Value>) -> Result<(Option<String>, Option<String>), Rejected> {
    let Some(test) = test else {
        return Ok((None, None));
    };
    let Value::Object(test) = test else {
        return Err(reject("invalid_field"));
    };
    let path = |key: &str| match test.get(key) {
        Some(Value::String(path)) if path != "test" && is_test_path(path, false) => {
            Ok(path.clone())
        }
        _ => Err(reject("invalid_field")),
    };
    let input = path("input")?;
    let expected = path("expected")?;
    if !expected.ends_with(".json") {
        return Err(reject("invalid_field"));
    }
    Ok((Some(input), Some(expected)))
}

fn matches_schema_version(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('1') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').skip(1).collect();
    (rest.is_empty() || rest.starts_with('.'))
        && parts.len() <= 2
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn matches_model_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    (2..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// `parse_manifest`.
pub fn parse_manifest(raw: Map<String, Value>) -> Result<ModelManifest, Rejected> {
    let schema_version = match get(&raw, "schema_version") {
        None => return Err(reject("missing_field")),
        Some(Value::String(text)) if matches_schema_version(text) => text.clone(),
        Some(_) => return Err(reject("unsupported_schema_version")),
    };
    let model_id = match raw.get("model_id") {
        Some(Value::String(text)) if matches_model_id(text) => text.clone(),
        _ => return Err(reject("invalid_model_id")),
    };
    let version = required_string(&raw, "version")?;
    match get(&raw, "display_name") {
        None => {}
        Some(Value::Object(names)) if names.values().all(Value::is_string) => {}
        Some(_) => return Err(reject("invalid_field")),
    }
    let family = optional_string(&raw, "family")?;
    let capability = choice(&raw, "capability", WORKLOADS)?;
    let input = input_spec(raw.get("input"))?;
    let runtime_contract = choice(&raw, "runtime_contract", RUNTIME_CONTRACTS)?;
    let output_adapter = Adapter::parse(&choice(&raw, "output_adapter", OUTPUT_ADAPTERS)?)
        .expect("choice returned an adapter name");
    let supported_backends: Vec<String> = match raw.get("supported_backends") {
        Some(Value::Array(backends))
            if !backends.is_empty()
                && backends
                    .iter()
                    .all(|b| b.as_str().is_some_and(|b| BACKENDS.contains(&b))) =>
        {
            let names: Vec<String> = backends
                .iter()
                .filter_map(|b| b.as_str().map(str::to_owned))
                .collect();
            let mut unique = names.clone();
            unique.sort();
            unique.dedup();
            if unique.len() != names.len() {
                return Err(reject("unsupported_supported_backends"));
            }
            names
        }
        _ => return Err(reject("unsupported_supported_backends")),
    };
    let precision_hint = match get(&raw, "precision_hint") {
        None => None,
        Some(Value::String(text)) if PRECISIONS.contains(&text.as_str()) => Some(text.clone()),
        Some(_) => return Err(reject("unsupported_precision_hint")),
    };
    let empty = Map::new();
    let requirements = match get(&raw, "requirements") {
        None => &empty,
        Some(Value::Object(requirements)) => requirements,
        Some(_) => return Err(reject("invalid_field")),
    };
    let (test_input, test_expected) = test_paths(get(&raw, "test"))?;
    optional_string(&raw, "license")?;
    optional_string(&raw, "notes")?;
    let min_memory_mb = optional_mb(requirements, "min_memory_mb")?;
    let min_storage_mb = optional_mb(requirements, "min_storage_mb")?;
    Ok(ModelManifest {
        schema_version,
        model_id,
        version,
        capability,
        input,
        runtime_contract,
        output_adapter,
        supported_backends,
        family,
        precision_hint,
        min_memory_mb,
        min_storage_mb,
        test_input,
        test_expected,
        raw,
    })
}

/// `parse_labels_txt`: UTF-8, one class per line, at least one, none over
/// 128 characters.
pub fn parse_labels(data: &[u8]) -> Result<Vec<String>, Rejected> {
    let text =
        std::str::from_utf8(data).map_err(|_| Rejected::new(Stage::Labels, "invalid_encoding"))?;
    validate_labels(simi_wire::release::parse_labels(text))
}

/// `validate_labels`.
pub fn validate_labels(labels: Vec<String>) -> Result<Vec<String>, Rejected> {
    if labels.is_empty() {
        return Err(Rejected::new(Stage::Labels, "no_labels"));
    }
    if labels
        .iter()
        .any(|label| label.chars().count() > MAX_LABEL_LENGTH)
    {
        return Err(Rejected::new(Stage::Labels, "label_too_long"));
    }
    Ok(labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_versions_follow_the_drone_pattern() {
        for ok in ["1", "1.0", "1.2.3", "1.10"] {
            assert!(matches_schema_version(ok), "{ok}");
        }
        for bad in ["1.2.3.4", "2", "1.x", "01", "1.", "1 ", "", "１"] {
            assert!(!matches_schema_version(bad), "{bad}");
        }
    }
}
