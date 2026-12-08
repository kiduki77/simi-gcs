"""An admin sets up an empty install with the first-run wizard alone and sees the SITL vehicle (G3-06).

simi-gcs starts on an empty var/. Over the HTTP API only, the login screen learns that the first admin
is needed and where the install token is, never its value. The admin is created with the token from
that file, then the wizard's steps run in the order the server names: admin, network, link (the
stack's mavp2p as the one fixed link), video, map (a key is stored and tried; any outcome is fine
offline), done. No restart happens. The vehicle must then appear in the fleet snapshot with a fresh
position, and the independent observer, on its own mavp2p output, confirms the vehicle is really there.
"""

from __future__ import annotations

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
VEHICLE_S = 60.0
FIRST_RUN = "/api/platform/v1/first-run"
FAKE_KEY = "E2E0-FAKE-0000-0000-0000"
TEST_OUTCOMES = {"ok", "key_rejected", "unreachable", "unexpected_response"}


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _step(gcs: Gcs, step: str, body: dict) -> dict:
    status, answer = gcs.call("POST", f"{FIRST_RUN}/{step}", body)
    assert status == 200, (step, status, answer)
    return answer


def _visible(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", "/api/ops/v1/vehicles")
    assert status == 200, body
    vehicle = next((v for v in body["vehicles"] if v["sysid"] == sysid), None)
    return vehicle is not None and vehicle["position"]["state"] == "fresh"


@pytest.mark.parametrize("name", STACKS)
def test_wizard_alone_brings_up_a_sitl_vehicle(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        status, admin = gcs.call("GET", f"{FIRST_RUN}/admin")
        assert status == 200, admin
        assert admin["admin_needed"] is True, admin
        token_file = tmp_path / "var" / "install-token"
        assert admin["install_token"]["path"] == "var/install-token", admin
        assert "exposed_to" not in admin["install_token"], admin
        assert token_file.read_text(encoding="utf-8").strip() not in str(admin)
        gcs.first_admin()
        status, admin = gcs.call("GET", f"{FIRST_RUN}/admin")
        assert admin == {"admin_needed": False, "install_token": None}, admin

        status, progress = gcs.call("GET", FIRST_RUN)
        assert status == 200, progress
        assert progress["next"] == "admin", progress
        bodies = {
            "admin": {"security_acknowledged": True},
            "network": {"listen": "127.0.0.1", "hostnames": []},
            "link": {"endpoints": [_tcp_endpoint(stack.server)]},
            "video": {"enabled": True, "advertise_address": "127.0.0.1"},
        }
        while progress["next"] in bodies:
            progress = _step(gcs, progress["next"], bodies[progress["next"]])
        assert progress["next"] == "map", progress
        assert progress["restart_required"] is False, progress
        map_step = _step(gcs, "map", {"vworld_key": FAKE_KEY})
        assert map_step["test"]["outcome"] in TEST_OUTCOMES, map_step
        progress = _step(gcs, "done", {})
        assert progress["next"] is None, progress

        status, key = gcs.call("GET", "/api/platform/v1/vworld-key")
        assert key["stored"] is not None and FAKE_KEY not in str(key), key
        status, links = gcs.call("GET", "/api/ops/v1/links")
        assert [(l["origin"], l["endpoint"]) for l in links["links"]] == [("fixed", _tcp_endpoint(stack.server))], links
        _until(lambda: _visible(gcs, sysid), VEHICLE_S, f"sysid {sysid} in the fleet snapshot with a fresh position")
    finally:
        gcs.stop()
