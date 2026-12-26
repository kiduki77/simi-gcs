"""Exports base Pi3X as `dino.onnx` and `backbone.onnx` (fp16 weights, fp32 inputs and outputs).

    python export_backbone.py --work <dir> --out <models dir>

Both graphs take any view count and any patch grid, so one file serves every resolution rung.
Needs a CUDA device: the fp16 trace runs there.
"""

import argparse
from pathlib import Path

import torch

import pi3x_model

OPSET = 18
DINO_OUTPUTS = ["tokens", "rgb_stats"]
BACKBONE_OUTPUTS = ["point_tokens", "conf_tokens", "local_points", "conf", "rotation",
                    "translation", "metric"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work", required=True)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    model = pi3x_model.load(args.work, "cuda", half=True)
    images = torch.rand(2, 3, 14 * 6, 14 * 8, device="cuda")
    dino = pi3x_model.Dino(model)
    with torch.inference_mode():
        torch.onnx.export(dino, (images,), str(args.out / "dino.onnx"), input_names=["images"],
                          output_names=DINO_OUTPUTS, opset_version=OPSET, dynamo=False,
                          dynamic_axes={"images": {0: "views", 2: "height", 3: "width"},
                                        "tokens": {0: "views", 1: "rows", 2: "columns"},
                                        "rgb_stats": {0: "views", 1: "rows", 2: "columns"}})
        tokens, _ = dino(images)
        grid = {0: "views", 1: "rows", 2: "columns"}
        torch.onnx.export(pi3x_model.Backbone(model), (tokens,), str(args.out / "backbone.onnx"),
                          input_names=["tokens"], output_names=BACKBONE_OUTPUTS,
                          opset_version=OPSET, dynamo=False,
                          dynamic_axes={"tokens": grid, "point_tokens": grid, "conf_tokens": grid,
                                        "local_points": grid, "conf": grid,
                                        "rotation": {0: "views"}, "translation": {0: "views"}})
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
