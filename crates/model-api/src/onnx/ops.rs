//! The operator schemas `onnx.checker` verifies a node against, read from
//! the table `parity/fixtures/dump/onnx_op_schemas.py` writes out of the
//! `onnx` package (Apache-2.0, see the header of the data file).

use std::collections::HashMap;
use std::sync::OnceLock;

const TABLE: &str = include_str!("../../data/onnx_op_schemas.tsv");

/// How many leading inputs or outputs a node's emptiness is tracked for. No
/// schema declares more formal parameters than this.
pub(super) const MAX_FORMALS: usize = 64;

/// `AttributeProto.AttributeType` numbers the checker reads a field for.
pub(super) mod attribute_type {
    pub(in super::super) const FLOAT: i32 = 1;
    pub(in super::super) const INT: i32 = 2;
    pub(in super::super) const STRING: i32 = 3;
    pub(in super::super) const TENSOR: i32 = 4;
    pub(in super::super) const GRAPH: i32 = 5;
    pub(in super::super) const FLOATS: i32 = 6;
    pub(in super::super) const INTS: i32 = 7;
    pub(in super::super) const STRINGS: i32 = 8;
    pub(in super::super) const TENSORS: i32 = 9;
    pub(in super::super) const GRAPHS: i32 = 10;
    pub(in super::super) const SPARSE_TENSOR: i32 = 11;
    pub(in super::super) const SPARSE_TENSORS: i32 = 12;
    pub(in super::super) const TYPE_PROTO: i32 = 13;
    pub(in super::super) const TYPE_PROTOS: i32 = 14;
    /// The enum is closed: any other number leaves the field unset.
    pub(in super::super) const MAX: i32 = 14;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Formal {
    Single,
    Optional,
    Variadic,
}

#[derive(Debug)]
pub(super) struct Attribute {
    pub(super) name: &'static str,
    pub(super) kind: i32,
    pub(super) required: bool,
}

#[derive(Debug)]
pub(super) struct Schema {
    since_version: i32,
    pub(super) deprecated: bool,
    pub(super) inputs: std::ops::RangeInclusive<u64>,
    pub(super) outputs: std::ops::RangeInclusive<u64>,
    pub(super) input_formals: Vec<Formal>,
    pub(super) output_formals: Vec<Formal>,
    pub(super) attributes: Vec<Attribute>,
}

type Registry = HashMap<&'static str, HashMap<&'static str, Vec<Schema>>>;

fn formals(letters: &str) -> Vec<Formal> {
    letters
        .chars()
        .filter(|&letter| letter != '-')
        .map(|letter| match letter {
            'S' => Formal::Single,
            'O' => Formal::Optional,
            'V' => Formal::Variadic,
            _ => panic!("unknown formal parameter option {letter}"),
        })
        .collect()
}

fn parse() -> Registry {
    let mut registry = Registry::new();
    for line in TABLE.lines().filter(|line| !line.starts_with('#')) {
        let cells: Vec<&'static str> = line.split('\t').collect();
        let &[
            domain,
            op_type,
            since,
            deprecated,
            min_in,
            max_in,
            min_out,
            max_out,
            inputs,
            outputs,
            attributes,
        ] = cells.as_slice()
        else {
            panic!("operator schema row has {} cells", cells.len());
        };
        let number = |cell: &str| cell.parse::<u64>().expect("a count");
        let attributes = attributes
            .split(',')
            .filter(|&attribute| attribute != "-")
            .map(|attribute| {
                let mut parts = attribute.split(':');
                let mut part = || parts.next().expect("name:type:required");
                Attribute {
                    name: part(),
                    kind: part().parse().expect("an attribute type"),
                    required: part() == "1",
                }
            })
            .collect();
        // Rows are sorted, so each operator's versions arrive ascending.
        registry
            .entry(domain)
            .or_default()
            .entry(op_type)
            .or_default()
            .push(Schema {
                since_version: since.parse().expect("a version"),
                deprecated: deprecated == "1",
                inputs: number(min_in)..=number(max_in),
                outputs: number(min_out)..=number(max_out),
                input_formals: formals(inputs),
                output_formals: formals(outputs),
                attributes,
            });
    }
    registry
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(parse)
}

/// `OpSchemaRegistry::Schema`: the newest schema of `op_type` no newer than
/// `version`. The registry files the default domain under `""` only.
pub(super) fn schema(domain: &[u8], op_type: &[u8], version: i32) -> Option<&'static Schema> {
    let domain = std::str::from_utf8(domain).ok()?;
    let op_type = std::str::from_utf8(op_type).ok()?;
    registry()
        .get(domain)?
        .get(op_type)?
        .iter()
        .rev()
        .find(|schema| schema.since_version <= version)
}

/// Domains whose operators must have a schema.
pub(super) fn is_builtin_domain(domain: &[u8]) -> bool {
    matches!(
        domain,
        b"" | b"ai.onnx" | b"ai.onnx.ml" | b"ai.onnx.training"
    )
}

/// `check_is_experimental_op` (onnx/checker.cc): these pass with a warning
/// and no schema check.
pub(super) fn is_experimental(domain: &[u8], op_type: &[u8]) -> bool {
    const EXPERIMENTAL: [&[u8]; 11] = [
        b"ATen",
        b"Affine",
        b"ConstantFill",
        b"Crop",
        b"DynamicSlice",
        b"GRUUnit",
        b"GivenTensorFill",
        b"ImageScaler",
        b"ParametricSoftplus",
        b"Scale",
        b"ScaledTanh",
    ];
    matches!(domain, b"" | b"ai.onnx") && EXPERIMENTAL.contains(&op_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_parses_and_fits_the_node_bookkeeping() {
        let registry = registry();
        let schemas = || registry.values().flat_map(HashMap::values).flatten();
        assert_eq!(schemas().count(), 659);
        for schema in schemas() {
            assert!(schema.input_formals.len() <= MAX_FORMALS);
            assert!(schema.output_formals.len() <= MAX_FORMALS);
            assert!(
                schema
                    .attributes
                    .iter()
                    .all(|attribute| (1..=attribute_type::MAX).contains(&attribute.kind))
            );
        }
    }

    #[test]
    fn lookup_picks_the_newest_schema_at_or_below_the_version() {
        assert!(schema(b"", b"Constant", 0).is_none());
        assert_eq!(schema(b"", b"Constant", 10).unwrap().since_version, 9);
        assert_eq!(schema(b"", b"Constant", 9999).unwrap().since_version, 25);
        assert!(schema(b"", b"Upsample", 10).unwrap().deprecated);
        assert!(schema(b"ai.onnx", b"Constant", 17).is_none());
        assert!(schema(b"", b"NoSuchOp", 17).is_none());
    }
}
