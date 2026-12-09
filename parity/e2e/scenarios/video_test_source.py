"""The video stack's test source reaches the stream list through the MediaMTX simi-gcs supervises (G6-13).

simi-gcs starts on an empty root with the pinned MediaMTX build next to it (deploy/windows/mediamtx.version:
the release archive is fetched and both its sha256 and the executable's are checked). An admin turns video on;
simi-gcs writes the config and starts MediaMTX as its child, with no restart. A relay pushes the stack's
720p test pattern to `vehicle-3` on that MediaMTX from loopback, which the auth hook lets publish. The
vehicle's video then reads live with H.264 at 1280x720 and a WHEP URL the server chose. An RTSP read with
the read token gets through the hook; one with a forged token is refused. When simi-gcs stops, MediaMTX stops
with it.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import platform
import signal
import socket
import subprocess
import tarfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

import pytest
import tomllib
from multi_vehicle_link import PASSWORD, START_S, _build_gcs, _free_port, _until

from parity.sitl.cli import selected_stack_names

REPO = Path(__file__).resolve().parents[3]
PIN = REPO / "deploy" / "windows" / "mediamtx.version"
STACKS = [n for n in selected_stack_names() if n == "video"]
SYSID = 3
LIVE_S = 60.0
RELEASE = "https://github.com/bluenviron/mediamtx/releases/download/v{version}/mediamtx_v{version}_{archive}"


def _pin() -> dict[str, str]:
    """`version`, each `<platform> <sha256>` line, and the archive digests named in the comments."""
    pin: dict[str, str] = {}
    for line in PIN.read_text(encoding="utf-8").splitlines():
        words = line.lstrip("#").split()
        if len(words) == 2:
            pin[words[0]] = words[1]
    return pin


def _mediamtx(dest: Path) -> Path:
    pin = _pin()
    system = platform.system()
    if system == "Linux":
        archive, member, exe, key = "linux_amd64.tar.gz", "mediamtx", "mediamtx", "linux-amd64"
    elif system == "Windows":
        archive, member, exe, key = "windows_amd64.zip", "mediamtx.exe", "mediamtx.exe", "windows-amd64"
    else:
        pytest.fail(f"no pinned MediaMTX for {system}", pytrace=False)
    with urllib.request.urlopen(RELEASE.format(version=pin["version"], archive=archive), timeout=120) as response:
        data = response.read()
    assert hashlib.sha256(data).hexdigest() == pin[f"{archive}"], f"{archive} is not the pinned release"
    if archive.endswith(".zip"):
        binary = zipfile.ZipFile(io.BytesIO(data)).read(member)
    else:
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            extracted = tar.extractfile(member)
            assert extracted is not None
            binary = extracted.read()
    assert hashlib.sha256(binary).hexdigest() == pin[key], f"{member} is not the pinned build"
    dest.mkdir(parents=True, exist_ok=True)
    path = dest / exe
    path.write_bytes(binary)
    path.chmod(0o755)
    return path


def _mediamtx_image() -> str:
    pins = tomllib.loads((REPO / "parity" / "pins.toml").read_text(encoding="utf-8"))
    return pins["images"]["mediamtx"]


class VideoGcs:
    def __init__(self, exe: Path, root: Path) -> None:
        self.root = root
        self.port = _free_port()
        self.ports = {"api_port": _free_port(), "rtsp_port": _free_port(), "webrtc_port": _free_port(),
                      "webrtc_udp_port": _free_port()}
        (root / "var").mkdir(parents=True, exist_ok=True)
        config = {"http_port": self.port, "studio_link_listen": "127.0.0.1", "studio_link_port": 0, "video": self.ports}
        (root / "var" / "gcs-config.json").write_text(json.dumps(config), encoding="utf-8")
        self.log = open(root / "stderr.txt", "ab")  # noqa: SIM115
        self.proc = subprocess.Popen([str(exe), "serve", "--root", str(root)], stdout=subprocess.DEVNULL, stderr=self.log)
        _until(self._listening, START_S, "simi-gcs listening")
        self.cookie: str | None = None

    def _listening(self) -> bool:
        assert self.proc.poll() is None, f"simi-gcs exited {self.proc.returncode}"
        with socket.socket() as sock:
            return sock.connect_ex(("127.0.0.1", self.port)) == 0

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
        if cookie := headers.get("Set-Cookie"):
            self.cookie = cookie.split(";", 1)[0]
        return status, json.loads(raw) if raw else None

    def first_admin(self) -> None:
        token = (self.root / "var" / "install-token").read_text(encoding="utf-8").strip()
        status, body = self.call("POST", "/api/auth/v1/first-admin",
                                 {"username": "admin", "password": PASSWORD, "install_token": token})
        assert status == 201, body

    def video(self) -> dict:
        status, body = self.call("GET", f"/api/ops/v1/vehicles/{SYSID}/video")
        assert status == 200, body
        assert isinstance(body, dict)
        return body

    def stop(self) -> None:
        # Windows: a hard kill, which the Job Object turns into MediaMTX's end too. Elsewhere a graceful
        # stop, as the service manager does it; nothing ties a child to a killed parent there.
        if self.proc.poll() is None:
            if os.name == "nt":
                self.proc.kill()
            else:
                self.proc.send_signal(signal.SIGINT)
            try:
                self.proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=30)
        self.log.close()


def _describe(url: str, password: str | None) -> int:
    """The status of an RTSP DESCRIBE, with Basic credentials when `password` is given."""
    host_port = url.split("/")[2]
    host, port = host_port.rsplit(":", 1)
    lines = [f"DESCRIBE {url} RTSP/1.0", "CSeq: 1", "Accept: application/sdp"]
    if password is not None:
        lines.append("Authorization: Basic " + base64.b64encode(f"viewer:{password}".encode()).decode())
    with socket.create_connection((host, int(port)), timeout=5) as sock:
        sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        head = sock.recv(4096).decode(errors="replace")
    return int(head.split()[1])


def _api_status(port: int, method: str = "GET", route: str = "/v3/paths/list") -> int | None:
    """The status of a control API call with no credentials, or None when nothing answers."""
    request = urllib.request.Request(f"http://127.0.0.1:{port}{route}", method=method)
    try:
        with urllib.request.urlopen(request, timeout=10) as reply:
            return reply.status
    except urllib.error.HTTPError as refused:
        return refused.code
    except OSError:
        return None


def _api_answers(port: int) -> bool:
    return _api_status(port) is not None


@pytest.mark.parametrize("name", STACKS)
def test_the_test_source_shows_in_the_stream_list_through_supervised_mediamtx(name, sitl, tmp_path):
    stack = sitl(name)
    assert stack.rtsp, "the video stack names its RTSP source"
    exe = _build_gcs()
    _mediamtx(tmp_path / "mediamtx")
    gcs = VideoGcs(exe, tmp_path)
    relay = None
    try:
        gcs.first_admin()
        assert gcs.video() == {"state": "none", "reason": "off"}
        status, body = gcs.call("PUT", "/api/platform/v1/settings/video", {
            "base_version": 0,
            "settings": {"section": "video", "doc": {"enabled": True, "advertise_address": None}},
        })
        assert status == 200, body
        _until(lambda: gcs.video() == {"state": "none", "reason": "no_stream"}, START_S, "MediaMTX ready")

        rtsp = gcs.ports["rtsp_port"]
        target = f"rtsp://127.0.0.1:{rtsp}/vehicle-{SYSID}"
        relay = subprocess.Popen(
            ["docker", "run", "--rm", "--network", "host", "--entrypoint", "ffmpeg", _mediamtx_image(),
             "-hide_banner", "-loglevel", "warning", "-rtsp_transport", "tcp", "-i", stack.rtsp,
             "-c", "copy", "-f", "rtsp", "-rtsp_transport", "tcp", target],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        _until(lambda: gcs.video().get("state") == "live", LIVE_S, f"vehicle {SYSID} live")
        live = gcs.video()
        assert live["codec"] == "H264", live
        assert (live["width"], live["height"]) == (1280, 720), live
        assert live["whep_url"] == f"http://127.0.0.1:{gcs.ports['webrtc_port']}/vehicle-{SYSID}/whep", live

        assert _describe(target, live["read_token"]) == 200
        assert _describe(target, "forged") == 401
        assert _describe(target, None) == 401

        api = gcs.ports["api_port"]
        assert _api_status(api) == 401
        assert _api_status(api, "POST", "/v3/config/pathdefaults/patch") == 401
    finally:
        if relay is not None:
            relay.kill()
            relay.wait(timeout=30)
        gcs.stop()
    deadline = time.monotonic() + 10
    while _api_answers(gcs.ports["api_port"]):
        assert time.monotonic() < deadline, "MediaMTX outlived simi-gcs"
        time.sleep(0.2)
