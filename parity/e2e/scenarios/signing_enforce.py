"""Three vehicles at one site get MAVLink signing in stages, then enforced, and an unsigned frame
claiming to be one of them is refused (spec FLT-23, FLT-24).

simi-gcs runs as a real process on the swarm stack: ArduPilot SITLs 11, 12 and 13 behind one
mavp2p, one TCP link. The vehicles have no companion, so a staging run gives each its own key as
SETUP_SIGNING over the link and waits until its autopilot signs with it. An enforcing run then has
the GCS drop every unsigned or badly signed frame from those sysids.

A spoofer on a second mavp2p client sends unsigned GLOBAL_POSITION_INT as sysid 11 at a far-off
position. Before signing the GCS takes it, which shows the frames reach the GCS. After enforcing it
never shows the spoofed position and counts the frames as unsigned, while the signed frames from
the real vehicle keep it fresh. ArduPilot accepts unsigned frames on its first port whatever its
key, so the refusal shown is the GCS's own; the vehicle side is the autopilot's concern.

At the end each autopilot gets an all-zero key, which turns its signing off for later scenarios.
"""

from __future__ import annotations

import os
import threading
import time
from typing import Self

import pytest
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil

STACK = "swarm"
SYSIDS = [11, 12, 13]
SPOOFED = 11
ROUTES_S = 60.0
RUN_S = 240.0
SPOOF_S = 6.0
FLEET = "/api/fleet/v1"


@pytest.fixture
def gcs_exe():
    return _build_gcs()


class Spoofer:
    """Unsigned GLOBAL_POSITION_INT as `sysid` at 0, 0, sent at 20 Hz while running."""

    def __init__(self, server: str, sysid: int) -> None:
        self.link = mavutil.mavlink_connection(server, source_system=sysid, source_component=1)
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._send, daemon=True)

    def _send(self) -> None:
        started = time.monotonic()
        while not self.stop.is_set():
            boot_ms = int((time.monotonic() - started) * 1000)
            self.link.mav.global_position_int_send(boot_ms, 0, 0, 10_000, 10_000, 0, 0, 0, 0)
            time.sleep(0.05)

    def __enter__(self) -> Self:
        self.thread.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.stop.set()
        self.thread.join(timeout=5)
        self.link.close()


def _heard(gcs: Gcs) -> list[int]:
    links = gcs.links()["links"]
    return links[0]["vehicles"] if links else []


def _latitude(gcs: Gcs, sysid: int) -> float | None:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    if status != 200:
        return None
    position = body["vehicle"]["position"]
    value = position.get("value") if position.get("state") == "fresh" else None
    return None if value is None else value["lat_deg"]


def _spoofed_latitudes(gcs: Gcs, server: str) -> list[float | None]:
    """What the GCS shows as sysid 11's latitude while the spoofer runs."""
    seen = []
    with Spoofer(server, SPOOFED):
        deadline = time.monotonic() + SPOOF_S
        while time.monotonic() < deadline:
            seen.append(_latitude(gcs, SPOOFED))
            time.sleep(0.1)
    return seen


def _signing(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"{FLEET}/vehicles/{sysid}/link-signing")
    assert status == 200, body
    return body


def _run(gcs: Gcs, action: str, site: str) -> dict:
    status, preview = gcs.call("POST", f"{FLEET}/runs/preview",
                               {"kind": "site_signing", "action": action, "site_profile": site})
    assert status == 200, preview
    included = [t["sysid"] for t in preview["targets"] if t["verdict"] == "included"]
    assert included == SYSIDS, preview
    # Spec A-16: a key may cross a network link in the clear only when the admin names the vehicle.
    acknowledge = [t["sysid"] for t in preview["targets"] if t.get("needs_plaintext_ack")]
    status, run = gcs.call("POST", f"{FLEET}/runs",
                           {"plan_id": preview["plan_id"], "acknowledge_plaintext_key": acknowledge})
    assert status == 202, run
    ended: dict = {}

    def finished() -> bool:
        status, body = gcs.call("GET", f"{FLEET}/runs/{run['run_id']}")
        assert status == 200, body
        ended.update(body)
        return body["state"] != "running"

    _until(finished, RUN_S, f"{action} run ends")
    assert ended["state"] == "succeeded", (ended["steps"], gcs._stderr())
    return ended


def _disable_signing(server: str) -> None:
    link = mavutil.mavlink_connection(server, source_system=254, source_component=190)
    try:
        for sysid in SYSIDS:
            link.mav.setup_signing_send(sysid, 1, bytes(32), 0)
    finally:
        link.close()


@pytest.mark.parametrize("name", [STACK])
def test_site_signing_staged_then_enforced_refuses_unsigned(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    for sysid in SYSIDS:
        obs.wait_heartbeat(sysid)
        obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _heard(gcs) == SYSIDS, ROUTES_S, f"vehicles {SYSIDS} on one link")
        _until(lambda: _latitude(gcs, SPOOFED) not in (None, 0.0), ROUTES_S, "sysid 11 has a position")

        status, site = gcs.call("POST", f"{FLEET}/site-profiles", {"name": "Field", "video_enabled": False})
        assert status == 201, site
        for sysid in SYSIDS:
            status, body = gcs.call("PUT", f"{FLEET}/vehicles/{sysid}/site-profile", {"site_profile": site["id"]})
            assert status == 200, body

        before = _spoofed_latitudes(gcs, stack.server)
        assert 0.0 in before, f"the spoofed frames reach the GCS of an unsigned vehicle: {before}"

        _run(gcs, "stage", site["id"])
        for sysid in SYSIDS:
            view = _signing(gcs, sysid)
            assert view["stage"] == "fc_signing", view
            assert view["delivery"] == "link", view
            assert view["signed_with"] == view["key_version"], view

        _run(gcs, "enforce", site["id"])
        for sysid in SYSIDS:
            assert _signing(gcs, sysid)["stage"] == "enforced"
        unsigned_before = _signing(gcs, SPOOFED)["unsigned"]

        after = _spoofed_latitudes(gcs, stack.server)
        assert 0.0 not in after, f"an unsigned frame was taken from an enforced vehicle: {after}"
        assert all(lat is not None for lat in after), f"the real, signed vehicle stays fresh: {after}"
        assert _signing(gcs, SPOOFED)["unsigned"] > unsigned_before, "the refused frames are counted"
        for sysid in SYSIDS:
            assert _signing(gcs, sysid)["bad_signature"] == 0
    finally:
        gcs.stop()
        _disable_signing(stack.server)
