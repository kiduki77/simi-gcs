"""Exports OpenFlyScan's quality head to `models/head.onnx` and writes the Expo West fixture.

    python export_head.py --work <dir>

The fixture `tests/fixtures/expo_west.json` holds upstream's eight sample regions with only
their real views, and `total`, upstream's `expo_west_sample_scores.npy`.
"""

import argparse
import dataclasses
import json

import numpy as np
import torch

from common import CRATE, checkout, short_float

INPUTS = ("point_features", "confidence_features", "dino_features", "pose_geometry_features",
          "quality_geometry_features", "rgb_stats", "query_features", "view_mask")
VIEW_FIELDS = {"point_features": "point", "confidence_features": "confidence",
               "dino_features": "dino", "pose_geometry_features": "pose_geometry",
               "quality_geometry_features": "quality_geometry", "rgb_stats": "rgb_stats"}


class Head(torch.nn.Module):
    def __init__(self, model, inputs_type):
        super().__init__()
        self.model = model
        self.inputs_type = inputs_type

    def forward(self, point_features, confidence_features, dino_features, pose_geometry_features,
                quality_geometry_features, rgb_stats, query_features, view_mask):
        return self.model(self.inputs_type(
            point_features, confidence_features, dino_features, pose_geometry_features,
            quality_geometry_features, rgb_stats, query_features, view_mask))["total"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work", required=True)
    args = parser.parse_args()
    root = checkout("openflyscan", args.work)
    from openflyscan import RegionInputs
    from openflyscan.inference import load_predictor
    from openflyscan.quality_predictor.model import LocalQueryQualityHead

    if [field.name for field in dataclasses.fields(RegionInputs)] != list(INPUTS):
        raise SystemExit("upstream RegionInputs changed")
    model = load_predictor(root / "weights/quality_predictor.pt")
    with np.load(root / "examples/quality_predictor/expo_west_sample_inputs.npz") as archive:
        arrays = {name: archive[name] for name in INPUTS}
    want = np.load(root / "examples/quality_predictor/expo_west_sample_scores.npy")
    tensors = [torch.as_tensor(arrays[name]) for name in INPUTS]
    with torch.inference_mode():
        got = model(RegionInputs(*tensors))["total"].numpy()
    if not np.allclose(got, want, atol=1e-6):
        raise SystemExit(f"PyTorch head {got} is not upstream's {want}")

    # The export traces one path; the shape checks are Python-side and stay in the runner.
    LocalQueryQualityHead._validate = lambda self, inputs: (0, 0)
    out = CRATE / "models/head.onnx"
    out.parent.mkdir(exist_ok=True)
    regions, views = torch.export.Dim("regions"), torch.export.Dim("views")
    shapes = tuple({0: regions} if name == "query_features" else {0: regions, 1: views} for name in INPUTS)
    program = torch.onnx.export(Head(model, RegionInputs), tuple(tensors), input_names=list(INPUTS),
                                output_names=["total"], dynamic_shapes=shapes, dynamo=True,
                                optimize=True, verbose=False)
    program.save(str(out))

    mask = arrays["view_mask"]
    regions = []
    for n in range(mask.shape[0]):
        views = [{field: [short_float(v) for v in arrays[name][n, view]]
                  for name, field in VIEW_FIELDS.items()} for view in np.flatnonzero(mask[n])]
        regions.append({"query": [short_float(v) for v in arrays["query_features"][n]], "views": views})
    fixture = {"views": int(mask.shape[1]), "regions": regions, "total": [short_float(v) for v in want]}
    path = CRATE / "tests/fixtures/expo_west.json"
    path.parent.mkdir(exist_ok=True)
    path.write_text(json.dumps(fixture, separators=(",", ":")) + "\n", newline="\n")
    print(f"wrote {out} and {path}")


if __name__ == "__main__":
    main()
