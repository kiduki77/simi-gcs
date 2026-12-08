//! The walk over a `ModelProto` and the checks of `onnx.checker.check_model`
//! (onnx 1.23.2, `onnx/checker.cc`) that need no shape inference.
//!
//! protobuf fails a load on any malformed nested message, so the walk
//! descends into every message field of the schema, never deeper than
//! protobuf's own recursion limit. A checker rule that fails marks the model
//! invalid and the walk goes on: a parse error further on still wins, as it
//! does when Python loads before it checks.
//!
//! A graph is read twice. Its nodes are checked against the names its
//! inputs and initializers define, and those sit after the nodes in the file.
//!
//! Stricter than the checker, on purpose: a singular message field given
//! twice (protobuf would merge the two), a group, any external tensor, a
//! model-local function, and names that are not UTF-8 where they are shown.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use super::ops::{self, Formal, attribute_type};
use super::schema::{self, Kind, Message};
use super::wire::{Reader, Value};
use super::{MAX_INITIALIZERS, MAX_VALUE_INFOS, TensorInfo, not_onnx, too_large};
use crate::Rejected;

/// protobuf's recursion limit: this many messages may nest below the model.
pub(super) const MAX_DEPTH: u32 = 100;
/// `onnx.IR_VERSION` of onnx 1.23.2.
const MAX_IR_VERSION: i64 = 14;
/// Past this a `names` metadata value is not read: Python gives no names.
pub(super) const MAX_METADATA_NAMES_BYTES: u64 = 200_000;

/// What the names the walk holds may cost in all.
pub const MAX_KEPT_BYTES: u64 = 192 * 1024 * 1024;
/// What one held name costs besides its bytes: its allocation and its slot in
/// a hash set while the set grows.
pub const KEPT_NAME_OVERHEAD: u64 = 128;

pub(super) type Name = Box<[u8]>;

/// The cost of the names held right now.
#[derive(Debug, Default)]
pub(super) struct Budget {
    held: u64,
}

impl Budget {
    fn fits(&self, len: u64) -> Result<u64, Rejected> {
        len.checked_add(KEPT_NAME_OVERHEAD)
            .and_then(|cost| self.held.checked_add(cost))
            .filter(|&held| held <= MAX_KEPT_BYTES)
            .ok_or_else(too_large)
    }

    /// Counts a name of `len` bytes, or refuses it.
    pub(super) fn hold(&mut self, len: u64) -> Result<(), Rejected> {
        self.held = self.fits(len)?;
        Ok(())
    }
}

/// The names one graph defines.
#[derive(Default)]
struct Scope {
    /// Graph inputs and the outputs of the nodes read so far.
    defined: HashSet<Name>,
    initializers: HashSet<Name>,
    sparse_initializers: HashSet<Name>,
}

impl Scope {
    fn has(&self, name: &[u8]) -> bool {
        self.defined.contains(name) || self.has_initializer(name)
    }

    fn has_initializer(&self, name: &[u8]) -> bool {
        self.initializers.contains(name) || self.sparse_initializers.contains(name)
    }

    fn initializer_count(&self) -> usize {
        self.initializers.len() + self.sparse_initializers.len()
    }
}

struct Attribute {
    name: Name,
    /// `AttributeProto.type`, 0 when unset.
    kind: i32,
    /// Bit `t` is set when the value field of attribute type `t` is present.
    used: u32,
    refers: bool,
}

pub(super) enum MetadataValue {
    Text(Vec<u8>),
    TooLong,
}

/// What the walk found.
pub(super) struct Model {
    pub(super) ir_version: i64,
    pub(super) producer: String,
    pub(super) opset: Option<i64>,
    pub(super) inputs: Vec<TensorInfo>,
    pub(super) outputs: Vec<TensorInfo>,
    pub(super) node_count: u64,
    pub(super) names_metadata: Option<MetadataValue>,
    /// A top-level initializer keeps its data outside the file.
    pub(super) external_data: bool,
    /// A checker rule failed.
    pub(super) invalid: bool,
}

pub(super) struct Walker<S> {
    pub(super) reader: Reader<S>,
    pub(super) budget: Budget,
    pub(super) invalid: bool,
    external_data: bool,
    pub(super) ir_version: i64,
    opsets: HashMap<Name, i32>,
    /// The main graph first, then each enclosing subgraph.
    scopes: Vec<Scope>,
    inputs: Vec<TensorInfo>,
    outputs: Vec<TensorInfo>,
    node_count: u64,
}

/// The depth of a message nested in one at `depth`.
pub(super) fn enter(depth: u32) -> Result<u32, Rejected> {
    if depth >= MAX_DEPTH {
        return Err(not_onnx());
    }
    Ok(depth + 1)
}

pub(super) fn text(bytes: Vec<u8>) -> Result<String, Rejected> {
    String::from_utf8(bytes).map_err(|_| not_onnx())
}

/// Reads a whole model of `len` bytes.
pub(super) fn model<S: Read + Seek>(source: S, len: u64) -> Result<Model, Rejected> {
    Walker {
        reader: Reader::new(source),
        budget: Budget::default(),
        invalid: false,
        external_data: false,
        ir_version: 0,
        opsets: HashMap::new(),
        scopes: Vec::new(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        node_count: 0,
    }
    .model(len)
}

impl<S: Read + Seek> Walker<S> {
    /// Reads a name the walk holds on to.
    pub(super) fn held(&mut self, len: u64) -> Result<Name, Rejected> {
        self.budget.hold(len)?;
        Ok(self.reader.bytes(len)?.into_boxed_slice())
    }

    /// Reads a name that is dropped at once. It must still fit the budget.
    fn glance(&mut self, len: u64) -> Result<Vec<u8>, Rejected> {
        self.budget.fits(len)?;
        self.reader.bytes(len)
    }

    /// A length-delimited field the checks do not read: parsed as protobuf
    /// parses it, for its wire format only.
    pub(super) fn other(
        &mut self,
        message: Message,
        number: u32,
        len: u64,
        depth: u32,
    ) -> Result<(), Rejected> {
        let end = self.reader.at + len;
        match schema::field(message, number) {
            Kind::Message(nested) => self.walk(nested, end, enter(depth)?, &mut |_, _| {}),
            Kind::PackedVarint => self.reader.packed_varints(end, |_| {}),
            Kind::PackedFixed(size) if !len.is_multiple_of(size) => Err(not_onnx()),
            Kind::PackedFixed(_) | Kind::Opaque => self.reader.skip(len, end),
        }
    }

    /// Walks a message for its wire format, telling `note` each field.
    pub(super) fn walk(
        &mut self,
        message: Message,
        end: u64,
        depth: u32,
        note: &mut dyn FnMut(u32, Value),
    ) -> Result<(), Rejected> {
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            note(number, value);
            if let Value::Len(len) = value {
                self.other(message, number, len, depth)?;
            }
        }
        Ok(())
    }

    fn model(mut self, end: u64) -> Result<Model, Rejected> {
        let mut ir_version = 0;
        let mut producer = String::new();
        let mut opsets = Vec::new();
        let mut graph = None;
        let mut functions = false;
        let mut metadata_keys = HashSet::new();
        let mut names_metadata = None;
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let at = self.reader.at;
            match (number, value) {
                (1, Value::Varint(v)) => ir_version = v.cast_signed(),
                (2, Value::Len(len)) => producer = text(self.held(len)?.into_vec())?,
                (7, Value::Len(len)) if graph.is_none() => {
                    graph = Some((at, at + len));
                    self.reader.skip(len, end)?;
                }
                (8, Value::Len(len)) => opsets.push(self.opset(at + len)?),
                (14, Value::Len(len)) => {
                    let (key, value) = self.metadata(at + len)?;
                    if names_metadata.is_none() && *key == *b"names" {
                        names_metadata = Some(value);
                    }
                    self.invalid |= !metadata_keys.insert(key);
                }
                (_, Value::Len(len)) => {
                    // A second `graph` would be merged into the first.
                    self.invalid |= number == 7;
                    functions |= number == 25;
                    self.other(Message::Model, number, len, 0)?;
                }
                _ => {}
            }
        }

        self.ir_version = ir_version;
        self.invalid |= !(1..=MAX_IR_VERSION).contains(&ir_version);
        let opset = opsets
            .iter()
            .find(|(domain, _)| matches!(&**domain, b"" | b"ai.onnx"))
            .map(|&(_, version)| version);
        self.invalid |= if ir_version >= 3 {
            opsets.is_empty()
        } else {
            !opsets.is_empty()
        };
        if opsets.is_empty() {
            opsets.push((Name::default(), 1));
        }
        for (domain, version) in opsets {
            let version = i32::try_from(version).unwrap_or_else(|_| {
                self.invalid = true;
                0
            });
            self.opsets.insert(domain, version);
        }
        // Model-local functions are checked from IR version 8 on. That check
        // is not ported, so such a model is refused.
        self.invalid |= functions && ir_version >= 8;

        match graph {
            Some((start, end)) => {
                self.reader.seek(start)?;
                self.graph(start, end, enter(0)?, true)?;
            }
            None => self.invalid = true,
        }
        Ok(Model {
            ir_version,
            producer,
            opset,
            inputs: self.inputs,
            outputs: self.outputs,
            node_count: self.node_count,
            names_metadata,
            external_data: self.external_data,
            invalid: self.invalid,
        })
    }

    /// `OperatorSetIdProto`: domain and version.
    fn opset(&mut self, end: u64) -> Result<(Name, i64), Rejected> {
        let mut domain = Name::default();
        let mut version = 0;
        while self.reader.at < end {
            match self.reader.field(end)? {
                (1, Value::Len(len)) => domain = self.held(len)?,
                (2, Value::Varint(v)) => version = v.cast_signed(),
                (_, Value::Len(len)) => self.reader.skip(len, end)?,
                _ => {}
            }
        }
        Ok((domain, version))
    }

    /// A `metadata_props` entry: its key, held, and its value.
    fn metadata(&mut self, end: u64) -> Result<(Name, MetadataValue), Rejected> {
        let mut key = Name::default();
        let mut value = MetadataValue::Text(Vec::new());
        while self.reader.at < end {
            match self.reader.field(end)? {
                (1, Value::Len(len)) => key = self.held(len)?,
                (2, Value::Len(len)) if len <= MAX_METADATA_NAMES_BYTES => {
                    value = MetadataValue::Text(self.reader.bytes(len)?);
                }
                (2, Value::Len(len)) => {
                    value = MetadataValue::TooLong;
                    self.reader.skip(len, end)?;
                }
                (_, Value::Len(len)) => self.reader.skip(len, end)?,
                _ => {}
            }
        }
        Ok((key, value))
    }

    fn defined(&self, name: &[u8]) -> bool {
        self.scopes.iter().any(|scope| scope.has(name))
    }

    /// `check_graph`. The reader stands at `start`.
    pub(super) fn graph(
        &mut self,
        start: u64,
        end: u64,
        depth: u32,
        main: bool,
    ) -> Result<(), Rejected> {
        let held_before = self.budget.held;
        let mut named = false;
        let mut scope = Scope::default();
        let mut outputs = Vec::new();
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let Value::Len(len) = value else { continue };
            let field_end = self.reader.at + len;
            match number {
                // Nodes wait for the second pass.
                1 => {
                    self.node_count += u64::from(main);
                    self.reader.skip(len, end)?;
                }
                2 => {
                    named = len > 0;
                    self.reader.skip(len, end)?;
                }
                5 | 15 => {
                    if scope.initializer_count() >= MAX_INITIALIZERS {
                        return Err(too_large());
                    }
                    let name = if number == 5 {
                        let tensor = self.tensor(field_end, enter(depth)?, true)?;
                        self.external_data |= main && tensor.external;
                        tensor.name
                    } else {
                        self.sparse_tensor(field_end, enter(depth)?, true)?
                    };
                    match name.filter(|name| !name.is_empty() && !scope.has_initializer(name)) {
                        Some(name) if number == 5 => _ = scope.initializers.insert(name),
                        Some(name) => _ = scope.sparse_initializers.insert(name),
                        None => self.invalid = true,
                    }
                }
                11 | 12 => {
                    if main && self.inputs.len() + self.outputs.len() >= MAX_VALUE_INFOS {
                        return Err(too_large());
                    }
                    let (name, info) = self.value_info(field_end, enter(depth)?, main)?;
                    if number == 11 {
                        self.inputs.extend(info);
                        self.invalid |= !scope.defined.insert(name);
                    } else {
                        self.outputs.extend(info);
                        outputs.push(name);
                    }
                }
                _ => self.other(Message::Graph, number, len, depth)?,
            }
        }
        self.invalid |= !named;
        // Up to IR version 3 every initializer is also a graph input.
        self.invalid |= self.ir_version <= 3
            && !scope
                .initializers
                .iter()
                .all(|name| scope.defined.contains(name));

        self.scopes.push(scope);
        self.reader.seek(start)?;
        while self.reader.at < end {
            match self.reader.field(end)? {
                (1, Value::Len(len)) => {
                    self.node(self.reader.at + len, enter(depth)?, main)?;
                }
                (_, Value::Len(len)) => self.reader.skip(len, end)?,
                _ => {}
            }
        }
        let scope = self.scopes.pop().expect("pushed above");
        self.invalid |= !outputs.iter().all(|name| scope.has(name));
        if main {
            self.inputs
                .retain(|input| !scope.initializers.contains(input.name.as_bytes()));
        } else {
            self.budget.held = held_before;
        }
        Ok(())
    }

    /// `check_node`, the topological order of its inputs, and SSA form of
    /// its outputs.
    fn node(&mut self, end: u64, depth: u32, main: bool) -> Result<(), Rejected> {
        let held_before = self.budget.held;
        let mut inputs = 0u64;
        // Bit `i` is set when input `i` is the empty string.
        let mut empty_inputs = 0u64;
        let mut outputs = Vec::new();
        let mut op_type = Name::default();
        let mut domain = Name::default();
        let mut attributes = Vec::new();
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let Value::Len(len) = value else { continue };
            match number {
                1 => {
                    let name = self.glance(len)?;
                    if name.is_empty() {
                        if inputs < ops::MAX_FORMALS as u64 {
                            empty_inputs |= 1 << inputs;
                        }
                    } else {
                        self.invalid |= !self.defined(&name);
                    }
                    inputs += 1;
                }
                // A subgraph of this node must not see these yet.
                2 => outputs.push(self.held(len)?),
                4 => op_type = self.held(len)?,
                7 => domain = self.held(len)?,
                5 => {
                    let attribute = self.attribute(self.reader.at + len, enter(depth)?, main)?;
                    attributes.push(attribute);
                }
                _ => self.other(Message::Node, number, len, depth)?,
            }
        }

        self.invalid |= op_type.is_empty() || (inputs == 0 && outputs.is_empty());
        let mut names = HashSet::new();
        self.invalid |= !attributes
            .iter()
            .all(|attribute| names.insert(&attribute.name));
        self.invalid |= !self.node_fits_schema(
            &domain,
            &op_type,
            inputs,
            empty_inputs,
            &outputs,
            &attributes,
        );

        self.budget.held = held_before;
        for output in outputs.into_iter().filter(|output| !output.is_empty()) {
            self.budget.hold(output.len() as u64)?;
            if self.defined(&output) {
                self.invalid = true;
            } else {
                let scope = self.scopes.last_mut().expect("a node sits in a graph");
                scope.defined.insert(output);
            }
        }
        Ok(())
    }

    /// The opset import of the node's domain and `OpSchema::Verify`.
    fn node_fits_schema(
        &self,
        domain: &[u8],
        op_type: &[u8],
        inputs: u64,
        empty_inputs: u64,
        outputs: &[Name],
        attributes: &[Attribute],
    ) -> bool {
        let import = self.opsets.get(domain).or_else(|| {
            domain
                .is_empty()
                .then(|| self.opsets.get(b"ai.onnx".as_slice()))?
        });
        let Some(&version) = import else {
            return false;
        };
        if ops::is_experimental(domain, op_type) {
            return true;
        }
        let Some(schema) = ops::schema(domain, op_type, version) else {
            return !ops::is_builtin_domain(domain);
        };
        if schema.deprecated
            || !schema.inputs.contains(&inputs)
            || !schema.outputs.contains(&(outputs.len() as u64))
            || !formals_fit(&schema.input_formals, inputs, |index| {
                empty_inputs >> index & 1 == 1
            })
            || !formals_fit(&schema.output_formals, outputs.len() as u64, |index| {
                outputs[index].is_empty()
            })
        {
            return false;
        }
        let attributes_fit = attributes.iter().all(|attribute| {
            let Some(expected) = schema
                .attributes
                .iter()
                .find(|expected| expected.name.as_bytes() == &*attribute.name)
            else {
                // Two leading underscores mark an implementation detail.
                return attribute.name.starts_with(b"__");
            };
            let needs_field = matches!(
                expected.kind,
                attribute_type::TENSOR
                    | attribute_type::SPARSE_TENSOR
                    | attribute_type::GRAPH
                    | attribute_type::TYPE_PROTO
            );
            attribute.kind == expected.kind
                && (attribute.refers || !needs_field || attribute.used >> expected.kind & 1 == 1)
        });
        attributes_fit
            && schema
                .attributes
                .iter()
                .filter(|expected| expected.required)
                .all(|expected| {
                    attributes
                        .iter()
                        .any(|attribute| *attribute.name == *expected.name.as_bytes())
                })
    }

    /// `check_attribute`.
    fn attribute(&mut self, end: u64, depth: u32, main: bool) -> Result<Attribute, Rejected> {
        use attribute_type as kind;
        let mut name = Name::default();
        let mut declared = None;
        let mut used = 0u32;
        let mut refers = None;
        while self.reader.at < end {
            let (number, value) = self.reader.field(end)?;
            let at = self.reader.at;
            // A singular message given twice would be merged by protobuf.
            let mut singular = |walker: &mut Self, kind: i32| {
                walker.invalid |= used >> kind & 1 == 1;
                used |= 1 << kind;
            };
            match (number, value) {
                (1, Value::Len(len)) => name = self.held(len)?,
                (2, Value::Fixed32) => used |= 1 << kind::FLOAT,
                (3, Value::Varint(_)) => used |= 1 << kind::INT,
                (4, Value::Len(len)) => {
                    used |= 1 << kind::STRING;
                    self.reader.skip(len, end)?;
                }
                (5, Value::Len(len)) => {
                    singular(self, kind::TENSOR);
                    self.tensor(at + len, enter(depth)?, false)?;
                }
                (6, Value::Len(len)) => {
                    singular(self, kind::GRAPH);
                    self.graph(at, at + len, enter(depth)?, false)?;
                }
                (14, Value::Len(len)) => {
                    singular(self, kind::TYPE_PROTO);
                    self.other(Message::Attribute, number, len, depth)?;
                }
                (22, Value::Len(len)) => {
                    singular(self, kind::SPARSE_TENSOR);
                    self.sparse_tensor(at + len, enter(depth)?, false)?;
                }
                (7, Value::Fixed32) => used |= 1 << kind::FLOATS,
                (8, Value::Varint(_)) => used |= 1 << kind::INTS,
                // An empty packed list is no value.
                (7, Value::Len(len)) => {
                    used |= u32::from(len > 0) << kind::FLOATS;
                    self.other(Message::Attribute, number, len, depth)?;
                }
                (8, Value::Len(len)) => {
                    used |= u32::from(len > 0) << kind::INTS;
                    self.other(Message::Attribute, number, len, depth)?;
                }
                (9, Value::Len(len)) => {
                    used |= 1 << kind::STRINGS;
                    self.reader.skip(len, end)?;
                }
                (10, Value::Len(len)) => {
                    used |= 1 << kind::TENSORS;
                    self.tensor(at + len, enter(depth)?, false)?;
                }
                (11, Value::Len(len)) => {
                    used |= 1 << kind::GRAPHS;
                    self.graph(at, at + len, enter(depth)?, false)?;
                }
                (15, Value::Len(len)) => {
                    used |= 1 << kind::TYPE_PROTOS;
                    self.other(Message::Attribute, number, len, depth)?;
                }
                (23, Value::Len(len)) => {
                    used |= 1 << kind::SPARSE_TENSORS;
                    self.sparse_tensor(at + len, enter(depth)?, false)?;
                }
                (20, Value::Varint(v)) => {
                    // A closed enum read as int32: an unknown number leaves it unset.
                    let v = (v as u32).cast_signed();
                    if (0..=kind::MAX).contains(&v) {
                        declared = Some(v);
                    }
                }
                (21, Value::Len(len)) => {
                    refers = Some(len > 0);
                    self.reader.skip(len, end)?;
                }
                (_, Value::Len(len)) => self.other(Message::Attribute, number, len, depth)?,
                _ => {}
            }
        }
        self.invalid |= name.is_empty()
            || (self.ir_version >= 2 && declared.is_none())
            || declared.is_some_and(|declared| used & !(1 << declared) != 0)
            || used.count_ones() > 1
            // In a subgraph an attribute that refers to its parent's holds no value.
            || (!main && refers.is_some() && used != 0);
        Ok(Attribute {
            name,
            kind: declared.unwrap_or(0),
            used,
            refers: refers == Some(true),
        })
    }
}

/// The per-parameter half of `OpSchema::Verify`: a single parameter is not
/// the empty string, and only a variadic last parameter takes extras.
fn formals_fit(formals: &[Formal], count: u64, is_empty: impl Fn(usize) -> bool) -> bool {
    for (index, formal) in formals.iter().enumerate() {
        if index as u64 >= count {
            return true;
        }
        if *formal == Formal::Single && is_empty(index) {
            return false;
        }
    }
    count <= formals.len() as u64 || formals.last() == Some(&Formal::Variadic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_refuses_past_its_cap_exactly() {
        let mut budget = Budget::default();
        let half = MAX_KEPT_BYTES / 2 - KEPT_NAME_OVERHEAD;
        budget.hold(half).unwrap();
        budget.hold(half).unwrap();
        assert_eq!(budget.held, MAX_KEPT_BYTES);
        assert_eq!(budget.hold(0).unwrap_err().reason, "onnx_too_large");
        assert_eq!(budget.held, MAX_KEPT_BYTES, "a refusal counts nothing");

        let mut budget = Budget::default();
        let fill = MAX_KEPT_BYTES - KEPT_NAME_OVERHEAD;
        assert!(Budget::default().hold(fill + 1).is_err());
        assert!(budget.fits(fill).is_ok());
        assert_eq!(budget.held, 0, "fits counts nothing");
        budget.hold(fill).unwrap();
        assert!(budget.fits(0).is_err());
        assert!(Budget::default().hold(u64::MAX).is_err());
    }

    #[test]
    fn nesting_stops_at_the_protobuf_limit() {
        assert_eq!(enter(MAX_DEPTH - 1), Ok(MAX_DEPTH));
        assert_eq!(enter(MAX_DEPTH).unwrap_err().reason, "not_onnx");
    }
}
