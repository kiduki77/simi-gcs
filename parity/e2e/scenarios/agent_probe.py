"""The GCS diagnoses the real dx-sky_drone agent by address, then over its signed, pinned client (G5-03).

fleet-agent's `agent_probe` example calls the functions the routes call. The probe reads the agent's
identity through first contact alone, and a closed port is unreachable. After pairing with a code the
agent's own CLI opened, the diagnostics read GET /api/v1/health and GET /api/v1/capabilities as
signed requests with verified responses. The same diagnostics pinned to another key fail during the
TLS handshake. Each fact is checked here against what the agent's CLI said about itself.

A stack with an agent builds the companion image from SIMI_DRONE_REPO. Where no such stack is
selected (SIMI_SITL_STACKS, as in CI), this test is deselected rather than skipped.
"""

from __future__ import annotations

import json
import shutil
import subprocess

import pytest

from parity.sitl.cli import REPO, load_stack, open_pairing, stack_names

STACKS = [name for name in stack_names() if load_stack(name).agent]
RUN_S = 900


def _json_line(stdout: str, prefix: str) -> dict:
    lines = [line.removeprefix(prefix) for line in stdout.splitlines() if line.startswith(prefix)]
    assert len(lines) == 1, f"expected one {prefix!r} line"
    return json.loads(lines[0])


@pytest.mark.parametrize("name", STACKS)
def test_probe_and_diagnose_real_agent(name, sitl, tmp_path):
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.fail("cargo is not on PATH; the probe runs fleet-agent's example", pytrace=False)
    stack = sitl(name)
    offer = open_pairing(stack)
    proc = subprocess.run(
        [cargo, "run", "--quiet", "-p", "fleet-agent", "--example", "agent_probe", "--",
         "--agent", stack.agent, "--code", offer["pairing_code"], "--key", str(tmp_path / "gcs-identity.key")],
        cwd=REPO, capture_output=True, encoding="utf-8", errors="replace", timeout=RUN_S, check=False,
    )
    print(proc.stdout)
    assert proc.returncode == 0, proc.stderr

    found = _json_line(proc.stdout, "probe: ")
    assert found["device_id"] == offer["device_id"], "the probe found a device other than the one that opened the code"
    assert found["pairing_open"] is True
    assert found["agent_version"], "an open offer tells the agent version"
    assert "probe of a closed port: unreachable" in proc.stdout.splitlines()

    diagnostics = _json_line(proc.stdout, "diagnostics: ")
    assert diagnostics["device_id"] == offer["device_id"]
    health, declarations = diagnostics["health"], diagnostics["declarations"]
    assert health["status"] == "observed", health
    assert declarations["status"] == "declared", declarations
    assert health["report"]["agent_version"] == found["agent_version"]
    assert declarations["declarations"]["agent_version"] == found["agent_version"]
    assert health["report"]["status"] in {"ok", "degraded", "failed", "unknown", "disabled"}
    contracts = declarations["declarations"]["contracts"]
    assert contracts and contracts.get("config_schema"), f"the agent declares its wire rules: {contracts}"

    assert "diagnostics pinned to another key: tls_pin_mismatch" in proc.stdout.splitlines()
    after = _json_line(proc.stdout, "probe after pairing: ")
    assert after["device_id"] == offer["device_id"] and after["paired"] is True
