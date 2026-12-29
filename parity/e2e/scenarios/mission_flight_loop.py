"""Mission progress on the vehicle snapshot numbers a flown mission by its upload record (G4-16, OPS-27).

simi-gcs runs as a real process over one TCP link to the ArduPilot stack's mavp2p. An operator
uploads a hop (takeoff, two waypoints, return) through simi-gcs, arms the vehicle and starts the
mission. The vehicle's `mission_progress` then rests on that upload: `basis.upload_id` is the
record's id and `total_items` is its item count without home, which is what MISSION_CURRENT.total
reports. The current item reaches 2 or more, and the reached item equals the last
MISSION_ITEM_REACHED seq that the independent observer heard on its own mavp2p output, because
ArduPilot numbers the record's items from seq 1. The vehicle returns, lands and disarms.

The scenarios share one SITL vehicle and its battery, and ArduCopter refuses to arm below the
reserve the safety push sets. The flight starts from a full battery and leaves the charge it found,
as `mission_start_first_item.py` does.

On PX4 (G4-17 F1) the same hop flies too: armed in LOITER with the stack's virtual RC and started
from the takeoff's wire seq. PX4's wire has no home item, so `total_items` is the record's whole
`wire` and the reached item is the last MISSION_ITEM_REACHED seq + 1. Its waits end at a named
state and fail at once when the vehicle disarms, lands or leaves the mission mode;
`HANG_GUARD_S` only stops a stalled run.

Moved from the old GCS's tests/e2e/test_mission_flight_loop.py.
"""

from __future__ import annotations

import pytest
from command_basics import _accepted, _arm, _command, _vehicle, gcs_exe  # noqa: F401
from mission_roundtrip import _connect, _hop, _save, _upload_when_ready
from mission_safety_push import _arm_retrying, _land_and_disarm
from mission_start_first_item import _battery_percent, _set_battery
from mission_start_verbs import RETURN_MODES, _flight_fault, _hold_mode, _seqs, _start, _wait
from multi_vehicle_link import Gcs, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
PX4 = [n for n in selected_stack_names() if n == "px4"]
# Takeoff, a 100 m leg and the first waypoint, with room for CI load.
PROGRESS_S = 240.0
LANDED_S = 300.0


def _progress(gcs: Gcs, sysid: int) -> dict | None:
    """The fresh `mission_progress` value the server shows, or `None`."""
    shown = (_vehicle(gcs, sysid) or {}).get("mission_progress", {})
    return shown.get("value") if shown.get("state") == "fresh" else None


def _uploaded_hop(gcs: Gcs, obs, sysid: int, items_of) -> tuple[dict, int]:
    """Uploads a hop and waits until progress rests on its record. `items_of` gives the record's
    item count from its wire."""
    home = obs.position(sysid)
    record = _upload_when_ready(gcs, sysid, _save(gcs, _hop("progress hop", home.lat, home.lon)))
    assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
    items = items_of(record["wire"])
    basis = {"kind": "upload", "upload_id": record["id"]}
    _until(lambda: (_progress(gcs, sysid) or {}).get("basis") == basis, PROGRESS_S,
           f"progress on upload {record['id']}: {_progress(gcs, sysid)}")
    assert _progress(gcs, sysid)["total_items"] == items, _progress(gcs, sysid)
    return basis, items


@pytest.mark.parametrize("name", STACKS)
def test_mission_progress_follows_the_upload_record(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    charge = _battery_percent(stack.observer, sysid)
    _set_battery(stack.observer, sysid, 100)
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        basis, items = _uploaded_hop(gcs, obs, sysid, lambda wire: len(wire) - 1)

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
            _set_battery(stack.observer, sysid, charge)


@pytest.mark.parametrize("name", PX4)
def test_px4_mission_progress_follows_the_upload_record(name, sitl, observer, virtual_rc, gcs_exe,  # noqa: F811
                                                        tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    assert virtual_rc(stack).streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    flying = frozenset({"MISSION"})
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        _hold_mode(gcs, obs, sysid, name)
        home = obs.position(sysid)
        record = _upload_when_ready(gcs, sysid, _save(gcs, _hop("progress hop", home.lat, home.lon)))
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
        basis = {"kind": "upload", "upload_id": record["id"]}
        items = len(record["wire"])
        takeoff, *_ = _seqs(record["wire"])
        _wait(obs, sysid, f"progress on upload {record['id']}",
              lambda: (_progress(gcs, sysid) or {}).get("basis") == basis)

        reached_before = len(obs.items_reached(sysid))
        _arm_retrying(gcs, obs, sysid)
        _start(gcs, obs, sysid, name, {"verb": "mission_start", "first_item": takeoff})
        _wait(obs, sysid, "entering MISSION", lambda: obs.mode(sysid) == "MISSION",
              lambda: _flight_fault(obs, sysid, frozenset({"LOITER", "MISSION"}), airborne=False))

        def at_item_2() -> bool:
            progress = _progress(gcs, sysid) or {}
            return progress.get("basis") == basis and (progress.get("current_item") or 0) >= 2

        _wait(obs, sysid, "current item 2 or later", at_item_2,
              lambda: _flight_fault(obs, sysid, flying, airborne=False))

        def reached_matches() -> bool:
            progress = _progress(gcs, sysid) or {}
            heard = obs.items_reached(sysid)[reached_before:]
            return bool(heard) and progress.get("reached_item") == heard[-1] + 1

        _wait(obs, sysid, "reached item equal to the observer's last reached seq + 1", reached_matches,
              lambda: _flight_fault(obs, sysid, flying))
        progress = _progress(gcs, sysid)
        assert progress["basis"] == basis and progress["total_items"] == items, progress
        assert progress["reached_item"] <= progress["current_item"], progress
        print(f"F1 {name}: item {progress['current_item']} of {items}, reached {progress['reached_item']}")

        _accepted(gcs, sysid, {"verb": "rtl"}, obs)
        _wait(obs, sysid, "returning, landing and disarming", lambda: not obs.armed(sysid),
              lambda: None if obs.mode(sysid) in RETURN_MODES[name] else f"left the return in {obs.mode(sysid)}")
    finally:
        try:
            _land_and_disarm(gcs, obs, sysid)
            _command(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"})
        finally:
            gcs.stop()
