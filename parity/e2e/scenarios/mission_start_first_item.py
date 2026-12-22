"""An ArduCopter mission_start flies from the mission's first item, whatever MIS_RESTART says (#125).

ArduCopter 4.5.7 does not read MISSION_START's first item, and with the default MIS_RESTART 0 an
entry into AUTO resumes where the mission stopped. simi-gcs runs as a real process over one TCP link
to the stack's mavp2p and sends `{"verb": "mission_start"}` as DO_SET_MISSION_CURRENT(0) and then
MISSION_START(0, 0). The independent observer, on its own mavp2p output, reads MISSION_CURRENT and
MISSION_ITEM_REACHED:

- a start to the vehicle flying its mission in AUTO is refused as vehicle_in_mission_mode, and the
  mission goes on where it was;
- after a pause (BRAKE) past item 4, a start reaches waypoint 2 before any later item, with
  MIS_RESTART 0 and with MIS_RESTART 1;
- a start past the first item is refused as invalid_param and the vehicle stays in BRAKE.

pymavlink (sysid 251) uploads the mission, sets DISARM_DELAY to 0 so the vehicle armed on the ground
never disarms itself while the safety check runs, and sets MIS_RESTART. Each test brings the vehicle
to its own starting state. At the end the vehicle returns, lands and disarms, and the parameters
and the link-loss choice go back to what they were.

The scenarios share one SITL vehicle and its battery monitor, and the safety push sets a 10 % reserve
(BATT_LOW_MAH) below which ArduCopter refuses to arm. These flights are long, so they start from a
full battery (MAV_CMD_BATTERY_RESET) and leave the charge they found, and later scenarios arm as
they would without them.
"""

from __future__ import annotations

import math
import os
import time
from collections.abc import Iterator
from dataclasses import dataclass

import pytest
from command_basics import _accepted, _arm, _command, _vehicle
from mission_safety_push import _connect, _push, _upload
from multi_vehicle_link import Gcs, _build_gcs, _until
from pad_order_swarm import _set_param

from parity.observer.observer import Observer
from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
LEG_M = 60.0
ALT_M = 20.0
FLY_S = 90.0
MODE_S = 30.0
# The safety check before the item frame (up to 13 s) and two ACKs (up to 3 s each), with margin.
ANCHOR_S = 30.0
FIRST_WAYPOINT_S = 60.0
WATCH_S = 5.0
LANDED_S = 180.0
UPLOADER_SYSID = 251
REQUEST_S = 2.0
BATTERY_S = 30.0


def _mission(home_lat: float, home_lon: float) -> list:
    """0 home, 1 take off, 2 to 5 a square of `LEG_M` sides north and east of home, 6 return."""
    rel = mavlink.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT
    north = LEG_M / 111_320.0
    east = LEG_M / (111_320.0 * math.cos(math.radians(home_lat)))

    def at(dn: float, de: float) -> tuple[int, int]:
        return int((home_lat + dn) * 1e7), int((home_lon + de) * 1e7)

    lat, lon = at(0.0, 0.0)
    return [
        (mavlink.MAV_FRAME_GLOBAL_INT, mavlink.MAV_CMD_NAV_WAYPOINT, lat, lon, 0.0),
        (rel, mavlink.MAV_CMD_NAV_TAKEOFF, lat, lon, ALT_M),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, *at(north, 0.0), ALT_M),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, *at(north, east), ALT_M),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, *at(0.0, east), ALT_M),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, *at(-north, east), ALT_M),
        (rel, mavlink.MAV_CMD_NAV_RETURN_TO_LAUNCH, 0, 0, 0.0),
    ]


def _battery_percent(url: str, sysid: int) -> int:
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        deadline = time.monotonic() + BATTERY_S
        while time.monotonic() < deadline:
            msg = conn.recv_match(type="SYS_STATUS", blocking=True, timeout=0.5)
            if msg is not None and msg.get_srcSystem() == sysid and msg.battery_remaining >= 0:
                return msg.battery_remaining
        pytest.fail(f"sysid {sysid}: no battery charge reported", pytrace=False)
    finally:
        conn.close()


def _set_battery(url: str, sysid: int, percent: int) -> None:
    """Sets the first battery's remaining charge (MAV_CMD_BATTERY_RESET)."""
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        deadline = time.monotonic() + BATTERY_S
        while time.monotonic() < deadline:
            conn.mav.command_long_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, mavlink.MAV_CMD_BATTERY_RESET, 0,
                                       1, percent, 0, 0, 0, 0, 0)
            answered = time.monotonic() + REQUEST_S
            while time.monotonic() < answered:
                msg = conn.recv_match(type="COMMAND_ACK", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == sysid
                        and msg.command == mavlink.MAV_CMD_BATTERY_RESET):
                    assert msg.result == mavlink.MAV_RESULT_ACCEPTED, f"battery reset to {percent} %: {msg}"
                    return
        pytest.fail(f"sysid {sysid}: battery reset to {percent} % never answered", pytrace=False)
    finally:
        conn.close()


@dataclass
class Flight:
    obs: Observer
    gcs: Gcs
    sysid: int
    url: str


def _current(f: Flight) -> int | None:
    samples = f.obs.mission_current(f.sysid)
    return samples[-1][1] if samples else None


def _shown_by_server(f: Flight, mode: str) -> bool:
    shown = _vehicle(f.gcs, f.sysid)["mode"]
    return shown["state"] == "fresh" and shown["value"].get("name") == mode


def _flying_past(f: Flight, item: int) -> None:
    """Flies the mission in AUTO until MISSION_CURRENT is `item` or later, without stopping it."""
    if not f.obs.armed(f.sysid):
        _arm(f.gcs, f.obs, f.sysid, ardupilot=True)
        _until(lambda: _shown_by_server(f, "GUIDED"), MODE_S, "the server shows GUIDED")
        _accepted(f.gcs, f.sysid, {"verb": "mission_start"})
    elif f.obs.mode(f.sysid) != "AUTO":
        _accepted(f.gcs, f.sysid, {"verb": "continue"}, f.obs)
    f.obs.wait_until(lambda: f.obs.mode(f.sysid) == "AUTO" and (_current(f) or 0) >= item, FLY_S,
                     f"sysid {f.sysid} flying its mission past item {item}")


def _paused_past(f: Flight, item: int) -> None:
    """Flies past `item` and pauses there in BRAKE, shown so by the observer and the server."""
    _flying_past(f, item)
    _accepted(f.gcs, f.sysid, {"verb": "pause"}, f.obs)
    f.obs.wait_until(lambda: f.obs.mode(f.sysid) == "BRAKE", MODE_S, f"sysid {f.sysid} in BRAKE")
    _until(lambda: _shown_by_server(f, "BRAKE"), MODE_S, "the server shows BRAKE")
    assert (_current(f) or 0) >= item, f.obs.mission_current(f.sysid)[-5:]


def _flies_to_the_first_waypoint(f: Flight, sent: float) -> None:
    """After `sent`, MISSION_CURRENT goes back to the first items, and waypoint 2 is reached before
    any later item. Samples before that anchor went out before the item frame, so they do not count."""

    def anchor() -> float | None:
        return next((t for t, seq in f.obs.mission_current(f.sysid) if t >= sent and seq <= 2), None)

    f.obs.wait_until(lambda: anchor() is not None, ANCHOR_S,
                     f"MISSION_CURRENT back at the first items: {f.obs.mission_current(f.sysid)[-5:]}")
    since = anchor()

    def reached() -> list[int]:
        return [seq for t, seq in f.obs.items_reached_at(f.sysid) if t >= since and seq >= 2]

    f.obs.wait_until(lambda: reached(), FIRST_WAYPOINT_S, "a waypoint reached after the start")
    assert reached()[0] == 2, f"the first waypoint reached after the start was {reached()[0]}, not 2"


@pytest.fixture(scope="module")
def flight(name, sitl, tmp_path_factory) -> Iterator[Flight]:
    stack = sitl(name)
    sysid = stack.sysids[0]
    obs = Observer(stack.observer)
    gcs = None
    try:
        disarm_delay = obs.param(sysid, "DISARM_DELAY")
        charge = _battery_percent(stack.observer, sysid)
        _set_battery(stack.observer, sysid, 100)
        home = obs.position(sysid)
        _upload(stack.observer, sysid, _mission(home.lat, home.lon))
        _set_param(stack.observer, sysid, "DISARM_DELAY", 0)
        _set_param(stack.observer, sysid, "MIS_RESTART", 0)
        gcs = Gcs(_build_gcs(), tmp_path_factory.mktemp("gcs"))
        _connect(gcs, stack)
        # A mission starts only on a vehicle whose safety settings Simi pushed and verified (G4-22).
        _push(gcs, sysid, {}, "rtl")
        yield Flight(obs, gcs, sysid, stack.observer)
        _set_param(stack.observer, sysid, "MIS_RESTART", 0)
        if obs.armed(sysid):
            _command(gcs, sysid, {"verb": "rtl"})
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned, landed and disarmed")
        _set_param(stack.observer, sysid, "DISARM_DELAY", disarm_delay)
        _set_battery(stack.observer, sysid, charge)
        _push(gcs, sysid, {}, "off")
    finally:
        if gcs is not None:
            gcs.stop()
        obs.close()


@pytest.mark.parametrize("name", STACKS, scope="module")
def test_start_in_the_mission_mode_is_refused(name, flight):
    f = flight
    _flying_past(f, 3)
    sent = time.monotonic()
    status, answer = _command(f.gcs, f.sysid, {"verb": "mission_start"})
    assert (status, answer.get("code")) == (409, "vehicle_in_mission_mode"), answer
    assert answer["params"]["mode"] == "AUTO", answer
    time.sleep(WATCH_S)
    modes = [mode for t, mode in f.obs.timeline(f.sysid).modes if t >= sent]
    assert modes == [] and f.obs.mode(f.sysid) == "AUTO", f"left AUTO: {modes}"
    restarted = [seq for t, seq in f.obs.mission_current(f.sysid) if t >= sent and seq <= 2]
    assert not restarted, f"the mission went back to item {restarted[0]}"
    reached = [seq for t, seq in f.obs.items_reached_at(f.sysid) if t >= sent and seq <= 2]
    assert not reached, f"item {reached[0]} reached again"


@pytest.mark.parametrize("name", STACKS, scope="module")
def test_start_after_a_partial_mission_flies_to_the_first_item(name, flight):
    f = flight
    _set_param(f.url, f.sysid, "MIS_RESTART", 0)
    _paused_past(f, 4)
    sent = time.monotonic()
    _accepted(f.gcs, f.sysid, {"verb": "mission_start"})
    _flies_to_the_first_waypoint(f, sent)


@pytest.mark.parametrize("name", STACKS, scope="module")
def test_start_with_mis_restart_1_flies_to_the_first_item(name, flight):
    f = flight
    _set_param(f.url, f.sysid, "MIS_RESTART", 1)
    try:
        _paused_past(f, 4)
        sent = time.monotonic()
        _accepted(f.gcs, f.sysid, {"verb": "mission_start", "first_item": 1})
        _flies_to_the_first_waypoint(f, sent)
    finally:
        _set_param(f.url, f.sysid, "MIS_RESTART", 0)


@pytest.mark.parametrize("name", STACKS, scope="module")
def test_start_past_the_first_item_is_refused(name, flight):
    f = flight
    _paused_past(f, 4)
    before = _current(f)
    sent = time.monotonic()
    status, answer = _command(f.gcs, f.sysid, {"verb": "mission_start", "first_item": 3})
    assert (status, answer.get("code")) == (400, "invalid_param"), answer
    assert answer["params"]["field"] == "first_item", answer
    time.sleep(WATCH_S)
    modes = [mode for t, mode in f.obs.timeline(f.sysid).modes if t >= sent]
    assert modes == [] and f.obs.mode(f.sysid) == "BRAKE", f"left BRAKE: {modes}"
    moved = {seq for t, seq in f.obs.mission_current(f.sysid) if t >= sent} - {before}
    assert not moved, f"MISSION_CURRENT moved from {before} to {sorted(moved)}"
