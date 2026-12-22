"""A PX4 mission cut short mid-line resumes from that line's start after landing (G4-12, MIS-26).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p, with the stack's virtual
RC streaming. An operator pushes the safety profile, uploads a survey and flies it. While the
vehicle flies the first line, the operator sends RTL; the vehicle lands and disarms with its
mission unfinished.

The survey takes no photos: the px4 stack has no companion, so the capture gate (spec C-2, G5-30)
refuses a distance-triggered one. With no capture section there is no line to rewind to, so the
resume names the item MISSION_CURRENT shows and goes through from it. A listener on its own mavp2p
connection sees MISSION_ITEM_REACHED for every waypoint from that item to the end, or
MISSION_CURRENT move past it should a reconnect lose one. Once the mission ended and the vehicle
disarmed again, a resume is refused `resume_nothing_left`: PX4 v1.18 reports the finished mission
as complete (premises P1, P2 and P4 of the design). The rewind to a line start is covered by the
ops-mission resume tests until a capture-capable PX4 bench flies this scenario.
"""

from __future__ import annotations

import os
import threading
import time

import pytest
from command_basics import _accepted, gcs_exe  # noqa: F401
from mission_roundtrip import _call, _north_east, _save, _step, _upload_when_ready
from mission_safety_push import _arm_retrying, _connect, _land_and_disarm, _push
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

PX4 = [n for n in selected_stack_names() if n == "px4"]
LISTENER_SYSID = 252
MODE_S = 30.0
LINE_S = 240.0
LANDED_S = 300.0
FLIGHT_S = 600.0
RESUME_S = 120.0
RETRY_S = 2.0
WAYPOINT = 16
# A resume the vehicle could not take yet: it still settles after the landing.
NOT_YET = {"vehicle_rejected", "arm_unconfirmed", "set_current_unconfirmed", "mission_busy"}


class Listener:
    """MISSION_CURRENT and MISSION_ITEM_REACHED of one vehicle, read on a connection of its own so
    the observer's state stays as it is. mavp2p may drop its TCP clients once in a while; the
    connection comes back like the observer's does."""

    def __init__(self, url: str, sysid: int) -> None:
        self.sysid = sysid
        self.current: int | None = None
        self.reached: list[int] = []
        # Every item MISSION_CURRENT moved to, in order.
        self.currents: list[int] = []
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._conn = mavutil.mavlink_connection(url, source_system=LISTENER_SYSID,
                                                source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER,
                                                autoreconnect=True, retries=1)
        self._thread = threading.Thread(target=self._run, name="resume listener", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                msg = self._conn.recv_match(type=["MISSION_CURRENT", "MISSION_ITEM_REACHED"],
                                            blocking=True, timeout=0.5)
            except OSError:
                time.sleep(0.5)
                continue
            if msg is None or msg.get_srcSystem() != self.sysid:
                continue
            with self._lock:
                kind = msg.get_type()
                if kind == "MISSION_CURRENT":
                    if self.current != msg.seq:
                        self.currents.append(msg.seq)
                    self.current = msg.seq
                else:
                    self.reached.append(msg.seq)

    def snapshot(self) -> tuple[int | None, list[int]]:
        with self._lock:
            return self.current, list(self.reached)

    def mark(self) -> tuple[int, int]:
        """Where `passed_since` counts from. The item current now counts once MISSION_CURRENT moves
        past it."""
        with self._lock:
            return len(self.reached), max(len(self.currents) - 1, 0)

    def passed_since(self, mark: tuple[int, int]) -> set[int]:
        """Items reported reached since `mark`, and items MISSION_CURRENT moved past since then.
        PX4 streams the last reached item, so a waypoint right before a DO item can show only as
        that DO item, and a reconnect may lose a report; the progress after it stays."""
        with self._lock:
            reached = set(self.reached[mark[0]:])
            currents = self.currents[mark[1]:]
        moved = {seq for i, later in enumerate(currents) for seq in currents[:i] if later > seq}
        return reached | moved

    def close(self) -> None:
        self._stop.set()
        self._thread.join(timeout=2.0)
        self._conn.close()


def _wait(predicate, timeout_s: float, what: str) -> None:
    deadline = time.monotonic() + timeout_s
    while not predicate():
        assert time.monotonic() < deadline, f"{what}: not within {timeout_s:.0f} s"
        time.sleep(0.5)


def _survey(lat: float, lon: float) -> dict:
    def at(north_m: float, east_m: float) -> dict:
        north, east = _north_east(lat, lon, north_m, east_m)
        return {"lat_deg": north, "lon_deg": east}

    alt = {"m": 30.0, "frame": "relative"}
    area = [at(60.0, 0.0), at(60.0, 60.0), at(140.0, 60.0), at(140.0, 0.0)]
    geometry = {"area": area, "alt": alt, "line_spacing_m": 40.0, "angle_deg": 0.0}
    survey = {"kind": "survey", "geometry": geometry,
              "capture": {"photo": {"kind": "off"}, "video": False},
              "path": {"planned_for": geometry,
                       "waypoints": [at(70.0, 10.0), at(130.0, 10.0), at(130.0, 50.0), at(70.0, 50.0)]},
              "basis": None}
    return {
        "version": 1, "name": "resume-px4", "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [_step("takeoff", {"kind": "takeoff", "alt": {"m": 20.0, "frame": "relative"}}),
                 _step("survey", {"kind": "intent", "intent": survey})],
        "lanes": [], "tail": [_step("end", {"kind": "rtl"})],
    }


def _resume(gcs: Gcs, sysid: int, from_item: int) -> tuple[int, dict]:
    return _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission/resume", {"from_item": from_item})


def _resumed(gcs: Gcs, sysid: int, from_item: int) -> dict:
    deadline = time.monotonic() + RESUME_S
    while True:
        status, body = _resume(gcs, sysid, from_item)
        if status == 200:
            return body
        assert body.get("code") in NOT_YET, (status, body)
        assert time.monotonic() < deadline, f"resume refused for {RESUME_S:.0f} s: {body}"
        time.sleep(RETRY_S)


@pytest.mark.parametrize("name", PX4)
def test_px4_resumes_from_the_line_start(name, sitl, observer, virtual_rc, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    assert rc.streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    listener = Listener(stack.observer, sysid)
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        _connect(gcs, stack)
        _push(gcs, sysid, {}, "rtl")
        record = _upload_when_ready(gcs, sysid, _save(gcs, _survey(home.lat, home.lon)))
        waypoints = sorted(item["seq"] for item in record["wire"] if item["command"] == WAYPOINT)
        assert len(waypoints) >= 3, f"a survey of two lines and more: {waypoints}"
        line_end, last_waypoint = waypoints[1], waypoints[-1]

        _accepted(gcs, sysid, {"verb": "set_mode", "mode": "MISSION"})
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        _arm_retrying(gcs, obs, sysid)
        _wait(lambda: listener.snapshot()[0] == line_end, LINE_S, f"sysid {sysid} flying line 1 (to {line_end})")
        _accepted(gcs, sysid, {"verb": "rtl"})
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned and disarmed")

        resumed = _resumed(gcs, sysid, line_end)
        assert resumed["steps"][-1] == "mission_start", resumed
        plan = resumed["plan"]
        assert (plan["resume_item"], plan["fc_item"], plan["rewound_from"]) == (line_end, line_end, None), plan
        assert plan["verification"] == "match", resumed
        mark = listener.mark()
        _wait(lambda: last_waypoint in listener.passed_since(mark), FLIGHT_S,
              f"sysid {sysid} passed its last waypoint {last_waypoint} ({listener.snapshot()})")
        _, reached = listener.snapshot()
        passed = listener.passed_since(mark)
        missing = [seq for seq in waypoints if seq >= line_end and seq not in passed]
        assert not missing, f"waypoints {missing} not passed after the resume: reached {reached}"
        print(f"{name}: resumed at {line_end}")

        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} ended its mission and disarmed")
        current, _ = listener.snapshot()
        status, body = _resume(gcs, sysid, current if current is not None else last_waypoint)
        assert (status, body.get("code")) == (409, "resume_nothing_left"), body
    finally:
        listener.close()
        _land_and_disarm(gcs, obs, sysid)
        gcs.stop()
