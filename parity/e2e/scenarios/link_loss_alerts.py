"""Cutting the link raises a link_loss alert and turns readiness unknown (G2-19).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is
identified, its readiness judges the live checks from telemetry: none of them is unreachable, and
no link_loss alert stands. Pausing the SITL container cuts the vehicle off while mavp2p keeps the
TCP connection open, so only silence tells (spec A-20). Within the link manager's silence rule the
server raises a critical link_loss alert, and readiness turns unknown with every live check
unknown for cause unreachable. Acknowledging the alert leaves it standing. Unpausing brings the
vehicle back: the alert clears and the live checks are judged again.
"""

from __future__ import annotations

import subprocess
import time

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
SERVICE = "ardupilot"
ROUTE_S = 90.0
CUT_S = 30.0
BACK_S = 60.0
LIVE_CHECKS = ("battery", "gps", "ekf", "onboard_fence", "failsafe")


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _identified(gcs: Gcs, sysid: int) -> bool:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    if status != 200:
        return False
    vehicle = body["vehicle"]
    return (vehicle["identity"]["state"] == "ok" and vehicle["profile"]["state"] == "resolved"
            and vehicle["battery"]["state"] == "fresh")


def _readiness(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/readiness")
    assert status == 200, body
    return body["readiness"]


def _checks(readiness: dict) -> dict[str, dict]:
    return {check["id"]: check for check in readiness["checks"]}


def _link_losses(gcs: Gcs, sysid: int) -> list[dict]:
    status, body = gcs.call("GET", "/api/ops/v1/alerts")
    assert status == 200, body
    return [a for a in body["alerts"] if a["kind"] == "link_loss" and a["sysid"] == sysid]


def _unreachable(readiness: dict) -> bool:
    checks = _checks(readiness)
    return readiness["status"] == "unknown" and all(
        checks[c]["outcome"] == "unknown" and checks[c]["cause"] == "unreachable" for c in LIVE_CHECKS)


def _compose(stack, action: str) -> None:
    subprocess.run(["docker", "compose", "-p", stack.project, action, SERVICE], check=True, capture_output=True)


@pytest.mark.parametrize("name", STACKS)
def test_cutting_the_link_raises_an_alert_and_readiness_turns_unknown(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    paused = False
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _identified(gcs, sysid), ROUTE_S, f"sysid {sysid} identified with fresh telemetry")

        before = _readiness(gcs, sysid)
        checks = _checks(before)
        assert set(LIVE_CHECKS) <= set(checks), before
        for check in ("battery", "gps", "ekf"):
            assert checks[check].get("cause") != "unreachable", before
        assert checks["battery"]["outcome"] != "unknown", f"a live vehicle's battery is judged: {before}"
        assert not _link_losses(gcs, sysid), "no link_loss while the vehicle talks"

        _compose(stack, "pause")
        paused = True
        _until(lambda: bool(_link_losses(gcs, sysid)), CUT_S, "link_loss raised")
        alert = _link_losses(gcs, sysid)[0]
        assert alert["severity"] == "critical", alert
        _until(lambda: _unreachable(_readiness(gcs, sysid)), CUT_S, "readiness unknown, live checks unreachable")
        cut = _readiness(gcs, sysid)
        assert all(check["outcome"] != "pass" or check["id"] not in LIVE_CHECKS for check in cut["checks"]), cut

        status, acked = gcs.call("POST", f"/api/ops/v1/alerts/{alert['id']}/ack")
        assert status == 200, acked
        assert acked["acknowledged"]["by"] == "admin", acked
        time.sleep(2.0)
        standing = _link_losses(gcs, sysid)
        assert [a["id"] for a in standing] == [alert["id"]], "acknowledging does not clear the alert"
        assert standing[0]["acknowledged"] is not None, standing

        _compose(stack, "unpause")
        paused = False
        _until(lambda: not _link_losses(gcs, sysid), BACK_S, "link_loss cleared once the vehicle talks again")
        _until(lambda: _checks(_readiness(gcs, sysid))["battery"]["outcome"] != "unknown", BACK_S,
               "battery judged again")
    finally:
        if paused:
            _compose(stack, "unpause")
        gcs.stop()
