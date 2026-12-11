"""An administrator calibrates an ArduCopter SITL vehicle and reboots its autopilot (G5-17).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is
trusted, disarmed and its parameter list is fetched, the administrator calibrates the gyros and
the level. ArduCopter answers both after the work, so each start comes back `succeeded`, and the
app stream carries each session to its end. A compass calibration then runs: the stream shows it
progressing, and a cancel ends it `cancelled`. Last, the autopilot reboots: the answer is
`accepted`, and the list is fetched again once the vehicle is back.

The vehicle is never armed. No step has a time budget of its own: a step that never happens leaves
the scenario to the runner's limit, so a slow machine cannot fail it.
"""

from __future__ import annotations

import base64
import json
import os
import socket
import threading
import time

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
POLL_S = 0.5
# Refusals while the armed state is not fresh yet, or while a fetch or the reboot window runs.
NOT_YET = {"vehicle_armed", "vehicle_setup_busy", "param_list_busy", "params_not_loaded",
           "link_signing_pending", "link_down"}


@pytest.fixture
def gcs_exe():
    return _build_gcs()


class AppStream:
    """A WebSocket client of /api/gcs/v1/stream that keeps every calibration view it is sent."""

    def __init__(self, port: int, cookie: str) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port))
        self.buffer = b""
        self.views: list[dict] = []
        self.lock = threading.Lock()
        key = base64.b64encode(os.urandom(16)).decode()
        host = f"127.0.0.1:{port}"
        request = (f"GET /api/gcs/v1/stream HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n"
                   f"Cookie: {cookie}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                   f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
        self.sock.sendall(request.encode())
        while b"\r\n\r\n" not in self.buffer:
            self._fill()
        head, _, self.buffer = self.buffer.partition(b"\r\n\r\n")
        assert head.startswith(b"HTTP/1.1 101"), head
        threading.Thread(target=self._read, daemon=True).start()

    def _fill(self) -> None:
        chunk = self.sock.recv(65536)
        assert chunk, "the GCS closed the app stream"
        self.buffer += chunk

    def _take(self, n: int) -> bytes:
        while len(self.buffer) < n:
            self._fill()
        taken, self.buffer = self.buffer[:n], self.buffer[n:]
        return taken

    def _send(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        masked = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        self.sock.sendall(bytes([0x80 | opcode, 0x80 | len(payload)]) + mask + masked)

    def _read(self) -> None:
        while True:
            first, second = self._take(2)
            n = second & 0x7F
            if n == 126:
                n = int.from_bytes(self._take(2), "big")
            elif n == 127:
                n = int.from_bytes(self._take(8), "big")
            payload = self._take(n)
            opcode = first & 0x0F
            if opcode == 0x9:
                self._send(0xA, payload)
            if opcode != 0x1:
                continue
            message = json.loads(payload)
            if message.get("type") == "ops" and message["data"].get("type") == "calibration":
                with self.lock:
                    self.views.append(message["data"]["data"])

    def seen(self, session: int) -> list[dict]:
        with self.lock:
            return [view for view in self.views if view["id"] == session]

    def until(self, session: int, done) -> dict:
        while True:
            for view in self.seen(session):
                if done(view):
                    return view
            time.sleep(POLL_S)

    def close(self) -> None:
        self.sock.close()


def _ready(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    if status != 200:
        return False
    vehicle = body["vehicle"]
    return (vehicle["identity"]["state"] == "ok" and vehicle["profile"]["state"] == "resolved"
            and vehicle["armed"]["state"] == "fresh")


def _list(gcs: Gcs, sysid: int, other_than: int | None = None) -> dict:
    while True:
        status, body = gcs.call("GET", f"/api/fleet/v1/vehicles/{sysid}/params")
        if (status == 200 and body["fetch"]["state"] == "fetched" and body["list"] is not None
                and body["list"]["revision"] != other_than):
            return body["list"]
        time.sleep(POLL_S)


def _retrying(gcs: Gcs, path: str, body: dict) -> tuple[int, dict]:
    while True:
        status, answer = gcs.call("POST", path, body)
        if status < 400 or answer.get("code") not in NOT_YET:
            return status, answer
        time.sleep(POLL_S)


@pytest.mark.parametrize("name", STACKS)
def test_calibration_ardupilot(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    base = f"/api/fleet/v1/vehicles/{sysid}"

    gcs = Gcs(gcs_exe, tmp_path)
    stream = None
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        while not _ready(gcs, sysid):
            time.sleep(POLL_S)
        listed = _list(gcs, sysid)
        stream = AppStream(gcs.port, gcs.cookie)

        for kind in ("gyro", "level"):
            status, view = _retrying(gcs, f"{base}/calibrations", {"kind": kind})
            assert status == 201, (kind, status, view)
            assert view["state"] == "succeeded", (kind, view)
            streamed = stream.until(view["id"], lambda v: v["state"] != "running")
            assert streamed["state"] == "succeeded", (kind, streamed)

        status, view = _retrying(gcs, f"{base}/calibrations", {"kind": "compass"})
        assert status == 201, (status, view)
        assert view["state"] == "running", view
        stream.until(view["id"], lambda v: any(c.get("progress_pct") is not None for c in v["compasses"]))
        status, cancelled = gcs.call("POST", f"{base}/calibrations/{view['id']}/cancel")
        assert status == 200, (status, cancelled)
        ended = stream.until(view["id"], lambda v: v["state"] != "running")
        assert ended["state"] == "cancelled", ended

        status, rebooted = _retrying(gcs, f"{base}/reboot", {"link_drop_acknowledged": True})
        assert status == 200, (status, rebooted)
        assert rebooted["outcome"] == "accepted", rebooted
        after = _list(gcs, sysid, other_than=listed["revision"])
        assert after["revision"] != listed["revision"], "the list is fetched again after the reboot"
        assert not obs.armed(sysid), "the vehicle was never armed"
    finally:
        if stream is not None:
            stream.close()
        gcs.stop()
