"""The ops video card's detection boxes and AI chip come from a real dx-sky_drone container's agent (G5-28).

The same companion-container stack as ai_deploy.py: simi-gcs runs as a real process and pairs with the
container's agent. The vehicle's flight controller is a heartbeat this scenario sends.

A screen opens `/api/ops/v1/vehicles/{sysid}/detections/stream`. The GCS opens the agent's signed detection
stream and says so. The container's runtime infers on its test picture, and its boxes reach the screen; a
message written into the agent's datagram socket naming another sysid does not. The fleet AI status and the
vehicle's AI resource read the container's report. The operator turns AI off: the agent takes the switch, the GCS
records it as applied with its audit row, the screen's AI chip turns off, and the boxes stop.
"""

from __future__ import annotations

import base64
import dataclasses
import json
import os
import socket
import time

import pytest
from ai_deploy import Gcs, Heartbeat, _gateway, _in_container, _wait
from channels_and_captures import ChannelStream
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    SYSID,
    _answers,
    _free_port,
    gcs_exe,
)

from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
WORKLOAD = "camera.detection"
STATE_ROOT = "/var/lib/dx-sky-drone"
VECTORS = os.path.join(os.path.dirname(__file__), "..", "..", "..", "crates", "simi-wire", "vectors", "vectors-ai.json")


class DetectionStream(ChannelStream):
    """A WebSocket client of the detection stream, as a browser opens it."""

    def __init__(self, host: str, port: int, sysid: int, cookie: str) -> None:
        self.sock = socket.create_connection((host, port), timeout=60)
        self.buffer = b""
        key = base64.b64encode(os.urandom(16)).decode()
        authority = f"{host}:{port}"
        request = (f"GET /api/ops/v1/vehicles/{sysid}/detections/stream HTTP/1.1\r\nHost: {authority}\r\n"
                   f"Origin: http://{authority}\r\nCookie: {cookie}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                   f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
        self.sock.sendall(request.encode())
        head = self._read_until(b"\r\n\r\n")
        assert head.startswith(b"HTTP/1.1 101"), head


def _message(sysid: int, frame_seq: int) -> dict:
    with open(VECTORS, encoding="utf-8") as file:
        message = json.load(file)["detection_message"]
    message["sysid"] = sysid
    message["frame"]["frame_seq"] = frame_seq
    return message


def _publish(stack, message: dict) -> None:
    """Writes one datagram into the agent's detection socket, as the onboard runtime does."""
    # The supervisor gives the agent its run directory; an exec'd shell does not have it, so find the socket.
    probe = (
        "import glob, os, socket, sys\n"
        "found = sorted({os.path.realpath(p) for root in ('/run', '/var/run', '/tmp', '/var/lib/dx-sky-drone')\n"
        "                for p in glob.glob(root + '/**/ai-detections.sock', recursive=True)})\n"
        "assert len(found) == 1, found\n"
        "sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)\n"
        "sock.sendto(sys.argv[1].encode(), found[0])\n"
    )
    _in_container(stack, "python", "-c", probe, json.dumps(message))


def _detections(stream: DetectionStream) -> dict:
    return stream.until("detections")["message"]


def _received(stream: DetectionStream, seconds: float) -> list[dict]:
    """Every detection message the screen gets within `seconds`."""
    got = []
    deadline = time.monotonic() + seconds
    try:
        while (left := deadline - time.monotonic()) > 0:
            stream.sock.settimeout(left)
            message = stream.message()
            if message["type"] == "detections":
                got.append(message["message"])
    except TimeoutError:
        pass
    finally:
        stream.sock.settimeout(60)
    return got


@pytest.mark.parametrize("name", STACKS)
def test_boxes_reach_the_screen_and_the_chip_follows_the_switch(name, sitl, gcs_exe, tmp_path):  # noqa: F811
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    mavlink_port = _free_port(socket.SOCK_DGRAM)
    gcs = Gcs(gcs_exe, tmp_path, _gateway(stack), mavlink_port)
    vehicle = None
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links",
                                {"endpoint": {"transport": "udp_listen", "address": "127.0.0.1", "port": mavlink_port}})
        assert status == 201, link
        vehicle = Heartbeat(mavlink_port)
        _wait(lambda: gcs.alive() == [SYSID], f"sysid {SYSID} live on the link")

        _wait(lambda: _answers(AGENT), f"agent answering at {AGENT}")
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

        status, one = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/ai?refresh=true")
        assert status == 200, one
        assert one["refreshed"] == "reached", one
        assert one["observed"] == "seen", one
        assert one["control"]["supported"], one
        status, fleet = gcs.call("GET", "/api/fleet/v1/ai/status")
        assert status == 200, fleet
        assert [row["sysid"] for row in fleet["vehicles"]] == [SYSID], fleet
        assert fleet["counts"]["total"] == 1, fleet

        stream = DetectionStream(gcs.host, gcs.port, SYSID, gcs.cookie)
        assert stream.message() == {"type": "hello", "sysid": SYSID}
        _wait(lambda: stream.until("upstream")["upstream"]["state"] == "connected", "the agent's detection stream open")

        own = _detections(stream)
        assert own["sysid"] == SYSID and own["workload"] == WORKLOAD and own["boxes"], own
        _publish(stack, _message(SYSID + 1, 1))
        seen = _received(stream, 5.0)
        assert seen, "the runtime keeps inferring while AI is on"
        assert all(message["sysid"] == SYSID for message in seen), "only this vehicle's boxes reach its screen"

        status, control = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/ai/disable", {"reason": "점검"})
        assert status == 200, control
        assert control["enabled"] is False, control
        assert control["delivery_state"] == "applied", control
        _wait(lambda: (stream.until("ai")["ai"] or {}).get("enabled") is False, "the AI chip off")
        _wait(lambda: not _received(stream, 5.0), "the boxes stop with AI off")
        status, one = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/ai")
        assert status == 200, one
        assert one["status"] == "ai_off", one
        status, audit = gcs.call("GET", "/api/platform/v1/audit?kind=fleet.ai.disable")
        assert status == 200, audit
        assert any(row["params"].get("sysid") == SYSID for row in audit["events"]), audit

        status, logs = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/ai/logs?lines=20")
        assert status == 200, logs
        assert isinstance(logs["lines"], list), logs
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
