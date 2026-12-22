"""An admin updates a real dx-sky_drone container's software over the air (G5-29).

The same companion-container stack as ai_deploy.py: simi-gcs runs as a real process and pairs with
the container's agent. The vehicle's flight controller is a heartbeat this scenario sends, armed or
disarmed to the GCS link only; the container's recorder always hears it disarmed, so whatever
refuses the armed start is the GCS's own `ArmedGuard(Ota)`.

The admin trusts a release key and uploads a bundle signed with it, as the drone's release builder
signs one, with a manifest naming every contract the container speaks. Started while armed, the
whole start is refused with `targets_refused` naming the vehicle as `armed`, and the agent's
software jobs stay as they were. Disarmed, the start goes out: the agent takes the job, downloads
the bundle through its ticket from the GCS's transfer listener, and asks its root to install it. Under
`dxsky_container` the root refuses every install with `software_unsupported`, and the GCS job ends
`failed` with that reason.
"""

from __future__ import annotations

import base64
import dataclasses
import json
import socket

import pytest
from ai_deploy import STATE_ROOT, Gcs, Heartbeat, _gateway, _in_container, _wait
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    SYSID,
    _answers,
    _drone_on_ground,
    _free_port,
    gcs_exe,
)

from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
VERSION = "99.0.0"
TERMINAL = ("succeeded", "failed", "canceled", "abandoned", "lost")

# Builds a signed release bundle inside the container with the drone's own libraries, so the
# manifest names every contract the container speaks (`CONTRACT_VERSIONS`), as `build_release_bundle`
# writes it. Prints the key and the bundle as JSON.
SIGN = r"""
import base64, hashlib, io, json, sys, tarfile
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
from dxsky_common.contract_versions import CONTRACT_VERSIONS

version = sys.argv[1]
key = Ed25519PrivateKey.from_private_bytes(bytes([0x2a]) * 32)
public = key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw)
key_id = "dxsky-release-" + hashlib.sha256(public).hexdigest()[:16]
manifest = {
    "kind": "dx-sky-drone-release",
    "schema": 1,
    "version": version,
    "build_sha": "0123abc",
    "contracts": dict(CONTRACT_VERSIONS),
}
manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
signature = key.sign(b"dx-sky-drone release manifest v1\n" + manifest_bytes)
sig_bytes = (json.dumps({"key_id": key_id, "alg": "ed25519",
                         "sig": base64.b64encode(signature).decode("ascii")}, indent=2) + "\n").encode("utf-8")
out = io.BytesIO()
with tarfile.open(fileobj=out, mode="w:xz", format=tarfile.PAX_FORMAT) as archive:
    for name, data in (("manifest.json", manifest_bytes), ("manifest.sig", sig_bytes),
                       ("payload/README", b"an ota scenario bundle\n")):
        info = tarfile.TarInfo(name)
        info.size = len(data)
        info.mode = 0o644
        archive.addfile(info, io.BytesIO(data))
print(json.dumps({
    "key_id": key_id,
    "public_key": base64.b64encode(public).decode("ascii"),
    "bundle": base64.b64encode(out.getvalue()).decode("ascii"),
}))
"""


def _signed_bundle(stack) -> tuple[str, str, bytes]:
    out = json.loads(_in_container(stack, "python", "-c", SIGN, VERSION))
    return out["key_id"], out["public_key"], base64.b64decode(out["bundle"])


def _software_jobs(stack) -> list[dict]:
    """The agent's own records of its software jobs, read from its job files."""
    probe = (
        "import glob, json\n"
        f"for path in glob.glob('{STATE_ROOT}/**/software_deploy/jobs/*.json', recursive=True):\n"
        "    print(json.dumps(json.load(open(path))['status']))\n"
    )
    out = _in_container(stack, "python", "-c", probe).strip()
    return [json.loads(line) for line in out.splitlines() if line.strip()]


def _start(gcs: Gcs) -> tuple[int, dict]:
    return gcs.call("POST", "/api/fleet/v1/rollouts", {"kind": "software", "version": VERSION, "targets": [SYSID]})


def _refused_reason(answer: dict) -> str | None:
    if answer.get("code") != "targets_refused":
        return None
    targets = answer.get("params", {}).get("targets", [])
    return targets[0]["reason"] if targets else None


@pytest.mark.parametrize("name", STACKS)
def test_ota_refused_armed_then_reaches_the_root(name, sitl, gcs_exe, tmp_path):  # noqa: F811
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

        key_id, public_key, bundle = _signed_bundle(stack)
        status, key = gcs.call("POST", "/api/fleet/v1/software/trusted-keys",
                               {"key_id": key_id, "public_key": public_key})
        assert status == 201, key
        status, release = gcs.call("POST", "/api/fleet/v1/software", raw=bundle,
                                   content_type="application/octet-stream")
        assert status == 201, release
        assert release["version"] == VERSION, release
        assert release["verdict"]["state"] == "compatible", release

        # Armed: the whole start is refused, and nothing reaches the agent. An earlier scenario on this
        # container may have left finished software jobs, so the check compares rather than wants none.
        jobs_before = _software_jobs(stack)
        status, refused = _start(gcs)
        assert status == 409, refused
        assert refused["code"] == "targets_refused", refused
        assert refused["params"]["targets"] == [{"sysid": SYSID, "reason": "armed"}], (
            f"the agent must advertise software_deploy and pass every check but the guard: {refused}"
        )
        status, compat = gcs.call("GET", "/api/fleet/v1/software/compat")
        assert status == 200, compat
        row = next(row for row in compat["vehicles"] if row["sysid"] == SYSID)
        assert row["software_deploy"] is True, f"the container advertises software_deploy: {row}"
        assert _software_jobs(stack) == jobs_before, "an armed start sends nothing"

        vehicle.gcs_armed.clear()
        # The agent refuses a start unless its recorder's snapshot is under 5 s old. That snapshot
        # still holds the last heartbeat of an earlier scenario until this one's reaches it.
        _wait(lambda: _drone_on_ground(stack), "the container's recorder hears the vehicle disarmed")
        started: dict = {}

        def accepted() -> bool:
            status, answer = _start(gcs)
            if status == 409 and _refused_reason(answer) == "armed":
                return False
            assert status == 201, answer
            started.update(answer)
            return True

        _wait(accepted, "the GCS hears the vehicle disarmed and starts the update")
        job_id = started["jobs"][0]["job_id"]

        def ended() -> bool:
            status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
            assert status == 200, job
            return job["state"] in TERMINAL

        _wait(ended, "the update reaches the container's root and ends")
        status, job = gcs.call("GET", f"/api/fleet/v1/jobs/{job_id}")
        assert job["state"] == "failed", job
        assert job["reason"] == "software_unsupported", job

        records = [record for record in _software_jobs(stack) if record["request_id"] == f"gcs-{job_id}"]
        assert len(records) == 1, records
        record = records[0]
        states = [row["state"] for row in record["history"]]
        assert "downloading" in states, record
        assert "verifying" in states, f"the bundle was downloaded through the ticket before the root: {record}"
        assert record["download"]["bytes_done"] == len(bundle), record
        assert record["state"] == "failed" and record["reason"] == "software_unsupported", record
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
