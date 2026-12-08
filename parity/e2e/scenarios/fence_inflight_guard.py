"""Uploading an onboard fence never makes a flying vehicle fire its breach action by surprise (G2-17).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. The vehicle arms and
hovers at 15 m in GUIDED. An upload without confirmation answers 409 `confirm_required` and sends
nothing. A keep-in the vehicle is outside of, with `action=land`, answers 409
`vehicle_would_breach` with or without the vehicle's name, and the independent observer sees the
vehicle stay in GUIDED and in the air with its fence parameters and items unchanged. A keep-in
around the vehicle, confirmed with the vehicle's name, uploads in flight and changes nothing the
vehicle does.

This is the regression for the review probe in which ArduCopter switched to LAND 0.6 s after
such an upload returned 200. ArduPilot only: the probe ran there, and PX4's GF_ACTION already
enforces any fence it holds.
"""

from __future__ import annotations

import time
from urllib.parse import quote

import pytest
from command_basics import _accepted, _arm
from fence_roundtrip import NOT_YET, _square
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
ROUTE_S = 90.0
UPLOAD_S = 120.0
CLIMB_S = 60.0
LANDED_S = 180.0
WATCH_S = 6.0
RETRY_S = 2.0
TAKEOFF_M = 15.0


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _ready(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    if status != 200:
        return False
    vehicle = body["vehicle"]
    return (vehicle["identity"]["state"] == "ok" and vehicle["profile"]["state"] == "resolved"
            and vehicle["home"] is not None)


def _upload(gcs: Gcs, sysid: int, fences: list[str], action: str, confirm: str | None = None) -> tuple[int, dict]:
    """The first answer that is not a refusal for a vehicle still being identified."""
    path = f"/api/ops/v1/vehicles/{sysid}/onboard-fence"
    if confirm is not None:
        path += f"?confirm={quote(confirm)}"
    deadline = time.monotonic() + UPLOAD_S
    while True:
        status, body = gcs.call("POST", path, {"fences": fences, "action": action})
        if status == 200 or body.get("code") not in NOT_YET:
            return status, body
        assert time.monotonic() < deadline, f"upload refused for {UPLOAD_S:.0f} s: {body}"
        time.sleep(RETRY_S)


def _fence_state(obs, sysid: int) -> tuple:
    return (int(obs.param(sysid, "FENCE_ENABLE")), int(obs.param(sysid, "FENCE_ACTION")),
            len(obs.fence_items(sysid)))


@pytest.mark.parametrize("name", STACKS)
def test_inflight_upload_guard(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    here = obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted with profile and home known")
        for fence_name, polygon in (
            ("ig-around", _square(here.lon, here.lat, 0.005)),
            ("ig-far", _square(here.lon + 0.02, here.lat + 0.02, 0.005)),
        ):
            status, fence = gcs.call("PUT", f"/api/ops/v1/fences/{fence_name}",
                                     {"kind": "keep_in", "polygon": polygon})
            assert status == 200, fence

        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "takeoff", "alt_m": TAKEOFF_M})
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.8, CLIMB_S,
                       f"sysid {sysid} near {TAKEOFF_M:.0f} m")
        before = _fence_state(obs, sysid)

        status, answer = _upload(gcs, sysid, ["ig-around"], "report")
        assert (status, answer["code"]) == (409, "confirm_required"), answer
        assert answer["params"]["reason"] == "armed", answer
        vehicle_name = answer["params"]["vehicle_name"]
        assert _fence_state(obs, sysid) == before, "an unconfirmed upload reached the vehicle"

        for confirm in (None, vehicle_name):
            status, answer = _upload(gcs, sysid, ["ig-far"], "land", confirm)
            assert (status, answer["code"]) == (409, "vehicle_would_breach"), (confirm, answer)
            assert answer["params"]["fences"] == ["ig-far"], answer
            assert answer["params"]["reason"] == "wrong_side", answer
        watch_until = time.monotonic() + WATCH_S
        while time.monotonic() < watch_until:
            assert "GUIDED" in obs.mode(sysid), f"the vehicle left GUIDED: {obs.mode(sysid)}"
            assert obs.armed(sysid), "the vehicle disarmed"
            time.sleep(0.5)
        assert obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.8, "the vehicle descended"
        assert _fence_state(obs, sysid) == before, "a refused upload reached the vehicle"

        status, answer = _upload(gcs, sysid, ["ig-around"], "report", vehicle_name)
        assert status == 200, answer
        assert answer["record"]["fences"] == ["ig-around"], answer
        assert int(obs.param(sysid, "FENCE_ENABLE")) == 1
        time.sleep(WATCH_S / 2)
        assert "GUIDED" in obs.mode(sysid), f"a confirmed upload changed the mode: {obs.mode(sysid)}"
    finally:
        try:
            if obs.armed(sysid):
                gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/commands", {"verb": "land"})
                obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
        finally:
            gcs.call("DELETE", f"/api/ops/v1/vehicles/{sysid}/onboard-fence")
            gcs.stop()
