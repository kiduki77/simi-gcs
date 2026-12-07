"""Import the old Python GCS backend and write fixture JSON that is byte-stable across runs."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from collections.abc import Callable
from importlib import metadata
from pathlib import Path
from typing import Any

DEFAULT_OLD_GCS = Path("C:/workspace/01_company/gcs/old/dx-sky_gcs")
REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURES_DIR = REPO_ROOT / "parity" / "fixtures"

HEADER_KEYS = ("source", "commit", "tolerance", "generated_by")


def _git(root: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True, text=True).stdout.strip()


def use_old_backend() -> str:
    """Put the old repo on sys.path so `import backend...` resolves, and return its HEAD commit.

    A tree with uncommitted tracked changes is refused because the recorded commit would not describe the code
    that produced the fixture.
    """
    root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    if not (root / "backend" / "__init__.py").is_file():
        raise SystemExit(f"OLD_GCS={root} has no backend package. Point OLD_GCS at a dx-sky_gcs checkout.")
    if _git(root, "status", "--porcelain", "--untracked-files=no"):
        raise SystemExit(f"OLD_GCS={root} has uncommitted changes. Dump only from a clean commit.")
    # The old repo is read-only for us, so its imports must not leave __pycache__ behind.
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(root))
    return _git(root, "rev-parse", "HEAD")


def source_of(fn: Callable[..., Any]) -> str:
    return f"{fn.__module__}.{fn.__qualname__}"


def package_versions(*names: str) -> dict[str, str]:
    return {name: metadata.version(name) for name in names}


def _compact(value: Any) -> str:
    return json.dumps(value, sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":"))


def render_fixture(header: dict[str, Any], cases: list[dict[str, Any]]) -> bytes:
    """Header keys first in HEADER_KEYS order, then `cases` with one compact, key-sorted case per line.

    Floats use Python's shortest round-trip repr, so the same inputs always give the same bytes.
    """
    if tuple(header) != HEADER_KEYS:
        raise ValueError(f"header keys must be exactly {HEADER_KEYS}, got {tuple(header)}")
    lines = ["{"]
    lines += [f"{_compact(key)}:{_compact(value)}," for key, value in header.items()]
    lines.append('"cases":[')
    lines.append(",\n".join(_compact(case) for case in cases))
    lines.append("]")
    lines.append("}")
    return ("\n".join(lines) + "\n").encode("utf-8")


def write_fixture(path: Path, header: dict[str, Any], cases: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(render_fixture(header, cases))
