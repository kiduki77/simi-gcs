"""An admin provisions a real dx-sky_drone companion container through simi-gcs (G5-14).

The same companion-container stack as config_push.py: simi-gcs runs as a real process, pairs with
the container's agent, and sees the vehicle through a heartbeat this scenario sends to both the
GCS link and the container's recorder.

Armed, the provisioning preview and the run preview refuse the vehicle without asking its agent.
Disarmed, the preview shows what the agent itself offers, refuses a service it does not offer,
and a provisioning run starts an agent job and follows it to `succeeded`.

The connection wizard's link fields go into the config preview. A simulator container takes only
`vehicle.name`, so the preview names the link paths it refuses: the GCS never pushes them there.
"""

from __future__ import annotations

import dataclasses
import socket

import pytest
from config_push import (  # noqa: F401  gcs_exe is a fixture
    AGENT,
    AGENT_S,
    LINK_S,
    PUSH_S,
    SYSID,
    Gcs,
    Heartbeat,
    _answers,
    _drone_on_ground,
    _free_port,
    _until,
    gcs_exe,
)

from parity.sitl.cli import open_pairing, selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "companion-container"]
PREVIEW = f"/api/fleet/v1/vehicles/{SYSID}/provisioning/preview"


def _run_preview(gcs: Gcs, order: dict) -> dict:
    status, preview = gcs.call("POST", "/api/fleet/v1/runs/preview",
                               {"kind": "companion_provisioning", "sysid": SYSID, "order": order})
    assert status == 200, preview
    return preview


def _verdict(preview: dict) -> str:
    target = preview["targets"][0]
    return target["verdict"] if target["verdict"] == "included" else target["reason"]


@pytest.mark.parametrize("name", STACKS)
def test_provisioning_runs_what_the_agent_offers(name, sitl, gcs_exe, tmp_path):  # noqa: F811
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    mavlink_port = _free_port(socket.SOCK_DGRAM)
    gcs = Gcs(gcs_exe, tmp_path, mavlink_port)
    vehicle = None
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links",
                                {"endpoint": {"transport": "udp_listen", "address": "127.0.0.1", "port": mavlink_port}})
        assert status == 201, link
        vehicle = Heartbeat(mavlink_port)
        _until(lambda: gcs.alive() == [SYSID], LINK_S, f"sysid {SYSID} live on the link")

        _until(lambda: _answers(AGENT), AGENT_S, f"agent answering at {AGENT}")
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

        vehicle.armed.set()
        _until(lambda: gcs.call("POST", PREVIEW, {})[1].get("code") == "vehicle_armed", LINK_S,
               "the GCS sees the vehicle armed")
        assert _verdict(_run_preview(gcs, {})) == "armed"

        vehicle.armed.clear()
        _until(lambda: gcs.call("POST", PREVIEW, {})[0] == 200, LINK_S, "the GCS sees the vehicle disarmed")
        _until(lambda: _drone_on_ground(stack), LINK_S, "the container sees the vehicle disarmed")
        status, preview = gcs.call("POST", PREVIEW, {})
        assert status == 200, preview
        assert preview["offered"]["agent_version"], preview
        assert preview["ready"] is True and preview["changes"] == [], preview
        assert "not_a_service" not in preview["offered"]["services"]
        status, refused = gcs.call("POST", PREVIEW, {"services": ["not_a_service"]})
        assert status == 409 and refused["code"] == "capability_missing", refused
        assert refused["params"]["capability"] == "not_a_service"

        plan = _run_preview(gcs, {})
        assert _verdict(plan) == "included", plan
        status, run = gcs.call("POST", "/api/fleet/v1/runs", {"plan_id": plan["plan_id"]})
        assert status == 202, run

        def ended() -> bool:
            status, view = gcs.call("GET", f"/api/fleet/v1/runs/{run['run_id']}")
            assert status == 200, view
            return view["state"] != "running"

        _until(ended, PUSH_S, "the provisioning run ends")
        status, run = gcs.call("GET", f"/api/fleet/v1/runs/{run['run_id']}")
        assert run["state"] == "succeeded", run
        assert run["steps"][0]["job_id"], "the step names the agent's job"

        status, wizard = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/connection-wizard/preview",
                                  {"answers": {"bearer": "wifi", "topology": "vpn"}, "gcs_host": "10.8.0.1"})
        assert status == 200, wizard
        assert wizard["link"] == {"network_kind": "vpn", "gcs_mode": "manual", "gcs_host": "10.8.0.1"}
        status, config = gcs.call("POST", f"/api/fleet/v1/vehicles/{SYSID}/config/preview", {"link": wizard["link"]})
        assert status == 200, config
        assert config["state"] == "no_desired" and config["reason"] == "container_unsupported", config
        assert {"gcs.host", "network.kind"} <= set(config["paths"]), config
    finally:
        if vehicle is not None:
            vehicle.stop()
        gcs.stop()
