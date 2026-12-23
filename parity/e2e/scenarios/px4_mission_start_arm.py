"""A PX4 mission_start from Simi never arms the vehicle (#126, spec A-11).

PX4 v1.18 arms on MISSION_START (Commander.cpp:1273-1301). Simi's PX4 start therefore never sends
it: MISSION_SET_CURRENT moves the current item to `first_item`, MISSION_CURRENT shows it, and
DO_SET_MODE(MISSION) enters the mission without arming. The start goes only while a fresh
HEARTBEAT shows the vehicle armed.

`test_px4_mission_mode_gate` is the design's SITL gate, sent by pymavlink (sysid 251) with no
Simi on the link. G1: an armed PX4 on the ground in LOITER takes MISSION_SET_CURRENT(k) and then
DO_SET_MODE(MISSION), climbs, keeps MISSION_CURRENT at k and reaches k first. G2: a disarmed PX4
accepts DO_SET_MODE(MISSION) and stays disarmed. G3: an RTL with RTL_TYPE 1 flies the mission's
items to its landing, and MISSION_SET_CURRENT moves it there while the mode stays RTL, so Simi
counts PX4 RTL as a mission mode a start is refused in.

`test_px4_mission_start_arms_a_disarmed_vehicle` shows the premise: MISSION_START arms a disarmed
PX4. `test_px4_mission_start_needs_seen_armed` drives simi-gcs over one TCP link: a fresh disarm
refuses `disarmed`, a paused autopilot refuses `observation_stale` on `armed` and nothing arms,
and a start right after the operator's arm flies from `first_item`.
"""

from __future__ import annotations

import math
import os
import struct
import subprocess
import time

import pytest
from _honesty import accepted as _accepted
from _honesty import command as _command
from command_basics import _vehicle, gcs_exe  # noqa: F401
from mission_safety_push import _arm_retrying, _connect, _land_and_disarm, _push, _upload
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

PX4 = [n for n in selected_stack_names() if n == "px4"]
PILOT_SYSID = 251
# PX4 custom modes: main mode AUTO with its sub modes.
AUTO = 4
LOITER = 3
MISSION = 4
RTL = 5
ALT_M = 10.0
CLIMBED_M = 5.0
ACK_S = 3.0
ARM_S = 180.0
MODE_S = 30.0
CURRENT_S = 30.0
CLIMB_S = 90.0
REACH_S = 180.0
LANDED_S = 300.0
QUIET_S = 10.0
STALE_TRIES = 3
STALE_POLL_S = 0.2
STALE_WAIT_S = 30.0
# What a start sent once the link counts the paused vehicle lost answers: the stale window was missed.
NOT_STALE = {"link_down", "unknown_vehicle", "observation_unknown"}


class Pilot:
    """A ground station of its own on the stack's mavp2p (sysid 251). It never sends HEARTBEAT,
    so the autopilot keeps Simi, when one is linked, as its ground station. Each send opens a
    connection of its own: mavp2p drops a TCP client that stops reading while the vehicle flies."""

    def __init__(self, url: str, sysid: int) -> None:
        self.url = url
        self.sysid = sysid

    def _connect(self):
        return mavutil.mavlink_connection(self.url, source_system=PILOT_SYSID,
                                          source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)

    def command(self, command: int, *params: float) -> int | None:
        """The autopilot's COMMAND_ACK result for `command`, or None when none came."""
        conn = self._connect()
        try:
            padded = [*params, *([0.0] * (7 - len(params)))]
            conn.mav.command_long_send(self.sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, command, 0, *padded)
            deadline = time.monotonic() + ACK_S
            while time.monotonic() < deadline:
                msg = conn.recv_match(type="COMMAND_ACK", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == self.sysid and msg.command == command
                        and msg.target_system == PILOT_SYSID):
                    return msg.result
            return None
        finally:
            conn.close()

    def set_mode(self, sub_mode: int) -> int | None:
        return self.command(mavlink.MAV_CMD_DO_SET_MODE, mavlink.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED, AUTO, sub_mode)

    def set_current(self, seq: int) -> None:
        conn = self._connect()
        try:
            conn.mav.mission_set_current_send(self.sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, seq)
        finally:
            conn.close()

    def set_int(self, name: str, value: int) -> None:
        conn = self._connect()
        try:
            conn.mav.param_set_send(self.sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, name.encode(),
                                    _px4_float(value), mavlink.MAV_PARAM_TYPE_INT32)
        finally:
            conn.close()

    def clear_rally(self) -> int | None:
        """The autopilot's MISSION_ACK result for clearing its rally points, or None when none came."""
        conn = self._connect()
        try:
            conn.mav.mission_clear_all_send(self.sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, mavlink.MAV_MISSION_TYPE_RALLY)
            deadline = time.monotonic() + ACK_S
            while time.monotonic() < deadline:
                msg = conn.recv_match(type="MISSION_ACK", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == self.sysid and msg.target_system == PILOT_SYSID
                        and msg.mission_type == mavlink.MAV_MISSION_TYPE_RALLY):
                    return msg.type
            return None
        finally:
            conn.close()


def _px4_float(value: int) -> float:
    return struct.unpack("<f", struct.pack("<i", value))[0]


def _north_east(lat: float, lon: float, north_m: float, east_m: float) -> tuple[int, int]:
    north = lat + north_m / 111_320.0
    east = lon + east_m / (111_320.0 * math.cos(math.radians(lat)))
    return int(north * 1e7), int(east * 1e7)


def _mission(lat: float, lon: float, legs: list[tuple[float, float]], *, land_start: bool = False) -> list:
    """Take off over home, fly `legs` (metres north and east of home), land at the last leg."""
    rel = mavlink.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT
    home = _north_east(lat, lon, 0.0, 0.0)
    items = [(rel, mavlink.MAV_CMD_NAV_TAKEOFF, *home, ALT_M)]
    for i, (north_m, east_m) in enumerate(legs):
        if land_start and i == len(legs) - 1:
            items.append((mavlink.MAV_FRAME_MISSION, mavlink.MAV_CMD_DO_LAND_START, 0, 0, 0.0))
        items.append((rel, mavlink.MAV_CMD_NAV_WAYPOINT, *_north_east(lat, lon, north_m, east_m), ALT_M))
    last = legs[-1]
    items.append((rel, mavlink.MAV_CMD_NAV_LAND, *_north_east(lat, lon, *last), 0.0))
    return items


def _current(obs, sysid: int) -> int | None:
    shown = obs.mission_current(sysid)
    return shown[-1][1] if shown else None


def _reached_since(obs, sysid: int, mark: int) -> list[int]:
    return obs.items_reached(sysid)[mark:]


def _pilot_arm(pilot: Pilot, obs, sysid: int) -> None:
    deadline = time.monotonic() + ARM_S
    while not obs.armed(sysid):
        assert time.monotonic() < deadline, f"sysid {sysid} not armed within {ARM_S:.0f} s"
        pilot.command(mavlink.MAV_CMD_COMPONENT_ARM_DISARM, 1)
        end = time.monotonic() + 2.0
        while time.monotonic() < end and not obs.armed(sysid):
            time.sleep(0.1)


def _pilot_loiter(pilot: Pilot, obs, sysid: int) -> None:
    obs.wait_until(lambda: pilot.set_mode(LOITER) == mavlink.MAV_RESULT_ACCEPTED and "LOITER" in obs.mode(sysid),
                   MODE_S, f"sysid {sysid} in LOITER")


def _pilot_landed(pilot: Pilot, obs, sysid: int) -> None:
    if obs.armed(sysid):
        pilot.command(mavlink.MAV_CMD_NAV_LAND)
    obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
    _pilot_loiter(pilot, obs, sysid)


def _set_int(pilot: Pilot, obs, sysid: int, name: str, value: int) -> None:
    def written() -> bool:
        pilot.set_int(name, value)
        return obs.param(sysid, name) == value

    obs.wait_until(written, MODE_S, f"sysid {sysid} {name} {value}")


def _cursor_at(pilot: Pilot, obs, sysid: int, seq: int) -> None:
    def shown() -> bool:
        if _current(obs, sysid) == seq:
            return True
        pilot.set_current(seq)
        return False

    obs.wait_until(shown, CURRENT_S, f"sysid {sysid} MISSION_CURRENT {seq}")


@pytest.mark.parametrize("name", PX4)
def test_px4_mission_mode_gate(name, sitl, observer, virtual_rc):
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    assert rc.streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    pilot = Pilot(stack.observer, sysid)
    k = 2
    try:
        _upload(stack.observer, sysid, _mission(home.lat, home.lon, [(40.0, 0.0), (80.0, 0.0), (0.0, 0.0)]))
        _pilot_loiter(pilot, obs, sysid)
        _cursor_at(pilot, obs, sysid, 0)

        # G1. The item, then the mission mode, on a vehicle armed on the ground.
        _pilot_arm(pilot, obs, sysid)
        mark = len(obs.items_reached(sysid))
        _cursor_at(pilot, obs, sysid, k)
        assert pilot.set_mode(MISSION) == mavlink.MAV_RESULT_ACCEPTED, "DO_SET_MODE(MISSION) accepted"
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > CLIMBED_M, CLIMB_S,
                       f"sysid {sysid} climbed above {CLIMBED_M} m")
        assert _current(obs, sysid) == k, f"MISSION_CURRENT after the entry: {obs.mission_current(sysid)[-5:]}"
        obs.wait_until(lambda: _reached_since(obs, sysid, mark), REACH_S, f"sysid {sysid} reached an item")
        assert _reached_since(obs, sysid, mark)[0] == k, f"first item reached: {_reached_since(obs, sysid, mark)}"
        print(f"G1: MISSION_CURRENT {k} held through the entry, first reached {k}")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} ended its mission and disarmed")
        _pilot_loiter(pilot, obs, sysid)

        # G2. The mission mode on a disarmed vehicle.
        _cursor_at(pilot, obs, sysid, 0)
        assert pilot.set_mode(MISSION) == mavlink.MAV_RESULT_ACCEPTED, "DO_SET_MODE(MISSION) accepted disarmed"
        quiet_until = time.monotonic() + QUIET_S
        while time.monotonic() < quiet_until:
            assert not obs.armed(sysid), "DO_SET_MODE(MISSION) armed the vehicle"
            time.sleep(0.2)
        print(f"G2: disarmed in {obs.mode(sysid)} for {QUIET_S:.0f} s after DO_SET_MODE(MISSION)")
        _pilot_loiter(pilot, obs, sysid)

        # G3. MISSION_SET_CURRENT during an RTL that flies to the mission landing.
        far = [(150.0, 0.0), (150.0, 100.0), (30.0, 30.0)]
        items = _mission(home.lat, home.lon, far, land_start=True)
        _upload(stack.observer, sysid, items)
        # RTL_TYPE 1 picks the closest of the mission landing and the rally points; earlier scenarios leave rally points.
        obs.wait_until(lambda: pilot.clear_rally() == mavlink.MAV_MISSION_ACCEPTED and not obs.rally_items(sysid),
                       MODE_S, f"sysid {sysid} has no rally points")
        _set_int(pilot, obs, sysid, "RTL_TYPE", 1)
        _pilot_loiter(pilot, obs, sysid)
        _cursor_at(pilot, obs, sysid, 0)
        _pilot_arm(pilot, obs, sysid)
        assert pilot.set_mode(MISSION) == mavlink.MAV_RESULT_ACCEPTED
        obs.wait_until(lambda: (_current(obs, sysid) or 0) >= 2, REACH_S, f"sysid {sysid} past item 1")
        assert pilot.set_mode(RTL) == mavlink.MAV_RESULT_ACCEPTED, "RTL accepted"
        obs.wait_until(lambda: "RTL" in obs.mode(sysid), MODE_S, f"sysid {sysid} in RTL")
        obs.wait_until(lambda: (_current(obs, sysid) or 0) >= 3, REACH_S, f"sysid {sysid} RTL at its land start")
        before = _current(obs, sysid)
        _cursor_at(pilot, obs, sysid, 1)
        assert "RTL" in obs.mode(sysid), f"G3: the mode after MISSION_SET_CURRENT: {obs.mode(sysid)}"
        print(f"G3: in RTL, MISSION_SET_CURRENT(1) moved the RTL from item {before} to item 1")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned and disarmed")
    finally:
        _set_int(pilot, obs, sysid, "RTL_TYPE", 0)
        _pilot_landed(pilot, obs, sysid)


@pytest.mark.parametrize("name", PX4)
def test_px4_mission_start_arms_a_disarmed_vehicle(name, sitl, observer, virtual_rc):
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    assert rc.streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    pilot = Pilot(stack.observer, sysid)
    try:
        _upload(stack.observer, sysid, _mission(home.lat, home.lon, [(20.0, 0.0), (20.0, 20.0)]))
        _pilot_loiter(pilot, obs, sysid)
        assert not obs.armed(sysid), "disarmed before MISSION_START"
        deadline = time.monotonic() + ARM_S
        while not obs.armed(sysid):
            assert time.monotonic() < deadline, f"MISSION_START never armed sysid {sysid} within {ARM_S:.0f} s"
            pilot.command(mavlink.MAV_CMD_MISSION_START, 0, 0)
            end = time.monotonic() + 2.0
            while time.monotonic() < end and not obs.armed(sysid):
                time.sleep(0.1)
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        print(f"{name}: MISSION_START armed a disarmed vehicle into {obs.mode(sysid)}")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} flew, landed and disarmed")
    finally:
        _pilot_landed(pilot, obs, sysid)


def _px4_container(stack) -> str:
    out = subprocess.run(["docker", "ps", "-q", "--filter", f"label=com.docker.compose.project={stack.project}",
                          "--filter", "label=com.docker.compose.service=px4"],
                         capture_output=True, encoding="utf-8", check=True).stdout.split()
    assert len(out) == 1, f"one px4 container in {stack.project}: {out}"
    return out[0]


def _docker(*args: str) -> None:
    subprocess.run(["docker", *args], capture_output=True, encoding="utf-8", check=True)


def _start_availability(gcs, sysid: int) -> dict | None:
    vehicle = _vehicle(gcs, sysid)
    if vehicle is None:
        return None
    return next((a for a in vehicle["availability"] if a["verb"] == "mission_start"), None)


def _stale_start(gcs, sysid: int, container: str) -> dict:
    """A start sent while the paused autopilot's armed is stale. The stale window lasts until the
    link counts the vehicle lost, so a try that misses it unpauses and tries again."""
    answers = []
    for _ in range(STALE_TRIES):
        _docker("pause", container)
        try:
            deadline = time.monotonic() + STALE_WAIT_S
            while True:
                shown = _start_availability(gcs, sysid)
                if shown is not None and shown["reason"] == "observation_stale":
                    break
                assert time.monotonic() < deadline, f"mission_start never shown stale: {shown}"
                time.sleep(STALE_POLL_S)
            status, answer = _command(gcs, sysid, {"verb": "mission_start", "first_item": 1})
        finally:
            _docker("unpause", container)
        if answer.get("code") not in NOT_STALE:
            return {"status": status, **answer}
        answers.append((status, answer))
        time.sleep(5.0)
    pytest.fail(f"every stale try missed its window: {answers}", pytrace=False)


@pytest.mark.parametrize("name", PX4)
def test_px4_mission_start_needs_seen_armed(name, sitl, observer, virtual_rc, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    assert rc.streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    first_item = 1
    _upload(stack.observer, sysid, _mission(home.lat, home.lon, [(20.0, 0.0), (20.0, 20.0)]))
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        _connect(gcs, stack)
        _push(gcs, sysid, {}, "rtl")
        _accepted(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"})
        obs.wait_until(lambda: "LOITER" in obs.mode(sysid), MODE_S, f"sysid {sysid} in LOITER")
        assert not obs.armed(sysid)

        # M33. A fresh disarm refuses.
        status, answer = _command(gcs, sysid, {"verb": "mission_start", "first_item": first_item})
        assert (status, answer.get("code")) == (409, "disarmed"), answer
        assert not obs.armed(sysid), "a refused start armed the vehicle"

        # M34, M36. A stale armed refuses on `armed`, and nothing arms after the autopilot comes back.
        stale = _stale_start(gcs, sysid, _px4_container(stack))
        assert (stale["status"], stale.get("code")) == (409, "observation_stale"), stale
        assert stale["params"]["field"] == "armed", stale
        quiet_until = time.monotonic() + QUIET_S
        while time.monotonic() < quiet_until:
            assert not obs.armed(sysid), "the vehicle armed after a refused stale start"
            assert "MISSION" not in obs.mode(sysid), "the vehicle entered MISSION after a refused stale start"
            time.sleep(0.2)

        # M35. The operator's arm, then the start from `first_item`.
        prflt = obs.param(sysid, "COM_DISARM_PRFLT")
        _arm_retrying(gcs, obs, sysid)
        armed_at = time.monotonic()
        status, answer = _command(gcs, sysid, {"verb": "mission_start", "first_item": first_item})
        if (status, answer.get("code")) == (409, "disarmed"):
            disarmed = [at for at, armed in obs.timeline(sysid).armed if at > armed_at and not armed]
            print(f"{name}: auto disarm {disarmed[0] - armed_at:.1f} s after the arm; "
                  f"COM_DISARM_PRFLT {prflt}")
            _arm_retrying(gcs, obs, sysid)
            status, answer = _command(gcs, sysid, {"verb": "mission_start", "first_item": first_item})
        assert status == 200, answer
        assert answer["confirmed_by"] == "ack", answer
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        assert _current(obs, sysid) == first_item, obs.mission_current(sysid)[-5:]
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > CLIMBED_M, CLIMB_S,
                       f"sysid {sysid} climbed above {CLIMBED_M} m")
        print(f"{name}: COM_DISARM_PRFLT {prflt}; start flew from item {first_item}")
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} ended its mission and disarmed")
    finally:
        _land_and_disarm(gcs, obs, sysid)
        _command(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"})
        gcs.stop()
