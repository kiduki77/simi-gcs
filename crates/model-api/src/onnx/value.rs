//! `check_value_info` (onnx/checker.cc) and the tensor type of a graph input
//! or output.

use std::io::{Read, Seek};

use super::schema::Message;
use super::walk::{Name, Walker, enter, text};
use super::wire::Value;
use super::{Dim, MAX_DIMS, TensorInfo, dtype, too_large};
use crate::Rejected;

/// `TypeProto.Tensor` or `TypeProto.SparseTensor`.
#[derive(Default)]
struct TensorType {
    elem_type: Option<i32>,
    shape: Option<Vec<Dim>>,
}

impl<S: Read + Seek> Walker<S> {
    /// A `ValueInfoProto` that ends at `end`: its name, and for the main
    /// graph its tensor type. A subgraph's value info needs only a name.
    pub(super) fn value_info(
        &mut self,
        end: u64,
        depth: u32,
        main: bool,
    ) -> Result<(Name, Option<TensorInfo>), Rejected> {
        let mut name = Name::default();
        let mut tensor = None;
        // The type is one the checker accepts.
        let mut typed = false;
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let Value::Len(len) = value else { continue };
            match number {
                1 => name = self.held(len)?,
                2 if main => {
                    // A singular message given twice would be merged by protobuf.
                    self.invalid |= tensor.is_some();
                    let (accepted, found) = self.type_proto(self.reader.at + len, enter(depth)?)?;
                    typed = accepted;
                    tensor = Some(found);
                }
                _ => self.other(Message::ValueInfo, number, len, depth)?,
            }
        }
        self.invalid |= name.is_empty() || (main && !typed);
        if !main {
            return Ok((name, None));
        }
        let tensor = tensor.unwrap_or_default();
        // The name is held twice: in the graph's scope and in the info.
        self.budget.hold(name.len() as u64)?;
        let info = TensorInfo {
            name: text(name.to_vec())?,
            dtype: dtype(tensor.elem_type.unwrap_or(0)).map(str::to_owned),
            shape: tensor.shape.unwrap_or_default(),
        };
        Ok((name, Some(info)))
    }

    /// A `TypeProto`: whether its fields are the ones `check_value_info`
    /// requires, and its tensor type, empty when it is another kind.
    fn type_proto(&mut self, end: u64, depth: u32) -> Result<(bool, TensorType), Rejected> {
        let mut case = None;
        let mut accepted = false;
        let mut tensor = TensorType::default();
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let Value::Len(len) = value else { continue };
            let field_end = self.reader.at + len;
            if !matches!(number, 1 | 4 | 5 | 7 | 8 | 9) {
                self.other(Message::Type, number, len, depth)?;
                continue;
            }
            // The last member of the oneof wins. The same member given twice
            // would be merged by protobuf.
            self.invalid |= case == Some(number);
            case = Some(number);
            tensor = TensorType::default();
            let depth = enter(depth)?;
            accepted = match number {
                1 | 8 => {
                    let found = self.tensor_type(field_end, depth)?;
                    let complete = found.elem_type.is_some() && found.shape.is_some();
                    if number == 1 {
                        tensor = found;
                    }
                    complete
                }
                // Sequence and optional: `elem_type` is present.
                4 | 9 => {
                    let mut elem_type = false;
                    self.walk(
                        Message::TypeSequence,
                        field_end,
                        depth,
                        &mut |number, value| {
                            elem_type |= matches!((number, value), (1, Value::Len(_)));
                        },
                    )?;
                    elem_type
                }
                // Map: `key_type` and `value_type` are present.
                5 => {
                    let mut key_type = false;
                    let mut value_type = false;
                    self.walk(Message::TypeMap, field_end, depth, &mut |number, value| {
                        key_type |= matches!((number, value), (1, Value::Varint(_)));
                        value_type |= matches!((number, value), (2, Value::Len(_)));
                    })?;
                    key_type && value_type
                }
                // Opaque: `name` is not empty.
                _ => {
                    let mut named = false;
                    self.walk(Message::Leaf, field_end, depth, &mut |number, value| {
                        if let (2, Value::Len(len)) = (number, value) {
                            named = len > 0;
                        }
                    })?;
                    named
                }
            };
        }
        Ok((accepted, tensor))
    }

    fn tensor_type(&mut self, end: u64, depth: u32) -> Result<TensorType, Rejected> {
        let mut found = TensorType::default();
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            match (number, value) {
                (1, Value::Varint(v)) => found.elem_type = Some((v as u32).cast_signed()),
                (2, Value::Len(len)) => {
                    self.invalid |= found.shape.is_some();
                    let shape = self.shape(self.reader.at + len, enter(depth)?)?;
                    found.shape = Some(shape);
                }
                (_, Value::Len(len)) => self.other(Message::TypeTensor, number, len, depth)?,
                _ => {}
            }
        }
        Ok(found)
    }

    /// A `TensorShapeProto`.
    fn shape(&mut self, end: u64, depth: u32) -> Result<Vec<Dim>, Rejected> {
        let mut shape = Vec::new();
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let Value::Len(len) = value else { continue };
            if number != 1 {
                self.other(Message::Shape, number, len, depth)?;
                continue;
            }
            if shape.len() >= MAX_DIMS {
                return Err(too_large());
            }
            enter(depth)?;
            let dim_end = self.reader.at + len;
            let mut dim = Dim::Unknown;
            while self.reader.at < dim_end {
                match self.reader.field(dim_end)? {
                    (1, Value::Varint(v)) => dim = Dim::Value(v.cast_signed()),
                    (2, Value::Len(len)) => dim = Dim::Param(text(self.held(len)?.into_vec())?),
                    (_, Value::Len(len)) => self.reader.skip(len, dim_end)?,
                    _ => {}
                }
            }
            shape.push(dim);
        }
        Ok(shape)
    }
}
