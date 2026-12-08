//! ONNX inspection without running the graph: opset, IR version, producer,
//! inputs, outputs, and class names from metadata (contract §3.1).
//!
//! A hand-written protobuf reader walks `ModelProto` over the file's bytes.
//! It decodes only the fields inspection needs and skips the rest without
//! allocating, so a graph of a million empty nodes costs a counter, not a
//! million structs. Nesting is fixed by the schema walk (model, graph, value
//! info, type, tensor, shape, dimension), never by the input. Sub-graphs and
//! non-tensor types are skipped whole. Every count it keeps is capped.

use serde::{Deserialize, Serialize};

use crate::adapters;
use crate::manifest::{MAX_LABEL_LENGTH, ModelManifest};
use crate::pystr;
use crate::{Rejected, Stage};

/// protobuf's own ceiling for one message.
pub const MAX_ONNX_BYTES: u64 = 2 * 1024 * 1024 * 1024 - 1;
/// Graph inputs plus outputs kept.
pub const MAX_VALUE_INFOS: usize = 4096;
pub const MAX_DIMS: usize = 64;
pub const MAX_INITIALIZERS: usize = 1_000_000;
const MAX_METADATA_NAMES_BYTES: usize = 200_000;
const MAX_METADATA_NAMES: usize = 1000;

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

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, at: 0 }
    }

    fn varint(&mut self) -> Result<u64, Rejected> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self.data.get(self.at).ok_or_else(not_onnx)?;
            self.at += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(not_onnx())
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], Rejected> {
        let len = usize::try_from(len).map_err(|_| not_onnx())?;
        let end = self.at.checked_add(len).ok_or_else(not_onnx)?;
        let bytes = self.data.get(self.at..end).ok_or_else(not_onnx)?;
        self.at = end;
        Ok(bytes)
    }

    fn next(&mut self) -> Result<Option<(u64, Field<'a>)>, Rejected> {
        if self.at == self.data.len() {
            return Ok(None);
        }
        let key = self.varint()?;
        let number = key >> 3;
        if number == 0 {
            return Err(not_onnx());
        }
        let field = match key & 7 {
            0 => Field::Varint(self.varint()?),
            1 => {
                self.take(8)?;
                Field::Fixed
            }
            2 => {
                let len = self.varint()?;
                Field::Bytes(self.take(len)?)
            }
            5 => {
                self.take(4)?;
                Field::Fixed
            }
            // Groups are long deprecated and appear in no ONNX field.
            _ => return Err(not_onnx()),
        };
        Ok(Some((number, field)))
    }
}

/// protobuf `int64` from a varint: two's complement.
fn int64(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

fn text(bytes: &[u8]) -> Result<String, Rejected> {
    String::from_utf8(bytes.to_vec()).map_err(|_| not_onnx())
}

#[derive(Default)]
struct Model {
    ir_version: i64,
    producer: String,
    opsets: Vec<(String, i64)>,
    graph_seen: bool,
    inputs: Vec<TensorInfo>,
    outputs: Vec<TensorInfo>,
    initializers: std::collections::HashSet<String>,
    external_data: bool,
    node_count: u64,
    names_metadata: Option<String>,
}

impl Model {
    fn parse(data: &[u8]) -> Result<Model, Rejected> {
        let mut model = Model::default();
        let mut reader = Reader::new(data);
        while let Some((number, field)) = reader.next()? {
            match (number, field) {
                (1, Field::Varint(v)) => model.ir_version = int64(v),
                (2, Field::Bytes(b)) => model.producer = text(b)?,
                (7, Field::Bytes(b)) => {
                    model.graph_seen = true;
                    model.graph(b)?;
                }
                (8, Field::Bytes(b)) => model.opsets.push(opset(b)?),
                (14, Field::Bytes(b)) => {
                    let (key, value) = string_pair(b)?;
                    if key == "names" && model.names_metadata.is_none() {
                        model.names_metadata = Some(value);
                    }
                }
                _ => {}
            }
        }
        Ok(model)
    }

    fn graph(&mut self, data: &[u8]) -> Result<(), Rejected> {
        let mut reader = Reader::new(data);
        while let Some((number, field)) = reader.next()? {
            match (number, field) {
                (1, Field::Bytes(_)) => self.node_count += 1,
                (5, Field::Bytes(b)) => {
                    let (name, external) = initializer(b)?;
                    self.external_data |= external;
                    if self.initializers.len() >= MAX_INITIALIZERS {
                        return Err(reject("onnx_too_large"));
                    }
                    self.initializers.insert(name);
                }
                (11 | 12, Field::Bytes(b)) => {
                    if self.inputs.len() + self.outputs.len() >= MAX_VALUE_INFOS {
                        return Err(reject("onnx_too_large"));
                    }
                    let info = value_info(b)?;
                    if number == 11 {
                        self.inputs.push(info);
                    } else {
                        self.outputs.push(info);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn opset(data: &[u8]) -> Result<(String, i64), Rejected> {
    let mut domain = String::new();
    let mut version = 0;
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        match (number, field) {
            (1, Field::Bytes(b)) => domain = text(b)?,
            (2, Field::Varint(v)) => version = int64(v),
            _ => {}
        }
    }
    Ok((domain, version))
}

fn string_pair(data: &[u8]) -> Result<(String, String), Rejected> {
    let mut key = String::new();
    let mut value = String::new();
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        match (number, field) {
            (1, Field::Bytes(b)) => key = text(b)?,
            (2, Field::Bytes(b)) => value = text(b)?,
            _ => {}
        }
    }
    Ok((key, value))
}

/// A `TensorProto`'s name and whether its data lives outside the file.
fn initializer(data: &[u8]) -> Result<(String, bool), Rejected> {
    const EXTERNAL: u64 = 1;
    let mut name = String::new();
    let mut external = false;
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        match (number, field) {
            (8, Field::Bytes(b)) => name = text(b)?,
            (14, Field::Varint(v)) => external = v == EXTERNAL,
            _ => {}
        }
    }
    Ok((name, external))
}

fn value_info(data: &[u8]) -> Result<TensorInfo, Rejected> {
    let mut info = TensorInfo {
        name: String::new(),
        dtype: None,
        shape: Vec::new(),
    };
    let mut elem_type = 0;
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        match (number, field) {
            (1, Field::Bytes(b)) => info.name = text(b)?,
            (2, Field::Bytes(b)) => tensor_type(b, &mut elem_type, &mut info.shape)?,
            _ => {}
        }
    }
    info.dtype = dtype(elem_type).map(str::to_owned);
    Ok(info)
}

/// `TypeProto.tensor_type`. Sequence, map, and optional types are skipped,
/// as Python reads them as an empty tensor type.
fn tensor_type(data: &[u8], elem_type: &mut u64, shape: &mut Vec<Dim>) -> Result<(), Rejected> {
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        let (1, Field::Bytes(tensor)) = (number, field) else {
            continue;
        };
        let mut tensor = Reader::new(tensor);
        while let Some((number, field)) = tensor.next()? {
            match (number, field) {
                (1, Field::Varint(v)) => *elem_type = v,
                (2, Field::Bytes(b)) => tensor_shape(b, shape)?,
                _ => {}
            }
        }
    }
    Ok(())
}

fn tensor_shape(data: &[u8], shape: &mut Vec<Dim>) -> Result<(), Rejected> {
    let mut reader = Reader::new(data);
    while let Some((number, field)) = reader.next()? {
        let (1, Field::Bytes(dim)) = (number, field) else {
            continue;
        };
        if shape.len() >= MAX_DIMS {
            return Err(reject("onnx_too_large"));
        }
        let mut value = Dim::Unknown;
        let mut dim = Reader::new(dim);
        while let Some((number, field)) = dim.next()? {
            match (number, field) {
                (1, Field::Varint(v)) => value = Dim::Value(int64(v)),
                (2, Field::Bytes(b)) => value = Dim::Param(text(b)?),
                _ => {}
            }
        }
        shape.push(value);
    }
    Ok(())
}

/// `helper.tensor_dtype_to_np_dtype`, as numpy names the type.
fn dtype(elem_type: u64) -> Option<&'static str> {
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
        23 => "float4_e2m1",
        _ => return None,
    })
}

/// `inspect_onnx` over a whole `.onnx` file.
pub fn inspect_onnx(data: &[u8]) -> Result<OnnxInspection, Rejected> {
    if data.len() as u64 > MAX_ONNX_BYTES {
        return Err(not_onnx());
    }
    let model = Model::parse(data)?;
    if model.external_data {
        return Err(reject("external_data"));
    }
    // The structural checks of onnx.checker this reader can make.
    if model.ir_version < 1
        || !model.graph_seen
        || (model.ir_version >= 3 && model.opsets.is_empty())
    {
        return Err(reject("onnx_invalid"));
    }
    let opset = model
        .opsets
        .iter()
        .find(|(domain, _)| domain.is_empty() || domain == "ai.onnx")
        .map(|&(_, version)| version);
    let class_names = model
        .names_metadata
        .as_deref()
        .map(metadata_class_names)
        .unwrap_or_default();
    Ok(OnnxInspection {
        opset,
        ir_version: model.ir_version,
        producer: Some(model.producer).filter(|p| !p.is_empty()),
        inputs: model
            .inputs
            .into_iter()
            .filter(|input| !model.initializers.contains(&input.name))
            .collect(),
        outputs: model.outputs,
        class_names,
        node_count: model.node_count,
    })
}

/// Ultralytics writes `names` as a Python dict literal, `{0: 'person', ..}`.
/// A list or tuple of strings is read too. Anything else gives no names.
fn metadata_class_names(raw: &str) -> Vec<String> {
    if raw.len() > MAX_METADATA_NAMES_BYTES {
        return Vec::new();
    }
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
    use super::*;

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
