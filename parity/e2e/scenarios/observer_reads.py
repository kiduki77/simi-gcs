"""The observer reads back what is really on the flight controller.

A bare pymavlink client on the server endpoint plays the ground station: it
uploads a mission and a fence, and the observer, on its own mavp2p output, must
download the same items. Parameters read through the observer must match the
vehicle's identity.
"""

from __future__ import annotations

import os

import pytest

os.environ.setdefault("MAVLINK20", "1")
from pymavlink import mavutil  # noqa: E402

from parity.sitl.cli import selected_stack_names  # noqa: E402

mavlink = mavutil.mavlink

SYSID_PARAM = {"ardupilot": "SYSID_THISMAV", "px4": "MAV_SYS_ID"}
STACKS = [n for n in selected_stack_names() if n in SYSID_PARAM]
SITE = (34.611195370122324, 127.2059363287375)


def _offset(north_m: float, east_m: float) -> tuple[int, int]:
    return round((SITE[0] + north_m / 111_320.0) * 1e7), round((SITE[1] + east_m / 91_600.0) * 1e7)


def _mission() -> list[tuple[int, int, tuple[float, float, float, float], tuple[int, int], float]]:
    rel = mavlink.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT
    return [
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, (0, 0, 0, 0), _offset(0, 0), 0.0),
        (rel, mavlink.MAV_CMD_NAV_TAKEOFF, (0, 0, 0, 0), _offset(0, 0), 20.0),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, (0, 0, 0, 0), _offset(60, 0), 20.0),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, (0, 0, 0, 0), _offset(60, 60), 25.0),
    ]


def _fence() -> list[tuple[int, int, tuple[float, float, float, float], tuple[int, int], float]]:
    vertex = mavlink.MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION
    corners = [_offset(-200, -200), _offset(-200, 200), _offset(200, 200), _offset(200, -200)]
    return [(mavlink.MAV_FRAME_GLOBAL, vertex, (4, 0, 0, 0), c, 0.0) for c in corners]


def _upload(server: str, sysid: int, mission_type: int, items: list) -> None:
    conn = mavutil.mavlink_connection(server, source_system=255, source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        conn.wait_heartbeat(timeout=30)
        conn.mav.mission_count_send(sysid, 1, len(items), mission_type)
        while True:
            msg = conn.recv_match(type=["MISSION_REQUEST_INT", "MISSION_REQUEST", "MISSION_ACK"],
                                  blocking=True, timeout=10)
            assert msg is not None, f"upload type {mission_type}: vehicle stopped asking"
            if msg.get_srcSystem() != sysid or msg.target_system != 255 or msg.mission_type != mission_type:
                continue
            if msg.get_type() == "MISSION_ACK":
                assert msg.type == mavlink.MAV_MISSION_ACCEPTED, f"upload type {mission_type} rejected: {msg}"
                return
            frame, command, params, (x, y), z = items[msg.seq]
            conn.mav.mission_item_int_send(sysid, 1, msg.seq, frame, command, 0, 1, *params, x, y, z, mission_type)
    finally:
        conn.close()


def _clear(server: str, sysid: int, mission_type: int) -> None:
    conn = mavutil.mavlink_connection(server, source_system=255, source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        conn.wait_heartbeat(timeout=30)
        conn.mav.mission_clear_all_send(sysid, 1, mission_type)
        conn.recv_match(type="MISSION_ACK", blocking=True, timeout=5)
    finally:
        conn.close()


@pytest.mark.parametrize("name", STACKS)
def test_observer_reads_identity_param(name, sitl, observer):
    stack = sitl(name)
    obs = observer(stack)
    for sysid in stack.sysids:
        assert obs.param(sysid, SYSID_PARAM[name]) == sysid


@pytest.mark.parametrize("name", STACKS)
@pytest.mark.parametrize("kind", ["mission", "fence"])
def test_observer_downloads_what_was_uploaded(name, kind, sitl, observer):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    mission_type, items, read = {
        "mission": (mavlink.MAV_MISSION_TYPE_MISSION, _mission(), obs.mission_items),
        "fence": (mavlink.MAV_MISSION_TYPE_FENCE, _fence(), obs.fence_items),
    }[kind]
    # ArduPilot keeps its home in mission item 0 and overwrites whatever was sent there.
    first = 1 if kind == "mission" and name == "ardupilot" else 0
    obs.wait_heartbeat(sysid)
    _upload(stack.server, sysid, mission_type, items)
    try:
        downloaded = read(sysid)
        assert [(i.command, i.x, i.y) for i in downloaded[first:]] == [
            (c, x, y) for _, c, _, (x, y), _ in items[first:]], downloaded
    finally:
        _clear(stack.server, sysid, mission_type)
    assert read(sysid)[first:] == []
