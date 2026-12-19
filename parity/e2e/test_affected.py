import tomllib

import pytest

from affected import NOT_OPERATIONAL, REPO, decide, members

MEMBERS = members()


@pytest.mark.parametrize(
    "path",
    [
        "crates/ops-link/src/lib.rs",
        "crates/fleet-agent/examples/agent_probe.rs",
        "crates/simi-mavlink/Cargo.toml",
        "apps/simi-gcs/src/assembly/mod.rs",
        "crates/new-crate/src/lib.rs",
        "Cargo.lock",
        "rust-toolchain.toml",
        "parity/pins.toml",
        "parity/sitl/stacks/px4.toml",
        "parity/e2e/scenarios/goto_loop.py",
        ".github/workflows/sitl-e2e.yml",
    ],
)
def test_runs_for_a_path_that_reaches_a_scenario(path):
    run, reason = decide(["docs/architecture.md", path], MEMBERS)
    assert run, reason
    assert reason.startswith(path)


@pytest.mark.parametrize(
    "path",
    [
        "docs/plan/simi-gcs.md",
        "web/apps/gcs/src/main.tsx",
        "web/packages/api-ops/src/index.ts",
        ".github/workflows/rust.yml",
        ".config/nextest.toml",
        "parity/check_vectors.py",
        "xtask/src/main.rs",
        "crates/catalog/src/lib.rs",
        "crates/ops-link/tests/appendix_a.rs",
        "apps/simi-gcs/tests/links.rs",
        "crates/ops-vehicle/README.md",
    ],
)
def test_skips_a_path_no_scenario_reaches(path):
    run, reason = decide([path], MEMBERS)
    assert not run, reason


def test_skips_an_empty_change():
    assert decide([], MEMBERS)[0] is False


def path_deps(manifest: dict) -> set[str]:
    tables = [manifest]
    tables += manifest.get("target", {}).values()
    found = set()
    for table in tables:
        for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
            for dep in table.get(kind, {}).values():
                if isinstance(dep, dict) and "path" in dep:
                    found.add(dep["path"])
    return found


def test_no_operational_member_depends_on_a_skipped_one():
    for member in MEMBERS:
        if member in NOT_OPERATIONAL or member == "apps/simi-gcs":
            continue
        manifest = tomllib.loads((REPO / member / "Cargo.toml").read_text(encoding="utf-8"))
        deps = {(REPO / member / p).resolve().relative_to(REPO).as_posix() for p in path_deps(manifest)}
        assert not deps & NOT_OPERATIONAL, f"{member} depends on {deps & NOT_OPERATIONAL}; drop them from NOT_OPERATIONAL"


def test_skipped_members_exist():
    assert NOT_OPERATIONAL <= set(MEMBERS)
