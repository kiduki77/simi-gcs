"""Decide whether a pull request can change the outcome of a SITL scenario.

Reads the changed repo-relative paths, one per line, on stdin and prints
`run=true|false` and `reason=...` for $GITHUB_OUTPUT. sitl-e2e.yml skips the
scenarios when nothing here says run.
"""

import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]

SITL_INPUTS = (
    ".github/workflows/sitl-e2e.yml",
    "parity/e2e/",
    "parity/sitl/",
    "parity/observer/",
    "parity/pins.toml",
    "parity/requirements.txt",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".cargo/",
)

# Members that no scenario drives. Only simi-gcs links them, and its own tests
# boot the assembled app. test_affected.py fails if an operational member starts
# depending on one of them.
NOT_OPERATIONAL = frozenset({"crates/assistant", "crates/catalog", "crates/sim-api", "xtask"})

# Paths inside a member that never reach its library, binaries or examples.
TEST_ONLY = ("tests/", "benches/")


def members() -> list[str]:
    return tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["members"]


def why_run(path: str, member_dirs: list[str]) -> str | None:
    if path.startswith(SITL_INPUTS):
        return "SITL input"
    member = next((m for m in member_dirs if path.startswith(m + "/")), None)
    if member is None:
        return "unknown crate" if path.startswith(("crates/", "apps/")) else None
    if member in NOT_OPERATIONAL:
        return None
    inner = path[len(member) + 1 :]
    if inner.startswith(TEST_ONLY) or inner.endswith(".md"):
        return None
    return f"operational crate {member}"


def decide(paths: list[str], member_dirs: list[str]) -> tuple[bool, str]:
    for path in paths:
        why = why_run(path, member_dirs)
        if why is not None:
            return True, f"{path} ({why})"
    return False, f"none of {len(paths)} changed paths can reach a scenario"


def main() -> None:
    paths = [line.strip() for line in sys.stdin if line.strip()]
    run, reason = decide(paths, members())
    print(f"run={str(run).lower()}")
    print(f"reason={reason}")


if __name__ == "__main__":
    main()
