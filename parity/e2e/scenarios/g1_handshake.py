"""The GCS pairs with the real dx-sky_drone agent and talks to it over TLS pinned to the drone's key.

The agent's own CLI opens a pairing offer. simi-identity's `handshake` example then pairs with that
code, checks that the drone's acknowledgement carries the key first contact saw, makes signed
GET /health and GET /api/v1/health requests and checks the device's signature on each response, and
shows that a connection pinned to another key is refused during the TLS handshake. Every connection is TLS 1.3 to the agent's self-signed certificate, with no CA.

A stack with an agent builds the companion image from SIMI_DRONE_REPO. Where no such stack is
selected (SIMI_SITL_STACKS, as in CI), this test is deselected rather than skipped.
"""

from __future__ import annotations

import re
import shutil
import subprocess

import pytest

from parity.sitl.cli import REPO, load_stack, open_pairing, stack_names

STACKS = [name for name in stack_names() if load_stack(name).agent]
STEPS = (
    "first contact: ",
    "paired over TLS pinned to that key: ",
    "signed GET /health: 200, device response signature verified",
    "signed GET /api/v1/health: 200, device response signature verified",
    "wrong pin: refused during the TLS handshake, before any request",
)
HANDSHAKE_S = 900


@pytest.mark.parametrize("name", STACKS)
def test_pairs_and_verifies_signed_health(name, sitl, tmp_path):
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.fail("cargo is not on PATH; the handshake runs simi-identity's example", pytrace=False)
    stack = sitl(name)
    offer = open_pairing(stack)
    proc = subprocess.run(
        [cargo, "run", "--quiet", "-p", "simi-identity", "--example", "handshake", "--",
         "--agent", stack.agent, "--code", offer["pairing_code"], "--key", str(tmp_path / "gcs-identity.key")],
        cwd=REPO, capture_output=True, encoding="utf-8", errors="replace", timeout=HANDSHAKE_S, check=False,
    )
    print(proc.stdout)
    assert proc.returncode == 0, proc.stderr
    lines = proc.stdout.splitlines()
    for step in STEPS:
        assert any(line.startswith(step) for line in lines), f"no {step!r} line"
    assert f"first contact: {offer['device_id']} " in proc.stdout, "paired a drone other than the one that opened the code"
    first_key = re.search(r"^first contact: \S+ names key (\S+) ", proc.stdout, re.M)
    paired_key = re.search(r"^paired over TLS pinned to that key: \S+ with key (\S+) ", proc.stdout, re.M)
    assert first_key and paired_key, "the handshake did not print both keys"
    assert paired_key[1] == first_key[1], (
        f"the acknowledged key {paired_key[1]} is not the key first contact saw {first_key[1]}; a relay answered first contact"
    )
