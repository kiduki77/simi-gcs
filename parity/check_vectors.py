"""Check that the vector directories hold exactly the drone wire vectors parity/pins.toml pins.

A vector lives in crates/simi-wire/vectors/ unless its pin names another `dir`, as the geometry
vectors do (crates/simi-geo/vectors/, next to the code they test).

Usage: python parity/check_vectors.py [--sources]

Without flags it compares each vector file's sha256 with pins.toml, which is what CI can do. With
--sources it also reads every pinned path from the old repos at drone_commit and old_gcs_commit
(DRONE_REPO and OLD_GCS, defaulting to the usual checkouts) and requires the same bytes.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import subprocess
import sys
import tomllib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DIR = "crates/simi-wire/vectors"
PINS = REPO_ROOT / "parity" / "pins.toml"
DEFAULT_DRONE_REPO = "C:/workspace/01_company/gcs/old/dx-sky_drone"
DEFAULT_OLD_GCS = "C:/workspace/01_company/gcs/old/dx-sky_gcs"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_show(repo: Path, commit: str, path: str) -> bytes:
    return subprocess.run(["git", "-C", str(repo), "show", f"{commit}:{path}"], check=True, capture_output=True).stdout


def check(pins: dict, root: Path, sources: bool) -> list[str]:
    errors = []
    pinned = pins.get("vectors", {})
    dir_of = {name: entry.get("dir", DEFAULT_DIR) for name, entry in pinned.items()}
    on_disk = {}
    for directory in sorted({DEFAULT_DIR, *dir_of.values()}):
        for path in (root / directory).iterdir():
            if path.is_file():
                on_disk[path.name] = directory
    errors += [f"{on_disk[name]}/{name}: on disk but not pinned" for name in sorted(on_disk.keys() - pinned.keys())]
    errors += [f"{dir_of[name]}/{name}: pinned but missing" for name in sorted(pinned.keys() - on_disk.keys())]
    errors += [
        f"{on_disk[name]}/{name}: pinned in {dir_of[name]}/"
        for name in sorted(pinned.keys() & on_disk.keys())
        if on_disk[name] != dir_of[name]
    ]

    repos = {
        "drone": (Path(os.environ.get("DRONE_REPO", DEFAULT_DRONE_REPO)), pins["drone_commit"]),
        "gcs": (Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS)), pins["old_gcs_commit"]),
    }
    for name in sorted(pinned.keys() & on_disk.keys()):
        entry = pinned[name]
        actual = sha256((root / on_disk[name] / name).read_bytes())
        if actual != entry["sha256"]:
            errors.append(f"{name}: sha256 {actual}, pins.toml says {entry['sha256']}")
        if not sources:
            continue
        for side, (repo, commit) in repos.items():
            if side not in entry:
                continue
            upstream = sha256(git_show(repo, commit, entry[side]))
            if upstream != entry["sha256"]:
                errors.append(f"{name}: {side} {commit[:12]}:{entry[side]} has sha256 {upstream}")
    return errors


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--sources", action="store_true", help="also compare with the old repos at the pinned commits")
    args = parser.parse_args()
    pins = tomllib.loads(PINS.read_text(encoding="utf-8"))
    errors = check(pins, REPO_ROOT, args.sources)
    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        sys.exit(1)
    print(f"{len(pins['vectors'])} vector files match parity/pins.toml" + (" and the old repos" if args.sources else ""))


if __name__ == "__main__":
    main()
