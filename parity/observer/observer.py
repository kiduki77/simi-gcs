"""Independent MAVLink observer for SITL scenarios.

The observer attaches to its own mavp2p output, never to the socket our server
uses, and shares no code with `simi-mavlink`. A scenario drives the server and
asks the observer whether the vehicle really did the thing.

The observer never sends HEARTBEAT, so the autopilot never mistakes it for a
ground station and a dead server still trips the link-loss failsafe. It only
sends targeted read requests (mission, fence, parameter downloads).
"""

from __future__ import annotations

import os
import queue
import struct
import threading
import time
from collections.abc import Callable, Collection, Iterator, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

# Deadlines measured on the old harness (dx-sky_gcs tests/e2e/sitl_loop_harness.py).
HEARTBEAT_S = 60.0
GPS_S = 180.0
ARM_S = 120.0
TAKEOFF_S = 90.0
LAND_S = 240.0

OBSERVER_SYSID = 250
OBSERVER_COMPID = mavlink.MAV_COMP_ID_MISSIONPLANNER

_VEHICLE_AUTOPILOTS = (mavlink.MAV_AUTOPILOT_ARDUPILOTMEGA, mavlink.MAV_AUTOPILOT_PX4)
_REQUEST_TIMEOUT_S = 1.5
_REQUEST_ATTEMPTS = 5


class ObserverTimeout(AssertionError):
    """The vehicle did not show the expected state before the deadline."""


@dataclass(frozen=True)
class Position:
    lat: float
    lon: float
    alt_msl_m: float
    relative_alt_m: float
    fix_type: int


@dataclass(frozen=True)
class MissionItem:
    seq: int
    frame: int
    command: int
    param1: float
    param2: float
    param3: float
    param4: float
    x: int
    y: int
    z: float


@dataclass(frozen=True)
class Timeline:
    """Every mode and armed change the observer saw of one vehicle, oldest first, each stamped with
    `time.monotonic()` when it was read. The first entry is the first HEARTBEAT."""

    autopilot: int
    modes: tuple[tuple[float, str], ...]
    armed: tuple[tuple[float, bool], ...]


def shown_since(changes: Sequence[tuple[float, Any]], shows: Collection[Any], after: float, at: float,
                kept: Collection[Any] = ()) -> float | None:
    """When the state in `shows` that still holds at `at` first showed, if it first showed at or after
    `after`. A value in `kept` carries the state on once it showed but never starts it. None when the
    state does not hold at `at`, or already held just before `after`."""
    before = [value for t, value in changes if t < after]
    if before and before[-1] in shows:
        return None
    start = None
    for t, value in reversed([(t, value) for t, value in changes if after <= t <= at]):
        if value in shows:
            start = t
        elif value not in kept:
            break
    return start


@dataclass
class _Vehicle:
    compid: int
    autopilot: int
    heartbeat: Any
    modes: list[tuple[float, str]]
    armed: list[tuple[float, bool]]
    gps_fix: int = 0
    position: Position | None = None
    reached: list[int] = field(default_factory=list)
    reached_at: list[tuple[float, int]] = field(default_factory=list)
    current: list[tuple[float, int]] = field(default_factory=list)


@dataclass
class _State:
    vehicles: dict[int, _Vehicle] = field(default_factory=dict)
    subscribers: list[queue.Queue] = field(default_factory=list)


class Observer:
    def __init__(self, url: str, connect_timeout_s: float = HEARTBEAT_S) -> None:
        self.url = url
        self._conn = _connect(url, connect_timeout_s)
        self._state = _State()
        self._cond = threading.Condition()
        self._send_lock = threading.Lock()
        self._closed = threading.Event()
        self._reader = threading.Thread(target=self._read_loop, name=f"observer {url}", daemon=True)
        self._reader.start()

    def __enter__(self) -> Observer:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def close(self) -> None:
        self._closed.set()
        self._reader.join(timeout=2.0)
        self._conn.close()

    def vehicles(self) -> list[int]:
        with self._cond:
            return sorted(self._state.vehicles)

    def wait_heartbeat(self, sysid: int, timeout_s: float = HEARTBEAT_S) -> None:
        self._wait(lambda s: sysid in s.vehicles, timeout_s, f"HEARTBEAT from sysid {sysid}")

    def position(self, sysid: int, timeout_s: float = GPS_S) -> Position:
        def fixed(s: _State) -> bool:
            v = s.vehicles.get(sysid)
            return v is not None and v.position is not None and v.position.fix_type >= 3
        self._wait(fixed, timeout_s, f"GPS 3D fix and position from sysid {sysid}")
        with self._cond:
            return self._state.vehicles[sysid].position

    def mode(self, sysid: int) -> str:
        return mavutil.mode_string_v10(self._vehicle(sysid).heartbeat)

    def armed(self, sysid: int) -> bool:
        return _armed(self._vehicle(sysid).heartbeat)

    def timeline(self, sysid: int) -> Timeline:
        vehicle = self._vehicle(sysid)
        with self._cond:
            return Timeline(vehicle.autopilot, tuple(vehicle.modes), tuple(vehicle.armed))

    def wait_until(self, predicate: Callable[[], bool], timeout_s: float, what: str) -> None:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.2)
        raise ObserverTimeout(f"{what}: not reached within {timeout_s:.0f} s ({self._summary()})")

    def items_reached(self, sysid: int) -> list[int]:
        """The `seq` of every MISSION_ITEM_REACHED the vehicle sent since the observer attached, in order."""
        vehicle = self._vehicle(sysid)
        with self._cond:
            return list(vehicle.reached)

    def items_reached_at(self, sysid: int) -> list[tuple[float, int]]:
        """Each MISSION_ITEM_REACHED since the observer attached as `(time.monotonic(), seq)`, in order."""
        vehicle = self._vehicle(sysid)
        with self._cond:
            return list(vehicle.reached_at)

    def mission_current(self, sysid: int) -> list[tuple[float, int]]:
        """Each MISSION_CURRENT since the observer attached as `(time.monotonic(), seq)`, in order."""
        vehicle = self._vehicle(sysid)
        with self._cond:
            return list(vehicle.current)

    def mission_items(self, sysid: int) -> list[MissionItem]:
        return self._download(sysid, mavlink.MAV_MISSION_TYPE_MISSION)

    def fence_items(self, sysid: int) -> list[MissionItem]:
        return self._download(sysid, mavlink.MAV_MISSION_TYPE_FENCE)

    def rally_items(self, sysid: int) -> list[MissionItem]:
        return self._download(sysid, mavlink.MAV_MISSION_TYPE_RALLY)

    def param(self, sysid: int, name: str) -> float | int:
        vehicle = self._vehicle(sysid)
        with self._subscription() as inbox:
            for _ in range(_REQUEST_ATTEMPTS):
                self._send(mavlink.MAVLink_param_request_read_message(
                    sysid, vehicle.compid, name.encode(), -1))
                msg = _await(inbox, _REQUEST_TIMEOUT_S, lambda m: m.get_type() == "PARAM_VALUE"
                             and m.get_srcSystem() == sysid and m.param_id == name)
                if msg is not None:
                    return _param_value(msg, vehicle.autopilot)
        raise ObserverTimeout(f"PARAM_VALUE {name} from sysid {sysid}: no answer after {_REQUEST_ATTEMPTS} requests")

    def param_count(self, sysid: int) -> int:
        """How many parameters the autopilot says it has, from its answer for index 0."""
        vehicle = self._vehicle(sysid)
        with self._subscription() as inbox:
            msg = self._request(
                inbox, mavlink.MAVLink_param_request_read_message(sysid, vehicle.compid, b"", 0),
                lambda m: m.get_type() == "PARAM_VALUE" and m.get_srcSystem() == sysid and m.param_index == 0,
                f"PARAM_VALUE index 0 from sysid {sysid}")
        return msg.param_count

    def _download(self, sysid: int, mission_type: int) -> list[MissionItem]:
        vehicle = self._vehicle(sysid)
        kind = {mavlink.MAV_MISSION_TYPE_FENCE: "fence", mavlink.MAV_MISSION_TYPE_RALLY: "rally"}.get(
            mission_type, "mission")

        def addressed(name: str) -> Callable[[Any], bool]:
            return lambda m: (m.get_type() == name and m.get_srcSystem() == sysid
                              and m.target_system == OBSERVER_SYSID and m.mission_type == mission_type)

        with self._subscription() as inbox:
            count = self._request(
                inbox, mavlink.MAVLink_mission_request_list_message(
                    sysid, vehicle.compid, mission_type),
                addressed("MISSION_COUNT"), f"{kind} MISSION_COUNT from sysid {sysid}").count
            items = []
            for seq in range(count):
                item_msg = self._request(
                    inbox, mavlink.MAVLink_mission_request_int_message(
                        sysid, vehicle.compid, seq, mission_type),
                    lambda m, seq=seq: addressed("MISSION_ITEM_INT")(m) and m.seq == seq,
                    f"{kind} item {seq} from sysid {sysid}")
                items.append(MissionItem(
                    item_msg.seq, item_msg.frame, item_msg.command, item_msg.param1, item_msg.param2,
                    item_msg.param3, item_msg.param4, item_msg.x, item_msg.y, item_msg.z))
            self._send(mavlink.MAVLink_mission_ack_message(
                sysid, vehicle.compid, mavlink.MAV_MISSION_ACCEPTED, mission_type))
        return items

    def _request(self, inbox: queue.Queue, request: Any, match: Callable[[Any], bool], what: str) -> Any:
        for _ in range(_REQUEST_ATTEMPTS):
            self._send(request)
            msg = _await(inbox, _REQUEST_TIMEOUT_S, match)
            if msg is not None:
                return msg
        raise ObserverTimeout(f"{what}: no answer after {_REQUEST_ATTEMPTS} requests")

    def _vehicle(self, sysid: int) -> _Vehicle:
        self.wait_heartbeat(sysid)
        with self._cond:
            return self._state.vehicles[sysid]

    def _wait(self, predicate: Callable[[_State], bool], timeout_s: float, what: str) -> None:
        deadline = time.monotonic() + timeout_s
        with self._cond:
            while not predicate(self._state):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise ObserverTimeout(f"{what}: not seen within {timeout_s:.0f} s ({self._summary_locked()})")
                self._cond.wait(remaining)

    def _summary(self) -> str:
        with self._cond:
            return self._summary_locked()

    def _summary_locked(self) -> str:
        if not self._state.vehicles:
            return f"no vehicle seen on {self.url}"
        parts = []
        for sysid, v in sorted(self._state.vehicles.items()):
            hb = v.heartbeat
            parts.append(f"sysid {sysid}: mode {mavutil.mode_string_v10(hb)}, armed {_armed(hb)}, "
                         f"gps fix {v.gps_fix}, position {v.position}")
        return "; ".join(parts)

    @contextmanager
    def _subscription(self) -> Iterator[queue.Queue]:
        inbox: queue.Queue = queue.Queue()
        with self._cond:
            self._state.subscribers.append(inbox)
        try:
            yield inbox
        finally:
            with self._cond:
                self._state.subscribers.remove(inbox)

    def _send(self, msg: Any) -> None:
        with self._send_lock:
            self._conn.mav.send(msg)

    def _read_loop(self) -> None:
        while not self._closed.is_set():
            try:
                msg = self._conn.recv_match(blocking=True, timeout=0.5)
            except OSError:
                time.sleep(0.5)
                continue
            if msg is None or msg.get_type() == "BAD_DATA":
                continue
            with self._cond:
                _ingest(self._state, msg, time.monotonic())
                for inbox in self._state.subscribers:
                    inbox.put(msg)
                self._cond.notify_all()


def _armed(heartbeat: Any) -> bool:
    return bool(heartbeat.base_mode & mavlink.MAV_MODE_FLAG_SAFETY_ARMED)


def _ingest(state: _State, msg: Any, now: float) -> None:
    sysid = msg.get_srcSystem()
    kind = msg.get_type()
    if kind == "HEARTBEAT":
        if msg.autopilot not in _VEHICLE_AUTOPILOTS:
            return
        mode, armed = mavutil.mode_string_v10(msg), _armed(msg)
        vehicle = state.vehicles.get(sysid)
        if vehicle is None:
            state.vehicles[sysid] = _Vehicle(msg.get_srcComponent(), msg.autopilot, msg, [(now, mode)], [(now, armed)])
            return
        vehicle.heartbeat = msg
        if vehicle.modes[-1][1] != mode:
            vehicle.modes.append((now, mode))
        if vehicle.armed[-1][1] != armed:
            vehicle.armed.append((now, armed))
        return
    vehicle = state.vehicles.get(sysid)
    if vehicle is None or msg.get_srcComponent() != vehicle.compid:
        return
    if kind == "GPS_RAW_INT":
        vehicle.gps_fix = msg.fix_type
    elif kind == "MISSION_ITEM_REACHED":
        vehicle.reached.append(msg.seq)
        vehicle.reached_at.append((now, msg.seq))
    elif kind == "MISSION_CURRENT":
        vehicle.current.append((now, msg.seq))
    elif kind == "GLOBAL_POSITION_INT" and (msg.lat or msg.lon):
        vehicle.position = Position(msg.lat / 1e7, msg.lon / 1e7, msg.alt / 1000.0,
                                    msg.relative_alt / 1000.0, vehicle.gps_fix)


def _param_value(msg: Any, autopilot: int) -> float | int:
    if msg.param_type in (mavlink.MAV_PARAM_TYPE_REAL32, mavlink.MAV_PARAM_TYPE_REAL64):
        return msg.param_value
    if autopilot == mavlink.MAV_AUTOPILOT_PX4:
        # PX4 encodes integer parameters bytewise inside the float field.
        return struct.unpack("<i", struct.pack("<f", msg.param_value))[0]
    return int(msg.param_value)


def _await(inbox: queue.Queue, timeout_s: float, match: Callable[[Any], bool]) -> Any:
    deadline = time.monotonic() + timeout_s
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            msg = inbox.get(timeout=remaining)
        except queue.Empty:
            return None
        if match(msg):
            return msg
    return None


def _connect(url: str, timeout_s: float) -> Any:
    deadline = time.monotonic() + timeout_s
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            return mavutil.mavlink_connection(
                url, source_system=OBSERVER_SYSID, source_component=OBSERVER_COMPID,
                autoreconnect=True, retries=1)
        except OSError as error:
            last_error = error
            time.sleep(1.0)
    raise ObserverTimeout(f"could not connect to {url} within {timeout_s:.0f} s: {last_error}")
