"""One admin takes one real dx-sky_drone container through the whole G5 fleet chain (G5-32).

The same companion-container stack as ai_deploy.py: simi-gcs runs as a real process and pairs with
the container's agent. The vehicle's flight controller is a heartbeat this scenario sends, disarmed
to the GCS link and to the container's recorder throughout.

One GCS process and one enrollment carry every step, with no re-pair and no restart. The admin
pairs the vehicle by code, pushes its config, deploys two models, rolls back to the first, and sends
it a signed OTA. Each step meets the state the earlier steps left on the same vehicle. Under
`dxsky_container` the root refuses every install, so the OTA ends `failed` with
`software_unsupported` after the bundle came down through its ticket.

The scenario asserts only on what its own run created: its vehicle name, its model blobs, its
software version and its request ids. So it passes on a fresh container and after every other
companion-container scenario.
"""

from __future__ import annotations

import base64
import dataclasses
import hashlib
import json
import secrets
import socket
import time
from collections.abc import Callable

import pytest
from ai_deploy import (
    WORKLOAD,
    Gcs,
    Heartbeat,
    _active_slot,
    _agent_job,
    _gateway,
    _in_container,
    _request,
    _wait,
)
from ai_rollback import ENDED, _package
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    SYSID,
    _answers,
    _container_config,
    _drone_on_ground,
    _free_port,
    gcs_exe,
)
from ota import SIGN, TERMINAL, VERSION, _software_jobs

from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
# The agent's terminal software job states (drone `software_deploy/models.py` TERMINAL_STATES).
SOFTWARE_ENDED = ("committed", "reverted", "failed", "canceled")


def _settle(gcs: Gcs, job_id: str, gcs_end: str, gcs_reason: str | None,
            agent: Callable[[], dict | None], agent_ended: tuple[str, ...], agent_end: str,
            what: str) -> tuple[dict, dict]:
    """Waits until the GCS job ends in `gcs_end` and the agent's record of it in `agent_end`.
    Either one ending in any other terminal state fails at once with its body."""

    def gcs_job() -> dict:
        status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
        assert status == 200, job
        if job["state"] in TERMINAL:
            assert job["state"] == gcs_end, job
            if gcs_reason is not None:
                assert job["reason"] == gcs_reason, job
        return job

    def agent_record() -> dict | None:
        record = agent()
        assert record is None or record["state"] not in agent_ended or record["state"] == agent_end, record
        return record

    def done() -> bool:
        job = gcs_job()
        record = agent_record()
        return job["state"] == gcs_end and record is not None and record["state"] == agent_end

    _wait(done, what)
    record = agent_record()
    assert record is not None
    return gcs_job(), record


def _deploy_model(gcs: Gcs, stack, version: str) -> tuple[str, str]:
    """Uploads, approves and deploys model `version` until the agent commits it and the GCS job
    succeeds. Returns the GCS job id and the sha256 of the model's `model.onnx`."""
    package, onnx_bytes = _package(version)
    model = gcs.upload(f"detector-{version}.dxmodel", package)["sha256"]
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
    assert status == 200 and preview["applicable"] == [SYSID], preview
    status, started = gcs.call("POST", "/api/fleet/v1/rollouts",
                               {"request": _request(model), "expected": preview["applicable"]})
    assert status == 201, started
    job_id = started["jobs"][0]["job_id"]
    _settle(gcs, job_id, "succeeded", None, lambda: _agent_job(stack, f"gcs-{job_id}"), ENDED, "committed",
            f"model {version} committed on the agent and succeeded in the GCS")
    blob = hashlib.sha256(onnx_bytes).hexdigest()
    active = _active_slot(stack)
    assert active is not None and active["blob_sha256"] == blob, active
    return job_id, blob


def _software_record(stack, request_id: str) -> dict | None:
    records = [record for record in _software_jobs(stack) if record["request_id"] == request_id]
    assert len(records) <= 1, records
    return records[0] if records else None


@pytest.mark.parametrize("name", STACKS)
def test_one_vehicle_through_the_fleet_chain(name, sitl, gcs_exe, tmp_path):  # noqa: F811
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    vehicle_name = f"Fleet-{secrets.token_hex(2)}"
    v = 1 + secrets.randbelow(1_000_000)
    software_version = f"99.{v}.0"
    assert software_version != VERSION
    began = time.monotonic()

    def step(what: str) -> None:
        print(f"step {what}: {time.monotonic() - began:.1f} s")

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
            "name": vehicle_name,
            "hardware": {"airframe": "quad", "link_transport": "udp"},
        })
        assert status == 200, enrolled
        assert enrolled["vehicle"]["sysid"] == SYSID, enrolled
        step("paired")

        def config_preview() -> dict:
            status, preview = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/preview")
            assert status == 200, preview
            return preview

        before = _container_config(stack)
        preview = config_preview()
        assert preview["state"] == "never_pushed", preview
        assert preview["actual"]["digest"] == before["digest"], "the GCS hashes the document to the container's digest"
        assert preview["changes"] == [
            {"path": "vehicle.name", "actual": before["vehicle"]["name"], "desired": vehicle_name}
        ], preview

        # The recorder's snapshot can be stale since the previous scenario stopped its heartbeat.
        _wait(lambda: config_preview()["guard"]["allowed"] is True, "the GCS allows the push")
        _wait(lambda: _drone_on_ground(stack), "the container sees the vehicle on the ground")
        status, pushed = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/push", {"token": preview["token"]})
        assert status == 202, pushed
        assert pushed["digest"] == preview["desired"]["digest"], pushed

        def config_view() -> dict:
            status, view = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/config")
            assert status == 200, view
            return view

        _wait(lambda: config_view()["last_job"]["state"] not in ("sending", "applying"), "the push ends")
        last_job = config_view()["last_job"]
        assert last_job["state"] == "applied", json.dumps(last_job)
        pushed_digest = preview["desired"]["digest"]
        after = _container_config(stack)
        assert after["vehicle"]["name"] == vehicle_name, after["vehicle"]
        assert after["digest"] == pushed_digest, "the container's digest is the one the GCS computed"
        assert config_preview()["state"] == "in_sync"
        step("config pushed")

        # The push restarted dxsky-agent and dxsky-record.
        _wait(lambda: _answers(AGENT), f"agent answering at {AGENT} after the push")
        _wait(lambda: _drone_on_ground(stack), "the restarted recorder sees the vehicle on the ground")
        # A scenario before this one may have left the vehicle's AI switched off.
        status, control = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/ai/enable", {"reason": "fleet chain"})
        assert status == 200, control
        assert control["enabled"] is True and control["delivery_state"] == "applied", control

        def ai_status() -> str:
            status, view = gcs.call("GET", f"/api/fleet/v1/vehicles/{SYSID}/ai")
            assert status == 200, view
            return view["status"]

        _wait(lambda: ai_status() != "ai_off", "the GCS hears the vehicle's AI on")
        first_job, first_blob = _deploy_model(gcs, stack, f"1.{v}.1")
        second_job, second_blob = _deploy_model(gcs, stack, f"1.{v}.2")
        assert first_blob != second_blob
        step("two models deployed")

        status, rolled = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/ai/rollback", {"workload": WORKLOAD})
        assert status == 201, rolled
        rollback_job = rolled["job_id"]
        _, record = _settle(gcs, rollback_job, "succeeded", None, lambda: _agent_job(stack, f"gcs-{rollback_job}"),
                            ENDED, "committed", "the rollback committed on the agent and succeeded in the GCS")
        assert record["kind"] == "model_rollback", record
        active = _active_slot(stack)
        assert active is not None and active["blob_sha256"] == first_blob, f"active is not the first model: {active}"
        step("rolled back")

        # The bundle is deterministic per version, so a version of its own keeps the agent from reusing a staged one.
        signed = json.loads(_in_container(stack, "python", "-c", SIGN, software_version))
        bundle = base64.b64decode(signed["bundle"])
        status, key = gcs.call("POST", "/api/fleet/v1/software/trusted-keys",
                               {"key_id": signed["key_id"], "public_key": signed["public_key"]})
        assert status == 201, key
        status, release = gcs.call("POST", "/api/fleet/v1/software", raw=bundle,
                                   content_type="application/octet-stream")
        assert status == 201, release
        assert release["version"] == software_version, release
        assert release["verdict"]["state"] == "compatible", release
        status, compat = gcs.call("GET", "/api/fleet/v1/software/compat")
        assert status == 200, compat
        row = next(row for row in compat["vehicles"] if row["sysid"] == SYSID)
        assert row["software_deploy"] is True, f"the container advertises software_deploy: {row}"

        # Finished AI jobs do not hold the vehicle busy, so the first start goes out.
        status, started = gcs.call("POST", "/api/fleet/v1/rollouts",
                                   {"kind": "software", "version": software_version, "targets": [SYSID]})
        assert status == 201, started
        ota_job = started["jobs"][0]["job_id"]
        ota_request = f"gcs-{ota_job}"
        job, record = _settle(gcs, ota_job, "failed", "software_unsupported",
                              lambda: _software_record(stack, ota_request), SOFTWARE_ENDED, "failed",
                              "the update reaches the container's root and ends")
        assert job["reason"] == "software_unsupported", job
        states = [row["state"] for row in record["history"]]
        assert "downloading" in states, record
        assert "verifying" in states, f"the bundle was downloaded through the ticket before the root: {record}"
        assert record["download"]["bytes_done"] == len(bundle), record
        assert record["download"].get("skipped") is not True, f"the bytes came through the ticket: {record}"
        assert record["reason"] == "software_unsupported", record
        step("ota refused by the root")

        for job_id in (first_job, second_job, rollback_job, ota_job):
            status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
            assert status == 200, job
            assert job["state"] in TERMINAL, job
        for job_id in (first_job, second_job, rollback_job):
            record = _agent_job(stack, f"gcs-{job_id}")
            assert record is not None and record["state"] in ENDED, record
        record = _software_record(stack, ota_request)
        assert record is not None and record["state"] in SOFTWARE_ENDED, record
        assert _container_config(stack)["digest"] == pushed_digest, "no AI or OTA step touched config.json"
        assert config_preview()["state"] == "in_sync"
        step("chain ended")
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
