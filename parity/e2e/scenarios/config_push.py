"""An admin pushes a vehicle's companion config to a real dx-sky_drone container (G5-12).

The companion-container stack runs the simulator companion as the GCS will host it: dxsky_container
supervising the root provisioner and the agent, config push enabled, runtime `container`. simi-gcs
runs as a real process and pairs with it. The vehicle's flight controller is a heartbeat this
scenario sends, armed or disarmed at will, to both the GCS link and the container's recorder: the
GCS judges appendix B from it and the container's provisioner its own flight guard.

The GCS's digest of the agent's document must be the digest the container wrote into its own
config.json, read here with docker exec. Renaming the vehicle in the registry makes the preview show
exactly `vehicle.name`. Armed, the push is refused and the container's file stays as it was.
Disarmed, the push lands: the job ends `applied`, and config.json then carries the new name and the
digest the GCS computed before it pushed.
"""

from __future__ import annotations

import dataclasses
import json
import shutil
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from pathlib import Path

import pytest
from pymavlink import mavutil

from parity.sitl.cli import REPO, agent_answers, open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
AGENT = "127.0.0.1:18766"
# The container's recorder listens for the flight controller here.
RECORDER = ("127.0.0.1", 18767)
SYSID = 1
AGENT_S = 120.0
LINK_S = 30.0
START_S = 60.0
PUSH_S = 120.0
BUILD_S = 1800
PASSWORD = "correct horse battery staple"
CONFIG_JSON = "/var/lib/dx-sky-drone/config/config.json"


def _free_port(kind: int) -> int:
    with socket.socket(socket.AF_INET, kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _until(predicate: Callable[[], bool], timeout_s: float, what: str) -> None:
    deadline = time.monotonic() + timeout_s
    while not predicate():
        assert time.monotonic() < deadline, f"{what}: not within {timeout_s:.0f} s"
        time.sleep(0.5)


def _answers(address: str) -> bool:
    """The published port resets connections until the agent inside listens."""
    try:
        return agent_answers(address)
    except OSError:
        return False


class Gcs:
    """One simi-gcs process on `root` with one MAVLink port, both on loopback."""

    def __init__(self, exe: Path, root: Path, mavlink_port: int) -> None:
        self.root = root
        self.port = _free_port(socket.SOCK_STREAM)
        (root / "var").mkdir(parents=True, exist_ok=True)
        config = {"http_port": self.port, "mavlink_ports": {"first": mavlink_port, "last": mavlink_port}}
        (root / "var" / "gcs-config.json").write_text(json.dumps(config), encoding="utf-8")
        self.log = open(root / "stderr.txt", "ab")  # noqa: SIM115
        self.proc = subprocess.Popen([str(exe), "serve", "--root", str(root)], stdout=subprocess.DEVNULL, stderr=self.log)
        _until(self._listening, START_S, "simi-gcs listening")
        self.cookie: str | None = None

    def _listening(self) -> bool:
        assert self.proc.poll() is None, f"simi-gcs exited {self.proc.returncode}"
        with socket.socket() as sock:
            return sock.connect_ex(("127.0.0.1", self.port)) == 0

    def call(self, method: str, path: str, body: object | None = None) -> tuple[int, dict]:
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        if self.cookie:
            request.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                status, raw, headers = response.status, response.read(), response.headers
        except urllib.error.HTTPError as error:
            status, raw, headers = error.code, error.read(), error.headers
        if cookie := headers.get("Set-Cookie"):
            self.cookie = cookie.split(";", 1)[0]
        return status, json.loads(raw) if raw else {}

    def first_admin(self) -> None:
        token = (self.root / "var" / "install-token").read_text(encoding="utf-8").strip()
        status, body = self.call("POST", "/api/auth/v1/first-admin",
                                 {"username": "admin", "password": PASSWORD, "install_token": token})
        assert status == 201, body

    def alive(self) -> list[int]:
        status, view = self.call("GET", "/api/ops/v1/links")
        assert status == 200, view
        return [vehicle["sysid"] for vehicle in view["vehicles"] if vehicle["route"]["state"] == "alive"]

    def preview(self) -> dict:
        status, preview = self.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/preview")
        assert status == 200, preview
        return preview

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait(timeout=30)
        self.log.close()


class Heartbeat:
    """Sysid 1's flight controller as far as the arm checks need one: a PX4 heartbeat at 4 Hz to the
    GCS link and to the container's recorder."""

    def __init__(self, gcs_port: int) -> None:
        self.armed = threading.Event()
        self.stopped = threading.Event()
        self.links = [
            mavutil.mavlink_connection(f"udpout:{host}:{port}", source_system=SYSID, source_component=1)
            for host, port in (("127.0.0.1", gcs_port), RECORDER)
        ]
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        mav = mavutil.mavlink
        while not self.stopped.wait(0.25):
            base = mav.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED | (mav.MAV_MODE_FLAG_SAFETY_ARMED if self.armed.is_set() else 0)
            state = mav.MAV_STATE_ACTIVE if self.armed.is_set() else mav.MAV_STATE_STANDBY
            for link in self.links:
                link.mav.heartbeat_send(mav.MAV_TYPE_QUADROTOR, mav.MAV_AUTOPILOT_PX4, base, 0, state)

    def stop(self) -> None:
        self.stopped.set()
        self.thread.join(timeout=5)
        for link in self.links:
            link.close()


def _container_config(stack) -> dict:
    out = subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "-u", "root", "agent", "cat", CONFIG_JSON],
                         capture_output=True, encoding="utf-8", timeout=60, check=True)
    return json.loads(out.stdout)


def _drone_on_ground(stack) -> bool:
    """The provisioner's own flight guard, from the recorder's snapshot, which lags the GCS link."""
    probe = "from dxsky_common.flight_state import flight_state_unsafe as f; print(f() or 'ground')"
    out = subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "agent", "python", "-c", probe],
                         capture_output=True, encoding="utf-8", timeout=60, check=False)
    return out.stdout.strip() == "ground"


@pytest.fixture
def gcs_exe() -> Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.fail("cargo is not on PATH; the scenario runs the simi-gcs binary", pytrace=False)
    proc = subprocess.run([cargo, "build", "--quiet", "-p", "simi-gcs", "--message-format=json"], cwd=REPO,
                          capture_output=True, encoding="utf-8", errors="replace", timeout=BUILD_S, check=False)
    assert proc.returncode == 0, proc.stderr
    for line in proc.stdout.splitlines():
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact" and message["target"]["name"] == "simi-gcs" and message.get("executable"):
            return Path(message["executable"])
    pytest.fail("cargo build named no simi-gcs executable", pytrace=False)


@pytest.mark.parametrize("name", STACKS)
def test_pushed_config_lands_with_the_digest_the_gcs_computed(name, sitl, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    mavlink_port = _free_port(socket.SOCK_DGRAM)
    gcs = Gcs(gcs_exe, tmp_path, mavlink_port)
    vehicle = None
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links",
                                {"endpoint": {"transport": "udp_listen", "address": "127.0.0.1", "port": mavlink_port}})
        assert status == 201, link
        vehicle = Heartbeat(mavlink_port)
        _until(lambda: gcs.alive() == [SYSID], LINK_S, f"sysid {SYSID} live on the link")

        _until(lambda: _answers(AGENT), AGENT_S, f"agent answering at {AGENT}")
        offer = open_pairing(stack)
        status, probe = gcs.call("POST", "/api/fleet/v1/probe", {"address": AGENT})
        assert status == 200 and probe["result"]["status"] == "agent", probe
        status, enrolled = gcs.call("POST", "/api/fleet/v1/enrollments", {
            "device_id": offer["device_id"],
            "address": probe["address"],
            "pairing_code": offer["pairing_code"],
            "name": "Survey-7",
            "hardware": {"airframe": "quad", "link_transport": "udp"},
        })
        assert status == 200, enrolled
        assert enrolled["vehicle"]["sysid"] == SYSID, enrolled

        before = _container_config(stack)
        preview = gcs.preview()
        assert preview["state"] == "never_pushed", preview
        assert preview["actual"]["digest"] == before["digest"], "the GCS hashes the document to the container's digest"
        assert preview["changes"] == [{"path": "vehicle.name", "actual": before["vehicle"]["name"], "desired": "Survey-7"}]
        assert preview["restart_units"] == ["dxsky-agent", "dxsky-record"]
        assert preview["approval"]["required"] is False

        vehicle.armed.set()
        _until(lambda: gcs.preview()["guard"] == {"allowed": False, "reason": "armed"}, LINK_S, "the GCS sees the vehicle armed")
        status, refused = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/push", {"token": preview["token"]})
        assert status == 409 and refused["code"] == "vehicle_armed", refused
        assert refused["params"]["reason"] == "armed"
        untouched = _container_config(stack)
        assert untouched["digest"] == before["digest"], f"an armed vehicle's config is not touched: {untouched['digest']}"

        vehicle.armed.clear()
        _until(lambda: gcs.preview()["guard"]["allowed"] is True, LINK_S, "the GCS sees the vehicle disarmed")
        _until(lambda: _drone_on_ground(stack), LINK_S, "the container sees the vehicle disarmed")
        status, job = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/push", {"token": preview["token"]})
        assert status == 202, job
        assert job["digest"] == preview["desired"]["digest"]

        def ended() -> bool:
            status, view = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/config")
            assert status == 200, view
            return view["last_job"]["state"] not in ("sending", "applying")

        _until(ended, PUSH_S, "the push ends")
        status, view = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/config")
        assert view["last_job"]["state"] == "applied", json.dumps(view["last_job"])

        after = _container_config(stack)
        assert after["vehicle"]["name"] == "Survey-7"
        assert after["digest"] == preview["desired"]["digest"], "the container's digest is the one the GCS computed"
        assert gcs.preview()["state"] == "in_sync"
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
