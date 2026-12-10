"""After a landing the GCS retrieves the judgment files of the vehicle's new sortie by itself; an admin
then retrieves the rest and releases the originals on the companion (G6-03, REC-19, REC-20).

The bench is enrolled as in retrieval.py. The auto watcher reads its ground baseline of the
companion's sorties at its 30 s ground tick once the vehicle is paired, so the scenario waits past
that before the arm. An operator arms over the command API, a complete sortie is written onto the
agent's shelf while the vehicle is armed (sortie.json last, so the agent never lists it half
written), and the vehicle disarms. A landing job for that sortie must verify within 60 s of the
disarm and hold only the judgment-role files. An admin start then verifies every file, the release
answers released (the vehicle is disarmed on a live link, so the guard passes), the agent's shelf no
longer holds the sortie's directory, and its tombstone stays in released/.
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
SORTIE = "1-20261210T100000Z"
JUDGMENT = {
    "channels/position.jsonl": ("channel", b'{"lat":37.0,"lon":127.0}\n' * 200),
    "events.jsonl": ("events", b'{"kind":"armed"}\n{"kind":"disarmed"}\n'),
}
OTHERS = {
    "captures/0001.jpg": ("capture", os.urandom(64 * 1024)),
    "logs/fc.ulg": ("fc_flight_log", os.urandom(256 * 1024)),
}
BASELINE_S = 40.0
READY_S = 60.0
ARM_S = 180.0
RETRY_S = 2.0
MODE_S = 20.0
LANDING_S = 60.0
RETRIEVE_S = 120.0
REFUSALS = {"vehicle_rejected", "ack_timeout", "observation_unknown", "observation_stale", "home_unknown"}


def in_agent(stack, script: str, data: bytes = b"") -> subprocess.CompletedProcess:
    return subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "-u", "root", "agent",
                           "sh", "-c", script], input=data, capture_output=True, timeout=60, check=False)


def write_sortie(stack) -> None:
    files = {**JUDGMENT, **OTHERS}
    for path, (_, data) in files.items():
        target = f"{SHELF}/{SORTIE}/{path}"
        in_agent(stack, f"mkdir -p \"$(dirname {target})\" && cat > {target}", data).check_returncode()
    manifest = {
        "schema_version": 2,
        "sortie_id": SORTIE,
        "sysid": stack.sysids[0],
        "generation": 1,
        "state": "complete",
        "close_reason": "disarm",
        "files": [{"role": role, "path": path, "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for path, (role, data) in files.items()],
    }
    # The agent removes the directory on release, so it must be able to write it.
    in_agent(stack, f"cat > {SHELF}/{SORTIE}/sortie.json && chmod -R a+rwX {SHELF}/{SORTIE}",
             json.dumps(manifest).encode()).check_returncode()


def on_shelf(stack, path: str) -> bool:
    return in_agent(stack, f"test -e {SHELF}/{path}").returncode == 0


def command(gcs: Gcs, sysid: int, verb: str) -> tuple[int, dict]:
    return gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/commands", {"verb": verb})


def ready(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    return status == 200 and body["vehicle"]["identity"]["state"] == "ok" and body["vehicle"]["home"] is not None


def arm(gcs: Gcs, obs, sysid: int) -> None:
    deadline = time.monotonic() + ARM_S
    while True:
        status, answer = command(gcs, sysid, "arm")
        if status == 200:
            obs.wait_until(lambda: obs.armed(sysid), MODE_S, f"sysid {sysid} armed after a 200")
            return
        assert answer["code"] in REFUSALS, answer
        assert not obs.armed(sysid), f"the server answered {answer['code']} but the vehicle armed"
        assert time.monotonic() < deadline, f"sysid {sysid} not armed within {ARM_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def row(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/sorties", timeout_s=60)
    assert status == 200, body
    return next(s for s in body["sorties"] if s["sortie_id"] == SORTIE)


def jobs(gcs: Gcs, sysid: int) -> list[dict]:
    status, page = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
    assert status == 200, page
    return [j for j in page["jobs"] if j["sortie_id"] == SORTIE]


def archived(tmp_path, job: dict) -> set[str]:
    archive = tmp_path / "var" / "sorties"
    device = next(p for p in archive.iterdir() if not p.name.startswith("."))
    sortie = device / SORTIE / f"g{job['generation']}"
    return {p.relative_to(sortie).as_posix() for p in sortie.rglob("*") if p.is_file()}


@pytest.mark.parametrize("name", STACKS)
def test_a_landing_retrieves_judgment_files_and_an_admin_releases_the_sortie(name, sitl, observer, gcs_exe,
                                                                             tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    obs.wait_heartbeat(stack.sysids[0])

    # A stack kept up from an earlier run may still hold this sortie or its tombstone.
    in_agent(stack, f"rm -rf {SHELF}/{SORTIE} {SHELF}/released/{SORTIE}.json").check_returncode()
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        sysid = enroll(gcs, stack)
        _until(lambda: ready(gcs, sysid), READY_S, f"sysid {sysid} trusted with home known")
        time.sleep(BASELINE_S)

        arm(gcs, obs, sysid)
        write_sortie(stack)
        status, answer = command(gcs, sysid, "disarm")
        assert status == 200 or answer.get("code") == "already_disarmed", answer
        obs.wait_until(lambda: not obs.armed(sysid), MODE_S, f"sysid {sysid} disarmed")
        disarmed_at = time.monotonic()

        while True:
            landing = next((j for j in jobs(gcs, sysid) if j["trigger"] == "landing"), None)
            if landing is not None and landing["state"] == "verified":
                break
            assert landing is None or landing["state"] == "running", landing
            assert time.monotonic() < disarmed_at + LANDING_S, \
                f"no verified landing job within {LANDING_S:.0f} s of the disarm: {landing}"
            time.sleep(0.5)
        assert landing["file_count"] == len(JUDGMENT), landing
        assert landing["total_bytes"] == sum(len(data) for _, data in JUDGMENT.values()), landing
        assert sorted(row(gcs, sysid)["held_files"]) == sorted(JUDGMENT), "the landing job holds judgment files only"
        assert archived(tmp_path, landing) == set(JUDGMENT)

        status, full = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/retrievals", {"sortie_id": SORTIE})
        assert status == 202, full
        assert full["trigger"] == "manual", full
        deadline = time.monotonic() + RETRIEVE_S
        while True:
            current = next(j for j in jobs(gcs, sysid) if j["id"] == full["id"])
            if current["state"] == "verified":
                break
            assert current["state"] == "running", current
            assert time.monotonic() < deadline, f"not verified in {RETRIEVE_S:.0f} s: {current}"
            time.sleep(0.5)
        assert row(gcs, sysid)["download_state"] == "downloaded"
        assert archived(tmp_path, full) == set(JUDGMENT) | set(OTHERS)

        status, released = gcs.call("POST", f"/api/ops/v1/sorties/{full['device_id']}/{SORTIE}/release",
                                    {"generation": full["generation"]}, timeout_s=120)
        assert status == 200, released
        assert released["state"] == "released", released
        assert released["vehicle_reason"] == "released_by_gcs", released
        assert (released["sortie_id"], released["generation"], released["sysid"]) == (SORTIE, 1, sysid), released
        assert not on_shelf(stack, SORTIE), "the agent removed the sortie's directory"
        assert on_shelf(stack, f"released/{SORTIE}.json"), "the agent kept the sortie's tombstone"
        held = row(gcs, sysid)
        assert (held["download_state"], held["release_state"]) == ("released", "released"), held
    finally:
        gcs.stop()
