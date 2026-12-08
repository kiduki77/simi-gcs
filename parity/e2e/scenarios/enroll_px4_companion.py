"""An admin enrolls the px4-companion bench with its 10-character pairing code (G5-05).

simi-gcs runs as a real process with a UDP link where the bench's router sends the GCS uplink.
Once PX4 is heard on that link, the bench's agent opens a pairing offer as `sudo dxsky pair` does.
Over the HTTP API the admin probes the agent's address, then enrolls the device the probe found
with the code and no sysid: the server takes the sysid the drone declares, and it must be the
sysid live on the link. Sending the same enrollment again claims nothing and answers the same
device. The registry now pairs that sysid, so the agent's diagnostics read over the signed client
and its identity alert is empty.
"""

from __future__ import annotations

import dataclasses
import json
import shutil
import socket
import subprocess
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from pathlib import Path

import pytest

from parity.sitl.cli import REPO, agent_answers, open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
# The bench's router sends the GCS uplink here.
UPLINK = ("127.0.0.1", 14550)
# The bench runs its agent with host networking on the agent's default address. The stack names no
# `agent`, so the general agent scenarios leave this bench alone.
AGENT = "127.0.0.1:8765"
AGENT_S = 120.0
LINK_S = 60.0
START_S = 60.0
BUILD_S = 1800
PASSWORD = "correct horse battery staple"


class Gcs:
    """One simi-gcs process on `root`, answering on a free loopback port."""

    def __init__(self, exe: Path, root: Path) -> None:
        self.root = root
        self.port = _free_port()
        (root / "var").mkdir(parents=True, exist_ok=True)
        config = {"http_port": self.port, "mavlink_ports": {"first": UPLINK[1], "last": UPLINK[1]}}
        (root / "var" / "gcs-config.json").write_text(json.dumps(config), encoding="utf-8")
        self.log = open(root / "stderr.txt", "ab")  # noqa: SIM115
        self.proc = subprocess.Popen([str(exe), "serve", "--root", str(root)], stdout=subprocess.DEVNULL, stderr=self.log)
        _until(self._listening, START_S, "simi-gcs listening")
        self.cookie: str | None = None

    def _listening(self) -> bool:
        assert self.proc.poll() is None, f"simi-gcs exited {self.proc.returncode}: {self._stderr()}"
        with socket.socket() as sock:
            return sock.connect_ex(("127.0.0.1", self.port)) == 0

    def _stderr(self) -> str:
        return (self.root / "stderr.txt").read_text(encoding="utf-8", errors="replace")[-2000:]

    def call(self, method: str, path: str, body: object | None = None, timeout_s: float = 30) -> tuple[int, object]:
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        if self.cookie:
            request.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(request, timeout=timeout_s) as response:
                status, raw, headers = response.status, response.read(), response.headers
        except urllib.error.HTTPError as error:
            status, raw, headers = error.code, error.read(), error.headers
        cookie = headers.get("Set-Cookie")
        if cookie:
            self.cookie = cookie.split(";", 1)[0]
        return status, json.loads(raw) if raw else None

    def first_admin(self) -> None:
        token = (self.root / "var" / "install-token").read_text(encoding="utf-8").strip()
        status, body = self.call("POST", "/api/auth/v1/first-admin",
                                 {"username": "admin", "password": PASSWORD, "install_token": token})
        assert status == 201, body

    def heard(self) -> list[int]:
        status, view = self.call("GET", "/api/ops/v1/links")
        assert status == 200, view
        return [vehicle["sysid"] for vehicle in view["vehicles"] if vehicle["route"]["state"] == "alive"]

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait(timeout=30)
        self.log.close()


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _agent_up() -> bool:
    try:
        return agent_answers(AGENT)
    except OSError:
        return False


def _until(predicate: Callable[[], bool], timeout_s: float, what: str) -> None:
    deadline = time.monotonic() + timeout_s
    while not predicate():
        assert time.monotonic() < deadline, f"{what}: not within {timeout_s:.0f} s"
        time.sleep(0.5)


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
def test_enroll_with_pairing_code_matches_live_link(name, sitl, observer, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    expected = stack.sysids[0]
    obs.wait_heartbeat(expected)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links",
                                {"endpoint": {"transport": "udp_listen", "address": UPLINK[0], "port": UPLINK[1]}})
        assert status == 201, link
        _until(lambda: gcs.heard() == [expected], LINK_S, f"sysid {expected} live on the link")

        _until(_agent_up, AGENT_S, f"agent answering at {AGENT}")
        offer = open_pairing(stack)
        status, probe = gcs.call("POST", "/api/fleet/v1/probe", {"address": AGENT})
        assert status == 200, probe
        assert probe["result"]["status"] == "agent", probe
        assert probe["result"]["device_id"] == offer["device_id"], "the probe found the device that opened the code"
        assert probe["result"]["pairing_open"] is True

        enrollment = {
            "device_id": offer["device_id"],
            "address": probe["address"],
            "pairing_code": offer["pairing_code"],
            "name": "PX4 벤치",
            "hardware": {"airframe": "quad", "link_transport": "udp"},
        }
        status, first = gcs.call("POST", "/api/fleet/v1/enrollments", enrollment)
        assert status == 200, first
        assert first["claimed"] is True
        assert first["declared_sysid"] == expected, first
        assert first["vehicle"]["sysid"] == expected, "the enrolled sysid is the drone's own"
        assert gcs.heard() == [first["vehicle"]["sysid"]], "the enrolled sysid is the one live on the link"
        assert first["device"]["device_id"] == offer["device_id"]
        assert first["encryption_key_changed"] is False

        status, again = gcs.call("POST", "/api/fleet/v1/enrollments", enrollment)
        assert status == 200, again
        assert again["claimed"] is False, "a device paired with this GCS is not claimed again"
        assert again["device"] == first["device"]

        status, registry = gcs.call("GET", "/api/fleet/v1/vehicles")
        assert status == 200, registry
        assert [(v["sysid"], v["name"]) for v in registry["vehicles"]] == [(expected, "PX4 벤치")]

        status, diagnostics = gcs.call("GET", f"/api/ops/v1/vehicles/{expected}/diagnostics")
        assert status == 200, diagnostics
        assert diagnostics["device_id"] == offer["device_id"]
        assert diagnostics["health"]["status"] == "observed", diagnostics["health"]
        assert diagnostics["declarations"]["status"] == "declared", diagnostics["declarations"]

        status, alert = gcs.call("GET", f"/api/ops/v1/vehicles/{expected}/identity-alert")
        assert status == 200, alert
        assert alert == {"sysid": expected, "device_id": offer["device_id"], "alerts": []}
    finally:
        gcs.stop()
