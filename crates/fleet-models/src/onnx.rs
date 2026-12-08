//! What the model list shows of an ONNX model: IR version, opset, producer,
//! and the main graph's inputs and outputs. A small protobuf reader walks
//! `ModelProto` off the file and seeks over everything else, so tensor data
//! is never read.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::path::Path;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Longest name or string kept, in bytes.
const MAX_STRING_BYTES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TensorInfo {
    pub name: String,
    /// Such as `float32`; `None` for a non-tensor value.
    pub elem_type: Option<String>,
    /// Each dimension as written: a number, a symbolic name, or `?`.
    pub shape: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OnnxMetadata {
    pub ir_version: i64,
    /// The default (`ai.onnx`) domain's opset.
    pub opset: Option<i64>,
    pub producer: Option<String>,
    /// Graph inputs that are not initializers.
    pub inputs: Vec<TensorInfo>,
    pub outputs: Vec<TensorInfo>,
}

pub fn read(path: &Path) -> io::Result<OnnxMetadata> {
    let file = File::open(path)?;
    let end = file.metadata()?.len();
    let mut reader = Reader {
        source: BufReader::new(file),
        at: 0,
    };
    let mut ir_version = None;
    let mut opset = None;
    let mut producer = None;
    let mut graph = Graph::default();
    reader.message(end, |r, number, value| {
        match (number, value) {
            (1, Value::Varint(v)) => ir_version = Some(v.cast_signed()),
            (2, Value::Len(end)) => producer = Some(r.string(end)?),
            (7, Value::Len(end)) => graph = r.graph(end)?,
            (8, Value::Len(end)) => {
                let (domain, version) = r.opset(end)?;
                if domain.is_empty() || domain == "ai.onnx" {
                    opset = Some(version);
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    let ir_version = ir_version.ok_or_else(malformed)?;
    let inputs = graph
        .inputs
        .into_iter()
        .filter(|input| !graph.initializers.contains(&input.name))
        .collect();
    Ok(OnnxMetadata {
        ir_version,
        opset,
        producer: producer.filter(|p| !p.is_empty()),
        inputs,
        outputs: graph.outputs,
    })
}

#[derive(Default)]
struct Graph {
    inputs: Vec<TensorInfo>,
    outputs: Vec<TensorInfo>,
    initializers: Vec<String>,
}

#[derive(Clone, Copy)]
enum Value {
    Varint(u64),
    /// A length-delimited field ending here. The reader stands at its start.
    Len(u64),
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "not an ONNX model")
}

fn elem_type_name(code: u64) -> String {
    match code {
        1 => "float32".to_owned(),
        2 => "uint8".to_owned(),
        3 => "int8".to_owned(),
        4 => "uint16".to_owned(),
        5 => "int16".to_owned(),
        6 => "int32".to_owned(),
        7 => "int64".to_owned(),
        8 => "string".to_owned(),
        9 => "bool".to_owned(),
        10 => "float16".to_owned(),
        11 => "float64".to_owned(),
        12 => "uint32".to_owned(),
        13 => "uint64".to_owned(),
        16 => "bfloat16".to_owned(),
        other => format!("type {other}"),
    }
}

struct Reader<S> {
    source: S,
    at: u64,
}

impl<S: Read + Seek> Reader<S> {
    fn varint(&mut self, end: u64) -> io::Result<u64> {
        let mut value = 0u64;
        for index in 0..10 {
            if self.at >= end {
                return Err(malformed());
            }
            let mut byte = [0u8; 1];
            self.source.read_exact(&mut byte)?;
            self.at += 1;
            value |= u64::from(byte[0] & 0x7f) << (7 * index);
            if byte[0] & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(malformed())
    }

    fn seek(&mut self, to: u64) -> io::Result<()> {
        if to != self.at {
            self.source
                .seek_relative(to.cast_signed() - self.at.cast_signed())?;
            self.at = to;
        }
        Ok(())
    }

    /// Calls `each` with every field of a message that ends at `end`. A
    /// length-delimited field `each` leaves unread is skipped.
    fn message(
        &mut self,
        end: u64,
        mut each: impl FnMut(&mut Self, u32, Value) -> io::Result<()>,
    ) -> io::Result<()> {
        while self.at < end {
            let tag = self.varint(end)?;
            let number = u32::try_from(tag >> 3).map_err(|_| malformed())?;
            let skip = match tag & 7 {
                0 => {
                    let value = self.varint(end)?;
                    each(self, number, Value::Varint(value))?;
                    continue;
                }
                1 => 8,
                5 => 4,
                2 => {
                    let len = self.varint(end)?;
                    let field_end = self
                        .at
                        .checked_add(len)
                        .filter(|&field_end| field_end <= end)
                        .ok_or_else(malformed)?;
                    each(self, number, Value::Len(field_end))?;
                    if self.at > field_end {
                        return Err(malformed());
                    }
                    self.seek(field_end)?;
                    continue;
                }
                _ => return Err(malformed()),
            };
            if self.at + skip > end {
                return Err(malformed());
            }
            self.seek(self.at + skip)?;
        }
        Ok(())
    }

    fn string(&mut self, end: u64) -> io::Result<String> {
        let len = (end - self.at).min(MAX_STRING_BYTES);
        let mut bytes = vec![0u8; usize::try_from(len).map_err(|_| malformed())?];
        self.source.read_exact(&mut bytes)?;
        self.at += len;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn opset(&mut self, end: u64) -> io::Result<(String, i64)> {
        let mut domain = String::new();
        let mut version = 0;
        self.message(end, |r, number, value| {
            match (number, value) {
                (1, Value::Len(end)) => domain = r.string(end)?,
                (2, Value::Varint(v)) => version = v.cast_signed(),
                _ => {}
            }
            Ok(())
        })?;
        Ok((domain, version))
    }

    fn graph(&mut self, end: u64) -> io::Result<Graph> {
        let mut graph = Graph::default();
        self.message(end, |r, number, value| {
            match (number, value) {
                (5, Value::Len(end)) => {
                    // TensorProto.name; the data fields are skipped.
                    r.message(end, |r, number, value| {
                        if let (8, Value::Len(end)) = (number, value) {
                            graph.initializers.push(r.string(end)?);
                        }
                        Ok(())
                    })?;
                }
                (11, Value::Len(end)) => graph.inputs.push(r.value_info(end)?),
                (12, Value::Len(end)) => graph.outputs.push(r.value_info(end)?),
                _ => {}
            }
            Ok(())
        })?;
        Ok(graph)
    }

    fn value_info(&mut self, end: u64) -> io::Result<TensorInfo> {
        let mut info = TensorInfo {
            name: String::new(),
            elem_type: None,
            shape: Vec::new(),
        };
        self.message(end, |r, number, value| {
            match (number, value) {
                (1, Value::Len(end)) => info.name = r.string(end)?,
                // TypeProto.tensor_type
                (2, Value::Len(end)) => r.message(end, |r, number, value| {
                    if let (1, Value::Len(end)) = (number, value) {
                        r.tensor_type(end, &mut info)?;
                    }
                    Ok(())
                })?,
                _ => {}
            }
            Ok(())
        })?;
        Ok(info)
    }

    fn tensor_type(&mut self, end: u64, info: &mut TensorInfo) -> io::Result<()> {
        self.message(end, |r, number, value| {
            match (number, value) {
                (1, Value::Varint(code)) => info.elem_type = Some(elem_type_name(code)),
                // TensorShapeProto.dim
                (2, Value::Len(end)) => r.message(end, |r, number, value| {
                    if let (1, Value::Len(end)) = (number, value) {
                        let mut dim = "?".to_owned();
                        r.message(end, |r, number, value| {
                            match (number, value) {
                                (1, Value::Varint(v)) => dim = v.cast_signed().to_string(),
                                (2, Value::Len(end)) => dim = r.string(end)?,
                                _ => {}
                            }
                            Ok(())
                        })?;
                        info.shape.push(dim);
                    }
                    Ok(())
                })?,
                _ => {}
            }
            Ok(())
        })
    }
}
