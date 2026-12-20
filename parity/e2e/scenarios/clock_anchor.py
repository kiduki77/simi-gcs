"""Each firmware answers the GCS's targeted TIMESYNC, and the GCS logs one clock anchor per vehicle and
minute (G6-18 S1, REC-28).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is heard the
link task asks its autopilot every fifth HEARTBEAT with a TIMESYNC that names its sysid, and the anchor
log keeps the lowest-sigma answer of each 60 s window. Within two windows `GET /events?kind=clock_anchor`
lists an anchor of the sysid: an FC boot time, a UTC near the event's own receipt time, and a sigma of
half a round trip under the 1 s bound. No more anchors than windows are logged.
"""

from __future__ import annotations

import time

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
ROUTE_S = 90.0
# The first window closes 60 s after the first answer; the second gives a slow start room.
ANCHOR_S = 150.0
WINDOW_MS = 60_000
MAX_SIGMA_NS = 500_000_000


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _anchors(gcs: Gcs, sysid: int) -> list[dict]:
    status, page = gcs.call("GET", f"/api/ops/v1/events?kind=clock_anchor&sysid={sysid}&limit=500")
    assert status == 200, page
    return page["events"]


@pytest.mark.parametrize("name", STACKS)
def test_the_autopilot_answers_timesync_and_one_anchor_is_logged_a_minute(name, sitl, observer, gcs_exe,
                                                                          tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.wait_heartbeat(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: bool(_anchors(gcs, sysid)), ROUTE_S + ANCHOR_S, f"a clock_anchor of sysid {sysid}")

        anchors = _anchors(gcs, sysid)
        for event in anchors:
            assert event["kind"] == "clock_anchor", event
            assert event["sysid"] == sysid, event
            params = event["params"]
            assert set(params) == {"fc_boot_ns", "utc_ns", "sigma_ns"}, params
            assert params["fc_boot_ns"] > 0, "tc1 is the FC's boot time"
            assert 0 <= params["sigma_ns"] <= MAX_SIGMA_NS, params
            receipt_ns = event["at_wall"] * 1_000_000
            assert receipt_ns - 2_000_000_000 <= params["utc_ns"] <= receipt_ns + 1_000_000, \
                f"the anchor's UTC is its send time plus half the round trip: {event}"
        first = min(event["at_wall"] for event in anchors)
        windows = (time.time() * 1000 - first) // WINDOW_MS + 2
        assert len(anchors) <= windows, f"one anchor per sysid per minute: {len(anchors)} in {windows} windows"
    finally:
        gcs.stop()
