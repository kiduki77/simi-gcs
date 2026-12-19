"""A mission planned above the ground goes up as items above home (G4-09, G4-19).

The operator plans two waypoints a fixed height above the terrain. The server reads the vehicle's
own HOME_POSITION, follows the GLO-30 terrain and sends home-relative items only: the flight
controller holds no terrain frame, and each planned waypoint sits at its ground height plus the
planned height, less the ground under home. The observer reads the same items from the flight
controller. The vehicle is never armed.
"""

from __future__ import annotations

import pytest
from command_basics import gcs_exe  # noqa: F401
from mission_roundtrip import _check_held, _connect, _hop, _save, _upload_when_ready
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
ABOVE_GROUND_M = 30.0
# MAV_FRAME_GLOBAL_RELATIVE_ALT and its INT variant.
RELATIVE_FRAMES = {3, 6}
# MAV_FRAME_GLOBAL_TERRAIN_ALT and its INT variant.
TERRAIN_FRAMES = {10, 11}
WAYPOINT = 16
# GLO-30 is bilinear between 1 arc second posts; the server and this check read the same posts.
HEIGHT_ABS_M = 0.5


def _ground(gcs: Gcs, points: list[dict]) -> list[float]:
    status, reply = gcs.call("POST", "/api/ops/v1/terrain/elevations", {"points": points})
    assert status == 200, reply
    heights = []
    for point, elevation in zip(points, reply["elevations"], strict=True):
        assert elevation["status"] == "known", (point, elevation)
        heights.append(elevation["amsl_m"])
    return heights


@pytest.mark.parametrize("name", STACKS)
def test_terrain_mission_uploads_relative_to_home(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    home = obs.position(stack.sysids[0])
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        sysid = _connect(gcs, stack)
        plan = _hop("terrain", home.lat, home.lon, frame="terrain", m=ABOVE_GROUND_M)
        key = _save(gcs, plan)
        record = _upload_when_ready(gcs, sysid, key)
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]

        # `items` are the logical items; ArduPilot's `wire` adds its home placeholder in front.
        frames = {item["frame"] for item in record["items"] if item["command"] == WAYPOINT}
        assert frames and frames <= RELATIVE_FRAMES, f"waypoints go up above home: {frames}"
        assert not any(item["frame"] in TERRAIN_FRAMES for item in record["wire"]), record["wire"]

        planned = [step["item"]["at"] for step in plan["head"] if step["item"]["kind"] == "waypoint"]
        home_ground = record["home"]["ground_amsl_m"]
        for point, ground in zip(planned, _ground(gcs, planned), strict=True):
            at = (round(point["lat_deg"] * 1e7), round(point["lon_deg"] * 1e7))
            items = [item for item in record["items"] if item["command"] == WAYPOINT and (item["x"], item["y"]) == at]
            assert len(items) == 1, f"one waypoint at {point}: {record['items']}"
            wanted = ground + ABOVE_GROUND_M - home_ground
            assert abs(items[0]["z"] - wanted) <= HEIGHT_ABS_M, (point, items[0]["z"], wanted)

        _check_held(name, obs, sysid, record)
    finally:
        gcs.stop()
