"""land_here flies to a point and lands there; the next command cancels it (spec OPS-09, A-5, G2-18).

simi-gcs runs as a real process. In the air, a land_here 55 m north is accepted and the vehicle
snapshot shows the wait. Halfway there the operator sends a goto back over home: the wait
ends, the vehicle settles over home, and the server never lands it. A second land_here runs to the
end: the independent observer sees the vehicle settle within 3 m of the point, switch to LAND by
itself, and disarm there.
"""

from __future__ import annotations

import time

import pytest
from command_basics import _accepted, _arm, _vehicle, gcs_exe  # noqa: F401
from goto_loop import metres
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
TAKEOFF_M = 15.0
NORTH_DEG = 0.0005  # about 55 m
ARRIVAL_M = 3.0
ROUTE_S = 60.0
CLIMB_S = 60.0
SETTLE_S = 90.0
QUIET_S = 15.0
HALFWAY_M = 20.0
LANDED_S = 240.0


def _waiting(gcs: Gcs, sysid: int) -> dict | None:
    return _vehicle(gcs, sysid)["pending"]["land_here"]


@pytest.mark.parametrize("name", STACKS)
def test_land_here_cancelled_then_landed(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    target = {"verb": "land_here", "lat": home.lat + NORTH_DEG, "lon": home.lon}

    def near_within(lat: float, lon: float, radius_m: float) -> bool:
        p = obs.position(sysid)
        return metres(p.lat, p.lon, lat, lon) <= radius_m

    def near(lat: float, lon: float) -> bool:
        return near_within(lat, lon, ARRIVAL_M)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _vehicle(gcs, sysid) is not None, ROUTE_S, f"sysid {sysid} seen")
        assert _waiting(gcs, sysid) is None

        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "takeoff", "alt_m": TAKEOFF_M})
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.8, CLIMB_S,
                       f"sysid {sysid} at {TAKEOFF_M:.0f} m")

        _accepted(gcs, sysid, target)
        _until(lambda: _waiting(gcs, sysid) is not None, 5.0, "the wait shown")
        wait = _waiting(gcs, sysid)
        assert wait is not None and abs(wait["target"]["lat_deg"] - target["lat"]) < 1e-6, wait
        obs.wait_until(lambda: not near_within(home.lat, home.lon, HALFWAY_M), SETTLE_S, f"sysid {sysid} on its way")
        _accepted(gcs, sysid, {"verb": "goto", "lat": home.lat, "lon": home.lon, "alt_m": TAKEOFF_M})
        _until(lambda: _waiting(gcs, sysid) is None, 5.0, "the goto ended the wait")
        obs.wait_until(lambda: near(home.lat, home.lon), SETTLE_S, f"sysid {sysid} back over home")
        quiet_until = time.monotonic() + QUIET_S
        while time.monotonic() < quiet_until:
            assert "LAND" not in obs.mode(sysid), "the cancelled land_here still landed"
            time.sleep(0.5)

        _accepted(gcs, sysid, target)
        obs.wait_until(lambda: near(target["lat"], target["lon"]), SETTLE_S,
                       f"sysid {sysid} within {ARRIVAL_M:.0f} m of the point")
        obs.wait_until(lambda: "LAND" in obs.mode(sysid) or not obs.armed(sysid), SETTLE_S,
                       f"sysid {sysid} landing by itself")
        _until(lambda: _waiting(gcs, sysid) is None, 10.0, "the wait ended")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
        landed = obs.position(sysid)
        assert metres(landed.lat, landed.lon, target["lat"], target["lon"]) <= ARRIVAL_M + 1.0, landed
    finally:
        gcs.stop()
