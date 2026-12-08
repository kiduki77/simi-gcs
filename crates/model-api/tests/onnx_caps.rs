//! The caps that bound what an ONNX inspection holds, each at its edge.

use model_api::onnx::{MAX_DIMS, MAX_INITIALIZERS, MAX_VALUE_INFOS};
use model_api::{OnnxInspection, Rejected, inspect_onnx, inspect_onnx_path};

fn varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn field(number: u64, payload: &[u8], out: &mut Vec<u8>) {
    varint(number << 3 | 2, out);
    varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

fn message(fields: &[(u64, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (number, payload) in fields {
        field(*number, payload, &mut out);
    }
    out
}

/// `ir_version` 8 and opset 17 around a graph named `g`.
fn model(graph_fields: &[u8]) -> Vec<u8> {
    let mut graph = message(&[(2, b"g")]);
    graph.extend_from_slice(graph_fields);
    let mut out = vec![0x08, 0x08];
    field(8, &[0x10, 17], &mut out);
    field(7, &graph, &mut out);
    out
}

/// A float `ValueInfoProto` of `dims` dimensions of size 1.
fn value_info(name: &[u8], dims: usize) -> Vec<u8> {
    let shape = message(&vec![(1, &[0x08, 0x01][..]); dims]);
    let mut tensor = vec![0x08, 0x01];
    field(2, &shape, &mut tensor);
    message(&[(1, name), (2, &message(&[(1, &tensor)]))])
}

/// A `Constant` node that writes `output`.
fn constant(output: &[u8]) -> Vec<u8> {
    let mut value = message(&[(1, b"value_float")]);
    value.extend_from_slice(&[0x15, 0, 0, 0, 0, 0xa0, 0x01, 0x01]);
    message(&[(2, output), (4, b"Constant"), (5, &value)])
}

fn reason(data: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.onnx");
    std::fs::write(&path, data).unwrap();
    let reason = |result: Result<OnnxInspection, Rejected>| match result {
        Ok(_) => "accepted".to_owned(),
        Err(rejected) => rejected.reason,
    };
    let from_memory = reason(inspect_onnx(data));
    assert_eq!(from_memory, reason(inspect_onnx_path(&path)));
    from_memory
}

/// A model with `count` empty float initializers named by their number.
fn model_with_initializers(count: usize) -> Vec<u8> {
    let mut graph = Vec::new();
    field(1, &constant(b"y"), &mut graph);
    for index in 0..count as u32 {
        // dims [0], data_type FLOAT, name.
        let mut tensor = vec![0x08, 0x00, 0x10, 0x01];
        field(8, &index.to_le_bytes(), &mut tensor);
        field(5, &tensor, &mut graph);
    }
    field(12, &value_info(b"y", 1), &mut graph);
    model(&graph)
}

#[test]
fn initializers_are_capped() {
    assert_eq!(
        reason(&model_with_initializers(MAX_INITIALIZERS)),
        "accepted"
    );
    assert_eq!(
        reason(&model_with_initializers(MAX_INITIALIZERS + 1)),
        "onnx_too_large"
    );
}

/// A model with `inputs` unused graph inputs and `outputs` graph outputs,
/// each written by its own node.
fn model_with_value_infos(inputs: usize, outputs: usize) -> Vec<u8> {
    let mut graph = Vec::new();
    for index in 0..outputs {
        field(1, &constant(format!("y{index}").as_bytes()), &mut graph);
    }
    for index in 0..inputs {
        field(
            11,
            &value_info(format!("x{index}").as_bytes(), 1),
            &mut graph,
        );
    }
    for index in 0..outputs {
        field(
            12,
            &value_info(format!("y{index}").as_bytes(), 1),
            &mut graph,
        );
    }
    model(&graph)
}

#[test]
fn graph_inputs_and_outputs_are_capped_together() {
    for (inputs, outputs) in [(MAX_VALUE_INFOS - 1, 1), (1, MAX_VALUE_INFOS - 1)] {
        let model = model_with_value_infos(inputs, outputs);
        let inspection = inspect_onnx(&model).unwrap();
        assert_eq!(inspection.inputs.len(), inputs);
        assert_eq!(inspection.outputs.len(), outputs);
        assert_eq!(reason(&model), "accepted");
    }
    for (inputs, outputs) in [(MAX_VALUE_INFOS, 1), (1, MAX_VALUE_INFOS)] {
        assert_eq!(
            reason(&model_with_value_infos(inputs, outputs)),
            "onnx_too_large"
        );
    }
}

#[test]
fn shape_dimensions_are_capped() {
    let with_dims = |dims| {
        let mut graph = Vec::new();
        field(1, &constant(b"y"), &mut graph);
        field(12, &value_info(b"y", dims), &mut graph);
        model(&graph)
    };
    let inspection = inspect_onnx(&with_dims(MAX_DIMS)).unwrap();
    assert_eq!(inspection.outputs[0].shape.len(), MAX_DIMS);
    assert_eq!(reason(&with_dims(MAX_DIMS)), "accepted");
    assert_eq!(reason(&with_dims(MAX_DIMS + 1)), "onnx_too_large");
}

#[test]
fn sparse_tensor_dimensions_are_capped() {
    // An empty sparse initializer `s`: values of shape [0], no indices.
    let with_dims = |dims: usize| {
        let values = message(&[(8, b"s")]);
        let mut values_tensor = vec![0x08, 0x00, 0x10, 0x01];
        values_tensor.extend_from_slice(&values);
        let mut sparse = message(&[(1, &values_tensor)]);
        // Packed and unpacked dimensions count alike.
        let packed = vec![0x01; dims / 2];
        field(3, &packed, &mut sparse);
        for _ in dims / 2..dims {
            sparse.extend_from_slice(&[0x18, 0x01]);
        }
        let mut graph = Vec::new();
        field(1, &constant(b"y"), &mut graph);
        field(15, &sparse, &mut graph);
        field(12, &value_info(b"y", 1), &mut graph);
        model(&graph)
    };
    assert_eq!(reason(&with_dims(MAX_DIMS)), "accepted");
    assert_eq!(reason(&with_dims(MAX_DIMS + 1)), "onnx_too_large");
}

#[test]
fn held_names_are_capped() {
    use model_api::onnx::{KEPT_NAME_OVERHEAD, MAX_KEPT_BYTES};
    // One node writes outputs until their names cost just over the cap.
    let name_len = 8u64;
    let count = MAX_KEPT_BYTES / (KEPT_NAME_OVERHEAD + name_len) + 1;
    let with_outputs = |count: u64| {
        let mut node = Vec::new();
        for index in 0..count {
            field(2, &index.to_le_bytes(), &mut node);
        }
        node.extend_from_slice(&message(&[(4, b"Op"), (7, b"custom")]));
        let mut graph = Vec::new();
        field(1, &node, &mut graph);
        let mut out = model(&graph);
        let mut opset = message(&[(1, b"custom")]);
        opset.extend_from_slice(&[0x10, 0x01]);
        field(8, &opset, &mut out);
        out
    };
    assert_eq!(reason(&with_outputs(count)), "onnx_too_large");
    assert_eq!(reason(&with_outputs(count / 2)), "accepted");
}

#[test]
fn a_names_value_past_the_python_limit_gives_no_class_names() {
    let with_names = |names: &[u8]| {
        let mut graph = Vec::new();
        field(1, &constant(b"y"), &mut graph);
        field(12, &value_info(b"y", 1), &mut graph);
        let mut out = model(&graph);
        field(14, &message(&[(1, b"names"), (2, names)]), &mut out);
        inspect_onnx(&out).unwrap().class_names
    };
    let padded = |len: usize| {
        let mut names = b"['a'".to_vec();
        names.resize(len - 1, b' ');
        names.push(b']');
        names
    };
    assert_eq!(with_names(&padded(200_000)), ["a"]);
    assert!(with_names(&padded(200_001)).is_empty());
}
