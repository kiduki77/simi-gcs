"""Dump the old backend's verdict on ONNX models that each exercise one rule of `onnx.checker.check_model`.

The judge is the old `inspect_onnx` (`onnx.load`, the external-data refusal, `onnx.checker.check_model`). The
models are written as protobuf wire bytes so that a failing case differs from a passing one by exactly the
field its rule reads, including encodings `onnx.helper` cannot produce (a truncated field, a split message).

Usage: python parity/fixtures/dump/onnx_checker.py [--out DIR]
"""

from __future__ import annotations

import argparse
import base64
import os
import sys
import tempfile
import types
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

FLOAT, UINT8, INT32, INT64, STRING, BOOL, DOUBLE, UINT32, COMPLEX64 = 1, 2, 6, 7, 8, 9, 11, 12, 14
UINT4, FLOAT6E2M3 = 21, 27
# AttributeProto.AttributeType
A_FLOAT, A_INT, A_STRING, A_TENSOR, A_GRAPH, A_FLOATS, A_INTS, A_TENSORS, A_GRAPHS, A_SPARSE, A_TYPE = 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 13


def varint(value: int) -> bytes:
    value &= (1 << 64) - 1
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if not value:
            out.append(byte)
            return bytes(out)
        out.append(byte | 0x80)


def raw(text: str | bytes) -> bytes:
    return text if isinstance(text, bytes) else text.encode()


def ld(number: int, payload: bytes) -> bytes:
    """A length-delimited field."""
    return varint(number << 3 | 2) + varint(len(payload)) + payload


def vf(number: int, value: int) -> bytes:
    """A varint field."""
    return varint(number << 3) + varint(value)


def f32(number: int, payload: bytes = b"\0\0\0\0") -> bytes:
    return varint(number << 3 | 5) + payload


def model(graph: bytes | None, *, ir: int | None = 8, opsets: tuple[tuple[str, int], ...] = (("", 17),), extra: bytes = b"") -> bytes:
    out = b"" if ir is None else vf(1, ir)
    for domain, version in opsets:
        out += ld(8, (ld(1, raw(domain)) if domain else b"") + vf(2, version))
    return out + (b"" if graph is None else ld(7, graph)) + extra


def graph(body: bytes, name: bytes = b"g") -> bytes:
    return ld(2, name) + body


def node(op: str | None, inputs: tuple[Any, ...] = (), outputs: tuple[Any, ...] = (), attrs: bytes = b"", domain: str | None = None) -> bytes:
    out = b"".join(ld(1, raw(name)) for name in inputs) + b"".join(ld(2, raw(name)) for name in outputs)
    if op is not None:
        out += ld(4, raw(op))
    out += attrs
    if domain is not None:
        out += ld(7, raw(domain))
    return ld(1, out)


def attr(name: str | bytes, kind: int | None, value: bytes = b"") -> bytes:
    return ld(5, ld(1, raw(name)) + value + (b"" if kind is None else vf(20, kind)))


def shape(dims: tuple[Any, ...]) -> bytes:
    return b"".join(ld(1, b"" if dim is None else vf(1, dim) if isinstance(dim, int) else ld(2, raw(dim))) for dim in dims)


def tensor_type(elem: int | None = FLOAT, dims: tuple[Any, ...] | None = (1,)) -> bytes:
    return (b"" if elem is None else vf(1, elem)) + (b"" if dims is None else ld(2, shape(dims)))


def value_info(field: int, name: str | bytes, type_proto: bytes | None = None) -> bytes:
    type_proto = ld(1, tensor_type()) if type_proto is None else type_proto
    return ld(field, ld(1, raw(name)) + ld(2, type_proto))


def graph_input(name: str | bytes, elem: int = FLOAT, dims: tuple[Any, ...] = (1,)) -> bytes:
    return value_info(11, name, ld(1, tensor_type(elem, dims)))


def graph_output(name: str | bytes = "y") -> bytes:
    return value_info(12, name)


def tensor(name: str | bytes | None, dims: tuple[int, ...], data_type: int | None, data: bytes = b"") -> bytes:
    out = b"".join(vf(1, dim) for dim in dims)
    if data_type is not None:
        out += vf(2, data_type)
    if name is not None:
        out += ld(8, raw(name))
    return out + data


def floats(count: int) -> bytes:
    return ld(9, b"\0" * (4 * count))


def packed(number: int, values: tuple[int, ...]) -> bytes:
    return ld(number, b"".join(varint(value) for value in values))


def external(location: str = "weights.bin") -> bytes:
    return ld(13, ld(1, b"location") + ld(2, raw(location))) + vf(14, 1)


def initializer(name: str | bytes | None = "w", dims: tuple[int, ...] = (2,), data_type: int | None = FLOAT, data: bytes | None = None) -> bytes:
    return ld(5, tensor(name, dims, data_type, floats(2) if data is None else data))


def sparse(values: bytes | None, indices: bytes | None, dims: tuple[int, ...]) -> bytes:
    out = b"" if values is None else ld(1, values)
    out += b"" if indices is None else ld(2, indices)
    return out + b"".join(vf(3, dim) for dim in dims)


def sparse_values(count: int = 2, name: str | None = "s") -> bytes:
    return tensor(name, (count,), FLOAT, floats(count))


def sparse_indices(dims: tuple[int, ...], values: tuple[int, ...]) -> bytes:
    return tensor(None, dims, INT64, packed(7, values) if values else b"")


CONST_VALUE = attr("value_float", A_FLOAT, f32(2))
# Constant at opset 1 knows only `value`.
OPSET_1_VALUE = attr("value", A_TENSOR, ld(5, tensor(None, (), FLOAT, floats(1))))
IDENTITY_W = node("Identity", ("w",), ("y",)) + graph_output()


def constant(output: str | bytes = "y", attrs: bytes = CONST_VALUE) -> bytes:
    return node("Constant", (), (output,), attrs)


def minimal(body: bytes = b"", **kw: Any) -> bytes:
    """A model that passes: one Constant feeding the graph output, plus `body`."""
    return model(graph(constant() + graph_output() + body), **kw)


def with_nodes(nodes: bytes, body: bytes = b"", **kw: Any) -> bytes:
    """Graph input `x`, the given nodes, graph output `y`."""
    return model(graph(nodes + graph_input("x") + graph_output() + body), **kw)


def with_initializer(tensor_bytes: bytes, **kw: Any) -> bytes:
    return model(graph(ld(5, tensor_bytes) + IDENTITY_W), **kw)


def with_attr(attribute: bytes, **kw: Any) -> bytes:
    """A custom-domain node carrying `attribute`: no schema, so only the generic attribute rules apply."""
    kw.setdefault("opsets", (("", 17), ("custom", 1)))
    return model(graph(node("Op", (), ("y",), attribute, domain="custom") + graph_output()), **kw)


def with_sparse(sparse_bytes: bytes) -> bytes:
    return model(graph(ld(15, sparse_bytes) + node("Identity", ("x",), ("y",)) + graph_input("x") + graph_output()))


def with_input_type(type_proto: bytes | None) -> bytes:
    declared = ld(11, ld(1, b"x") + (b"" if type_proto is None else ld(2, type_proto)))
    return model(graph(node("Identity", ("x",), ("y",)) + declared + graph_output()))


def branch(body: bytes, output: str = "b", name: bytes = b"branch") -> bytes:
    return graph(body + ld(12, ld(1, raw(output))), name)


def if_node(then_branch: bytes, else_branch: bytes | None = None, output: str = "y") -> bytes:
    else_branch = then_branch if else_branch is None else else_branch
    attrs = attr("then_branch", A_GRAPH, ld(6, then_branch)) + attr("else_branch", A_GRAPH, ld(6, else_branch))
    return node("If", ("c",), (output,), attrs)


def with_if(then_branch: bytes, else_branch: bytes | None = None, before: bytes = b"", after: bytes = b"") -> bytes:
    """Graph inputs `c` (bool) and `x`, nodes `before`, an If over the branches, nodes `after`."""
    body = before + if_node(then_branch, else_branch) + after + graph_input("c", BOOL) + graph_input("x") + graph_output()
    return model(graph(body))


def nested_subgraphs(levels: int) -> bytes:
    inner = graph(constant("y"))
    for level in range(levels):
        inner = graph(node("Op", (), (f"o{level}",), attr("body", A_GRAPH, ld(6, inner)), domain="custom"))
    return model(inner, opsets=(("", 17), ("custom", 1)))


def nested_sequence_type(levels: int) -> bytes:
    """A TypeProto whose tensor type sits `2 * levels + 1` messages below it."""
    type_proto = ld(1, tensor_type(FLOAT, None))
    for _ in range(levels):
        type_proto = ld(4, ld(1, type_proto))
    return type_proto


def malformed_nested_fields() -> list[tuple[str, bytes]]:
    """A malformed payload in every field protobuf parses into: each nested message and each packed list of
    the ONNX schema, read off the `onnx` package's own descriptors.

    Each is reached three ways where the schema allows: through the main graph, through a training graph, and
    through a function. The checker reads only the first, but `onnx.load` parses all three.
    """
    import onnx
    from google.protobuf.descriptor import Descriptor, FieldDescriptor

    fixed = {
        FieldDescriptor.TYPE_FLOAT: 4,
        FieldDescriptor.TYPE_FIXED32: 4,
        FieldDescriptor.TYPE_SFIXED32: 4,
        FieldDescriptor.TYPE_DOUBLE: 8,
        FieldDescriptor.TYPE_FIXED64: 8,
        FieldDescriptor.TYPE_SFIXED64: 8,
    }
    unparsed = (FieldDescriptor.TYPE_STRING, FieldDescriptor.TYPE_BYTES)

    def nested(message: Descriptor) -> list[FieldDescriptor]:
        return [field for field in message.fields if field.type == FieldDescriptor.TYPE_MESSAGE]

    def routes_from(start: Descriptor) -> dict[str, tuple[Descriptor, tuple[int, ...]]]:
        """The shortest run of field numbers from `start` to each message it can hold."""
        found = {start.full_name: (start, ())}
        queue = [start]
        while queue:
            message = queue.pop(0)
            for field in sorted(nested(message), key=lambda field: field.number):
                if field.message_type.full_name not in found:
                    found[field.message_type.full_name] = (field.message_type, (*found[message.full_name][1], field.number))
                    queue.append(field.message_type)
        return found

    def wrap(route: tuple[int, ...], payload: bytes) -> bytes:
        for number in reversed(route):
            payload = ld(number, payload)
        return payload

    model_message = onnx.ModelProto.DESCRIPTOR
    graph_message = onnx.GraphProto.DESCRIPTOR
    contexts = (
        ("graph", (7,), graph_message),
        ("training", (20, 1), graph_message),
        ("function", (25,), onnx.FunctionProto.DESCRIPTOR),
        ("model", (), model_message),
    )
    out = []
    seen: set[str] = set()
    for context, prefix, start in contexts:
        for name, (message, route) in sorted(routes_from(start).items()):
            # The model context is only for what no graph or function holds.
            if context == "model" and name in seen:
                continue
            seen.add(name)
            for field in sorted(message.fields, key=lambda field: field.number):
                if field.type == FieldDescriptor.TYPE_MESSAGE:
                    # A field tag with no value after it.
                    payload = b"\x08"
                elif field.is_repeated and field.type not in unparsed:
                    # A packed list cut short: one byte less than a fixed value, or an unfinished varint.
                    payload = b"\x80" * (fixed.get(field.type, 2) - 1)
                else:
                    continue
                short = name.removeprefix("onnx.")
                out.append((f"malformed_{context}_{short}.{field.name}", wrap((*prefix, *route, field.number), payload)))
            # Fields the schema does not know, of each wire type. The payload would not parse as fields.
            unknown = ld(1000, b"\xff\xff") + vf(1001, 1) + f32(1002) + varint(1003 << 3 | 1) + b"\0" * 8
            out.append((f"unknown_{context}_{name.removeprefix('onnx.')}", wrap((*prefix, *route), unknown)))
    return out


def cases() -> list[tuple[str, bytes]]:
    c: list[tuple[str, bytes]] = []

    def case(case_id: str, data: bytes) -> None:
        c.append((case_id, data))

    good = minimal()
    names = ld(14, ld(1, b"names") + ld(2, b"{0: 'person', 1: 'car'}"))

    # What an accepted inspection reports.
    case("ok_minimal", good)
    case("ok_identity_with_producer_and_names", with_nodes(node("Identity", ("x",), ("y",)), extra=ld(2, b"pytorch") + names))
    case("ok_dynamic_and_unknown_dims", model(graph(node("Identity", ("x",), ("y",)) + graph_input("x", UINT8, ("batch", 3, None, 32)) + graph_output())))
    for elem in range(17, 30):
        case(f"ok_input_elem_type_{elem}", model(graph(node("Identity", ("x",), ("y",)) + graph_input("x", elem) + graph_output())))
    case("ok_class_names_under_another_key", minimal(extra=ld(14, ld(1, b"labels") + ld(2, b"{0: 'person'}"))))
    case("ok_names_metadata_not_first_key", minimal(extra=ld(14, ld(1, b"author") + ld(2, b"me")) + names))

    # The wire format: onnx.load.
    case("wire_truncated_fixed32", good + varint(100 << 3 | 5) + b"\0\0")
    case("wire_length_past_the_end", good + varint(100 << 3 | 2) + varint(10) + b"ab")
    case("wire_length_varint_5_bytes", good + varint(100 << 3 | 2) + b"\x82\x80\x80\x80\x00" + b"ab")
    case("wire_length_varint_6_bytes", good + varint(100 << 3 | 2) + b"\x82\x80\x80\x80\x80\x00" + b"ab")
    case("wire_tag_varint_5_bytes", good + b"\xa0\x86\x80\x80\x00" + b"\x00")
    case("wire_tag_varint_past_32_bits", good + b"\xa0\x86\x80\x80\x10" + b"\x00")
    case("wire_nested_length_past_its_message", good + ld(14, varint(1 << 3 | 2) + varint(5) + b"a"))
    case("wire_type_6", good + varint(100 << 3 | 6))
    case("wire_field_number_zero", good + b"\x00\x00")
    case("wire_field_number_max", good + vf((1 << 29) - 1, 0))
    case("wire_field_number_past_max", good + vf(1 << 29, 0))
    case("wire_varint_10_bytes", good + varint(100 << 3) + b"\xff" * 9 + b"\x7f")
    case("wire_varint_11_bytes", good + varint(100 << 3) + b"\xff" * 10 + b"\x01")
    case("wire_end_group_alone", good + varint(100 << 3 | 4))
    case("wire_unknown_group", good + varint(100 << 3 | 3) + vf(1, 1) + varint(100 << 3 | 4))
    case("wire_known_field_with_another_wire_type", good + vf(7, 5) + ld(1, b"\x08"))
    case("wire_packed_floats_misaligned", with_initializer(tensor("w", (1,), FLOAT, ld(4, b"\0" * 7))))
    case("wire_packed_varint_truncated", with_initializer(tensor("w", (1,), INT64, ld(7, b"\x80"))))
    case("wire_tensor_segment_malformed", with_initializer(tensor("w", (2,), FLOAT, floats(2) + ld(3, b"\x08"))))
    case("wire_training_info_malformed", good + ld(20, ld(1, ld(1, b"\x0a\x05"))))
    case("wire_node_metadata_malformed", model(graph(ld(1, ld(2, b"y") + ld(4, b"Constant") + CONST_VALUE + ld(9, b"\x0a\x05")) + graph_output())))
    case("wire_value_info_type_malformed_in_subgraph", with_if(branch(constant("b") + ld(13, ld(1, b"v") + ld(2, b"\x0a\x05")))))
    case("wire_unpacked_dims_and_float_data", with_initializer(vf(2, FLOAT) + ld(8, b"w") + ld(1, b"\x02") + f32(4) + f32(4)))
    case("depth_subgraphs_32", nested_subgraphs(32))
    case("depth_subgraphs_33", nested_subgraphs(33))
    # Messages below the model: graph, value info, type, then the nested types.
    case("depth_value_info_type_100", model(graph(constant() + graph_output() + ld(13, ld(1, b"v") + ld(2, nested_sequence_type(48))))))
    case("depth_value_info_type_102", model(graph(constant() + graph_output() + ld(13, ld(1, b"v") + ld(2, nested_sequence_type(49))))))
    case("depth_attribute_type_99", with_attr(attr("a", A_TYPE, ld(14, nested_sequence_type(47)))))
    case("depth_attribute_type_101", with_attr(attr("a", A_TYPE, ld(14, nested_sequence_type(48)))))

    # check_model.
    case("model_empty_file", b"")
    case("model_ir_version_zero", minimal(ir=0))
    case("model_ir_version_14", minimal(ir=14))
    case("model_ir_version_15", minimal(ir=15))
    case("model_ir_version_past_32_bits", minimal(ir=(1 << 32) + 8))
    case("model_ir_version_negative", model(graph(constant(attrs=OPSET_1_VALUE) + graph_output()), ir=-1, opsets=()))
    case("model_ir_version_given_twice", good + vf(1, 99))
    case("model_metadata_duplicate_keys", minimal(extra=ld(14, ld(1, b"k") + ld(2, b"a")) * 2))
    case("model_metadata_distinct_keys", minimal(extra=ld(14, ld(1, b"k") + ld(2, b"a")) + ld(14, ld(1, b"l") + ld(2, b"a"))))
    case("model_no_opset_import", minimal(opsets=()))
    case("model_ir_2_with_opset_import", model(graph(constant(attrs=OPSET_1_VALUE) + graph_output()), ir=2))
    case("model_ir_2_without_opset_import", model(graph(constant(attrs=OPSET_1_VALUE) + graph_output()), ir=2, opsets=()))
    case("model_opset_version_past_int32", minimal(opsets=(("", 1 << 31),)))
    case("model_opset_version_far_future", minimal(opsets=(("", 9999),)))
    case("model_opset_version_zero", minimal(opsets=(("", 0),)))
    case("model_opset_domain_twice_last_too_old", minimal(opsets=(("", 17), ("", 1))))
    case("model_opset_domain_twice_last_new", minimal(opsets=(("", 1), ("", 17))))
    case("model_opset_under_ai_onnx", minimal(opsets=(("ai.onnx", 17),)))
    case("model_graph_missing", model(None))
    case("model_graph_given_twice", good + ld(7, b""))
    case("model_graph_given_twice_second_malformed", good + ld(7, b"\x08"))
    case("model_graph_given_twice_same", minimal(extra=ld(7, graph(constant() + graph_output()))))
    case("model_functions_at_ir_8", good + ld(25, ld(1, b"f") + ld(10, b"custom")))
    case("model_functions_at_ir_7", minimal(ir=7, extra=ld(25, ld(1, b"f"))))

    # check_graph and check_value_info.
    case("graph_name_empty", model(graph(constant() + graph_output(), name=b"")))
    case("graph_name_missing", model(constant() + graph_output()))
    case("graph_input_duplicate", with_nodes(node("Identity", ("x",), ("y",)), graph_input("x")))
    case("graph_input_name_empty", with_nodes(node("Identity", ("x",), ("y",)), graph_input("")))
    case("graph_input_without_type", with_input_type(None))
    case("graph_input_type_empty", with_input_type(b""))
    case("graph_input_tensor_without_shape", with_input_type(ld(1, tensor_type(FLOAT, None))))
    case("graph_input_tensor_without_elem_type", with_input_type(ld(1, tensor_type(None, (1,)))))
    case("graph_input_sequence", with_input_type(ld(4, ld(1, ld(1, tensor_type())))))
    case("graph_input_sequence_without_elem_type", with_input_type(ld(4, b"")))
    case("graph_input_optional", with_input_type(ld(9, ld(1, ld(1, tensor_type())))))
    case("graph_input_map", with_input_type(ld(5, vf(1, INT64) + ld(2, ld(1, tensor_type())))))
    case("graph_input_map_without_key_type", with_input_type(ld(5, ld(2, ld(1, tensor_type())))))
    case("graph_input_sparse_tensor", with_input_type(ld(8, tensor_type())))
    case("graph_input_sparse_tensor_without_shape", with_input_type(ld(8, tensor_type(FLOAT, None))))
    case("graph_input_opaque", with_input_type(ld(7, ld(2, b"blob"))))
    case("graph_input_opaque_name_empty", with_input_type(ld(7, ld(2, b""))))
    case("graph_input_opaque_without_name", with_input_type(ld(7, ld(1, b"domain"))))
    case("graph_input_type_last_member_wins", with_input_type(ld(4, ld(1, ld(1, tensor_type()))) + ld(1, tensor_type(UINT8, (2,)))))
    case("graph_output_without_type", model(graph(constant() + ld(12, ld(1, b"y")))))
    case("graph_output_name_empty", minimal(ld(12, ld(2, ld(1, tensor_type())))))
    case("graph_output_not_produced", minimal(graph_output("z")))
    case("graph_output_is_an_initializer", model(graph(initializer() + constant() + graph_output() + graph_output("w"))))
    case("graph_output_is_an_input", with_nodes(node("Identity", ("x",), ("y",)), graph_output("x")))
    case("initializer_ok", with_initializer(tensor("w", (2,), FLOAT, floats(2))))
    case("initializer_without_name", with_initializer(tensor(None, (2,), FLOAT, floats(2))))
    case("initializer_name_empty", with_initializer(tensor("", (2,), FLOAT, floats(2))))
    case("initializer_duplicate", model(graph(initializer() * 2 + IDENTITY_W)))
    case("initializer_ir_3_not_an_input", model(graph(initializer() + IDENTITY_W), ir=3))
    case("sparse_initializer_ir_3_not_an_input", model(graph(ld(15, sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,))) + node("Identity", ("x",), ("y",)) + graph_input("x") + graph_output()), ir=3))
    case("initializer_ir_3_is_an_input", model(graph(initializer() + IDENTITY_W + graph_input("w", FLOAT, (2,)) + graph_input("x")), ir=3))
    case("initializer_ir_4_shadows_an_input", model(graph(initializer() + IDENTITY_W + graph_input("w", FLOAT, (2,)) + graph_input("x")), ir=4))

    # External data.
    case("external_initializer", with_initializer(tensor("w", (2,), FLOAT, external())))
    case("external_initializer_and_invalid_model", with_initializer(tensor("w", (2,), FLOAT, external()), ir=99))
    case("external_initializer_and_parse_error", with_initializer(tensor("w", (2,), FLOAT, external())) + b"\x00\x00")
    case("external_initializer_location_enum_past_32_bits", with_initializer(tensor("w", (2,), FLOAT, floats(2) + vf(14, (1 << 32) + 1))))
    case("external_initializer_location_enum_unknown", with_initializer(tensor("w", (2,), FLOAT, floats(2) + vf(14, 2))))
    case("external_initializer_with_data", with_initializer(tensor("w", (2,), FLOAT, floats(2) + external())))
    case("external_initializer_without_location", with_initializer(tensor("w", (2,), FLOAT, vf(14, 1))))
    case("external_initializer_location_hash", with_initializer(tensor("w", (2,), FLOAT, external("#weights"))))
    case("external_constant_value", minimal(node("Constant", (), ("k",), attr("value", A_TENSOR, ld(5, tensor(None, (2,), FLOAT, external()))))))
    case("external_constant_value_location_hash", minimal(node("Constant", (), ("k",), attr("value", A_TENSOR, ld(5, tensor(None, (2,), FLOAT, external("#weights")))))))
    case("external_attribute_tensors", with_attr(attr("a", A_TENSORS, ld(10, tensor(None, (2,), FLOAT, floats(2))) + ld(10, tensor(None, (2,), FLOAT, external())))))
    case("external_sparse_initializer_values", with_sparse(sparse(tensor("s", (2,), FLOAT, external()), sparse_indices((2,), (0, 3)), (4,))))
    case("external_sparse_initializer_indices", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, external()), (4,))))
    case("external_constant_sparse_value", minimal(node("Constant", (), ("k",), attr("sparse_value", A_SPARSE, ld(22, sparse(tensor(None, (2,), FLOAT, external()), sparse_indices((2,), (0, 3)), (4,)))))))
    case("external_subgraph_initializer", with_if(branch(ld(5, tensor("bw", (2,), FLOAT, external())) + node("Identity", ("bw",), ("b",)))))
    case("external_subgraph_constant", with_if(branch(node("Constant", (), ("b",), attr("value", A_TENSOR, ld(5, tensor(None, (2,), FLOAT, external())))))))
    case("external_graphs_list_initializer", with_attr(attr("a", A_GRAPHS, ld(11, branch(ld(5, tensor("bw", (2,), FLOAT, external())) + node("Identity", ("bw",), ("b",)))))))

    # check_tensor.
    case("tensor_without_data_type", with_initializer(tensor("w", (2,), None, floats(2))))
    case("tensor_data_type_undefined", with_initializer(tensor("w", (2,), 0, floats(2))))
    case("tensor_data_type_past_32_bits", with_initializer(tensor("w", (2,), (1 << 32) + FLOAT, floats(2))))
    case("tensor_two_value_fields", with_initializer(tensor("w", (2,), FLOAT, floats(2) + ld(4, b"\0" * 8))))
    case("tensor_no_elements_with_data", with_initializer(tensor("w", (0,), FLOAT, floats(1))))
    case("tensor_no_elements_no_data", with_initializer(tensor("w", (0,), FLOAT)))
    case("tensor_elements_without_data", with_initializer(tensor("w", (2,), FLOAT)))
    case("tensor_scalar", with_initializer(tensor("w", (), FLOAT, floats(1))))
    case("tensor_negative_dim", with_initializer(tensor("w", (-1,), FLOAT, floats(1))))
    case("tensor_dims_overflow", with_initializer(tensor("w", (1 << 62, 4, 0), FLOAT)))
    case("tensor_packed_dims", with_initializer(ld(1, b"\x02\x01") + vf(2, FLOAT) + ld(8, b"w") + floats(2)))
    case("tensor_packed_dims_data_short", with_initializer(ld(1, b"\x03\x01") + vf(2, FLOAT) + ld(8, b"w") + floats(2)))
    case("tensor_int32_data_unpacked", with_initializer(tensor("w", (2,), INT32, vf(5, 1) + vf(5, 2))))
    case("tensor_int32_data_unpacked_short", with_initializer(tensor("w", (3,), INT32, vf(5, 1) + vf(5, 2))))
    case("tensor_float6_int32_data_unpacked_wide", with_initializer(tensor("w", (2,), FLOAT6E2M3, vf(5, 0x40) + vf(5, 0))))
    case("tensor_int64_data_unpacked", with_initializer(tensor("w", (2,), INT64, vf(7, 1) + vf(7, 2))))
    case("tensor_int64_data_unpacked_short", with_initializer(tensor("w", (3,), INT64, vf(7, 1) + vf(7, 2))))
    case("tensor_double_data_unpacked", with_initializer(tensor("w", (2,), DOUBLE, (varint(10 << 3 | 1) + b"\0" * 8) * 2)))
    case("tensor_double_data_unpacked_short", with_initializer(tensor("w", (3,), DOUBLE, (varint(10 << 3 | 1) + b"\0" * 8) * 2)))
    case("tensor_uint64_data_unpacked", with_initializer(tensor("w", (2,), 13, vf(11, 1) + vf(11, 2))))
    case("tensor_uint64_data_unpacked_short", with_initializer(tensor("w", (3,), 13, vf(11, 1) + vf(11, 2))))
    case("tensor_data_location_external_then_default", with_initializer(tensor("w", (2,), FLOAT, floats(2) + vf(14, 1) + vf(14, 0))))
    case("tensor_empty_raw_beside_typed_data", with_initializer(tensor("w", (2,), FLOAT, ld(9, b"") + ld(4, b"\0" * 8))))
    case("tensor_empty_raw_alone", with_initializer(tensor("w", (2,), FLOAT, ld(9, b""))))
    case("tensor_uint4_raw_two_in_one_byte", with_initializer(tensor("w", (2,), UINT4, ld(9, b"\0"))))
    case("tensor_uint2_raw", with_initializer(tensor("w", (5,), 25, ld(9, b"\0\0"))))
    case("tensor_uint2_raw_four_in_one_byte", with_initializer(tensor("w", (4,), 25, ld(9, b"\0"))))
    case("tensor_uint2_raw_short", with_initializer(tensor("w", (5,), 25, ld(9, b"\0"))))
    case("tensor_uint2_int32_data", with_initializer(tensor("w", (17,), 25, packed(5, (1, 2)))))
    case("tensor_uint2_int32_data_sixteen_in_one", with_initializer(tensor("w", (16,), 25, packed(5, (1,)))))
    case("tensor_uint2_int32_data_short", with_initializer(tensor("w", (17,), 25, packed(5, (1,)))))
    case("tensor_uint4_int32_data_eight_in_one", with_initializer(tensor("w", (8,), UINT4, packed(5, (1,)))))
    case("tensor_uint8_raw_short", with_initializer(tensor("w", (2,), UINT8, ld(9, b"\0"))))
    case("tensor_uint16_raw_short", with_initializer(tensor("w", (2,), 4, ld(9, b"\0" * 3))))
    case("tensor_int64_raw_short", with_initializer(tensor("w", (2,), INT64, ld(9, b"\0" * 15))))
    case("tensor_complex128_raw_short", with_initializer(tensor("w", (1,), 15, ld(9, b"\0" * 15))))
    case("tensor_complex128_two_doubles_each", with_initializer(tensor("w", (1,), 15, ld(10, b"\0" * 16))))
    case("tensor_complex128_short", with_initializer(tensor("w", (1,), 15, ld(10, b"\0" * 8))))
    case("tensor_float6_raw_whole_bytes", with_initializer(tensor("w", (4,), FLOAT6E2M3, ld(9, b"\xff\xff\xff"))))
    case("tensor_float6_raw_whole_bytes_short", with_initializer(tensor("w", (4,), FLOAT6E2M3, ld(9, b"\xff\xff"))))
    case("tensor_float6_raw_one_element", with_initializer(tensor("w", (1,), FLOAT6E2M3, ld(9, b"\x3f"))))
    case("tensor_float6_raw_one_element_padding_set", with_initializer(tensor("w", (1,), FLOAT6E2M3, ld(9, b"\x7f"))))
    case("tensor_float6_raw_three_elements", with_initializer(tensor("w", (3,), FLOAT6E2M3, ld(9, b"\xff\xff\x03"))))
    case("tensor_float6_raw_three_elements_padding_set", with_initializer(tensor("w", (3,), FLOAT6E2M3, ld(9, b"\xff\xff\x07"))))
    case("tensor_float6_raw_three_elements_short", with_initializer(tensor("w", (3,), FLOAT6E2M3, ld(9, b"\xff\xff"))))
    case("tensor_float6_raw_padding_set_past_the_data", with_initializer(tensor("w", (2,), FLOAT6E2M3, ld(9, b"\xff\x0f\xff"))))
    case("tensor_raw_too_small", with_initializer(tensor("w", (3,), FLOAT, floats(2))))
    case("tensor_raw_larger_than_needed", with_initializer(tensor("w", (1,), FLOAT, floats(2))))
    case("tensor_raw_string", with_initializer(tensor("w", (1,), STRING, floats(1))))
    case("tensor_raw_unknown_data_type", with_initializer(tensor("w", (1,), 99, floats(1))))
    case("tensor_typed_unknown_data_type", with_initializer(tensor("w", (1,), 99, ld(4, b"\0" * 4))))
    case("tensor_empty_unknown_data_type", with_initializer(tensor("w", (0,), 99)))
    case("tensor_float_data", with_initializer(tensor("w", (2,), FLOAT, ld(4, b"\0" * 8))))
    case("tensor_float_data_short", with_initializer(tensor("w", (3,), FLOAT, ld(4, b"\0" * 8))))
    case("tensor_float_in_int32_data", with_initializer(tensor("w", (2,), FLOAT, packed(5, (1, 2)))))
    case("tensor_complex64_two_floats_each", with_initializer(tensor("w", (2,), COMPLEX64, ld(4, b"\0" * 16))))
    case("tensor_complex64_short", with_initializer(tensor("w", (2,), COMPLEX64, ld(4, b"\0" * 12))))
    case("tensor_double_data", with_initializer(tensor("w", (2,), DOUBLE, ld(10, b"\0" * 16))))
    case("tensor_double_data_short", with_initializer(tensor("w", (2,), DOUBLE, ld(10, b"\0" * 8))))
    case("tensor_int32_data", with_initializer(tensor("w", (2,), INT32, packed(5, (1, 2)))))
    case("tensor_uint8_in_int32_data_short", with_initializer(tensor("w", (3,), UINT8, packed(5, (1, 2)))))
    case("tensor_int64_data", with_initializer(tensor("w", (2,), INT64, packed(7, (1, 2)))))
    case("tensor_int64_data_short", with_initializer(tensor("w", (3,), INT64, packed(7, (1, 2)))))
    case("tensor_uint32_in_uint64_data", with_initializer(tensor("w", (2,), UINT32, packed(11, (1, 2)))))
    case("tensor_uint32_in_int32_data", with_initializer(tensor("w", (2,), UINT32, packed(5, (1, 2)))))
    case("tensor_string_data", with_initializer(tensor("w", (2,), STRING, ld(6, b"a") + ld(6, b"b"))))
    case("tensor_string_data_short", with_initializer(tensor("w", (2,), STRING, ld(6, b"a"))))
    case("tensor_uint4_packed_in_int32_data", with_initializer(tensor("w", (9,), UINT4, packed(5, (1, 2)))))
    case("tensor_uint4_packed_in_int32_data_short", with_initializer(tensor("w", (9,), UINT4, packed(5, (1,)))))
    case("tensor_uint4_raw", with_initializer(tensor("w", (3,), UINT4, ld(9, b"\0\0"))))
    case("tensor_uint4_raw_short", with_initializer(tensor("w", (3,), UINT4, ld(9, b"\0"))))
    case("tensor_float6_int32_data", with_initializer(tensor("w", (2,), FLOAT6E2M3, packed(5, (0x3F, 0)))))
    case("tensor_float6_int32_data_wide", with_initializer(tensor("w", (2,), FLOAT6E2M3, packed(5, (0x40, 0)))))
    case("tensor_float6_raw", with_initializer(tensor("w", (2,), FLOAT6E2M3, ld(9, b"\xff\x0f"))))
    case("tensor_float6_raw_padding_set", with_initializer(tensor("w", (2,), FLOAT6E2M3, ld(9, b"\xff\x1f"))))
    case("tensor_float6_raw_short", with_initializer(tensor("w", (2,), FLOAT6E2M3, ld(9, b"\xff"))))

    # check_sparse_tensor.
    case("sparse_initializer_linear_indices", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_initializer_coordinate_indices", with_sparse(sparse(sparse_values(), sparse_indices((2, 2), (0, 1, 1, 0)), (2, 2))))
    case("sparse_initializer_raw_indices", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, ld(9, (0).to_bytes(8, "little") + (3).to_bytes(8, "little"))), (4,))))
    case("sparse_initializer_raw_indices_longer_than_needed", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, ld(9, (0).to_bytes(8, "little") + (3).to_bytes(8, "little") + b"\0" * 9)), (4,))))
    case("sparse_initializer_raw_indices_unsorted", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, ld(9, (3).to_bytes(8, "little") + (0).to_bytes(8, "little"))), (4,))))
    case("sparse_packed_dims", with_sparse(ld(1, sparse_values()) + ld(2, sparse_indices((2, 2), (0, 1, 1, 0))) + ld(3, b"\x02\x02")))
    case("sparse_unknown_field", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,)) + ld(100, b"\xff\xff")))
    case("sparse_values_given_twice", with_sparse(ld(1, sparse_values()) + sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_indices_given_twice", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,)) + ld(2, sparse_indices((2,), (0, 3)))))
    case("sparse_indices_unpacked", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, vf(7, 0) + vf(7, 3)), (4,))))
    case("sparse_indices_unpacked_unsorted", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, vf(7, 3) + vf(7, 0)), (4,))))
    case("sparse_indices_two_packed_runs", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, packed(7, (0,)) + packed(7, (3,))), (4,))))
    case("sparse_indices_two_packed_runs_unsorted", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, packed(7, (3,)) + packed(7, (0,))), (4,))))
    case("sparse_empty_with_indices", with_sparse(sparse(tensor("s", (0,), FLOAT), tensor(None, (0,), INT64), (4,))))
    case("sparse_values_rank_2_same_count", with_sparse(sparse(tensor("s", (2, 1), FLOAT, floats(2)), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_values_invalid", with_sparse(sparse(tensor("s", (2,), FLOAT, floats(2) + ld(4, b"\0" * 8)), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_without_dims_one_value", with_sparse(sparse(sparse_values(1), sparse_indices((1,), (0,)), ())))
    case("sparse_dims_negative", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), (-2, -2))))
    case("sparse_indices_int32_raw", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT32, ld(9, (0).to_bytes(8, "little") + (3).to_bytes(8, "little"))), (4,))))
    case("sparse_indices_invalid", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT64, ld(9, (0).to_bytes(8, "little") + (3).to_bytes(8, "little")) + packed(7, (0, 3))), (4,))))
    case("sparse_indices_count_differs_raw", with_sparse(sparse(sparse_values(), tensor(None, (1,), INT64, ld(9, (0).to_bytes(8, "little") + (3).to_bytes(8, "little"))), (4,))))
    case("sparse_coordinates_width_differs_raw", with_sparse(sparse(sparse_values(), tensor(None, (2, 1), INT64, ld(9, b"".join(v.to_bytes(8, "little") for v in (0, 1, 1, 0)))), (2, 2))))
    case("sparse_initializer_no_values", with_sparse(sparse(None, sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_initializer_without_name", with_sparse(sparse(sparse_values(name=None), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_initializer_name_of_an_initializer", model(graph(initializer("s") + ld(15, sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,))) + node("Identity", ("s",), ("y",)) + graph_output())))
    case("sparse_initializer_feeds_a_node", model(graph(ld(15, sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4,))) + node("Identity", ("s",), ("y",)) + graph_output())))
    case("sparse_values_rank_2", with_sparse(sparse(tensor("s", (1, 2), FLOAT, floats(2)), sparse_indices((2,), (0, 3)), (4,))))
    case("sparse_without_dims", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), ())))
    case("sparse_dim_zero", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 3)), (4, 0))))
    case("sparse_no_indices_with_values", with_sparse(sparse(sparse_values(), None, (4,))))
    case("sparse_no_indices_no_values", with_sparse(sparse(tensor("s", (0,), FLOAT), None, (4,))))
    case("sparse_indices_int32", with_sparse(sparse(sparse_values(), tensor(None, (2,), INT32, packed(5, (0, 3))), (4,))))
    case("sparse_indices_rank_3", with_sparse(sparse(sparse_values(), sparse_indices((2, 1, 1), (0, 3)), (4,))))
    case("sparse_indices_count_differs", with_sparse(sparse(sparse_values(), sparse_indices((1,), (0,)), (4,))))
    case("sparse_indices_unsorted", with_sparse(sparse(sparse_values(), sparse_indices((2,), (3, 0)), (4,))))
    case("sparse_indices_repeated", with_sparse(sparse(sparse_values(), sparse_indices((2,), (3, 3)), (4,))))
    case("sparse_indices_out_of_range", with_sparse(sparse(sparse_values(), sparse_indices((2,), (0, 4)), (4,))))
    case("sparse_indices_negative", with_sparse(sparse(sparse_values(), sparse_indices((2,), (-1, 0)), (4,))))
    case("sparse_coordinates_width_differs", with_sparse(sparse(sparse_values(), sparse_indices((2, 1), (0, 1)), (2, 2))))
    case("sparse_coordinates_unsorted", with_sparse(sparse(sparse_values(), sparse_indices((2, 2), (1, 0, 0, 1)), (2, 2))))
    case("sparse_coordinates_out_of_range", with_sparse(sparse(sparse_values(), sparse_indices((2, 2), (0, 1, 1, 2)), (2, 2))))
    case("sparse_constant_value", minimal(node("Constant", (), ("k",), attr("sparse_value", A_SPARSE, ld(22, sparse(sparse_values(name=None), sparse_indices((2,), (0, 3)), (4,)))))))
    case("sparse_constant_value_unsorted", minimal(node("Constant", (), ("k",), attr("sparse_value", A_SPARSE, ld(22, sparse(sparse_values(name=None), sparse_indices((2,), (3, 0)), (4,)))))))

    # Topological order and SSA form.
    two = node("Identity", ("x",), ("m",)) + node("Identity", ("m",), ("y",))
    case("order_chain", with_nodes(two))
    case("order_reversed", with_nodes(node("Identity", ("m",), ("y",)) + node("Identity", ("x",), ("m",))))
    case("order_input_never_defined", with_nodes(node("Identity", ("nowhere",), ("y",))))
    case("order_node_reads_its_own_output", with_nodes(node("Identity", ("y",), ("y",))))
    case("order_optional_input_left_empty", with_nodes(node("Clip", ("x", "", ""), ("y",))))
    case("ssa_output_twice", with_nodes(node("Identity", ("x",), ("y",)) * 2))
    case("ssa_output_twice_in_one_node", with_nodes(node("Split", ("x",), ("y", "y"))))
    case("ssa_output_is_an_input", with_nodes(node("Identity", ("x",), ("y",)) + node("Identity", ("y",), ("x",))))
    case("ssa_output_is_an_initializer", model(graph(initializer() + node("Identity", ("w",), ("y",)) + node("Identity", ("y",), ("w",)) + graph_output())))

    # check_node and OpSchema::Verify.
    case("node_op_type_empty", with_nodes(node("", ("x",), ("y",))))
    case("node_op_type_missing", with_nodes(node(None, ("x",), ("y",))))
    case("node_without_inputs_and_outputs", minimal(node("Identity")))
    case("node_attribute_twice", with_attr(attr("a", A_INT, vf(3, 1)) * 2))
    case("node_op_unknown", with_nodes(node("NoSuchOp", ("x",), ("y",))))
    case("node_op_newer_than_opset", with_nodes(node("Trilu", ("x",), ("y",)), opsets=(("", 13),)))
    case("node_op_at_its_first_opset", with_nodes(node("Trilu", ("x",), ("y",)), opsets=(("", 14),)))
    case("node_op_deprecated", with_nodes(node("Upsample", ("x", "x"), ("y",)), opsets=(("", 10),)))
    case("node_op_before_deprecation", with_nodes(node("Upsample", ("x", "x"), ("y",)), opsets=(("", 9),)))
    case("node_op_experimental", with_nodes(node("ATen", ("x",), ("y",))))
    case("node_domain_ai_onnx", with_nodes(node("Identity", ("x",), ("y",), domain="ai.onnx"), opsets=(("ai.onnx", 17),)))
    case("node_domain_not_imported", with_nodes(node("Op", ("x",), ("y",), domain="custom")))
    case("node_custom_domain", with_nodes(node("Op", ("x",), ("y",), domain="custom"), opsets=(("", 17), ("custom", 1))))
    case("node_ml_domain_op", with_nodes(node("Binarizer", ("x",), ("y",), domain="ai.onnx.ml"), opsets=(("", 17), ("ai.onnx.ml", 3))))
    case("node_ml_domain_unknown_op", with_nodes(node("NoSuchOp", ("x",), ("y",), domain="ai.onnx.ml"), opsets=(("", 17), ("ai.onnx.ml", 3))))
    case("node_training_domain_unknown_op", with_nodes(node("NoSuchOp", ("x",), ("y",), domain="ai.onnx.training"), opsets=(("", 17), ("ai.onnx.training", 1))))
    case("node_preview_training_domain_unknown_op", with_nodes(node("NoSuchOp", ("x",), ("y",), domain="ai.onnx.preview.training"), opsets=(("", 17), ("ai.onnx.preview.training", 1))))
    case("node_preview_training_domain_op_misused", with_nodes(node("Adagrad", ("x",), ("y",), domain="ai.onnx.preview.training"), opsets=(("", 17), ("ai.onnx.preview.training", 1))))
    case("verify_too_few_inputs", with_nodes(node("Add", ("x",), ("y",))))
    case("verify_too_many_inputs", with_nodes(node("Identity", ("x", "x"), ("y",))))
    case("verify_too_many_outputs", with_nodes(node("Identity", ("x",), ("y", "z"))))
    case("verify_single_input_empty", with_nodes(node("Add", ("x", ""), ("y",))))
    case("verify_single_output_empty", with_nodes(node("Identity", ("x",), ("",)) + constant()))
    case("verify_optional_output_empty", with_nodes(node("Dropout", ("x",), ("y", ""))))
    case("verify_variadic_inputs", with_nodes(node("Sum", ("x", "x", "x", "x"), ("y",))))
    case("verify_variadic_input_empty", with_nodes(node("Sum", ("x", "", "x"), ("y",))))
    case("verify_attribute_unknown", with_nodes(node("Identity", ("x",), ("y",), attr("extra", A_INT, vf(3, 1)))))
    case("verify_attribute_internal", with_nodes(node("Identity", ("x",), ("y",), attr("__extra", A_INT, vf(3, 1)))))
    case("verify_attribute_of_another_type", with_nodes(node("Cast", ("x",), ("y",), attr("to", A_FLOAT, f32(2)))))
    case("verify_attribute", with_nodes(node("Cast", ("x",), ("y",), attr("to", A_INT, vf(3, FLOAT)))))
    case("verify_required_attribute_missing", with_nodes(node("Cast", ("x",), ("y",))))
    case("verify_tensor_attribute_without_tensor", minimal(node("Constant", (), ("k",), attr("value", A_TENSOR))))
    case("verify_graph_attribute_without_graph", model(graph(node("If", ("c",), ("y",), attr("then_branch", A_GRAPH) + attr("else_branch", A_GRAPH)) + graph_input("c", BOOL) + graph_output())))
    case("verify_attribute_refers_to_a_parent", minimal(node("Constant", (), ("k",), attr("value", A_TENSOR, ld(21, b"outer")))))

    # check_attribute.
    case("attribute_int", with_attr(attr("a", A_INT, vf(3, 1))))
    case("attribute_name_empty", with_attr(attr("", A_INT, vf(3, 1))))
    case("attribute_without_type", with_attr(attr("a", None, vf(3, 1))))
    # An experimental op has no schema, so only check_attribute reads the attribute.
    case("attribute_without_type_ir_1", model(graph(node("ATen", (), ("y",), attr("a", None, vf(3, 1))) + graph_output()), ir=1, opsets=()))
    case("attribute_without_type_ir_2", model(graph(node("ATen", (), ("y",), attr("a", None, vf(3, 1))) + graph_output()), ir=2, opsets=()))
    case("attribute_type_unknown_enum", with_attr(attr("a", 99, vf(3, 1))))
    case("attribute_type_past_32_bits", with_attr(attr("a", (1 << 32) + A_INT, vf(3, 1))))
    case("attribute_type_undefined_without_value", with_attr(attr("a", 0)))
    case("attribute_type_differs_from_field", with_attr(attr("a", A_FLOAT, vf(3, 1))))
    case("attribute_two_value_fields", with_attr(attr("a", A_INT, vf(3, 1) + f32(2))))
    case("attribute_without_value", with_attr(attr("a", A_INT)))
    case("attribute_floats_unpacked", with_attr(attr("a", A_FLOATS, f32(7) + f32(7))))
    case("attribute_floats_packed", with_attr(attr("a", A_FLOATS, ld(7, b"\0" * 8))))
    case("attribute_ints_packed_empty_with_int", with_attr(attr("a", A_INT, vf(3, 1) + ld(8, b""))))
    case("attribute_ints_packed_with_int", with_attr(attr("a", A_INT, vf(3, 1) + packed(8, (1,)))))
    case("attribute_tensor_invalid", with_attr(attr("a", A_TENSOR, ld(5, tensor(None, (2,), FLOAT)))))
    case("attribute_tensors_one_invalid", with_attr(attr("a", A_TENSORS, ld(10, tensor(None, (1,), FLOAT, floats(1))) + ld(10, tensor(None, (2,), 0, floats(2))))))
    case("attribute_type_proto_unchecked", with_attr(attr("a", A_TYPE, ld(14, b""))))
    case("attribute_ref_name_with_value_in_main_graph", with_attr(attr("a", A_INT, vf(3, 1) + ld(21, b"outer"))))
    case("attribute_ref_name_with_value_in_subgraph", with_if(branch(node("Op", (), ("b",), attr("a", A_INT, vf(3, 1) + ld(21, b"outer")), domain="custom"))))

    # Subgraphs.
    case("subgraph_ok", with_if(branch(constant("b"))))
    case("subgraph_reads_outer_input", with_if(branch(node("Identity", ("x",), ("b",)))))
    case("subgraph_reads_earlier_outer_node", with_if(branch(node("Identity", ("m",), ("b",))), before=node("Identity", ("x",), ("m",))))
    case("subgraph_reads_later_outer_node", with_if(branch(node("Identity", ("m",), ("b",))), after=node("Identity", ("x",), ("m",))))
    case("subgraph_reads_its_own_node_output", with_if(branch(node("Identity", ("y",), ("b",)))))
    case("subgraph_output_shadows_outer_name", with_if(branch(constant("x"), output="x")))
    case("subgraph_names_reused_across_branches", with_if(branch(constant("b")), branch(constant("b"))))
    case("subgraph_name_leaks_to_outer_graph", with_if(branch(constant("b")), after=node("Identity", ("b",), ("z",))))
    case("subgraph_input_shadows_outer_name", with_if(branch(constant("b") + ld(11, ld(1, b"x")))))
    case("subgraph_value_info_without_type", with_if(branch(constant("b") + ld(11, ld(1, b"bi")))))
    case("subgraph_input_name_empty", with_if(branch(constant("b") + ld(11, b""))))
    case("subgraph_name_empty", with_if(branch(constant("b"), name=b"")))
    case("subgraph_output_not_produced", with_if(branch(constant("b"), output="nowhere")))
    case("subgraph_output_from_outer_scope", with_if(branch(b"", output="x")))
    case("subgraph_node_invalid", with_if(branch(node("NoSuchOp", (), ("b",)))))
    case("subgraph_tensor_invalid", with_if(branch(ld(5, tensor("bw", (2,), FLOAT)) + node("Identity", ("bw",), ("b",)))))
    inner_if = node("If", ("c",), ("b",), attr("then_branch", A_GRAPH, ld(6, branch(node("Identity", ("x",), ("bb",)), output="bb"))) + attr("else_branch", A_GRAPH, ld(6, branch(node("Identity", ("m",), ("bb",)), output="bb"))))
    case("subgraph_nested_reads_two_levels_up", with_if(branch(node("Identity", ("x",), ("m",)) + inner_if)))
    inner_bad = node("If", ("c",), ("b",), attr("then_branch", A_GRAPH, ld(6, branch(node("Identity", ("late",), ("bb",)), output="bb"))) + attr("else_branch", A_GRAPH, ld(6, branch(constant("bb"), output="bb"))))
    case("subgraph_nested_reads_later_name", with_if(branch(inner_bad + node("Identity", ("x",), ("late",)))))
    case("subgraph_in_graphs_list_invalid", with_attr(attr("a", A_GRAPHS, ld(11, branch(constant("b"))) + ld(11, branch(node("NoSuchOp", (), ("b",)))))))
    case("subgraph_in_graphs_list", with_attr(attr("a", A_GRAPHS, ld(11, branch(constant("b"))) + ld(11, branch(constant("b"))))))
    c.extend(malformed_nested_fields())
    case("subgraph_given_twice_in_one_attribute", model(graph(node("If", ("c",), ("y",), attr("then_branch", A_GRAPH, ld(6, branch(constant("b"))) + ld(6, b"")) + attr("else_branch", A_GRAPH, ld(6, branch(constant("b"))))) + graph_input("c", BOOL) + graph_output())))
    return c


def _skip_package_inits(root: Path, *names: str) -> None:
    # backend.model_registry/__init__ imports the Postgres adapters and backend.platform.storage/__init__ the
    # database layer. Registering the bare packages lets their submodules import without either.
    for name in names:
        package = types.ModuleType(name)
        package.__path__ = [str(root.joinpath(*name.split(".")))]
        sys.modules[name] = package


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "models")
    args = parser.parse_args()

    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    _skip_package_inits(root, "backend.model_registry", "backend.platform.storage")

    from backend.model_registry.model_package_rejection import PackageRejected
    from backend.model_registry.onnx_inspection import inspect_onnx

    built = cases()
    ids = [case_id for case_id, _ in built]
    if len(set(ids)) != len(ids):
        raise SystemExit("duplicate case id")

    dumped = []
    # The checker resolves external data against the working directory. An empty one holds no such file.
    start = Path.cwd()
    with tempfile.TemporaryDirectory() as work:
        os.chdir(work)
        path = Path(work) / "model.onnx"
        for case_id, data in built:
            path.write_bytes(data)
            entry: dict[str, Any] = {"id": case_id, "input_b64": base64.b64encode(data).decode("ascii")}
            try:
                entry["inspection"] = inspect_onnx(path).to_json()
                entry["rejected"] = None
            except PackageRejected as exc:
                entry["inspection"] = None
                entry["rejected"] = {"stage": exc.stage, "reason": exc.reason}
            dumped.append(entry)
        os.chdir(start)

    header = {
        "source": [source_of(inspect_onnx)],
        "commit": commit,
        "tolerance": {"verdict": "exact"},
        "generated_by": {
            "script": "parity/fixtures/dump/onnx_checker.py",
            "packages": {**package_versions("onnx", "protobuf", "numpy", "ml-dtypes"), "python": sys.version.split()[0]},
        },
    }
    write_fixture(args.out / "onnx_checker.json", header, dumped)


if __name__ == "__main__":
    main()
