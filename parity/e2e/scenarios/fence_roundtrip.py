"""An administrator uploads registered fences as the vehicle's onboard fence, verifies and clears it (G2-17).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Two fences are registered
around the vehicle and uploaded with a breach action. The independent observer, on its own mavp2p
output, then reads the flight controller's fence items and parameters: the items are the
registered vertices as int32 degrees x 1e7, the hash of those items equals the hash the server
recorded, and the fence is on with the chosen action. A second upload puts the original action
back, a verify reads it all back again, and a clear leaves no fence items and no record.

Ported from dx-sky_gcs tests/e2e/test_fence_roundtrip.py, which drove the flight controller
directly and ran on ArduPilot only. The vehicle is never armed.
"""

from __future__ import annotations

import hashlib
import math
import struct
import time

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
ROUTE_S = 90.0
UPLOAD_S = 120.0
RETRY_S = 2.0
# Refusals while the vehicle is still being identified (firmware version, signing, route).
NOT_YET = {"codec_unverified", "profile_unresolved", "link_down", "link_signing_pending", "mission_busy"}
INCLUSION, EXCLUSION = 5001, 5002
# What each action writes: ArduPilot FENCE_ACTION, PX4 GF_ACTION.
ACTION_VALUES = {
    "ardupilot": {"report": 0, "rtl": 1, "land": 2, "brake": 4},
    "px4": {"report": 1, "brake": 2, "rtl": 3, "land": 5},
}
ACTION_PARAM = {"ardupilot": "FENCE_ACTION", "px4": "GF_ACTION"}
POLYGON_BIT = 4


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _square(lon: float, lat: float, half: float) -> dict:
    ring = [[lon - half, lat - half], [lon + half, lat - half], [lon + half, lat + half], [lon - half, lat + half]]
    return {"type": "Polygon", "coordinates": [ring + [ring[0]]]}


def _vehicle(gcs: Gcs, sysid: int) -> dict | None:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    return body["vehicle"] if status == 200 else None


def _ready(gcs: Gcs, sysid: int) -> bool:
    vehicle = _vehicle(gcs, sysid)
    return (vehicle is not None and vehicle["identity"]["state"] == "ok"
            and vehicle["profile"]["state"] == "resolved" and vehicle["armed"]["state"] == "fresh")


def _e7(degrees: float) -> int:
    """Degrees x 1e7 rounded half away from zero, as Rust's f64::round does."""
    return int(math.copysign(math.floor(abs(degrees * 1e7) + 0.5), degrees))


def _expected_items(fences: list[dict]) -> list[tuple[int, float, int, int]]:
    """(command, vertex count, lat e7, lon e7) per vertex, fences by name, as the server stores them."""
    items = []
    for fence in sorted(fences, key=lambda f: f["name"]):
        ring = fence["polygon"]["coordinates"][0][:-1]
        command = INCLUSION if fence["kind"] == "keep_in" else EXCLUSION
        items += [(command, float(len(ring)), _e7(lat), _e7(lon)) for lon, lat in ring]
    return items


def _set_hash(items: list[tuple[int, float, int, int]]) -> str:
    digest = hashlib.sha256(b"simi.onboard_fence.v1" + struct.pack("<I", len(items)))
    for command, count, lat_e7, lon_e7 in items:
        digest.update(struct.pack("<Ifii", command, count, lat_e7, lon_e7))
    return digest.hexdigest()


def _observed_items(obs, sysid: int) -> list[tuple[int, float, int, int]]:
    return [(item.command, item.param1, item.x, item.y) for item in obs.fence_items(sysid)]


def _upload(gcs: Gcs, sysid: int, fences: list[str], action: str) -> dict:
    deadline = time.monotonic() + UPLOAD_S
    while True:
        status, body = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/onboard-fence",
                                {"fences": fences, "action": action})
        if status == 200:
            return body
        assert body["code"] in NOT_YET, (status, body)
        assert time.monotonic() < deadline, f"upload refused for {UPLOAD_S:.0f} s: {body}"
        time.sleep(RETRY_S)


def _verify(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/onboard-fence/verify")
    assert status == 200, body
    return body


def _onboard_action(obs, firmware: str, sysid: int) -> int:
    return int(obs.param(sysid, ACTION_PARAM[firmware]))


@pytest.mark.parametrize("name", STACKS)
def test_upload_verify_clear(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    here = obs.position(sysid)
    values = ACTION_VALUES[name]
    original = _onboard_action(obs, name, sysid)
    restore = next((action for action, value in values.items() if value == original), "rtl")
    other = "land" if restore != "land" else "brake"

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted, profile and armed state known")

        fences = []
        for fence_name, body in (
            ("fr-field", {"kind": "keep_in", "polygon": _square(here.lon, here.lat, 0.005)}),
            ("fr-school", {"kind": "keep_out", "polygon": _square(here.lon + 0.003, here.lat + 0.003, 0.0005)}),
        ):
            status, fence = gcs.call("PUT", f"/api/ops/v1/fences/{fence_name}", body)
            assert status == 200, fence
            fences.append(fence)
        expected = _expected_items(fences)

        status, answer = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/onboard-fence",
                                  {"fences": ["fr-field", "fr-lake"], "action": other})
        assert (status, answer["code"]) == (422, "unknown_fence"), answer

        uploaded = _upload(gcs, sysid, ["fr-school", "fr-field"], other)
        record = uploaded["record"]
        assert uploaded["vertex_count"] == len(expected), uploaded
        assert record["fences"] == ["fr-field", "fr-school"], record
        assert record["action"] == other, record
        observed = _observed_items(obs, sysid)
        assert observed == expected, "the flight controller holds other vertices than the ones registered"
        assert record["set_hash"] == _set_hash(observed), "the recorded hash is not the hash of what the vehicle stores"
        assert _onboard_action(obs, name, sysid) == values[other]
        if name == "ardupilot":
            assert int(obs.param(sysid, "FENCE_ENABLE")) == 1
            assert int(obs.param(sysid, "FENCE_TYPE")) & POLYGON_BIT

        uploaded = _upload(gcs, sysid, ["fr-field", "fr-school"], restore)
        assert uploaded["record"]["set_hash"] == record["set_hash"], uploaded
        assert _onboard_action(obs, name, sysid) == original, "the original breach action is back"

        verified = _verify(gcs, sysid)
        assert verified["verified"] is True, verified
        assert verified["readback"]["set_hash"] == record["set_hash"], verified
        assert verified["readback"]["action"] == restore, verified
        assert verified["registry_changed"] is False, verified

        status, answer = gcs.call("DELETE", f"/api/ops/v1/vehicles/{sysid}/onboard-fence")
        assert status == 204, answer
        assert obs.fence_items(sysid) == [], "the fence items were not cleared"
        if name == "ardupilot":
            assert int(obs.param(sysid, "FENCE_ENABLE")) == 0
        verified = _verify(gcs, sysid)
        assert verified["record"] is None and verified["verified"] is False, verified
        assert verified["readback"]["vertex_count"] == 0, verified
    finally:
        gcs.call("DELETE", f"/api/ops/v1/vehicles/{sysid}/onboard-fence")
        gcs.stop()
