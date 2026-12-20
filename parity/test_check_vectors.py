from __future__ import annotations

import shutil
import tomllib
from pathlib import Path

import pytest

from check_vectors import DEFAULT_DIR, PINS, REPO_ROOT, check

GEO_DIR = "crates/simi-geo/vectors"


def _pins() -> dict:
    return tomllib.loads(PINS.read_text(encoding="utf-8"))


def _copy(tmp_path: Path) -> Path:
    directories = {DEFAULT_DIR, *(entry.get("dir", DEFAULT_DIR) for entry in _pins()["vectors"].values())}
    for directory in directories:
        shutil.copytree(REPO_ROOT / directory, tmp_path / directory)
    return tmp_path


def test_committed_vectors_match_pins() -> None:
    assert check(_pins(), REPO_ROOT, sources=False) == []


def test_reports_a_changed_byte(tmp_path: Path) -> None:
    root = _copy(tmp_path)
    path = root / DEFAULT_DIR / "contract-vectors.json"
    data = bytearray(path.read_bytes())
    data[-2] ^= 1
    path.write_bytes(bytes(data))
    [error] = check(_pins(), root, sources=False)
    assert error.startswith("contract-vectors.json: sha256 ")


def test_reports_unpinned_and_missing_files(tmp_path: Path) -> None:
    root = _copy(tmp_path)
    (root / GEO_DIR / "vectors-geo.json").rename(root / GEO_DIR / "vectors-geo-2.json")
    assert check(_pins(), root, sources=False) == [
        f"{GEO_DIR}/vectors-geo-2.json: on disk but not pinned",
        f"{GEO_DIR}/vectors-geo.json: pinned but missing",
    ]


def test_reports_a_vector_in_the_wrong_directory(tmp_path: Path) -> None:
    root = _copy(tmp_path)
    (root / GEO_DIR / "vectors-geo.json").rename(root / DEFAULT_DIR / "vectors-geo.json")
    assert check(_pins(), root, sources=False) == [f"{DEFAULT_DIR}/vectors-geo.json: pinned in {GEO_DIR}/"]


@pytest.mark.needs_old_repo
def test_vectors_match_the_old_repos_at_the_pinned_commits() -> None:
    assert check(_pins(), REPO_ROOT, sources=True) == []
