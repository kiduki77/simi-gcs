from __future__ import annotations

import shutil
import tomllib
from pathlib import Path

import pytest

from check_vectors import PINS, VECTORS_DIR, check


def _pins() -> dict:
    return tomllib.loads(PINS.read_text(encoding="utf-8"))


def _copy(tmp_path: Path) -> Path:
    copy = tmp_path / "vectors"
    shutil.copytree(VECTORS_DIR, copy)
    return copy


def test_committed_vectors_match_pins() -> None:
    assert check(_pins(), VECTORS_DIR, sources=False) == []


def test_reports_a_changed_byte(tmp_path: Path) -> None:
    vectors = _copy(tmp_path)
    path = vectors / "contract-vectors.json"
    data = bytearray(path.read_bytes())
    data[-2] ^= 1
    path.write_bytes(bytes(data))
    [error] = check(_pins(), vectors, sources=False)
    assert error.startswith("contract-vectors.json: sha256 ")


def test_reports_unpinned_and_missing_files(tmp_path: Path) -> None:
    vectors = _copy(tmp_path)
    (vectors / "vectors-geo.json").rename(vectors / "vectors-geo-2.json")
    assert check(_pins(), vectors, sources=False) == [
        "vectors-geo-2.json: in vectors/ but not pinned",
        "vectors-geo.json: pinned but missing from vectors/",
    ]


@pytest.mark.needs_old_repo
def test_vectors_match_the_old_repos_at_the_pinned_commits() -> None:
    assert check(_pins(), VECTORS_DIR, sources=True) == []
