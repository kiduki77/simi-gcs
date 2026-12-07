"""Every selected stack comes up and the observer sees what it should.

MAVLink stacks: HEARTBEAT and a GPS-fixed position near the test site from each
expected sysid (1 on ardupilot, px4 and px4-companion; 11, 12, 13 on swarm), and
no other vehicle on the link. The video stack: its RTSP source describes an H.264
video track.
"""

from __future__ import annotations

import math
import time

import pytest

from parity.observer.observer import GPS_S
from parity.sitl.cli import rtsp_describe, selected_stack_names

TEST_SITE = (34.611195370122324, 127.2059363287375)
TEST_SITE_RADIUS_M = 1000.0
_SETTLE_S = 3.0


def _meters(a: tuple[float, float], b: tuple[float, float]) -> float:
    mean_lat = math.radians((a[0] + b[0]) / 2)
    dy = (b[0] - a[0]) * 111_320.0
    dx = (b[1] - a[1]) * 111_320.0 * math.cos(mean_lat)
    return math.hypot(dx, dy)


@pytest.mark.parametrize("name", selected_stack_names())
def test_stack_is_observable(name, sitl, observer):
    stack = sitl(name)
    if stack.sysids:
        obs = observer(stack)
        started = time.monotonic()
        for sysid in stack.sysids:
            obs.wait_heartbeat(sysid)
            position = obs.position(sysid, GPS_S)
            distance = _meters(TEST_SITE, (position.lat, position.lon))
            assert distance < TEST_SITE_RADIUS_M, f"sysid {sysid} at {position}, {distance:.0f} m from the test site"
            print(f"{name} sysid {sysid}: mode {obs.mode(sysid)}, armed {obs.armed(sysid)}, {position}, "
                  f"fix seen {time.monotonic() - started:.1f} s after attach")
        time.sleep(_SETTLE_S)
        assert obs.vehicles() == sorted(stack.sysids), f"vehicles on {stack.observer}: {obs.vehicles()}"
    if stack.rtsp:
        sdp = rtsp_describe(stack.rtsp)
        assert "m=video" in sdp and "H264" in sdp, f"{stack.rtsp} SDP has no H.264 video track:\n{sdp}"
