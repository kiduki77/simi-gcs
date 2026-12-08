//! ONNX inspection without running the graph: opset, IR version, producer,
//! inputs, outputs, and class names from metadata (contract §3.1).
//!
//! A hand-written protobuf reader walks `ModelProto` straight off the file
//! and applies the rules of `onnx.checker.check_model` as it goes (`walk`).
//! Tensor data is skipped, so memory follows the names the checks compare,
//! not the file's size, and those are capped ([`INSPECTION_MEMORY_BYTES`]).

mod ops;
mod schema;
mod tensor;
mod value;
mod walk;
mod wire;

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub use walk::{KEPT_NAME_OVERHEAD, MAX_KEPT_BYTES};

use crate::adapters;
use crate::manifest::{MAX_LABEL_LENGTH, ModelManifest};
use crate::pystr;
use crate::{Rejected, Stage};

/// protobuf's own ceiling for one message.
pub const MAX_ONNX_BYTES: u64 = 2 * 1024 * 1024 * 1024 - 1;
/// Inputs plus outputs of the main graph.
pub const MAX_VALUE_INFOS: usize = 4096;
/// Dimensions of one shape.
pub const MAX_DIMS: usize = 64;
/// Initializers, dense and sparse, of one graph.
pub const MAX_INITIALIZERS: usize = 1_000_000;
const MAX_METADATA_NAMES: usize = 1000;

/// The memory an inspection needs whatever the file's size: the names it
/// holds at once (`MAX_KEPT_BYTES`, each name counted with its bookkeeping)
/// plus 64 MiB for the process, its read buffer, and the value infos.
pub const INSPECTION_MEMORY_BYTES: u64 = MAX_KEPT_BYTES + 64 * 1024 * 1024;

/// One tensor dimension: fixed, named, or unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Dim {
    Value(i64),
    Param(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TensorInfo {
    pub name: String,
    /// The numpy name of the element type, such as `float32`.
    pub dtype: Option<String>,
    pub shape: Vec<Dim>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnnxInspection {
    pub opset: Option<i64>,
    pub ir_version: i64,
    pub producer: Option<String>,
    /// Graph inputs that are not initializers.
    pub inputs: Vec<TensorInfo>,
    pub outputs: Vec<TensorInfo>,
    pub class_names: Vec<String>,
    /// Counted, not kept.
    #[serde(default)]
    pub node_count: u64,
}

fn reject(reason: &str) -> Rejected {
    Rejected::new(Stage::Onnx, reason)
}

fn not_onnx() -> Rejected {
    reject("not_onnx")
}

fn too_large() -> Rejected {
    reject("onnx_too_large")
}

/// `helper.tensor_dtype_to_np_dtype`, as numpy names the type.
fn dtype(elem_type: i32) -> Option<&'static str> {
    Some(match elem_type {
        1 => "float32",
        2 => "uint8",
        3 => "int8",
        4 => "uint16",
        5 => "int16",
        6 => "int32",
        7 => "int64",
        8 => "object",
        9 => "bool",
        10 => "float16",
        11 => "float64",
        12 => "uint32",
        13 => "uint64",
        14 => "complex64",
        15 => "complex128",
        16 => "bfloat16",
        17 => "float8_e4m3fn",
        18 => "float8_e4m3fnuz",
        19 => "float8_e5m2",
        20 => "float8_e5m2fnuz",
        21 => "uint4",
        22 => "int4",
        23 => "float4_e2m1fn",
        24 => "float8_e8m0fnu",
        25 => "uint2",
        26 => "int2",
        27 => "float6_e2m3fn",
        28 => "float6_e3m2fn",
        _ => return None,
    })
}

/// `inspect_onnx` over a whole `.onnx` file held in memory.
pub fn inspect_onnx(data: &[u8]) -> Result<OnnxInspection, Rejected> {
    inspect(Cursor::new(data), data.len() as u64)
}

/// `inspect_onnx` over a file on disk, read as a stream: the same verdict
/// as [`inspect_onnx`] gives for its bytes.
pub fn inspect_onnx_path(path: &Path) -> Result<OnnxInspection, Rejected> {
    let file = File::open(path).map_err(|_| not_onnx())?;
    let len = file.metadata().map_err(|_| not_onnx())?.len();
    inspect(BufReader::with_capacity(64 * 1024, file), len)
}

fn inspect<S: Read + Seek>(source: S, len: u64) -> Result<OnnxInspection, Rejected> {
    if len > MAX_ONNX_BYTES {
        return Err(not_onnx());
    }
    let model = walk::model(source, len)?;
    // Python refuses external initializers before it runs the checker.
    if model.external_data {
        return Err(reject("external_data"));
    }
    if model.invalid {
        return Err(reject("onnx_invalid"));
    }
    let class_names = match model.names_metadata {
        Some(walk::MetadataValue::Text(raw)) => String::from_utf8(raw)
            .map(|raw| metadata_class_names(&raw))
            .unwrap_or_default(),
        Some(walk::MetadataValue::TooLong) | None => Vec::new(),
    };
    Ok(OnnxInspection {
        opset: model.opset,
        ir_version: model.ir_version,
        producer: Some(model.producer).filter(|p| !p.is_empty()),
        inputs: model.inputs,
        outputs: model.outputs,
        class_names,
        node_count: model.node_count,
    })
}

/// Ultralytics writes `names` as a Python dict literal, `{0: 'person', ..}`.
/// A list or tuple of strings is read too. Anything else gives no names.
fn metadata_class_names(raw: &str) -> Vec<String> {
    let Some(names) = literal::names(raw) else {
        return Vec::new();
    };
    let valid = !names.is_empty()
        && names.len() <= MAX_METADATA_NAMES
        && names.iter().all(|name| {
            let stripped = pystr::strip(name).chars().count();
            stripped > 0 && stripped <= MAX_LABEL_LENGTH
        });
    if !valid {
        return Vec::new();
    }
    names
        .iter()
        .map(|name| pystr::strip(name).to_owned())
        .collect()
}

mod literal {
    //! The subset of Python literals class names come in.

    pub(super) fn names(raw: &str) -> Option<Vec<String>> {
        let mut parser = Parser {
            chars: raw.chars().collect(),
            at: 0,
        };
        parser.space();
        let names = match parser.peek()? {
            '{' => parser.dict()?,
            '[' => parser.sequence('[', ']')?,
            '(' => parser.sequence('(', ')')?,
            _ => return None,
        };
        parser.space();
        (parser.at == parser.chars.len()).then_some(names)
    }

    struct Parser {
        chars: Vec<char>,
        at: usize,
    }

    impl Parser {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.at).copied()
        }

        fn space(&mut self) {
            while self.peek().is_some_and(char::is_whitespace) {
                self.at += 1;
            }
        }

        fn eat(&mut self, c: char) -> bool {
            self.space();
            let found = self.peek() == Some(c);
            self.at += usize::from(found);
            found
        }

        /// `{0: 'a', 1: 'b'}` with keys exactly `0..n` in any order.
        fn dict(&mut self) -> Option<Vec<String>> {
            self.eat('{');
            let mut entries = Vec::new();
            if !self.eat('}') {
                loop {
                    let key = self.int()?;
                    if !self.eat(':') {
                        return None;
                    }
                    entries.push((key, self.string()?));
                    if self.eat('}') {
                        break;
                    }
                    if !self.eat(',') {
                        return None;
                    }
                    if self.eat('}') {
                        break;
                    }
                }
            }
            entries.sort_by_key(|(key, _)| *key);
            let ordered = entries
                .iter()
                .enumerate()
                .all(|(i, (key, _))| usize::try_from(*key).ok() == Some(i));
            ordered.then(|| entries.into_iter().map(|(_, name)| name).collect())
        }

        fn sequence(&mut self, open: char, close: char) -> Option<Vec<String>> {
            self.eat(open);
            let mut names = Vec::new();
            if !self.eat(close) {
                loop {
                    names.push(self.string()?);
                    if self.eat(close) {
                        break;
                    }
                    if !self.eat(',') {
                        return None;
                    }
                    if self.eat(close) {
                        break;
                    }
                }
            }
            Some(names)
        }

        fn int(&mut self) -> Option<i64> {
            self.space();
            let start = self.at;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.at += 1;
            }
            self.chars[start..self.at]
                .iter()
                .collect::<String>()
                .parse()
                .ok()
        }

        fn string(&mut self) -> Option<String> {
            self.space();
            let quote = self.peek().filter(|c| matches!(c, '\'' | '"'))?;
            self.at += 1;
            let mut out = String::new();
            loop {
                let c = self.peek()?;
                self.at += 1;
                match c {
                    '\\' => {
                        let escaped = self.peek()?;
                        self.at += 1;
                        out.push(match escaped {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            '\\' | '\'' | '"' => escaped,
                            _ => return None,
                        });
                    }
                    '\n' => return None,
                    c if c == quote => return Some(out),
                    c => out.push(c),
                }
            }
        }
    }
}

/// A manifest-independent check: one graph input, fixed shape. The drone
/// fails on the first frame otherwise.
pub fn check_graph_input(inspection: &OnnxInspection) -> Result<&TensorInfo, Rejected> {
    let [input] = inspection.inputs.as_slice() else {
        return Err(reject("input_mismatch"));
    };
    if !input.shape.iter().all(|dim| matches!(dim, Dim::Value(_))) {
        return Err(reject("dynamic_input"));
    }
    Ok(input)
}

/// The graph's input against `manifest.input`.
pub fn check_input(inspection: &OnnxInspection, manifest: &ModelManifest) -> Result<(), Rejected> {
    let input = check_graph_input(inspection)?;
    let spec = &manifest.input;
    let shape: Vec<Dim> = spec.shape.iter().map(|&d| Dim::Value(d)).collect();
    if input.name != spec.tensor
        || input.shape != shape
        || input.dtype.as_deref() != Some(&spec.dtype)
    {
        return Err(reject("input_mismatch"));
    }
    Ok(())
}

/// What the manifest check found besides an outright refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestCheck {
    pub classes: i64,
    pub warnings: Vec<String>,
    /// Problems that hold the version back from approval.
    pub held: Vec<String>,
}

pub const OPSET_OLD_BELOW: i64 = 13;

/// `check_against_manifest`.
pub fn check_against_manifest(
    inspection: &OnnxInspection,
    manifest: &ModelManifest,
    label_count: usize,
) -> Result<ManifestCheck, Rejected> {
    check_input(inspection, manifest)?;
    let classes = adapters::classes(manifest.output_adapter, &inspection.outputs)?;
    let labels = i64::try_from(label_count).unwrap_or(i64::MAX);
    let mut warnings = Vec::new();
    let mut held = Vec::new();
    if labels > classes {
        held.push("class_count_mismatch".to_owned());
    } else if labels < classes {
        warnings.push(
            if labels > 0 {
                "labels_partial"
            } else {
                "labels_missing"
            }
            .to_owned(),
        );
    }
    if inspection
        .opset
        .is_some_and(|opset| opset < OPSET_OLD_BELOW)
    {
        warnings.push("opset_old".to_owned());
    }
    Ok(ManifestCheck {
        classes,
        warnings,
        held,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::SeekFrom;

    use super::*;

    /// Counts the bytes the walk reads, as against the ones it seeks over.
    struct Counted<'a> {
        inner: Cursor<Vec<u8>>,
        read: &'a Cell<usize>,
    }

    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read.set(self.read.get() + n);
            Ok(n)
        }
    }

    impl Seek for Counted<'_> {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn tensor_data_is_skipped_not_read() {
        const WEIGHTS: usize = 8 * 1024 * 1024;
        let field = |number: u8, payload: &[u8]| {
            let mut out = vec![number << 3 | 2];
            let mut len = payload.len();
            while len >= 0x80 {
                out.push(len as u8 | 0x80);
                len >>= 7;
            }
            out.push(len as u8);
            out.extend_from_slice(payload);
            out
        };
        // dims [WEIGHTS], data_type UINT8, name `w`, raw_data.
        let mut tensor = vec![0x08, 0x80, 0x80, 0x80, 0x04, 0x10, 0x02];
        tensor.extend(field(8, b"w"));
        tensor.extend(field(9, &vec![0u8; WEIGHTS]));
        let node = [field(1, b"w"), field(2, b"y"), field(4, b"Identity")].concat();
        let graph = [field(1, &node), field(2, b"g"), field(5, &tensor)].concat();
        let model = [vec![0x08, 0x08], field(7, &graph), field(8, &[0x10, 17])].concat();

        let read = Cell::new(0);
        let len = model.len() as u64;
        let source = Counted {
            inner: Cursor::new(model),
            read: &read,
        };
        let inspection = inspect(source, len).unwrap();
        assert_eq!(inspection.node_count, 1);
        assert!(read.get() < 1024, "{} bytes read", read.get());
    }

    #[test]
    fn metadata_names_read_dicts_and_lists() {
        assert_eq!(
            metadata_class_names("{0: 'person', 1: \"car\"}"),
            ["person", "car"]
        );
        assert_eq!(metadata_class_names("{1: 'b', 0: 'a',}"), ["a", "b"]);
        assert_eq!(metadata_class_names("['x', ' y ']"), ["x", "y"]);
        assert!(metadata_class_names("{0: 'a', 2: 'c'}").is_empty());
        assert!(metadata_class_names("__import__('os')").is_empty());
        assert!(metadata_class_names("{0: ''}").is_empty());
    }
}
