"""An operator flies a vehicle to a point on the map, and a keep-in fence pulls the point in (G2-16, G2-18).

Ported from the old GCS's test_goto_loop. simi-gcs runs as a real process with a keep-in fence 40 m
around home. A goto on the ground is refused. In the air, a goto 55 m north lies outside the fence:
the server answers with the point it really sent, 5 m inside the fence, and the independent observer
sees the vehicle settle within 3 m of that point, never of the requested one. The vehicle then
returns and lands.
"""

from __future__ import annotations

import math

import pytest
from command_basics import _accepted, _arm, _command, _ready, gcs_exe  # noqa: F401
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
TAKEOFF_M = 15.0
GOTO_M = 25.0
NORTH_DEG = 0.0005  # about 55 m
FENCE_M = 40.0
MARGIN_M = 5.0
ARRIVAL_M = 3.0
ROUTE_S = 60.0
CLIMB_S = 60.0
GOTO_S = 120.0
LANDED_S = 240.0
M_PER_DEG = 111_320.0


def metres(lat_a: float, lon_a: float, lat_b: float, lon_b: float) -> float:
    north = (lat_b - lat_a) * M_PER_DEG
    east = (lon_b - lon_a) * M_PER_DEG * math.cos(math.radians(lat_a))
    return math.hypot(north, east)


def keep_in_around(lat: float, lon: float, half_m: float) -> dict:
    dlat = half_m / M_PER_DEG
    dlon = half_m / (M_PER_DEG * math.cos(math.radians(lat)))
    ring = [[lon - dlon, lat - dlat], [lon + dlon, lat - dlat], [lon + dlon, lat + dlat],
            [lon - dlon, lat + dlat], [lon - dlon, lat - dlat]]
    return {"kind": "keep_in", "polygon": {"type": "Polygon", "coordinates": [ring]}}


@pytest.mark.parametrize("name", STACKS)
def test_goto_pulled_into_the_fence_arrives_there(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted with home known")
        status, fence = gcs.call("PUT", "/api/ops/v1/fences/e2e-field", keep_in_around(home.lat, home.lon, FENCE_M))
        assert status == 200, fence

        target = {"verb": "goto", "lat": home.lat + NORTH_DEG, "lon": home.lon, "alt_m": GOTO_M}
        status, answer = _command(gcs, sysid, target)
        assert (status, answer["code"]) == (409, "disarmed"), answer

        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "takeoff", "alt_m": TAKEOFF_M})
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.8, CLIMB_S,
                       f"sysid {sysid} at {TAKEOFF_M:.0f} m")

        answer = _accepted(gcs, sysid, target)
        adjusted = answer["adjusted"]
        assert adjusted is not None and adjusted["fence"] == "e2e-field", answer
        applied = adjusted["applied"]
        pulled_in = metres(home.lat, home.lon, applied["lat_deg"], applied["lon_deg"])
        assert abs(pulled_in - (FENCE_M - MARGIN_M)) < 1.5, f"applied {pulled_in:.1f} m from home"

        def at_applied() -> bool:
            p = obs.position(sysid)
            return metres(p.lat, p.lon, applied["lat_deg"], applied["lon_deg"]) <= ARRIVAL_M

        obs.wait_until(at_applied, GOTO_S, f"sysid {sysid} within {ARRIVAL_M:.0f} m of the clamped point")
        here = obs.position(sysid)
        assert metres(here.lat, here.lon, target["lat"], target["lon"]) > 10.0, "it went past the fence"

        _accepted(gcs, sysid, {"verb": "rtl"})
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} home and disarmed")
        status, _ = gcs.call("DELETE", "/api/ops/v1/fences/e2e-field")
        assert status == 204
    finally:
        gcs.stop()
