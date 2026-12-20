"""An admin rolls one vehicle back to its previous model on a real dx-sky_drone container (G5-27).

The same companion-container stack as ai_deploy.py. Model A is deployed and committed, then
model B, so the agent's previous slot holds A. The vehicle's flight controller is a heartbeat
this scenario sends; the GCS link hears it armed while the container's recorder hears it
disarmed, so the agent itself never refuses. Whatever holds the rollback is the GCS's own
`ArmedGuard(AiActivate)`.

Started while the GCS hears the vehicle armed, the rollback job waits in the GCS and the agent
never gets a rollback job. Once the GCS link hears it disarmed, the agent's rollback job ends
`committed` and the active slot runs A's blob again.
"""

from __future__ import annotations

import dataclasses
import hashlib
import io
import json
import socket
import time
import zipfile

import onnx
import pytest
from ai_deploy import (
    HELD_POLLS,
    POLL_S,
    STACKS,
    WORKLOAD,
    Gcs,
    Heartbeat,
    _active_slot,
    _agent_job,
    _gateway,
    _onnx_model,
    _request,
    _wait,
)
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    SYSID,
    _answers,
    _free_port,
    gcs_exe,
)

from parity.sitl.cli import open_pairing

ENDED = ("committed", "failed", "canceled", "reverted", "revert_failed")


def _package(version: str) -> tuple[bytes, bytes]:
    """A `.dxmodel` as ai_deploy.py builds it, named `version`. The graph's doc string carries the
    version, so each package has its own blob. Returns the package and its `model.onnx`."""
    model = onnx.load_from_string(_onnx_model())
    model.doc_string = f"tiny detector {version}"
    onnx_bytes = model.SerializeToString()
    manifest = {
        "schema_version": "1.0",
        "model_id": "tiny-detector",
        "version": version,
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


def _deploy(gcs: Gcs, stack, version: str) -> str:
    """Uploads, approves and deploys a model to the disarmed vehicle until the agent commits it
    and the GCS records the job as succeeded. Returns the sha256 of its `model.onnx`."""
    package, onnx_bytes = _package(version)
    model = gcs.upload(f"detector-{version}.dxmodel", package)["sha256"]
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
    assert status == 200 and preview["applicable"] == [SYSID], preview
    status, started = gcs.call("POST", "/api/fleet/v1/rollouts",
                               {"request": _request(model), "expected": preview["applicable"]})
    assert status == 201, started
    job_id = started["jobs"][0]["job_id"]
    request_id = f"gcs-{job_id}"

    def ended() -> bool:
        job = _agent_job(stack, request_id)
        return job is not None and job["state"] in ENDED

    _wait(ended, f"model {version} committed")
    job = _agent_job(stack, request_id)
    assert job["state"] == "committed", job

    # The GCS learns of the commit on its own later poll, and until then it holds the vehicle
    # busy: a preview or rollback sent in between is refused. Wait for the GCS job to end too.
    def recorded() -> bool:
        status, gcs_job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
        assert status == 200, gcs_job
        return gcs_job["state"] == "succeeded"

    _wait(recorded, f"the GCS records model {version}")
    blob = hashlib.sha256(onnx_bytes).hexdigest()
    active = _active_slot(stack)
    assert active is not None and active["blob_sha256"] == blob, active
    return blob


def _gcs_armed(gcs: Gcs, armed: bool) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{SYSID}")
    if status != 200:
        return False
    seen = body["vehicle"]["armed"]
    return seen["state"] == "fresh" and seen["value"]["armed"] is armed


@pytest.mark.parametrize("name", STACKS)
def test_rollback_waits_for_disarm_then_restores_previous(name, sitl, gcs_exe, tmp_path):  # noqa: F811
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
        assert enrolled["vehicle"]["sysid"] == SYSID, enrolled

        _wait(lambda: _gcs_armed(gcs, False), "the GCS hears the vehicle disarmed")
        blob_a = _deploy(gcs, stack, "0.0.1")
        blob_b = _deploy(gcs, stack, "0.0.2")
        assert blob_a != blob_b

        vehicle.gcs_armed.set()
        _wait(lambda: _gcs_armed(gcs, True), "the GCS hears the vehicle armed")
        status, started = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/ai/rollback", {"workload": WORKLOAD})
        assert status == 201, started
        job_id = started["job_id"]
        request_id = f"gcs-{job_id}"

        def held() -> bool:
            status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
            assert status == 200, job
            assert job["state"] in ("queued", "dispatching"), job
            return job["state"] == "queued" and job["hold"] == "armed"

        _wait(held, "the rollback waits while the GCS hears the vehicle armed")
        # Slowness here only means fewer GCS ticks, which can never make the checks below fail.
        time.sleep(HELD_POLLS * POLL_S)
        assert _agent_job(stack, request_id) is None, "the GCS sent a rollback to an armed vehicle"
        active = _active_slot(stack)
        assert active is not None and active["blob_sha256"] == blob_b, active

        vehicle.gcs_armed.clear()

        def ended() -> bool:
            job = _agent_job(stack, request_id)
            return job is not None and job["state"] in ENDED

        _wait(ended, "the rollback runs once the GCS hears the vehicle disarmed")
        job = _agent_job(stack, request_id)
        assert job["state"] == "committed", job
        assert job["kind"] == "model_rollback", job
        active = _active_slot(stack)
        assert active is not None and active["blob_sha256"] == blob_a, f"active is not A's release: {active}"

        def succeeded() -> bool:
            status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
            assert status == 200, job
            return job["state"] == "succeeded"

        _wait(succeeded, "the GCS records the rollback")
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
