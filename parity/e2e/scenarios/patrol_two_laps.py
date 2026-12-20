"""A patrol of three points flies two laps, and the upload record names each arrival (G4-24).

simi-gcs runs as a real process over one TCP link to the ArduPilot stack's mavp2p. An operator
saves a plan whose one step is a patrol of three points around home, two laps, and uploads it. Two
laps fit the item cap, so they go up written out. The record's `patrol_map` names the point and lap
of each item it sent. The operator arms the vehicle and starts the mission. The independent
observer, on its own mavp2p output, collects every MISSION_ITEM_REACHED until the vehicle has
returned, landed and disarmed. Each point is reached twice, once per lap, in the record's order,
and each arrival's `seq` is the one the map gives that point and lap.
"""

from __future__ import annotations

import pytest
from command_basics import _accepted, _arm, gcs_exe  # noqa: F401
from mission_roundtrip import _connect, _north_east, _plan, _save, _step, _upload_when_ready
from mission_safety_push import _land_and_disarm
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
# Takeoff, six legs of 30 m, the return and the landing, with room for CI load.
FLIGHT_S = 420.0
ALT_M = 20.0
LAPS = 2
# North and east of home, metres.
POINTS = {"gate": (30.0, 0.0), "roof": (30.0, 30.0), "yard": (0.0, 30.0)}


def _patrol(lat: float, lon: float) -> dict:
    points = []
    for point_id, (north_m, east_m) in POINTS.items():
        p_lat, p_lon = _north_east(lat, lon, north_m, east_m)
        points.append({"id": point_id, "position": {"lat_deg": p_lat, "lon_deg": p_lon},
                       "alt": {"m": ALT_M, "frame": "relative"}, "dwell_s": 0, "actions": []})
    return _step("patrol", {"kind": "intent", "intent": {
        "kind": "patrol", "points": points, "repeat": {"kind": "times", "laps": LAPS}, "speed_mps": None,
    }})


@pytest.mark.parametrize("name", STACKS)
def test_patrol_two_laps_reach_the_mapped_points(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        key = _save(gcs, _plan("patrol two laps", [_patrol(home.lat, home.lon)]))
        record = _upload_when_ready(gcs, sysid, key)
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]

        mapped = {entry["seq"]: (entry["point_id"], entry["lap"]["n"]) for entry in record["patrol_map"]["entries"]}
        planned = [(point_id, lap) for lap in range(1, LAPS + 1) for point_id in POINTS]
        assert sorted(mapped.values(), key=planned.index) == planned, record["patrol_map"]

        reached_before = len(obs.items_reached(sysid))
        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "mission_start"}, obs)
        obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} flew the patrol, landed and disarmed")

        reached = obs.items_reached(sysid)[reached_before:]
        arrivals = [mapped[seq] for seq in reached if seq in mapped]
        assert arrivals == planned, f"arrivals {arrivals}, reached seqs {reached}, map {mapped}"
        for point_id in POINTS:
            assert sum(1 for seen, _ in arrivals if seen == point_id) == LAPS, (point_id, arrivals)
        print(f"{name}: {len(arrivals)} arrivals at {len(POINTS)} points match the upload record")
    finally:
        try:
            _land_and_disarm(gcs, obs, sysid)
        finally:
            gcs.stop()
