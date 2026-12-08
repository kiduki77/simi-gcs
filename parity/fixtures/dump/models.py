"""Dump the registration check cells the old backend records for an uploaded `.dxmodel` or `.onnx`.

Each case drives the old ModelRegistryService's sync internals (`_prepare_package`, `_start_import`,
`_prepare_import`) on a real CheckBoard, with the board calls and the PackageRejected handling of the async
wrappers around them (`register_package`, `start_import`, `confirm_import`). Storage is left out: the service
is built without its constructor and gets only what those paths touch.

One name is replaced: `gcs_test_inference.run_test_inference` (ONNX Runtime) returns a fixed passed outcome.
The Rust side does not run test inference, so the `test_inference` cell is dropped from every board.

Usage: python parity/fixtures/dump/models.py [--out DIR]
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import os
import random
import sys
import tempfile
import types
import zipfile
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 2121
TRUSTED_SEED = bytes([0x0C]) * 32
UNKNOWN_SEED = bytes([0x0D]) * 32
TRUSTED_KEY_ID = "dxsky-model-test"
UNKNOWN_KEY_ID = "dxsky-model-other"
IMPORT_ID = "0" * 32
SIZE = 32
LABELS = ["person", "car"]
ZIP_TIME = (1980, 1, 1, 0, 0, 0)


def _skip_package_inits(root: Path, *names: str) -> None:
    # backend.model_registry/__init__ imports the Postgres adapters and backend.platform.storage/__init__ the
    # database layer. Registering the bare packages lets their submodules import without either.
    for name in names:
        package = types.ModuleType(name)
        package.__path__ = [str(root.joinpath(*name.split(".")))]
        sys.modules[name] = package


def onnx_model(
    outputs: dict[str, tuple[int, ...]],
    *,
    input_shape: tuple[int | str, ...] = (1, 3, SIZE, SIZE),
    input_dtype: str = "float32",
    extra_inputs: int = 0,
    opset: int = 17,
    names: str | None = None,
    external_initializer: bool = False,
) -> bytes:
    """A graph whose outputs are constants of the declared shapes. Every model passes onnx.checker except the
    external-data one, so no case fails on something only the checker sees."""
    import numpy as np
    import onnx
    from onnx import TensorProto, helper, numpy_helper

    elem = {"float32": TensorProto.FLOAT, "uint8": TensorProto.UINT8}[input_dtype]
    inputs = [helper.make_tensor_value_info("images", elem, list(input_shape))]
    inputs += [helper.make_tensor_value_info(f"extra{i}", elem, list(input_shape)) for i in range(extra_inputs)]
    nodes = [
        helper.make_node("Constant", [], [name], value=numpy_helper.from_array(np.zeros(shape, np.float32), name=f"{name}_value"))
        for name, shape in outputs.items()
    ]
    graph_outputs = [helper.make_tensor_value_info(name, TensorProto.FLOAT, list(shape)) for name, shape in outputs.items()]
    graph = helper.make_graph(nodes, "tiny", inputs, graph_outputs)
    if external_initializer:
        weight = onnx.TensorProto(name="weight", data_type=TensorProto.FLOAT, dims=[4])
        weight.data_location = TensorProto.EXTERNAL
        for key, value in (("location", "weights.bin"), ("offset", "0"), ("length", "16")):
            weight.external_data.add(key=key, value=value)
        graph.initializer.append(weight)
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", opset)], producer_name="simi-parity")
    model.ir_version = 8
    if names is not None:
        helper.set_model_props(model, {"names": names})
    if not external_initializer:
        onnx.checker.check_model(model)
    return model.SerializeToString()


def rfdetr(classes: int = 2, **kwargs: Any) -> bytes:
    return onnx_model({"dets": (1, 10, 4), "labels": (1, 10, classes)}, **kwargs)


def yolo(classes: int = 2, **kwargs: Any) -> bytes:
    return onnx_model({"output0": (1, 4 + classes, 100)}, **kwargs)


def ambiguous() -> bytes:
    # yolo-v8 can read [1, 6, 5], but N is not above 4+C, so the old guess names no adapter.
    return onnx_model({"output0": (1, 6, 5)})


def manifest(adapter: str = "rfdetr-v1", **overrides: Any) -> dict[str, Any]:
    value: dict[str, Any] = {
        "schema_version": "1.0",
        "model_id": "dx.test-detector",
        "display_name": {"ko": "시험 탐지기", "en": "Test Detector"},
        "version": "0.1.0",
        "family": "rf-detr" if adapter == "rfdetr-v1" else "yolo",
        "capability": "camera.detection",
        "input": {
            "modality": "rgb_camera",
            "tensor": "images",
            "shape": [1, 3, SIZE, SIZE],
            "dtype": "float32",
            "layout": "NCHW",
            "color": "RGB",
            "resize": "stretch",
            "normalization": {"scale": 1 / 255},
        },
        "runtime_contract": "dx-detection-v1",
        "output_adapter": adapter,
        "supported_backends": ["onnxruntime", "tensorrt"],
        "precision_hint": "fp16",
        "requirements": {"min_memory_mb": 1024, "min_storage_mb": 50},
        "license": "Apache-2.0",
    }
    value.update(overrides)
    return value


def labels_txt(labels: list[str]) -> bytes:
    return ("\n".join(labels) + "\n").encode("utf-8")


def png_bytes() -> bytes:
    from PIL import Image

    buffer = io.BytesIO()
    Image.new("RGB", (64, 48), (40, 80, 120)).save(buffer, format="PNG")
    return buffer.getvalue()


def zip_bytes(files: dict[str, bytes], compression: int = zipfile.ZIP_STORED) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        for name, data in files.items():
            info = zipfile.ZipInfo(name, date_time=ZIP_TIME)
            info.compress_type = compression
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            archive.writestr(info, data)
    return buffer.getvalue()


def package_files(
    *,
    model: bytes | None = None,
    manifest_value: dict[str, Any] | None = None,
    labels: list[str] | None = None,
) -> dict[str, bytes]:
    return {
        "model.onnx": rfdetr() if model is None else model,
        "manifest.json": json.dumps(manifest() if manifest_value is None else manifest_value, ensure_ascii=False).encode("utf-8"),
        "labels.txt": labels_txt(LABELS if labels is None else labels),
    }


def _upload(received_upload: type, path: Path, data: bytes) -> Any:
    path.write_bytes(data)
    return received_upload(path=path, sha256=hashlib.sha256(data).hexdigest(), size=len(data))


class Drafts:
    """Stands in for ModelArtifactStore. `_start_import` saves the draft; the dump hands the draft to the
    confirm step itself, through the old `_draft_json` / `_draft_from_json` round trip."""

    def save_import(self, import_id: str, path: Path, draft: dict[str, Any]) -> None:
        pass


class RecordingInspector:
    """Keeps the last report the old in-process inspector returned, for the case's inspection and
    manifest_check. A rejection leaves it None."""

    def __init__(self, inner: Any) -> None:
        self.inner = inner
        self.last: Any = None

    def draft(self, *args: Any, **kwargs: Any) -> Any:
        self.last = self.inner.draft(*args, **kwargs)
        return self.last

    def check(self, *args: Any, **kwargs: Any) -> Any:
        self.last = self.inner.check(*args, **kwargs)
        return self.last


def _manifest_check(report: Any) -> dict[str, Any] | None:
    if report is None:
        return None
    return {"classes": report.classes, "warnings": list(report.warnings), "held": list(report.held)}


def _board(board: Any) -> list[dict[str, Any]]:
    return [
        {"key": check.key, "state": check.state, "value": check.value, "detail": check.detail}
        for check in board.snapshot()
        if check.key != "test_inference"
    ]


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "models")
    args = parser.parse_args()

    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    _skip_package_inits(root, "backend.model_registry", "backend.platform.storage")

    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    import backend.model_registry.gcs_test_inference as test_inference
    import backend.model_registry.model_registry_service as registry_service
    import backend.model_registry.registration_checks as checks
    from backend.model_registry.model_inspection_runner import InProcessModelInspector
    from backend.model_registry.model_inspection_worker import run_inspection_request
    from backend.model_registry.model_package_rejection import PackageRejected
    from backend.model_registry.model_upload import ReceivedUpload
    from backend.model_registry.release_digest import release_digest, sha256_hex
    from backend.model_registry.release_signature import TrustedModelKeys, raw_public_bytes

    def stub_test_inference(onnx_path: Path, manifest: Any, test_files: Any, *, label_count: int, declared_classes: int) -> Any:
        return test_inference.TestInferenceOutcome(state="passed", mode="scenes", ms=0.0, detail="stub", failure=None, classes=None)

    # model_inspection_worker imports this name inside run_inspection_request, so patching the module attribute
    # reaches every inspection.
    test_inference.run_test_inference = stub_test_inference

    trusted_key = Ed25519PrivateKey.from_private_bytes(TRUSTED_SEED)
    unknown_key = Ed25519PrivateKey.from_private_bytes(UNKNOWN_SEED)
    trusted = {TRUSTED_KEY_ID: trusted_key.public_key()}
    rng = random.Random(SEED)

    def signed(files: dict[str, bytes], signer: Any, key_id: str, *, digest_of: dict[str, bytes] | None = None) -> dict[str, bytes]:
        # The signature covers the release_digest hex text (release_signature.check_signature).
        source = digest_of or files
        digest = release_digest(
            blob_sha256=sha256_hex(source["model.onnx"]),
            manifest=json.loads(source["manifest.json"]),
            labels=[line.strip() for line in source["labels.txt"].decode("utf-8").splitlines() if line.strip()],
            test_assets={name: sha256_hex(data) for name, data in sorted(source.items()) if name.startswith("test/")},
        )
        signature = {"key_id": key_id, "alg": "ed25519", "sig": base64.b64encode(signer.sign(digest.encode("ascii"))).decode("ascii")}
        return {**files, "signature.json": json.dumps(signature).encode("utf-8")}

    valid_files = package_files()
    test_assets = {
        "test/input.png": png_bytes(),
        "test/expected.json": json.dumps({"boxes": [], "iou_min": 0.5}).encode("utf-8"),
    }
    without_labels = {name: data for name, data in valid_files.items() if name != "labels.txt"}
    other_release = package_files(labels=["person", "bicycle"])
    valid_model = rfdetr()

    dxmodel_cases: list[tuple[str, bytes, dict[str, Any]]] = [
        ("dxmodel_rfdetr_valid", zip_bytes(valid_files), {}),
        ("dxmodel_yolo_valid", zip_bytes(package_files(model=yolo(), manifest_value=manifest("yolo-v8"))), {}),
        ("dxmodel_labels_partial", zip_bytes(package_files(labels=["person"])), {}),
        ("dxmodel_class_count_mismatch", zip_bytes(package_files(labels=["person", "car", "truck"])), {}),
        ("dxmodel_opset_old", zip_bytes(package_files(model=rfdetr(opset=11))), {}),
        ("dxmodel_signed_trusted", zip_bytes(signed(valid_files, trusted_key, TRUSTED_KEY_ID)), trusted),
        ("dxmodel_signed_unknown_key", zip_bytes(signed(valid_files, unknown_key, UNKNOWN_KEY_ID)), trusted),
        (
            "dxmodel_signed_wrong_signature",
            zip_bytes(signed(valid_files, trusted_key, TRUSTED_KEY_ID, digest_of=other_release)),
            trusted,
        ),
        ("dxmodel_not_a_zip", rng.randbytes(256), {}),
        ("dxmodel_missing_labels", zip_bytes(without_labels), {}),
        ("dxmodel_empty_labels", zip_bytes({**valid_files, "labels.txt": b"\n  \n"}), {}),
        ("dxmodel_bad_manifest_field", zip_bytes(package_files(manifest_value=manifest(capability="camera.segmentation"))), {}),
        ("dxmodel_input_name_mismatch", zip_bytes(package_files(manifest_value=manifest(input={**manifest()["input"], "tensor": "input"}))), {}),
        ("dxmodel_dynamic_input", zip_bytes(package_files(model=rfdetr(input_shape=("batch", 3, SIZE, SIZE)))), {}),
        ("dxmodel_two_inputs", zip_bytes(package_files(model=rfdetr(extra_inputs=1))), {}),
        ("dxmodel_external_data", zip_bytes(package_files(model=rfdetr(external_initializer=True))), {}),
        ("dxmodel_adapter_outputs_mismatch", zip_bytes(package_files(model=yolo())), {}),
        ("dxmodel_deflated", zip_bytes(valid_files, zipfile.ZIP_DEFLATED), {}),
        ("dxmodel_path_escape", zip_bytes({**valid_files, "../evil.txt": b"x"}), {}),
        ("dxmodel_model_not_onnx", zip_bytes({**valid_files, "model.onnx": rng.randbytes(256)}), {}),
        (
            "dxmodel_with_test_assets",
            zip_bytes(
                {
                    **package_files(manifest_value=manifest(test={"input": "test/input.png", "expected": "test/expected.json"})),
                    **test_assets,
                }
            ),
            {},
        ),
    ]
    truncated = valid_model[: len(valid_model) // 2]
    draft_cases: list[tuple[str, bytes]] = [
        ("draft_rfdetr", valid_model),
        ("draft_yolo", yolo()),
        ("draft_ambiguous", ambiguous()),
        ("draft_metadata_names", rfdetr(names="{0: 'person', 1: 'car'}")),
        ("draft_uint8_input", rfdetr(input_dtype="uint8")),
        ("draft_nhwc_input", rfdetr(input_shape=(1, SIZE, SIZE, 3))),
        ("draft_opset_old", rfdetr(opset=11)),
        ("draft_unreadable_outputs", onnx_model({"scores": (1, 10)})),
        ("draft_dynamic_input", rfdetr(input_shape=(1, 3, "height", "width"))),
        ("draft_garbage", rng.randbytes(256)),
        ("draft_empty", b""),
        ("draft_truncated", truncated),
    ]

    def confirmation(model_id: str = "dx.imported", labels: list[str] | None = None, adapter: str | None = None, **overrides: Any) -> dict[str, Any]:
        return {
            "model_id": model_id,
            "version": "1.0.0",
            "labels": LABELS if labels is None else labels,
            "output_adapter": adapter,
            "input_overrides": overrides,
        }

    confirm_cases: list[tuple[str, bytes, dict[str, Any]]] = [
        ("confirm_rfdetr", valid_model, confirmation()),
        ("confirm_ambiguous_no_adapter", ambiguous(), confirmation()),
        ("confirm_ambiguous_yolo_adapter", ambiguous(), confirmation(adapter="yolo-v8")),
        ("confirm_bad_model_id", valid_model, confirmation(model_id="Bad Model")),
        ("confirm_letterbox", valid_model, confirmation(resize="letterbox")),
        ("confirm_labels_more_than_classes", valid_model, confirmation(labels=["person", "car", "truck"])),
        ("confirm_no_labels", valid_model, confirmation(labels=["  "])),
    ]

    def service(keys: dict[str, Any]) -> Any:
        svc = object.__new__(registry_service.ModelRegistryService)
        svc.artifacts = Drafts()
        svc.trusted = TrustedModelKeys(keys)
        svc.inspector = RecordingInspector(InProcessModelInspector())
        return svc

    def outcome(rejected: Any) -> dict[str, str] | None:
        return None if rejected is None else {"stage": rejected.stage, "reason": rejected.reason}

    cases: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory() as scratch:
        work_root = Path(scratch)

        for case_id, data, keys in dxmodel_cases:
            work = work_root / case_id
            work.mkdir()
            svc = service(keys)
            board = checks.new_board("dxmodel")
            rejected = digest = None
            try:
                prepared = svc._prepare_package(_upload(ReceivedUpload, work / "upload.dxmodel", data), work / "staging", board, None)
                digest = prepared.release.release_digest
            except PackageRejected as exc:
                checks.fail_rejected(board, "dxmodel", exc)
                rejected = exc
            report = svc.inspector.last
            cases.append(
                {
                    "id": case_id,
                    "flow": "dxmodel",
                    "input_b64": base64.b64encode(data).decode("ascii"),
                    "trusted_keys": {key_id: base64.b64encode(raw_public_bytes(key)).decode("ascii") for key_id, key in keys.items()},
                    "rejected": outcome(rejected),
                    "board": _board(board),
                    "inspection": None if report is None else report.inspection.to_json(),
                    "manifest_check": _manifest_check(report),
                    "release_digest": digest,
                }
            )

        def start_import(svc: Any, upload: Any, work: Path) -> tuple[Any, Any, Any]:
            board = checks.new_board("onnx")
            try:
                checks.onnx_upload_cells(board)
                draft = svc._start_import(upload, "model.onnx", work / "draft-staging", IMPORT_ID, board)
            except PackageRejected as exc:
                checks.fail_rejected(board, "onnx", exc)
                return board, None, exc
            return board, draft, None

        for case_id, data in draft_cases:
            work = work_root / case_id
            work.mkdir()
            svc = service({})
            board, draft, rejected = start_import(svc, _upload(ReceivedUpload, work / "upload.onnx", data), work)
            report = svc.inspector.last
            cases.append(
                {
                    "id": case_id,
                    "flow": "onnx_draft",
                    "input_b64": base64.b64encode(data).decode("ascii"),
                    "trusted_keys": {},
                    "rejected": outcome(rejected),
                    "board": _board(board),
                    "inspection": None if report is None else report.inspection.to_json(),
                    "manifest_check": None if report is None else _manifest_check(report.check),
                    "release_digest": None,
                    "suggested_adapter": None if draft is None else draft.suggested_adapter,
                    "manifest_draft": None if draft is None else draft.manifest_draft,
                    "labels": None if draft is None else list(draft.labels),
                }
            )

        for case_id, data, confirm in confirm_cases:
            work = work_root / case_id
            work.mkdir()
            svc = service({})
            upload = _upload(ReceivedUpload, work / "upload.onnx", data)
            _draft_board, draft, draft_rejected = start_import(svc, upload, work)
            if draft_rejected is not None:
                raise SystemExit(f"{case_id}: the draft step was rejected ({draft_rejected.reason}); a confirm case needs a draft")
            draft = registry_service._draft_from_json(registry_service._draft_json(draft))
            svc.inspector.last = None
            board = checks.new_board("onnx")
            board.reset()
            board.set("file_format", "passed", "onnx")
            rejected = digest = None
            try:
                prepared = svc._prepare_import(
                    upload.path,
                    draft,
                    registry_service.ImportConfirmation(**confirm),
                    work / "confirm-staging",
                    board,
                )
                digest = prepared.release.release_digest
            except PackageRejected as exc:
                checks.fail_rejected(board, "onnx", exc)
                rejected = exc
            report = svc.inspector.last
            cases.append(
                {
                    "id": case_id,
                    "flow": "onnx_confirm",
                    "input_b64": base64.b64encode(data).decode("ascii"),
                    "trusted_keys": {},
                    "confirmation": confirm,
                    "rejected": outcome(rejected),
                    "board": _board(board),
                    "inspection": None if report is None else report.inspection.to_json(),
                    "manifest_check": _manifest_check(report),
                    "release_digest": digest,
                }
            )

    header = {
        "source": [
            source_of(registry_service.ModelRegistryService._prepare_package),
            source_of(registry_service.ModelRegistryService._start_import),
            source_of(registry_service.ModelRegistryService._prepare_import),
            source_of(registry_service.ModelRegistryService._checked_release),
            source_of(checks.onnx_upload_cells),
            source_of(checks.fail_rejected),
            source_of(run_inspection_request),
        ],
        "commit": commit,
        "tolerance": {"board": "exact"},
        "generated_by": {
            "script": "parity/fixtures/dump/models.py",
            "seed": SEED,
            "seeds": {"trusted_ed25519": TRUSTED_SEED.hex(), "unknown_ed25519": UNKNOWN_SEED.hex()},
            "packages": {**package_versions("onnx", "protobuf", "numpy", "pillow", "cryptography"), "python": sys.version.split()[0]},
            "replaced": (
                "backend.model_registry.gcs_test_inference.run_test_inference returns "
                "passed/scenes/0 ms/detail 'stub' instead of running ONNX Runtime; "
                "the test_inference cell is dropped from every board"
            ),
        },
    }
    write_fixture(args.out / "registration_checks.json", header, cases)


if __name__ == "__main__":
    main()
