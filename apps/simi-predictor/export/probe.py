"""Writes `src/probe.onnx`, the one-node graph the helper loads on CUDA to learn whether a device
is there before it reads any photo.

    python probe.py
"""

import onnx
from onnx import TensorProto, helper

from common import CRATE

graph = helper.make_graph(
    [helper.make_node("Add", ["x", "x"], ["y"])], "probe",
    [helper.make_tensor_value_info("x", TensorProto.FLOAT, [1])],
    [helper.make_tensor_value_info("y", TensorProto.FLOAT, [1])])
model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)], producer_name="simi-predictor")
model.ir_version = 8
onnx.checker.check_model(model)
onnx.save(model, str(CRATE / "src/probe.onnx"))
print("wrote", CRATE / "src/probe.onnx")
