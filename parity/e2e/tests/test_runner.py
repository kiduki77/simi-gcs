"""The runner turns anything that did not really run into a failed exit."""

from __future__ import annotations

import os
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

RUNNER = Path(__file__).resolve().parents[1] / "runner.py"


def _run(args: list[str], junit: Path, **env: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(RUNNER), *args, "--junit", str(junit)],
                          capture_output=True, encoding="utf-8", errors="replace", timeout=300,
                          env={**os.environ, **env}, check=False)


def _totals(junit: Path) -> dict[str, int]:
    suite = ET.parse(junit).getroot()
    suite = suite if suite.tag == "testsuite" else suite.find("testsuite")
    return {k: int(suite.get(k, 0)) for k in ("tests", "failures", "errors", "skipped")}


def test_runner_fails_on_skip(tmp_path):
    junit = tmp_path / "junit.xml"
    proc = _run(["harness_smoke"], junit, DOCKER_HOST="tcp://127.0.0.1:1", SIMI_SITL_STACKS="ardupilot")
    assert proc.returncode == 1, proc.stdout + proc.stderr
    totals = _totals(junit)
    assert totals["skipped"] == 0 and totals["failures"] + totals["errors"] == totals["tests"] == 1, totals
    assert "Docker is not available" in junit.read_text(encoding="utf-8")


def test_runner_deselects_tests_of_unselected_stacks(tmp_path):
    junit = tmp_path / "junit.xml"
    proc = _run(["harness_smoke", "g1_handshake"], junit, DOCKER_HOST="tcp://127.0.0.1:1",
                SIMI_SITL_STACKS="ardupilot")
    assert "1 deselected" in proc.stdout, proc.stdout + proc.stderr
    assert "g1_handshake.py::test_pairs_and_verifies_signed_health[agent] (stack agent)" in proc.stdout, proc.stdout
    assert "Not run, counted as failure:" not in proc.stdout
    assert _totals(junit)["tests"] == 1


def test_runner_counts_skip_and_xfail_as_failure(tmp_path):
    scenario = tmp_path / "not_run.py"
    scenario.write_text(
        "import pytest\n"
        "def test_skipped():\n    pytest.skip('precondition missing')\n"
        "@pytest.mark.xfail(reason='known broken')\n"
        "def test_xfailed():\n    assert False\n"
        "def test_passes():\n    pass\n",
        encoding="utf-8",
    )
    junit = tmp_path / "junit.xml"
    proc = _run([str(scenario)], junit)
    assert proc.returncode == 1, proc.stdout + proc.stderr
    assert "::test_skipped: skipped" in proc.stdout
    assert "::test_xfailed: xfail marker" in proc.stdout
    assert _totals(junit)["tests"] == 3


def test_runner_passes_when_everything_ran(tmp_path):
    scenario = tmp_path / "all_pass.py"
    scenario.write_text("def test_passes():\n    pass\n", encoding="utf-8")
    proc = _run([str(scenario)], tmp_path / "junit.xml")
    assert proc.returncode == 0, proc.stdout + proc.stderr
