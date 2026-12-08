"""Three vehicles share one link, lose their routes one at a time, and the link survives a GCS restart.

Ported from the old GCS's test_multi_vehicle_link. simi-gcs runs as a real process. Over its HTTP API
an admin adds one TCP link to the swarm stack's mavp2p, where SITLs 11, 12 and 13 arrive together.
Stopping one SITL must expire only that vehicle's route while the link stays alive. After a GCS
restart the saved link comes back by itself. The SITLs are disarmed, so the guard clears them, but a
vehicle that went quiet is not cleared: with SITL 12 stopped, removing the link first answers
confirm_required naming 12, then removes it once the name is sent back. The observer, on its own
mavp2p output, confirms all three vehicles are up first.

The overlapping-command check of the old test (request_in_flight) waits for the command API (G2-15);
ops-link's a17 tests cover it below the API.
"""

from __future__ import annotations

import json
import shutil
import socket
import subprocess
import time
import urllib.error
import urllib.request
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest

from parity.sitl.cli import REPO

STACK = "swarm"
SYSIDS = [11, 12, 13]
VICTIM_SYSID = 12
VICTIM_SERVICE = "swarm-2"
ROUTES_S = 60.0
EXPIRY_S = 30.0
START_S = 60.0
BUILD_S = 1800
PASSWORD = "correct horse battery staple"


class Gcs:
    """One simi-gcs process on `root`, answering on `port`."""

    def __init__(self, exe: Path, root: Path) -> None:
        self.exe = exe
        self.root = root
        self.port = _free_port()
        (root / "var").mkdir(parents=True, exist_ok=True)
        (root / "var" / "gcs-config.json").write_text(json.dumps({"http_port": self.port}), encoding="utf-8")
        self.log = open(root / "stderr.txt", "ab")  # noqa: SIM115
        self.proc = subprocess.Popen([str(exe), "serve", "--root", str(root)], stdout=subprocess.DEVNULL, stderr=self.log)
        _until(lambda: self._listening(), START_S, "simi-gcs listening")
        self.cookie: str | None = None

    def _listening(self) -> bool:
        assert self.proc.poll() is None, f"simi-gcs exited {self.proc.returncode}: {self._stderr()}"
        with socket.socket() as sock:
            return sock.connect_ex(("127.0.0.1", self.port)) == 0

    def _stderr(self) -> str:
        return (self.root / "stderr.txt").read_text(encoding="utf-8", errors="replace")[-2000:]

    def call(self, method: str, path: str, body: object | None = None) -> tuple[int, object]:
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        if self.cookie:
            request.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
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

    def login(self) -> None:
        status, body = self.call("POST", "/api/auth/v1/login", {"username": "admin", "password": PASSWORD})
        assert status == 200, body

    def links(self) -> dict:
        status, body = self.call("GET", "/api/ops/v1/links")
        assert status == 200, body
        return body

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait(timeout=30)
        self.log.close()


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _until(predicate: Callable[[], bool], timeout_s: float, what: str) -> None:
    deadline = time.monotonic() + timeout_s
    while not predicate():
        assert time.monotonic() < deadline, f"{what}: not within {timeout_s:.0f} s"
        time.sleep(0.5)


def _build_gcs() -> Path:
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


@pytest.fixture
def gcs_exe() -> Path:
    return _build_gcs()


@pytest.fixture
def victim(sitl) -> Iterator[Callable[[str], None]]:
    stack = sitl(STACK)

    def compose(action: str) -> None:
        subprocess.run(["docker", "compose", "-p", stack.project, action, VICTIM_SERVICE], check=True, capture_output=True)

    yield compose
    compose("start")


def _tcp_endpoint(server: str) -> dict:
    scheme, host, port = server.split(":")
    assert scheme == "tcp", server
    return {"transport": "tcp_client", "host": host, "port": int(port)}


def _heard(gcs: Gcs) -> list[int]:
    links = gcs.links()["links"]
    return links[0]["vehicles"] if links else []


@pytest.mark.parametrize("name", [STACK])
def test_three_vehicles_share_one_link_lose_routes_independently_and_survive_restart(
        name, sitl, observer, victim, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    for sysid in SYSIDS:
        obs.wait_heartbeat(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _heard(gcs) == SYSIDS, ROUTES_S, f"vehicles {SYSIDS} on one link")
        view = gcs.links()
        assert len(view["links"]) == 1, view
        assert {v["sysid"]: v["route"]["state"] for v in view["vehicles"]} == {s: "alive" for s in SYSIDS}, view
        assert {v["route"]["link"] for v in view["vehicles"]} == {link["id"]}, "all three come over the one link"

        victim("stop")
        _until(lambda: _heard(gcs) == [11, 13], EXPIRY_S, f"vehicle {VICTIM_SYSID} expired alone")
        view = gcs.links()
        assert view["links"][0]["phase"]["state"] == "alive", "one vehicle going silent does not kill the link"
        routes = {v["sysid"]: v["route"]["state"] for v in view["vehicles"]}
        assert routes == {11: "alive", 12: "lost", 13: "alive"}, view

        victim("start")
        _until(lambda: _heard(gcs) == SYSIDS, ROUTES_S, f"vehicle {VICTIM_SYSID} back on the link")
    finally:
        gcs.stop()

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.login()
        view = gcs.links()
        assert [l["endpoint"] for l in view["links"]] == [_tcp_endpoint(stack.server)], "the saved link came back"
        _until(lambda: _heard(gcs) == SYSIDS, ROUTES_S, "vehicles back after the restart")
        link_id = gcs.links()["links"][0]["id"]

        victim("stop")
        _until(lambda: _heard(gcs) == [11, 13], EXPIRY_S, f"vehicle {VICTIM_SYSID} expired after the restart")
        status, refusal = gcs.call("DELETE", f"/api/ops/v1/links/{link_id}")
        assert status == 409, refusal
        assert refusal["code"] == "confirm_required", refusal
        names = refusal["params"]["vehicle_name"]
        assert names == "12", "only the lost vehicle needs confirming; 11 and 13 are disarmed"
        status, body = gcs.call("DELETE", f"/api/ops/v1/links/{link_id}?confirm={urllib.request.quote(names)}")
        assert status == 204, body
        assert gcs.links()["links"] == []
    finally:
        gcs.stop()

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.login()
        assert gcs.links()["links"] == [], "a removed link stays removed after a restart"
    finally:
        gcs.stop()
