"""Two windows watch the px4-companion bench's channels over one agent connection, and the camera's
captures list and fetch through the GCS (G5-09).

The bench is enrolled as in enroll_px4_companion. Two channel streams then subscribe to the same
channels at different rates. Both receive the agent's samples while this host holds one more TCP
connection to the agent's port than before, and that connection closes a linger after both windows
leave. A file
written into the agent's capture folder is listed with a link, and the link serves its exact bytes.
A name that leaves the folder is refused.

The bench runs with host networking, so the agent's connections are this host's: they are counted
from /proc/net/tcp.
"""

from __future__ import annotations

import base64
import dataclasses
import json
import os
import socket
import subprocess
import urllib.request
from pathlib import Path

import pytest

from parity.e2e.scenarios.enroll_px4_companion import (  # noqa: F401  (gcs_exe is a fixture)
    AGENT,
    AGENT_S,
    LINK_S,
    UPLINK,
    Gcs,
    _agent_up,
    _until,
    gcs_exe,
)
from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
AGENT_PORT = int(AGENT.rpartition(":")[2])
SAMPLES_S = 60.0
# The hub keeps a vehicle's stream 5 s after its last window leaves.
CLOSE_S = 20.0
CAPTURE_DIR = "/var/lib/dx-sky-drone/captures"
CAPTURE = "simi-e2e-0001.jpg"
CAPTURE_BYTES = b"\xff\xd8\xff\xe0" + os.urandom(48 * 1024) + b"\xff\xd9"


class ChannelStream:
    """A WebSocket client of /api/ops/v1/vehicles/{sysid}/channels/stream, as a browser opens it."""

    def __init__(self, port: int, sysid: int, cookie: str) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=SAMPLES_S)
        self.buffer = b""
        key = base64.b64encode(os.urandom(16)).decode()
        host = f"127.0.0.1:{port}"
        request = (f"GET /api/ops/v1/vehicles/{sysid}/channels/stream HTTP/1.1\r\nHost: {host}\r\n"
                   f"Origin: http://{host}\r\nCookie: {cookie}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                   f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
        self.sock.sendall(request.encode())
        head = self._read_until(b"\r\n\r\n")
        assert head.startswith(b"HTTP/1.1 101"), head

    def _read_until(self, marker: bytes) -> bytes:
        while marker not in self.buffer:
            self._fill()
        head, _, self.buffer = self.buffer.partition(marker)
        return head

    def _fill(self) -> None:
        chunk = self.sock.recv(65536)
        assert chunk, "the GCS closed the channel stream"
        self.buffer += chunk

    def _take(self, n: int) -> bytes:
        while len(self.buffer) < n:
            self._fill()
        taken, self.buffer = self.buffer[:n], self.buffer[n:]
        return taken

    def _send(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        n = len(payload)
        if n < 126:
            length = bytes([0x80 | n])
        elif n < 65536:
            length = bytes([0x80 | 126]) + n.to_bytes(2, "big")
        else:
            length = bytes([0x80 | 127]) + n.to_bytes(8, "big")
        masked = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        self.sock.sendall(bytes([0x80 | opcode]) + length + mask + masked)

    def subscribe(self, channels: list[dict]) -> None:
        self._send(0x1, json.dumps({"channels": channels}).encode())

    def message(self) -> dict:
        while True:
            first, second = self._take(2)
            n = second & 0x7F
            if n == 126:
                n = int.from_bytes(self._take(2), "big")
            elif n == 127:
                n = int.from_bytes(self._take(8), "big")
            payload = self._take(n)
            opcode = first & 0x0F
            if opcode == 0x1:
                return json.loads(payload)
            if opcode == 0x8:
                code = int.from_bytes(payload[:2], "big") if payload else None
                raise AssertionError(f"the GCS closed the channel stream with {code}")
            if opcode == 0x9:
                self._send(0xA, payload)

    def until(self, kind: str) -> dict:
        while True:
            message = self.message()
            if message["type"] == kind:
                return message

    def close(self) -> None:
        try:
            self._send(0x8, (1000).to_bytes(2, "big"))
        finally:
            self.sock.close()


def agent_connections() -> int:
    """Established TCP connections to the agent's port, as this host's kernel lists them."""
    count = 0
    for table in ("/proc/net/tcp", "/proc/net/tcp6"):
        path = Path(table)
        if not path.exists():
            continue
        for line in path.read_text().splitlines()[1:]:
            fields = line.split()
            remote, state = fields[2], fields[3]
            if state == "01" and int(remote.rpartition(":")[2], 16) == AGENT_PORT:
                count += 1
    return count


def enroll(gcs: Gcs, stack) -> int:
    status, link = gcs.call("POST", "/api/ops/v1/links",
                            {"endpoint": {"transport": "udp_listen", "address": UPLINK[0], "port": UPLINK[1]}})
    assert status == 201, link
    expected = stack.sysids[0]
    _until(lambda: gcs.heard() == [expected], LINK_S, f"sysid {expected} live on the link")
    _until(_agent_up, AGENT_S, f"agent answering at {AGENT}")
    offer = open_pairing(stack)
    status, probe = gcs.call("POST", "/api/fleet/v1/probe", {"address": AGENT})
    assert status == 200 and probe["result"]["status"] == "agent", probe
    status, enrolled = gcs.call("POST", "/api/fleet/v1/enrollments", {
        "device_id": offer["device_id"],
        "address": probe["address"],
        "pairing_code": offer["pairing_code"],
        "name": "PX4 벤치",
        "hardware": {"airframe": "quad", "link_transport": "udp"},
    })
    assert status == 200, enrolled
    assert enrolled["vehicle"]["sysid"] == expected, enrolled
    return expected


def write_capture(stack) -> None:
    subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "-u", "root", "agent", "sh", "-c",
                    f"mkdir -p {CAPTURE_DIR} && cat > {CAPTURE_DIR}/{CAPTURE} && chmod 644 {CAPTURE_DIR}/{CAPTURE}"],
                   input=CAPTURE_BYTES, capture_output=True, timeout=60, check=True)


def get_bytes(gcs: Gcs, path: str) -> tuple[int, str, bytes]:
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}{path}")
    request.add_header("Cookie", gcs.cookie or "")
    with urllib.request.urlopen(request, timeout=30) as response:
        return response.status, response.headers["Content-Type"], response.read()


@pytest.mark.parametrize("name", STACKS)
def test_two_windows_share_one_agent_stream_and_captures_relay(name, sitl, observer, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    observer(stack).wait_heartbeat(stack.sysids[0])

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        sysid = enroll(gcs, stack)
        assert gcs.cookie
        before = agent_connections()

        windows = [ChannelStream(gcs.port, sysid, gcs.cookie) for _ in range(2)]
        try:
            for window, rate in zip(windows, (5, 1), strict=True):
                hello = window.until("hello")
                assert hello["sysid"] == sysid
                assert hello["limits"] == {"max_channels": 32, "max_hz": 20.0}
                window.subscribe([{"channel": "vehicle.*", "max_hz": rate}])
                assert window.until("subscribed")["channels"] == [{"channel": "vehicle.*", "max_hz": rate}]
            for window in windows:
                samples = window.until("samples")
                assert samples["channel"].startswith("vehicle."), samples
                assert samples["samples"][0]["seq"] >= 1
            assert agent_connections() == before + 1, "two windows on one vehicle share one agent connection"

            windows[0].subscribe([{"channel": "vehicle.*", "max_hz": 21}])
            assert windows[0].until("subscribe_refused")["reason"] == "rate_out_of_range"
        finally:
            for window in windows:
                window.close()
        _until(lambda: agent_connections() == before, CLOSE_S, "the agent connection closed after both windows left")

        write_capture(stack)
        status, listing = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/captures?limit=200")
        assert status == 200, listing
        assert listing["capture_root"] == CAPTURE_DIR
        listed = [capture for capture in listing["captures"] if capture["name"] == CAPTURE]
        assert listed, listing
        assert listed[0]["bytes"] == len(CAPTURE_BYTES)
        assert listed[0]["url"] == f"/api/ops/v1/vehicles/{sysid}/captures/{CAPTURE}"
        status, content_type, body = get_bytes(gcs, listed[0]["url"])
        assert (status, content_type) == (200, "image/jpeg")
        assert body == CAPTURE_BYTES, "the capture arrives byte for byte"

        status, refused = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/captures/..%2Fconfig%2Fagent.json")
        assert status == 422 and refused["code"] == "invalid_capture_name", refused
        status, missing = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/captures/nothing-here.jpg")
        assert status == 404 and missing["code"] == "capture_not_found", missing
    finally:
        gcs.stop()
