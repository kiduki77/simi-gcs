"""A PX4 mission cut short mid-line resumes from that line's start after landing (G4-12, MIS-26).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p, with the stack's virtual
RC streaming. An operator pushes the safety profile, uploads a distance-triggered survey and flies
it. While the vehicle flies the first line, the operator sends RTL; the vehicle lands and disarms
with its mission unfinished.

The first resume names the item MISSION_CURRENT shows and is refused `resume_plan_changed`: the
server rewound it to the line's start. The resume with that item goes through, and a listener on
its own mavp2p connection sees MISSION_ITEM_REACHED for every waypoint from the line's start to
the end, or MISSION_CURRENT move past it should a reconnect lose one. When the vehicle triggered
photos on the first leg, it triggers more on the resumed one. Once the mission ended and the
vehicle disarmed again, a resume is refused `resume_nothing_left`: PX4 v1.18 reports the finished
mission as complete (premises P1, P2 and P4 of the design).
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
TRIGGER_DISTANCE = 206
# A resume the vehicle could not take yet: it still settles after the landing.
NOT_YET = {"vehicle_rejected", "arm_unconfirmed", "set_current_unconfirmed", "mission_busy"}


class Listener:
    """MISSION_CURRENT, MISSION_ITEM_REACHED and CAMERA_TRIGGER of one vehicle, read on a
    connection of its own so the observer's state stays as it is. mavp2p may drop its TCP clients
    once in a while; the connection comes back like the observer's does."""

    def __init__(self, url: str, sysid: int) -> None:
        self.sysid = sysid
        self.current: int | None = None
        self.reached: list[int] = []
        # Every item MISSION_CURRENT moved to, in order.
        self.currents: list[int] = []
        self.photos = 0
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
                msg = self._conn.recv_match(type=["MISSION_CURRENT", "MISSION_ITEM_REACHED", "CAMERA_TRIGGER"],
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
                elif kind == "MISSION_ITEM_REACHED":
                    self.reached.append(msg.seq)
                else:
                    self.photos += 1

    def snapshot(self) -> tuple[int | None, list[int], int]:
        with self._lock:
            return self.current, list(self.reached), self.photos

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
              "capture": {"photo": {"kind": "distance", "m": 10.0}, "video": False},
              "path": {"planned_for": geometry,
                       "waypoints": [at(70.0, 10.0), at(130.0, 10.0), at(130.0, 50.0), at(70.0, 50.0)]},
              "basis": None}
    return {
        "version": 1, "name": "resume-px4", "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [_step("takeoff", {"kind": "takeoff", "alt": {"m": 20.0, "frame": "relative"}}),
                 _step("survey", {"kind": "intent", "intent": survey})],
        "lanes": [], "tail": [_step("end", {"kind": "rtl"})],
    }


def _lines(wire: list[dict]) -> list[tuple[int, int]]:
    """The old `survey_lines`: waypoints between a distance trigger on and off, in pairs, with the
    waypoint right before the trigger first when the count is odd."""
    lines: list[tuple[int, int]] = []
    section: list[int] = []
    lead = None
    capturing = False
    previous = None

    def close() -> None:
        if lead is not None and len(section) % 2 == 1:
            section.insert(0, lead)
        lines.extend((section[i], section[i + 1]) for i in range(0, len(section) - 1, 2))
        section.clear()

    for item in wire:
        if item["command"] == TRIGGER_DISTANCE:
            close()
            capturing = (item["param1"] or 0.0) > 0.0
            lead = previous["seq"] if capturing and previous and previous["command"] == WAYPOINT else None
        elif capturing and item["command"] == WAYPOINT:
            section.append(item["seq"])
        previous = item
    close()
    return lines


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
        wire = record["wire"]
        lines = _lines(wire)
        assert len(lines) >= 2, f"a survey of two lines: {lines}"
        start, end = lines[0]
        last_waypoint = max(item["seq"] for item in wire if item["command"] == WAYPOINT)

        _accepted(gcs, sysid, {"verb": "set_mode", "mode": "MISSION"})
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        _arm_retrying(gcs, obs, sysid)
        _wait(lambda: listener.snapshot()[0] == end, LINE_S, f"sysid {sysid} flying line 1 ({start}-{end})")
        _accepted(gcs, sysid, {"verb": "rtl"})
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned and disarmed")
        _, _, photos_before = listener.snapshot()

        status, body = _resume(gcs, sysid, end)
        assert (status, body.get("code")) == (409, "resume_plan_changed"), body
        plan = body["params"]["plan"]
        assert (plan["resume_item"], plan["fc_item"], plan["rewound_from"], plan["line"]) == (start, end, end, 1), plan

        resumed = _resumed(gcs, sysid, start)
        assert resumed["steps"][-1] == "mission_start", resumed
        assert resumed["plan"]["verification"] == "match", resumed
        mark = listener.mark()
        _wait(lambda: last_waypoint in listener.passed_since(mark), FLIGHT_S,
              f"sysid {sysid} passed its last waypoint {last_waypoint} ({listener.snapshot()})")
        _, reached, photos_after = listener.snapshot()
        passed = listener.passed_since(mark)
        flown = [seq for seq in (item["seq"] for item in wire if item["command"] == WAYPOINT) if seq >= start]
        missing = [seq for seq in flown if seq not in passed]
        assert not missing, f"waypoints {missing} not passed after the resume: reached {reached}"
        if photos_before:
            assert photos_after > photos_before, f"no photo on the resumed line: {photos_before} before"
        print(f"{name}: resumed at {start} (FC {end}); photos {photos_before} -> {photos_after}")

        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} ended its mission and disarmed")
        current, _, _ = listener.snapshot()
        status, body = _resume(gcs, sysid, current if current is not None else last_waypoint)
        assert (status, body.get("code")) == (409, "resume_nothing_left"), body
    finally:
        listener.close()
        _land_and_disarm(gcs, obs, sysid)
        gcs.stop()
