"""The vehicle actor's snapshot shows what is really on the flight controller (G2-11).

A bare pymavlink client takes the vehicle off to 30 m. Meanwhile ops-vehicle's `snapshot_probe`
example runs the real link manager and vehicle fleet against the stack's server endpoint and
prints each vehicle's snapshot once a second. The independent observer, on its own mavp2p output,
records every position it sees. Each snapshot must match the observer's position nearest in time
within 1 m, and its observation time must be within 1 s of that observer sample.
"""

from __future__ import annotations

import math
import os
import re
import shutil
import subprocess
import threading
import time

import pytest

os.environ.setdefault("MAVLINK20", "1")
from pymavlink import mavutil  # noqa: E402

from parity.sitl.cli import REPO, selected_stack_names  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
GUIDED = 4
LAND = 9
TAKEOFF_M = 30.0
ARM_S = 180.0
PROBE_S = 25
BUILD_S = 1_800
LANDED_S = 120.0
TOLERANCE_M = 1.0
TOLERANCE_S = 1.0
LINE = re.compile(
    r"^snapshot sys=(?P<sys>\d+) status=(?P<status>\w+) armed=(?P<armed>\S+) lat=(?P<lat>\S+) lon=(?P<lon>\S+) "
    r"rel_alt=(?P<alt>\S+) at_unix_ms=(?P<at>\d+) fresh=(?P<fresh>\w+) identity=(?P<identity>.+)$"
)


def _distance_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    north = (lat2 - lat1) * 111_320.0
    east = (lon2 - lon1) * 111_320.0 * math.cos(math.radians(lat1))
    return math.hypot(north, east)


class Recorder:
    """Samples the observer's latest position every 20 ms, stamped with wall time."""

    def __init__(self, obs, sysid: int) -> None:
        self.samples: list[tuple[float, float, float, float]] = []
        self._obs, self._sysid = obs, sysid
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self) -> None:
        last = None
        while not self._stop.is_set():
            p = self._obs.position(self._sysid)
            if p != last:
                self.samples.append((time.time(), p.lat, p.lon, p.relative_alt_m))
                last = p
            time.sleep(0.02)

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=2.0)

    def nearest(self, at: float) -> tuple[float, float, float, float]:
        return min(self.samples, key=lambda s: abs(s[0] - at))


def _command(conn, sysid: int, command: int, *params: float) -> None:
    padded = [*params, *([0.0] * (7 - len(params)))]
    conn.mav.command_long_send(sysid, 1, command, 0, *padded)


def _take_off(conn, obs, sysid: int) -> None:
    deadline = time.monotonic() + ARM_S
    while not obs.armed(sysid):
        assert time.monotonic() < deadline, f"sysid {sysid} did not arm within {ARM_S} s"
        conn.mav.set_mode_send(sysid, mavlink.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED, GUIDED)
        _command(conn, sysid, mavlink.MAV_CMD_COMPONENT_ARM_DISARM, 1)
        time.sleep(2.0)
    _command(conn, sysid, mavlink.MAV_CMD_NAV_TAKEOFF, 0, 0, 0, 0, 0, 0, TAKEOFF_M)


def _land(conn, obs, sysid: int) -> None:
    conn.mav.set_mode_send(sysid, mavlink.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED, LAND)
    obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")


@pytest.mark.parametrize("name", STACKS)
def test_snapshot_matches_observer(name, sitl, observer):
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.fail("cargo is not on PATH; the probe is ops-vehicle's example", pytrace=False)
    build = subprocess.run([cargo, "build", "--quiet", "-p", "ops-vehicle", "--example", "snapshot_probe"],
                           cwd=REPO, capture_output=True, text=True, timeout=BUILD_S, check=False)
    assert build.returncode == 0, build.stderr

    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.position(sysid)
    host, port = stack.server.removeprefix("tcp:").rsplit(":", 1)
    recorder = Recorder(obs, sysid)
    conn = mavutil.mavlink_connection(stack.server, source_system=255, source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        conn.wait_heartbeat(timeout=30)
        _take_off(conn, obs, sysid)
        probe = subprocess.run([cargo, "run", "--quiet", "-p", "ops-vehicle", "--example", "snapshot_probe", "--",
                                host, port, str(PROBE_S)],
                               cwd=REPO, capture_output=True, text=True, timeout=PROBE_S + 120, check=False)
    finally:
        recorder.stop()
        try:
            _land(conn, obs, sysid)
        finally:
            conn.close()
    print(probe.stdout)
    assert probe.returncode == 0, probe.stderr

    lines = [m for m in map(LINE.match, probe.stdout.splitlines()) if m and int(m["sys"]) == sysid]
    assert len(lines) >= PROBE_S - 8, f"only {len(lines)} snapshots with a position"
    climbed = 0
    for line in lines:
        assert line["fresh"] == "true", f"a live vehicle's position read stale: {line.string}"
        assert line["identity"] == "Ok", line.string
        at = int(line["at"]) / 1000.0
        t, lat, lon, alt = recorder.nearest(at)
        assert abs(t - at) <= TOLERANCE_S, f"observer saw no position within {TOLERANCE_S} s of {line.string}"
        distance = _distance_m(float(line["lat"]), float(line["lon"]), lat, lon)
        assert distance <= TOLERANCE_M, f"{distance:.2f} m from the observer: {line.string}"
        assert abs(float(line["alt"]) - alt) <= TOLERANCE_M, f"altitude {alt:.2f} m on the observer: {line.string}"
        if line["armed"] == "Some(Armed)" and float(line["alt"]) > 2.0:
            assert line["status"] == "Flying", line.string
            climbed += 1
    assert climbed >= 5, "the comparison never covered the vehicle in the air"
