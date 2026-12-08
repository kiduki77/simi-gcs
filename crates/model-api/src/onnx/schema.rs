//! The ONNX message layout (`onnx.proto`, IR version 14): which fields hold
//! a nested message or a packed list. protobuf parses those when it loads a
//! model, so a malformed one fails the load wherever it sits. Every other
//! length-delimited field is a string, bytes, or unknown, and is skipped.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Message {
    Model,
    Graph,
    Node,
    Attribute,
    Tensor,
    SparseTensor,
    ValueInfo,
    Type,
    /// `TypeProto.Tensor` and `TypeProto.SparseTensor`.
    TypeTensor,
    /// `TypeProto.Sequence` and `TypeProto.Optional`.
    TypeSequence,
    TypeMap,
    Shape,
    TensorAnnotation,
    TrainingInfo,
    Function,
    NodeDeviceConfiguration,
    ShardingSpec,
    ShardedDim,
    IntIntListEntry,
    /// A message with no nested message or packed list: `StringStringEntryProto`,
    /// `OperatorSetIdProto`, `TensorShapeProto.Dimension`, `TensorProto.Segment`,
    /// `TypeProto.Opaque`, `DeviceConfigurationProto`, `SimpleShardedDimProto`.
    Leaf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Message(Message),
    PackedVarint,
    /// Packed fixed-width values of this many bytes each.
    PackedFixed(u64),
    Opaque,
}

/// What a length-delimited field `number` of `message` holds.
pub(super) fn field(message: Message, number: u32) -> Kind {
    use Kind::{Opaque, PackedFixed, PackedVarint};
    use Message as M;
    let nested = |message| Kind::Message(message);
    match (message, number) {
        (M::Model, 7) => nested(M::Graph),
        (M::Model, 8 | 14 | 26) => nested(M::Leaf),
        (M::Model, 20) => nested(M::TrainingInfo),
        (M::Model, 25) => nested(M::Function),

        (M::Graph, 1) => nested(M::Node),
        (M::Graph, 5) => nested(M::Tensor),
        (M::Graph, 15) => nested(M::SparseTensor),
        (M::Graph, 11..=13) => nested(M::ValueInfo),
        (M::Graph, 14) => nested(M::TensorAnnotation),
        (M::Graph, 16) => nested(M::Leaf),

        (M::Node, 5) => nested(M::Attribute),
        (M::Node, 9) => nested(M::Leaf),
        (M::Node, 10) => nested(M::NodeDeviceConfiguration),

        (M::Attribute, 5 | 10) => nested(M::Tensor),
        (M::Attribute, 6 | 11) => nested(M::Graph),
        (M::Attribute, 14 | 15) => nested(M::Type),
        (M::Attribute, 22 | 23) => nested(M::SparseTensor),
        (M::Attribute, 7) => PackedFixed(4),
        (M::Attribute, 8) => PackedVarint,

        (M::Tensor, 1 | 5 | 7 | 11) => PackedVarint,
        (M::Tensor, 4) => PackedFixed(4),
        (M::Tensor, 10) => PackedFixed(8),
        (M::Tensor, 3 | 13 | 16) => nested(M::Leaf),

        (M::SparseTensor, 1 | 2) => nested(M::Tensor),
        (M::SparseTensor, 3) => PackedVarint,

        (M::ValueInfo, 2) => nested(M::Type),
        (M::ValueInfo, 4) => nested(M::Leaf),

        (M::Type, 1 | 8) => nested(M::TypeTensor),
        (M::Type, 4 | 9) => nested(M::TypeSequence),
        (M::Type, 5) => nested(M::TypeMap),
        (M::Type, 7) => nested(M::Leaf),
        (M::TypeTensor, 2) => nested(M::Shape),
        (M::TypeSequence, 1) => nested(M::Type),
        (M::TypeMap, 2) => nested(M::Type),
        (M::Shape, 1) => nested(M::Leaf),

        (M::TensorAnnotation, 2) => nested(M::Leaf),
        (M::TrainingInfo, 1 | 2) => nested(M::Graph),
        (M::TrainingInfo, 3 | 4) => nested(M::Leaf),

        (M::Function, 7) => nested(M::Node),
        (M::Function, 9 | 14) => nested(M::Leaf),
        (M::Function, 11) => nested(M::Attribute),
        (M::Function, 12) => nested(M::ValueInfo),

        (M::NodeDeviceConfiguration, 2) => nested(M::ShardingSpec),
        (M::ShardingSpec, 2) => PackedVarint,
        (M::ShardingSpec, 3) => nested(M::IntIntListEntry),
        (M::ShardingSpec, 4) => nested(M::ShardedDim),
        (M::ShardedDim, 2) => nested(M::Leaf),
        (M::IntIntListEntry, 2) => PackedVarint,

        _ => Opaque,
    }
}
