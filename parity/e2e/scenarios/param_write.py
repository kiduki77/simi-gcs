"""An administrator writes parameters one by one and as a batch, then reverts the batch (G5-16).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is
trusted and its list is fetched, an administrator writes one parameter. The independent observer,
on its own mavp2p output, reads the value the autopilot holds: it is the value written, bit for
bit as float32. A batch of two writes is planned, applied with the plan's digest, and reverted:
the observer sees the new values after the batch and the old values after the revert. A batch
writes only on a firmware series whose descriptions are verified, so on any other series the
scenario checks the refusal instead and puts the single write back by hand.

The vehicle is never armed.
"""

from __future__ import annotations

import struct
import time

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
ROUTE_S = 90.0
FETCH_S = 300.0
WRITE_S = 60.0
RETRY_S = 1.0
# Refusals while the armed state is not fresh yet, or while the automatic fetch runs.
NOT_YET = {"vehicle_armed", "param_list_busy", "param_write_busy", "params_not_loaded", "link_signing_pending"}
SINGLE = {"ardupilot": ("WPNAV_SPEED", 750.0), "px4": ("MPC_XY_CRUISE", 4.5)}
BATCH = {
    "ardupilot": [("PILOT_SPEED_UP", 300.0), ("WPNAV_ACCEL", 200.0)],
    "px4": [("MPC_XY_VEL_MAX", 11.0), ("MPC_Z_VEL_MAX_UP", 2.5)],
}


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _ready(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    if status != 200:
        return False
    vehicle = body["vehicle"]
    return (vehicle["identity"]["state"] == "ok" and vehicle["profile"]["state"] == "resolved"
            and vehicle["armed"]["state"] == "fresh")


def _list(gcs: Gcs, sysid: int) -> dict:
    deadline = time.monotonic() + FETCH_S
    while True:
        status, body = gcs.call("GET", f"/api/fleet/v1/vehicles/{sysid}/params")
        if status == 200 and body["fetch"]["state"] == "fetched" and body["list"] is not None:
            return body["list"]
        assert status != 200 or body["fetch"]["state"] != "failed", body
        assert time.monotonic() < deadline, f"no list within {FETCH_S:.0f} s: {body}"
        time.sleep(0.5)


def _retrying(gcs: Gcs, method: str, path: str, body: dict) -> dict:
    deadline = time.monotonic() + WRITE_S
    while True:
        status, answer = gcs.call(method, path, body)
        if status == 200:
            return answer
        assert answer["code"] in NOT_YET, (status, answer)
        assert time.monotonic() < deadline, f"{path} refused for {WRITE_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def _f32(value: float) -> bytes:
    return struct.pack("<f", value)


def _holds(obs, sysid: int, name: str, value: float) -> None:
    seen = obs.param(sysid, name)
    assert _f32(seen) == _f32(value), f"{name}: observer {seen}, expected {value}"


def _write(gcs: Gcs, sysid: int, revision: int, name: str, value: float) -> dict:
    return _retrying(gcs, "PUT", f"/api/fleet/v1/vehicles/{sysid}/params",
                     {"name": name, "value": value, "list_revision": revision})


@pytest.mark.parametrize("name", STACKS)
def test_write_batch_revert_match_observer(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted, profile and armed state known")
        listed = _list(gcs, sysid)
        by_name = {p["name"]: p for p in listed["params"]}

        param, value = SINGLE[name]
        before = by_name[param]["value"]
        written = _write(gcs, sysid, listed["revision"], param, value)
        assert _f32(written["value"]) == _f32(value), written
        _holds(obs, sysid, param, value)
        after = _list(gcs, sysid)
        assert after["revision"] == listed["revision"], "a write changes one item, not the list"
        assert _f32({p["name"]: p for p in after["params"]}[param]["value"]) == _f32(value)

        changes = [{"name": n, "value": v} for n, v in BATCH[name]]
        path = f"/api/fleet/v1/vehicles/{sysid}/params/batch"
        if name == "ardupilot":
            assert listed["metadata"]["support"] == "supported", "the batch path must run here"
        if listed["metadata"]["support"] != "supported":
            status, refused = gcs.call("POST", path, {"changes": changes})
            assert status == 409 and refused["code"] == "metadata_unverified", (status, refused)
            _write(gcs, sysid, listed["revision"], param, before)
            _holds(obs, sysid, param, before)
            return

        old = {n: by_name[n]["value"] for n, _ in BATCH[name]}
        plan = _retrying(gcs, "POST", path, {"changes": changes})
        assert plan["state"] == "planned", plan
        assert sorted(row["name"] for row in plan["rows"]) == sorted(old), plan
        applied = _retrying(gcs, "POST", path, {"changes": changes, "plan_digest": plan["plan_digest"]})
        assert applied["state"] == "applied", applied
        for n, v in BATCH[name]:
            _holds(obs, sysid, n, v)

        reverted = _retrying(gcs, "POST", f"{path}/{applied['id']}/revert", {})
        assert reverted["complete"] is True, reverted
        for n, v in old.items():
            _holds(obs, sysid, n, v)

        _write(gcs, sysid, listed["revision"], param, before)
        _holds(obs, sysid, param, before)
    finally:
        gcs.stop()
