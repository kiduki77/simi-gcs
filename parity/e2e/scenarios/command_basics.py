"""An operator arms, takes off, returns and lands a vehicle over the command API (G2-15).

simi-gcs runs as a real process. An admin adds one TCP link to the stack's mavp2p, then sends every
command to `POST /api/ops/v1/vehicles/{sysid}/commands`. A command counts only when the server
answers 200, which it does only for the vehicle's accept, and the independent observer, on its own
mavp2p output, sees what the command asked for: armed, climbing, in RTL, landed and disarmed.

Arming retries while the autopilot still refuses (pre-arm checks, GPS lock); every refusal must be
an honest error code, never one the observer contradicts (`_honesty`).
"""

from __future__ import annotations

import pytest
from _honesty import MODE_S
from _honesty import accepted as _accepted
from _honesty import arm as _arm
from _honesty import command as _command
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
TAKEOFF_M = 15.0
ROUTE_S = 60.0
CLIMB_S = 60.0
LANDED_S = 180.0


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _vehicle(gcs: Gcs, sysid: int) -> dict | None:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    return body["vehicle"] if status == 200 else None


def _ready(gcs: Gcs, sysid: int) -> bool:
    vehicle = _vehicle(gcs, sysid)
    return vehicle is not None and vehicle["identity"]["state"] == "ok" and vehicle["home"] is not None


def _shown_disarmed(gcs: Gcs, sysid: int) -> bool:
    armed = _vehicle(gcs, sysid)["armed"]
    return armed["state"] == "fresh" and armed["value"]["armed"] is False


@pytest.mark.parametrize("name", STACKS)
def test_arm_takeoff_rtl_land(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted with home known")

        status, answer = _command(gcs, sysid, {"verb": "arm", "source": "pad_order"})
        assert (status, answer["code"]) == (400, "invalid_command"), answer
        status, answer = _command(gcs, sysid, {"verb": "takeoff", "alt_m": -5})
        assert (status, answer["code"]) == (400, "invalid_param"), answer
        assert answer["params"]["field"] == "alt_m", answer
        status, answer = _command(gcs, sysid, {"verb": "takeoff", "alt_m": TAKEOFF_M})
        assert (status, answer["code"]) == (409, "disarmed"), answer

        _arm(gcs, obs, sysid, name == "ardupilot")
        _accepted(gcs, sysid, {"verb": "takeoff", "alt_m": TAKEOFF_M}, obs)
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.6, CLIMB_S,
                       f"sysid {sysid} climbing toward {TAKEOFF_M:.0f} m")

        _accepted(gcs, sysid, {"verb": "rtl"}, obs)
        obs.wait_until(lambda: "RTL" in obs.mode(sysid), MODE_S, f"sysid {sysid} in RTL")

        _accepted(gcs, sysid, {"verb": "land"}, obs)
        obs.wait_until(lambda: "LAND" in obs.mode(sysid) or not obs.armed(sysid), MODE_S,
                       f"sysid {sysid} landing")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
        _until(lambda: _shown_disarmed(gcs, sysid), MODE_S, "the server shows the vehicle disarmed")
    finally:
        gcs.stop()
