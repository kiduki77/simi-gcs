"""Dump mission payload hash bytes from the old backend's RFC 8785 canonicalizer.

Usage: python parity/fixtures/dump/jcs.py [--out DIR]
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
import struct
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture
from float_repr import floats

MODULE = "backend.platform.storage.canonical_json"
PLAN_FIXTURES = (
    "tests/flight_records/fixtures/sitl_px4_x500_gimbal_4220bbdb_plan.json",
    "tests/flight_records/fixtures/sitl_px4_x500_gimbal_4b1a40f7_plan.json",
    "tests/flight_records/fixtures/sitl_px4_x500_gimbal_c75faa09_plan.json",
)

# The old repo's tests/storage/test_canonical_json.py vectors, then the rules each one leaves open.
DOCUMENTS: tuple[Any, ...] = (
    {"b": 1, "a": 2},
    {"a": 2, "b": 1},
    {},
    [],
    [100.0, 1e-7, 1e21, 3.5, -0.0],
    [2, 1],
    {"name": "3구역 순찰"},
    True,
    None,
    False,
    "",
    0,
    -0.0,
    [[], [[]], [[1, [2.5, [{"z": None}]]]]],
    {"b": 1, "B": 2, "가": 3, "a": 4},
    {"": 1, "\U0001f600": 2},
    {"｡": 1, "\U00010000": 2, "é": 3, "e": 4},
    {"s": "a\nb\tc\u0001\u001f\u007f\"\\/ \b\f\r"},
    {"e": "\U0001f600 측량 é"},
    [2**53 - 1, -(2**53 - 1), 9007199254740992.0, 1e16, 123456789012345680.0],
    [1e-6, 1e-7, 1.5e-5, 0.000123, 1e20, 1e21, 5e-324, 1.7976931348623157e308],
    [2**53],
    [-(2**53)],
    {"altitude": 9007199254740993},
)


def _load_old_module(root: Path) -> Any:
    """Load the canonicalizer file alone: its package __init__ pulls in the database layer, which the dump does not need."""
    spec = importlib.util.spec_from_file_location(MODULE, root / "backend/platform/storage/canonical_json.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _document_case(module: Any, document: Any) -> dict[str, Any]:
    try:
        jcs = module.canonical_bytes(document)
    except module.CanonicalizationError as exc:
        return {"document": document, "error": type(exc.__cause__).__name__}
    return {"document": document, "jcs": jcs.decode("utf-8"), "sha256": hashlib.sha256(jcs).hexdigest()}


def _float_case(module: Any, value: float) -> dict[str, Any]:
    bits = struct.unpack("<Q", struct.pack("<d", value))[0]
    return {"bits": f"{bits:016x}", "jcs": module.canonical_bytes(value).decode("utf-8")}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "wire")
    args = parser.parse_args()
    commit = use_old_backend()
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    module = _load_old_module(root)

    plans = [json.loads((root / path).read_text(encoding="utf-8"))["mission"]["payload"] for path in PLAN_FIXTURES]
    cases = [_document_case(module, document) for document in (*DOCUMENTS, *plans)]
    cases += [_float_case(module, value) for value in floats()]

    header = {
        "source": [source_of(module.canonical_bytes)],
        "commit": commit,
        "tolerance": "exact",
        "generated_by": {
            "packages": package_versions("rfc8785"),
            "plans": list(PLAN_FIXTURES),
            "script": "parity/fixtures/dump/jcs.py",
        },
    }
    write_fixture(args.out / "jcs.json", header, cases)


if __name__ == "__main__":
    main()
