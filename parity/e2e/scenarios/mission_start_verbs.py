"""The start verbs fly an uploaded mission only when they should, on ArduPilot and PX4 (G4-17).

Ported from the old GCS's tests/e2e/test_mission_start_verbs.py. simi-gcs runs as a real process
over one TCP link to the stack's mavp2p, and every outcome is judged by the independent observer
on its own mavp2p output:

- V1. A disarmed `mission_start` is 409 `disarmed`, and the vehicle stays disarmed in its mode.
- V2. A hop (takeoff 20 m, two waypoints about 100 m out, RTL) uploads with link loss `off`, and
  the flight controller holds the record's `wire`.
- V3. After the arm (ArduPilot GUIDED, PX4 LOITER with the virtual RC) `mission_start` is 200, the
  vehicle enters AUTO or MISSION and climbs past 18 m before it leaves the takeoff item.
- V4. In flight, an upload and a clear are both 409 `vehicle_airborne`, and nothing changed: the
  vehicle still holds V2's `wire`, the uploads list has no new row and V2's row is not cleared.
- V5. Once `w0` is reached and the vehicle is `REWIND_CLEAR_M` past it, `set_current` back to
  `w0` is 200, MISSION_CURRENT goes back to it and `w0` is reached a second time. A dropped
  command shows neither, so it cannot pass. Inside its acceptance radius (PX4 multicopter
  NAV_ACC_RAD, 10 m by default) PX4 counts the rewound item reached at once and moves on before
  the next 1 Hz MISSION_CURRENT, so the rewind waits until the vehicle is clear of `w0`.
- V6. The mission flies to its RTL item, lands and disarms; a clear on the ground empties the
  vehicle's mission and marks V2's row cleared.
- V7. A `mission_start` of the cleared vehicle after an arm is refused, and from the arm to the
  disarm the vehicle never enters the mission mode or climbs above 2 m.

Every wait ends at a named state and fails at once on its fail states. `HANG_GUARD_S` only stops a
stalled run; no assertion bounds elapsed time. The scenarios share one vehicle: ArduCopter starts
from a full battery and gets back the charge it had, and the vehicle ends landed and disarmed,
PX4 in LOITER.
"""

from __future__ import annotations

import math
import threading
import time
from collections.abc import Callable

import pytest
from command_basics import _accepted, _arm, _command, gcs_exe  # noqa: F401
from mission_roundtrip import (
    NOT_YET,
    _check_held,
    _connect,
    _hop,
    _save,
    _upload,
    _upload_when_ready,
    _uploads,
)
from mission_safety_push import _arm_retrying, _has, _land_and_disarm
from mission_start_first_item import _battery_percent, _set_battery
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
HANG_GUARD_S = 300.0
POLL_S = 0.2
CLIMBED_M = 18.0
# Three times PX4's default multicopter acceptance radius (NAV_ACC_RAD 10 m); w0 to w1 is 100 m.
REWIND_CLEAR_M = 30.0
AIRBORNE_M = 5.0
LANDED_M = 1.0
GROUND_M = 2.0
MAV_CMD_NAV_WAYPOINT = 16
MAV_CMD_NAV_RETURN_TO_LAUNCH = 20
MAV_CMD_NAV_TAKEOFF = 22
MISSION_MODE = {"ardupilot": "AUTO", "px4": "MISSION"}
HOLD_MODE = {"ardupilot": "GUIDED", "px4": "LOITER"}
RETURN_MODES = {"ardupilot": frozenset({"AUTO", "RTL", "LAND"}), "px4": frozenset({"MISSION", "RTL", "LAND"})}
# What the merged checkers of mission_safety_push.py read, besides the RTL altitude.
SAFETY_VALUES = {
    "ardupilot": ("FS_THR_ENABLE", "FS_OPTIONS", "FS_GCS_ENABLE", "FS_GCS_TIMEOUT", "BATT_LOW_MAH", "BATT_FS_LOW_ACT"),
    "px4": ("NAV_RCL_ACT", "COM_RCL_EXCEPT", "NAV_DLL_ACT", "COM_DLL_EXCEPT", "COM_DL_LOSS_T", "BAT_CRIT_THR",
            "COM_LOW_BAT_ACT"),
}
OVERRIDES = ("ops.mission.airspace_override", "ops.mission.altitude_override")
AUDIT = "/api/platform/v1/audit?kind={kind}&limit=50"


def _shown(obs, sysid: int) -> str:
    current = obs.mission_current(sysid)
    return (f"mode {obs.mode(sysid)}, armed {obs.armed(sysid)}, "
            f"relative alt {obs.position(sysid).relative_alt_m:.1f} m, "
            f"MISSION_CURRENT {current[-1][1] if current else None}, reached {obs.items_reached(sysid)[-6:]}")


def _wait(obs, sysid: int, state: str, done: Callable[[], bool],
          fault: Callable[[], str | None] = lambda: None) -> None:
    """Polls until `done`. A `fault` fails at once; `HANG_GUARD_S` only stops a stalled run."""
    stalled = time.monotonic() + HANG_GUARD_S
    while not done():
        why = fault()
        assert why is None, f"{state}: {why} ({_shown(obs, sysid)})"
        assert time.monotonic() < stalled, f"stalled in {state} ({_shown(obs, sysid)})"
        time.sleep(POLL_S)


def _flight_fault(obs, sysid: int, modes: frozenset[str], *, airborne: bool = True) -> str | None:
    """Why the vehicle is no longer flying the mission: disarmed, landed, or in another mode."""
    if not obs.armed(sysid):
        return "disarmed"
    mode = obs.mode(sysid)
    if mode not in modes:
        return f"left the mission in {mode}"
    if airborne and obs.position(sysid).relative_alt_m < LANDED_M:
        return "landed"
    return None


def _seqs(wire: list[dict]) -> tuple[int, int, int, int]:
    """The wire seq of the hop's takeoff, `w0`, `w1` and RTL item."""
    takeoff = [item["seq"] for item in wire if item["command"] == MAV_CMD_NAV_TAKEOFF]
    waypoints = [item["seq"] for item in wire if item["command"] == MAV_CMD_NAV_WAYPOINT]
    rtl = [item["seq"] for item in wire if item["command"] == MAV_CMD_NAV_RETURN_TO_LAUNCH]
    assert len(takeoff) == 1 and len(rtl) == 1, wire
    # ArduPilot item 0 is home, a NAV_WAYPOINT before the takeoff.
    w0, w1 = [seq for seq in waypoints if seq > takeoff[0]]
    return takeoff[0], w0, w1, rtl[0]


def _from_item_m(obs, sysid: int, item: dict) -> float:
    """Horizontal metres from the vehicle to the wire `item`."""
    here = obs.position(sysid)
    lat, lon = item["x"] / 1e7, item["y"] / 1e7
    north = (lat - here.lat) * 111_320.0
    east = (lon - here.lon) * 111_320.0 * math.cos(math.radians(here.lat))
    return math.hypot(north, east)


def _rtl_param(obs, sysid: int, name: str) -> str:
    if name == "px4":
        return "RTL_RETURN_ALT"
    return "RTL_ALT_M" if _has(obs, sysid, "RTL_ALT_M") else "RTL_ALT"


def _safety_names(obs, sysid: int, name: str) -> tuple[str, ...]:
    return (_rtl_param(obs, sysid, name), *SAFETY_VALUES[name])


def _safety_values(obs, sysid: int, names: tuple[str, ...]) -> tuple[tuple[str, float | int], ...]:
    return tuple((n, obs.param(sysid, n)) for n in names)


def _audit(gcs: Gcs, kind: str) -> list[dict]:
    status, page = gcs.call("GET", AUDIT.format(kind=kind))
    assert status == 200, page
    return [event for event in page["events"] if event["kind"] == kind]


def _override_ids(gcs: Gcs) -> list[int]:
    return [event["id"] for kind in OVERRIDES for event in _audit(gcs, kind)]


def _hold_mode(gcs: Gcs, obs, sysid: int, name: str) -> None:
    mode = HOLD_MODE[name]
    if obs.mode(sysid) != mode:
        _accepted(gcs, sysid, {"verb": "set_mode", "mode": mode}, obs)
    _wait(obs, sysid, f"in {mode}", lambda: obs.mode(sysid) == mode)


def _arm_for(gcs: Gcs, obs, sysid: int, name: str) -> None:
    if name == "ardupilot":
        _arm(gcs, obs, sysid, True)
    else:
        _arm_retrying(gcs, obs, sysid)


def _start(gcs: Gcs, obs, sysid: int, name: str, body: dict) -> dict:
    """The start's 200. The one refusal retried is 409 `disarmed` after the autopilot disarmed
    itself on the ground since the arm: it arms again and starts once more."""
    status, answer = _command(gcs, sysid, body)
    if (status, answer.get("code")) == (409, "disarmed"):
        assert not obs.armed(sysid), f"refused disarmed while the observer shows armed: {answer}"
        print(f"{name}: the autopilot disarmed itself before the start; arming again")
        _arm_for(gcs, obs, sysid, name)
        status, answer = _command(gcs, sysid, body)
    assert status == 200, (body, status, answer)
    return answer


def _start_body(name: str, takeoff: int) -> dict:
    return {"verb": "mission_start"} if name == "ardupilot" else {"verb": "mission_start", "first_item": takeoff}


def _clear(gcs: Gcs, obs, sysid: int) -> tuple[int, dict | None]:
    """The clear's answer once the vehicle is read; `NOT_YET` refusals are retried."""
    stalled = time.monotonic() + HANG_GUARD_S
    while True:
        status, answer = gcs.call("DELETE", f"/api/ops/v1/vehicles/{sysid}/mission")
        if status < 300 or (answer or {}).get("code") not in NOT_YET:
            return status, answer
        assert time.monotonic() < stalled, f"stalled in the clear: {answer} ({_shown(obs, sysid)})"
        time.sleep(2.0)


class _Highest:
    """The highest relative altitude the observer shows while it runs, sampled every `POLL_S`."""

    def __init__(self, obs, sysid: int) -> None:
        self.obs, self.sysid = obs, sysid
        self.highest = obs.position(sysid).relative_alt_m
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="highest altitude", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        while not self._stop.wait(POLL_S):
            self.highest = max(self.highest, self.obs.position(self.sysid).relative_alt_m)

    def stop(self) -> float:
        self._stop.set()
        self._thread.join(timeout=5.0)
        return max(self.highest, self.obs.position(self.sysid).relative_alt_m)


@pytest.mark.parametrize("name", STACKS)
def test_mission_start_and_set_current(name, sitl, observer, virtual_rc, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    if name == "px4":
        assert virtual_rc(stack).streaming, "the vehicle arms with RC present"
    mission = MISSION_MODE[name]
    flying = frozenset({mission})
    home = obs.position(sysid)
    charge = _battery_percent(stack.observer, sysid) if name == "ardupilot" else None
    if charge is not None:
        _set_battery(stack.observer, sysid, 100)
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        _hold_mode(gcs, obs, sysid, name)
        safety_names = _safety_names(obs, sysid, name)

        # V1. A disarmed start.
        assert not obs.armed(sysid), "disarmed before V1"
        mode = obs.mode(sysid)
        mark = time.monotonic()
        status, answer = _command(gcs, sysid, _start_body(name, 0))
        assert (status, answer.get("code")) == (409, "disarmed"), answer
        timeline = obs.timeline(sysid)
        assert not obs.armed(sysid) and not [a for t, a in timeline.armed if t >= mark], timeline.armed
        assert obs.mode(sysid) == mode and not [m for t, m in timeline.modes if t >= mark], timeline.modes
        print(f"V1 {name}: disarmed start refused {status} {answer['code']}, still disarmed in {mode}")

        # V2. The upload.
        key = _save(gcs, _hop("start verbs", home.lat, home.lon))
        record = _upload_when_ready(gcs, sysid, key)
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
        _check_held(name, obs, sysid, record)
        takeoff, w0, w1, rtl = _seqs(record["wire"])
        print(f"V2 {name}: upload {record['id']} held, takeoff {takeoff}, w0 {w0}, w1 {w1}, rtl {rtl}")

        # V3. Arm and start; the vehicle enters the mission and climbs out of its takeoff.
        _hold_mode(gcs, obs, sysid, name)
        _arm_for(gcs, obs, sysid, name)
        _start(gcs, obs, sysid, name, _start_body(name, takeoff))
        started = time.monotonic()
        hold = HOLD_MODE[name]
        _wait(obs, sysid, f"entering {mission}", lambda: obs.mode(sysid) == mission,
              lambda: _flight_fault(obs, sysid, frozenset({hold, mission}), airborne=False))

        def climb_fault() -> str | None:
            why = _flight_fault(obs, sysid, flying, airborne=False)
            if why is not None:
                return why
            past = [seq for t, seq in obs.mission_current(sysid) if t >= started and seq > takeoff]
            if past and obs.position(sysid).relative_alt_m < CLIMBED_M:
                return f"MISSION_CURRENT {past[0]} past the takeoff below {CLIMBED_M:.0f} m"
            return None

        _wait(obs, sysid, f"climbing past {CLIMBED_M:.0f} m", lambda: obs.position(sysid).relative_alt_m > CLIMBED_M,
              climb_fault)
        print(f"V3 {name}: started in {mission}, climbed past {CLIMBED_M:.0f} m")

        # V4. Upload and clear refused in flight; nothing changed.
        assert obs.position(sysid).relative_alt_m > AIRBORNE_M, _shown(obs, sysid)
        rows = [row["id"] for row in _uploads(gcs, sysid)]
        values, overrides = _safety_values(obs, sysid, safety_names), _override_ids(gcs)
        status, answer = _upload(gcs, sysid, key)
        assert (status, answer.get("code")) == (409, "vehicle_airborne"), (status, answer)
        status, answer = gcs.call("DELETE", f"/api/ops/v1/vehicles/{sysid}/mission")
        assert (status, (answer or {}).get("code")) == (409, "vehicle_airborne"), (status, answer)
        _check_held(name, obs, sysid, record)
        after = _uploads(gcs, sysid)
        assert [row["id"] for row in after] == rows, "a refused upload added a row"
        assert next(row for row in after if row["id"] == record["id"])["cleared_at_ms"] is None, after[0]
        assert _safety_values(obs, sysid, safety_names) == values, "a refused upload changed a safety value"
        assert _override_ids(gcs) == overrides, "a refused upload wrote an override row"
        assert _flight_fault(obs, sysid, flying) is None, _shown(obs, sysid)
        print(f"V4 {name}: upload and clear refused vehicle_airborne, upload {record['id']} still held")

        # V5. Rewind to w0 once it is reached.
        _wait(obs, sysid, f"reaching w0 ({w0})",
              lambda: w0 in [seq for t, seq in obs.items_reached_at(sysid) if t >= started],
              lambda: _flight_fault(obs, sysid, flying))
        _wait(obs, sysid, f"MISSION_CURRENT past w0 ({w0})",
              lambda: bool(obs.mission_current(sysid)) and obs.mission_current(sysid)[-1][1] > w0,
              lambda: _flight_fault(obs, sysid, flying))
        w0_item = next(item for item in record["wire"] if item["seq"] == w0)
        _wait(obs, sysid, f"{REWIND_CLEAR_M:.0f} m past w0 ({w0})",
              lambda: _from_item_m(obs, sysid, w0_item) > REWIND_CLEAR_M,
              lambda: _flight_fault(obs, sysid, flying))
        sent = time.monotonic()
        status, answer = _command(gcs, sysid, {"verb": "set_current", "item": w0})
        assert status == 200, (status, answer)

        def back_at() -> float | None:
            return next((t for t, seq in obs.mission_current(sysid) if t >= sent and seq == w0), None)

        def rewind_fault() -> str | None:
            why = _flight_fault(obs, sysid, flying)
            if why is not None:
                return why
            back = back_at()
            later = [seq for t, seq in obs.items_reached_at(sysid)
                     if t >= sent and seq > w0 and (back is None or t < back)]
            return f"reached item {later[0]} after set_current before MISSION_CURRENT showed {w0}" if later else None

        _wait(obs, sysid, f"MISSION_CURRENT back at w0 ({w0})", lambda: back_at() is not None, rewind_fault)
        back = back_at()
        _wait(obs, sysid, f"reaching w0 ({w0}) again",
              lambda: w0 in [seq for t, seq in obs.items_reached_at(sysid) if t >= back],
              lambda: _flight_fault(obs, sysid, flying))
        print(f"V5 {name}: set_current {w0} {status}, MISSION_CURRENT went back and w0 was reached again")

        # V6. On to the RTL item, land, disarm; then clear on the ground.
        _wait(obs, sysid, "returning, landing and disarming", lambda: not obs.armed(sysid),
              lambda: None if obs.mode(sysid) in RETURN_MODES[name] else f"left the mission in {obs.mode(sysid)}")
        status, answer = _clear(gcs, obs, sysid)
        assert 200 <= status < 300, (status, answer)
        held = obs.mission_items(sysid)
        if name == "ardupilot":
            assert len(held) <= 1 and all(item.seq == 0 for item in held), held
        else:
            assert held == [], held
        cleared = next(row for row in _uploads(gcs, sysid) if row["id"] == record["id"])
        assert cleared["cleared_at_ms"] is not None, cleared
        print(f"V6 {name}: landed and disarmed, cleared, {len(held)} items held")

        # V7. A start of the cleared vehicle after an arm.
        _hold_mode(gcs, obs, sysid, name)
        mark = time.monotonic()
        highest = _Highest(obs, sysid)
        try:
            _arm_for(gcs, obs, sysid, name)
            status, answer = _command(gcs, sysid, _start_body(name, takeoff))
            assert status != 200 and answer.get("code"), (status, answer)
            if obs.armed(sysid):
                _command(gcs, sysid, {"verb": "disarm"})
            _wait(obs, sysid, "disarmed after the refused start", lambda: not obs.armed(sysid))
        finally:
            climbed = highest.stop()
        modes = [m for t, m in obs.timeline(sysid).modes if t >= mark]
        assert mission not in modes, f"entered {mission} after the refused start: {modes}"
        assert climbed <= GROUND_M, f"climbed to {climbed:.1f} m after the refused start"
        print(f"V7 {name}: cleared start refused {status} {answer['code']}, highest {climbed:.1f} m, modes {modes}")
    finally:
        try:
            _land_and_disarm(gcs, obs, sysid)
            if name == "px4":
                _command(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"})
        finally:
            gcs.stop()
            if charge is not None:
                _set_battery(stack.observer, sysid, charge)
