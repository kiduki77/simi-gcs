"""Mission progress on the vehicle snapshot numbers a flown mission by its upload record (G4-16, OPS-27).

simi-gcs runs as a real process over one TCP link to the ArduPilot stack's mavp2p. An operator
uploads a hop (takeoff, two waypoints, return) through simi-gcs, arms the vehicle and starts the
mission. The vehicle's `mission_progress` then rests on that upload: `basis.upload_id` is the
record's id and `total_items` is its item count without home, which is what MISSION_CURRENT.total
reports. The current item reaches 2 or more, and the reached item equals the last
MISSION_ITEM_REACHED seq that the independent observer heard on its own mavp2p output, because
ArduPilot numbers the record's items from seq 1. The vehicle returns, lands and disarms.

Moved from the old GCS's tests/e2e/test_mission_flight_loop.py.
"""

from __future__ import annotations

import pytest
from command_basics import _accepted, _arm, _vehicle, gcs_exe  # noqa: F401
from mission_roundtrip import _connect, _hop, _save, _upload_when_ready
from mission_safety_push import _land_and_disarm
from multi_vehicle_link import Gcs, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
# Takeoff, a 100 m leg and the first waypoint, with room for CI load.
PROGRESS_S = 240.0
LANDED_S = 300.0


def _progress(gcs: Gcs, sysid: int) -> dict | None:
    """The fresh `mission_progress` value the server shows, or `None`."""
    shown = (_vehicle(gcs, sysid) or {}).get("mission_progress", {})
    return shown.get("value") if shown.get("state") == "fresh" else None


@pytest.mark.parametrize("name", STACKS)
def test_mission_progress_follows_the_upload_record(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        record = _upload_when_ready(gcs, sysid, _save(gcs, _hop("progress hop", home.lat, home.lon)))
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
        items = len(record["wire"]) - 1
        basis = {"kind": "upload", "upload_id": record["id"]}
        _until(lambda: (_progress(gcs, sysid) or {}).get("basis") == basis, PROGRESS_S,
               f"progress on upload {record['id']}: {_progress(gcs, sysid)}")
        assert _progress(gcs, sysid)["total_items"] == items, _progress(gcs, sysid)

        reached_before = len(obs.items_reached(sysid))
        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "mission_start"}, obs)

        def flying() -> bool:
            progress = _progress(gcs, sysid) or {}
            return progress.get("basis") == basis and (progress.get("current_item") or 0) >= 2

        _until(flying, PROGRESS_S, f"current item 2 or later: {_progress(gcs, sysid)}")

        def reached_matches() -> bool:
            progress = _progress(gcs, sysid) or {}
            heard = obs.items_reached(sysid)[reached_before:]
            return bool(heard) and progress.get("reached_item") == heard[-1]

        _until(reached_matches, PROGRESS_S,
               f"reached item {_progress(gcs, sysid)}, observer {obs.items_reached(sysid)[reached_before:]}")
        progress = _progress(gcs, sysid)
        assert progress["basis"] == basis and progress["total_items"] == items, progress
        assert progress["reached_item"] <= progress["current_item"], progress
        print(f"{name}: item {progress['current_item']} of {items}, reached {progress['reached_item']}")

        _accepted(gcs, sysid, {"verb": "rtl"}, obs)
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned, landed and disarmed")
    finally:
        try:
            _land_and_disarm(gcs, obs, sysid)
        finally:
            gcs.stop()
