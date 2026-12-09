"""An administrator fetches a vehicle's full parameter list and reads its descriptions (G5-15).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is
trusted, the GCS fetches the list by itself. An administrator then fetches it again over HTTP and
waits for the end. The independent observer, on its own mavp2p output, asks the autopilot how many
parameters it has: the list holds exactly that many. A few values are read back by the observer
and match the list bit for bit as float32. The descriptions the list names are served and describe
its parameters, and the setup sections are filled from it.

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
RETRY_S = 2.0
# Refusals while the vehicle is still being identified, or while the automatic fetch runs.
NOT_YET = {"profile_unresolved", "link_down", "identity_unverified", "param_list_busy"}
SAMPLES = {
    "ardupilot": ["SYSID_THISMAV", "WPNAV_SPEED", "FENCE_ACTION"],
    "px4": ["MAV_SYS_ID", "MPC_XY_CRUISE", "GF_ACTION"],
}


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _vehicle(gcs: Gcs, sysid: int) -> dict | None:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    return body["vehicle"] if status == 200 else None


def _ready(gcs: Gcs, sysid: int) -> bool:
    vehicle = _vehicle(gcs, sysid)
    return (vehicle is not None and vehicle["identity"]["state"] == "ok"
            and vehicle["profile"]["state"] == "resolved")


def _params(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"/api/fleet/v1/vehicles/{sysid}/params")
    assert status == 200, body
    return body


def _fetch(gcs: Gcs, sysid: int) -> dict:
    deadline = time.monotonic() + FETCH_S
    while True:
        status, body = gcs.call("POST", f"/api/fleet/v1/vehicles/{sysid}/params/fetch")
        if status == 202:
            return body
        assert body["code"] in NOT_YET, (status, body)
        assert time.monotonic() < deadline, f"fetch refused for {FETCH_S:.0f} s: {body}"
        time.sleep(RETRY_S)


def _fetched_after(gcs: Gcs, sysid: int, started_ms: int) -> dict:
    deadline = time.monotonic() + FETCH_S
    while True:
        body = _params(gcs, sysid)
        fetch = body["fetch"]
        if fetch["state"] == "fetched" and fetch["at"] >= started_ms:
            return body
        assert fetch["state"] != "failed", body["fetch"]
        assert time.monotonic() < deadline, f"no list within {FETCH_S:.0f} s: {fetch}"
        time.sleep(0.5)


def _f32(value: float) -> bytes:
    return struct.pack("<f", value)


@pytest.mark.parametrize("name", STACKS)
def test_fetch_matches_observer(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    expected = obs.param_count(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted and profile known")

        started = _fetch(gcs, sysid)
        assert started["fetch"]["state"] == "fetching", started
        body = _fetched_after(gcs, sysid, started["fetch"]["started_at"])
        listed = body["list"]
        assert body["fetch"]["count"] == expected, f"server {body['fetch']['count']}, observer {expected}"
        assert len(listed["params"]) == expected
        assert listed["firmware"] == name
        assert sorted({p["index"] for p in listed["params"]}) == list(range(expected)), "every index once"

        by_name = {p["name"]: p for p in listed["params"]}
        for param in SAMPLES[name]:
            row = by_name[param]
            seen = obs.param(sysid, param)
            if row["type"] == "real32":
                assert _f32(row["value"]) == _f32(seen), (param, row, seen)
            else:
                assert row["value"] == seen, (param, row, seen)

        status, metadata = gcs.call("GET", f"/api/fleet/v1/param-metadata/{listed['metadata']['set']}")
        assert status == 200, metadata
        described = [p for p in by_name if p in metadata["parameters"]]
        assert len(described) * 2 > expected, f"{len(described)} of {expected} described by {metadata['set']}"
        items = [item["param"] for s in listed["sections"] for g in s["groups"] for item in g["items"]]
        assert items and all(item in by_name for item in items), items
    finally:
        gcs.stop()
