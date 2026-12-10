"""A landed sortie on the px4-companion bench is retrieved through the GCS API and its files hash as
the vehicle listed them (G6-02).

The bench is enrolled as in enroll_px4_companion. A closed sortie is written onto the agent's shelf:
a flight log of several 1 MiB chunks and a channel file, with its sortie.json written last so the
agent never lists it half written. The GCS lists it as vehicle_only, retrieves it on an operator's
start, and lists it as downloaded only once the job is verified. The archived bytes hash to the
listed sha256, and the archive's usage counts them.
"""

from __future__ import annotations

import dataclasses
import hashlib
import json
import os
import subprocess
import time

import pytest

from parity.e2e.scenarios.channels_and_captures import enroll
from parity.e2e.scenarios.enroll_px4_companion import (  # noqa: F401  (gcs_exe is a fixture)
    AGENT,
    Gcs,
    _until,
    gcs_exe,
)
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
SHELF = "/var/lib/dx-sky-drone/sorties"
SORTIE = "1-20261210T090000Z"
FILES = {
    "logs/fc.ulg": os.urandom(5 * 1024 * 1024 // 2),
    "channels/position.jsonl": b'{"lat":37.0,"lon":127.0}\n' * 400,
}
RETRIEVE_S = 120.0


def write_sortie(stack) -> None:
    def put(path: str, data: bytes) -> None:
        target = f"{SHELF}/{SORTIE}/{path}"
        subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "-u", "root", "agent", "sh", "-c",
                        f"mkdir -p \"$(dirname {target})\" && cat > {target} && chmod -R a+rX {SHELF}"],
                       input=data, capture_output=True, timeout=60, check=True)

    for path, data in FILES.items():
        put(path, data)
    manifest = {
        "schema_version": 2,
        "sortie_id": SORTIE,
        "sysid": stack.sysids[0],
        "generation": 1,
        "state": "complete",
        "close_reason": "disarm",
        "files": [{"role": "log" if path.startswith("logs/") else "channel", "path": path,
                   "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for path, data in FILES.items()],
    }
    put("sortie.json", json.dumps(manifest).encode())


def row(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/sorties", timeout_s=60)
    assert status == 200, body
    return next(s for s in body["sorties"] if s["sortie_id"] == SORTIE)


@pytest.mark.parametrize("name", STACKS)
def test_a_landed_sortie_is_retrieved_and_hashes_as_listed(name, sitl, observer, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    observer(stack).wait_heartbeat(stack.sysids[0])

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        sysid = enroll(gcs, stack)
        write_sortie(stack)
        _until(lambda: row(gcs, sysid)["download_state"] == "vehicle_only", 30.0, "sortie listed")

        status, job = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/retrievals", {"sortie_id": SORTIE})
        assert status == 202, job
        assert job["total_bytes"] == sum(len(d) for d in FILES.values())

        deadline = time.monotonic() + RETRIEVE_S
        while True:
            status, page = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
            assert status == 200, page
            current = next(j for j in page["jobs"] if j["id"] == job["id"])
            if current["state"] == "verified":
                break
            assert current["state"] == "running", current
            assert row(gcs, sysid)["download_state"] != "downloaded", "a running download is not shown as held"
            assert time.monotonic() < deadline, f"not verified in {RETRIEVE_S} s: {current}"
            time.sleep(0.5)

        held = row(gcs, sysid)
        assert held["download_state"] == "downloaded", held
        archive = tmp_path / "var" / "sorties"
        device = next(p for p in archive.iterdir() if not p.name.startswith("."))
        for path, data in FILES.items():
            got = (device / SORTIE / f"g{job['generation']}" / path).read_bytes()
            assert hashlib.sha256(got).hexdigest() == hashlib.sha256(data).hexdigest(), path

        status, usage = gcs.call("GET", "/api/ops/v1/archive/usage")
        assert status == 200, usage
        assert usage["held_bytes"] == sum(len(d) for d in FILES.values())
    finally:
        gcs.stop()
