"""An admin deploys an approved `.dxmodel` to a real dx-sky_drone container (G5-26).

The same companion-container stack as config_push.py: simi-gcs runs as a real process and pairs
with the container's agent. The vehicle's flight controller is a heartbeat this scenario sends.
The GCS link hears it armed while the container's recorder hears it disarmed, so the agent itself
never refuses: whatever holds the switch is the GCS's own `ArmedGuard(AiActivate)`.

The model is uploaded, given a bench record and approved. The preview keeps the armed vehicle as
deployable and notes that activation waits. Started while armed, the vehicle downloads and
prepares the model to `staged`, and the GCS never asks it to switch: the agent's job stays
`staged` and its active slot stays as it was. Once the GCS link hears it disarmed, the job ends
`committed` and the active slot runs the blob the GCS derived from the package.

The container downloads from the GCS's transfer listener, so the GCS listens on the stack's
docker network gateway: an address of this host the container reaches, and not every interface.
"""

from __future__ import annotations

import dataclasses
import hashlib
import io
import json
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request
import zipfile
from collections.abc import Callable
from pathlib import Path

import numpy as np
import onnx
import pytest
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    RECORDER,
    SYSID,
    _answers,
    _free_port,
    gcs_exe,
)
from onnx import TensorProto, helper, numpy_helper
from pymavlink import mavutil

from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
PASSWORD = "correct horse battery staple"
WORKLOAD = "camera.detection"
STATE_ROOT = "/var/lib/dx-sky-drone"
# Reads of the agent's job the GCS makes while the switch is held: 2 s apart (design §6).
HELD_POLLS = 3
POLL_S = 2.0


def _wait(predicate: Callable[[], bool], what: str) -> None:
    """Polls until `predicate` holds. No deadline: a slow machine only waits longer, and the CI
    job's own limit ends a run that never gets there."""
    print(f"waiting: {what}")
    while not predicate():
        time.sleep(0.5)


def _onnx_model() -> bytes:
    """A tiny real graph, built as the drone's own tests build one (`tests/ai_helpers.py`
    `rfdetr_model`): it reads `images` [1, 3, 32, 32] float32 and answers fixed RF-DETR outputs."""
    outputs = {
        "dets": np.array([[[0.5, 0.5, 0.2, 0.4], [0.1, 0.1, 0.05, 0.05], [0.25, 0.25, 0.1, 0.1]]], dtype=np.float32),
        "labels": np.array([[[3.0, -3.0], [-5.0, -5.0], [-3.0, 1.0]]], dtype=np.float32),
    }
    nodes = [
        helper.make_node("ReduceMean", ["images"], ["mean"], keepdims=0),
        helper.make_node("Mul", ["mean", "zero"], ["nothing"]),
    ]
    initializers = [numpy_helper.from_array(np.array(0.0, dtype=np.float32), "zero")]
    graph_outputs = []
    for index, (name, value) in enumerate(outputs.items()):
        initializers.append(numpy_helper.from_array(value, f"const{index}"))
        nodes.append(helper.make_node("Add", [f"const{index}", "nothing"], [name]))
        graph_outputs.append(helper.make_tensor_value_info(name, TensorProto.FLOAT, list(value.shape)))
    graph = helper.make_graph(
        nodes,
        "tiny",
        [helper.make_tensor_value_info("images", TensorProto.FLOAT, [1, 3, 32, 32])],
        graph_outputs,
        initializer=initializers,
    )
    model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)])
    model.ir_version = 8
    onnx.checker.check_model(model)
    return model.SerializeToString()


def _package() -> tuple[bytes, bytes]:
    """A `.dxmodel` the agent installs for real, with the drone's own test manifest (`tests/ai_helpers.py`
    `manifest`). It carries no test assets, so the agent's test stage runs one frame through the
    graph and the adapter. Returns the package and its `model.onnx`."""
    onnx_bytes = _onnx_model()
    manifest = {
        "schema_version": "1.0",
        "model_id": "tiny-detector",
        "version": "0.0.1",
        "capability": WORKLOAD,
        "input": {
            "modality": "rgb_camera",
            "tensor": "images",
            "shape": [1, 3, 32, 32],
            "dtype": "float32",
            "layout": "NCHW",
            "color": "RGB",
            "resize": "stretch",
            "normalization": {"scale": 1 / 255},
        },
        "runtime_contract": "dx-detection-v1",
        "output_adapter": "rfdetr-v1",
        "supported_backends": ["onnxruntime"],
    }
    entries = {
        "model.onnx": onnx_bytes,
        "manifest.json": json.dumps(manifest, indent=4).encode("utf-8"),
        "labels.txt": b"person\ncar\n",
    }
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for name, content in entries.items():
            archive.writestr(name, content)
    return out.getvalue(), onnx_bytes


def _gateway(stack) -> str:
    out = subprocess.run(
        ["docker", "network", "inspect", f"{stack.project}_default", "-f", "{{(index .IPAM.Config 0).Gateway}}"],
        capture_output=True, encoding="utf-8", check=True,
    )
    return out.stdout.strip()


def _in_container(stack, *command: str) -> str:
    out = subprocess.run(["docker", "compose", "-p", stack.project, "exec", "-T", "agent", *command],
                         capture_output=True, encoding="utf-8", check=True)
    return out.stdout


def _agent_job(stack, request_id: str) -> dict | None:
    """The agent's own record of the deploy job, read from its job files."""
    probe = (
        "import glob, json, sys\n"
        f"for path in glob.glob('{STATE_ROOT}/**/ai_deploy/jobs/*.json', recursive=True):\n"
        "    record = json.load(open(path))\n"
        "    if record['status']['request_id'] == sys.argv[1]:\n"
        "        print(json.dumps(record['status']))\n"
    )
    out = _in_container(stack, "python", "-c", probe, request_id).strip()
    return json.loads(out) if out else None


def _active_slot(stack) -> dict | None:
    # The supervisor gives its units DXSKY_STATE_DIR=<root>/agent; an exec'd shell does not have it.
    status = json.loads(_in_container(stack, "env", f"DXSKY_STATE_DIR={STATE_ROOT}/agent",
                                      "python", "-m", "dxsky_ai.cli", "status", "--json"))
    return (status.get("workloads", {}).get(WORKLOAD) or {}).get("slots", {}).get("active")


class Gcs:
    """One simi-gcs process on `root`, its HTTP and transfer listeners on `host`."""

    def __init__(self, exe: Path, root: Path, host: str, mavlink_port: int) -> None:
        self.root = root
        self.host = host
        self.port = _free_port(socket.SOCK_STREAM)
        (root / "var").mkdir(parents=True, exist_ok=True)
        config = {
            "listen": host,
            "hostnames": [host],
            "http_port": self.port,
            "transfer_port": _free_port(socket.SOCK_STREAM),
            "mavlink_ports": {"first": mavlink_port, "last": mavlink_port},
        }
        (root / "var" / "gcs-config.json").write_text(json.dumps(config), encoding="utf-8")
        self.log = open(root / "stderr.txt", "ab")  # noqa: SIM115
        self.proc = subprocess.Popen([str(exe), "serve", "--root", str(root)], stdout=subprocess.DEVNULL, stderr=self.log)
        _wait(self._listening, "simi-gcs listening")
        self.cookie: str | None = None

    def _listening(self) -> bool:
        assert self.proc.poll() is None, f"simi-gcs exited {self.proc.returncode}"
        with socket.socket() as sock:
            return sock.connect_ex((self.host, self.port)) == 0

    def call(self, method: str, path: str, body: object | None = None,
             raw: bytes | None = None, content_type: str = "application/json") -> tuple[int, dict]:
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        request = urllib.request.Request(f"http://{self.host}:{self.port}{path}", data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", content_type)
        if self.cookie:
            request.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(request) as response:
                status, answer, headers = response.status, response.read(), response.headers
        except urllib.error.HTTPError as error:
            status, answer, headers = error.code, error.read(), error.headers
        if cookie := headers.get("Set-Cookie"):
            self.cookie = cookie.split(";", 1)[0]
        return status, json.loads(answer) if answer else {}

    def first_admin(self) -> None:
        token = (self.root / "var" / "install-token").read_text(encoding="utf-8").strip()
        status, body = self.call("POST", "/api/auth/v1/first-admin",
                                 {"username": "admin", "password": PASSWORD, "install_token": token})
        assert status == 201, body

    def alive(self) -> list[int]:
        status, view = self.call("GET", "/api/ops/v1/links")
        assert status == 200, view
        return [vehicle["sysid"] for vehicle in view["vehicles"] if vehicle["route"]["state"] == "alive"]

    def upload(self, filename: str, data: bytes) -> dict:
        boundary = "simi-ai-deploy-boundary"
        body = (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n"
            "Content-Type: application/octet-stream\r\n\r\n"
        ).encode() + data + f"\r\n--{boundary}--\r\n".encode()
        status, model = self.call("POST", "/api/fleet/v1/models", raw=body,
                                  content_type=f"multipart/form-data; boundary={boundary}")
        assert status in (200, 201), model
        return model

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait()
        self.log.close()


class Heartbeat:
    """Sysid 1's flight controller: a PX4 heartbeat at 4 Hz to the GCS link and to the container's
    recorder, each armed or disarmed on its own."""

    def __init__(self, gcs_port: int) -> None:
        self.gcs_armed = threading.Event()
        self.stopped = threading.Event()
        self.links = [
            (mavutil.mavlink_connection(f"udpout:127.0.0.1:{gcs_port}", source_system=SYSID, source_component=1), True),
            (mavutil.mavlink_connection(f"udpout:{RECORDER[0]}:{RECORDER[1]}", source_system=SYSID, source_component=1), False),
        ]
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        mav = mavutil.mavlink
        while not self.stopped.wait(0.25):
            for link, to_gcs in self.links:
                armed = to_gcs and self.gcs_armed.is_set()
                base = mav.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED | (mav.MAV_MODE_FLAG_SAFETY_ARMED if armed else 0)
                state = mav.MAV_STATE_ACTIVE if armed else mav.MAV_STATE_STANDBY
                link.mav.heartbeat_send(mav.MAV_TYPE_QUADROTOR, mav.MAV_AUTOPILOT_PX4, base, 0, state)

    def stop(self) -> None:
        self.stopped.set()
        self.thread.join()
        for link, _ in self.links:
            link.close()


def _request(model: str) -> dict:
    return {
        "model_sha256": model,
        "targets": [SYSID],
        "strategy": {"strategy": "all_at_once"},
        "canary_sysid": None,
        "max_concurrent": 1,
        "max_failures": 0,
        "scheduled_at": None,
        "max_kbps": 0,
    }


@pytest.mark.parametrize("name", STACKS)
def test_armed_vehicle_prepares_and_switches_after_landing(name, sitl, gcs_exe, tmp_path):  # noqa: F811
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
        vehicle.gcs_armed.set()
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
        assert enrolled["vehicle"]["sysid"] == SYSID, enrolled

        package, onnx = _package()
        model = gcs.upload("detector.dxmodel", package)["sha256"]
        assert model == hashlib.sha256(package).hexdigest()
        status, record = gcs.call("POST", f"/api/fleet/v1/models/{model}/bench-records",
                                  {"kind": "bench", "passed": True, "summary": "bench run", "metrics": []})
        assert status == 201, record
        status, approval = gcs.call("GET", f"/api/fleet/v1/models/{model}/approval")
        assert status == 200, approval
        status, approved = gcs.call("POST", f"/api/fleet/v1/models/{model}/approve", {
            "basis": "standard", "approval_token": approval["approval_token"], "reason": "bench run passed",
        })
        assert status == 200, approved

        status, preview = gcs.call("POST", "/api/fleet/v1/rollouts/preview", _request(model))
        assert status == 200, preview
        assert preview["applicable"] == [SYSID], preview
        target = preview["targets"][0]
        assert target["group"] == "deployable", target
        assert {"note": "activation_waits", "reason": "armed"} in target["notes"], target

        before = _active_slot(stack)
        status, started = gcs.call("POST", "/api/fleet/v1/rollouts",
                                   {"request": _request(model), "expected": preview["applicable"]})
        assert status == 201, started
        request_id = f"gcs-{started['jobs'][0]['job_id']}"

        def staged() -> bool:
            job = _agent_job(stack, request_id)
            assert job is None or job["state"] not in ("failed", "canceled", "switching", "committed"), job
            return job is not None and job["state"] == "staged"

        _wait(staged, "the armed vehicle downloads and prepares the model")
        # Slowness here only means fewer GCS polls, which can never make the checks below fail.
        time.sleep(HELD_POLLS * POLL_S)
        job = _agent_job(stack, request_id)
        assert job["state"] == "staged", f"the GCS switched an armed vehicle: {job}"
        assert _active_slot(stack) == before, "the running model is untouched while armed"

        vehicle.gcs_armed.clear()

        def ended() -> bool:
            job = _agent_job(stack, request_id)
            return job["state"] in ("committed", "failed", "canceled", "reverted", "revert_failed")

        _wait(ended, "the vehicle switches once the GCS hears it disarmed")
        job = _agent_job(stack, request_id)
        assert job["state"] == "committed", job
        active = _active_slot(stack)
        assert active is not None and active["blob_sha256"] == hashlib.sha256(onnx).hexdigest(), active
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
