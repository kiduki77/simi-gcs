"""A saved plan goes up through the upload route and the flight controller holds what the record says (G4-09).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. An operator saves a plan
near the vehicle and uploads it (`POST /api/ops/v1/vehicles/{sysid}/mission`). The server
expands it against the vehicle's own home, judges terrain, airspace and the altitude limit, pushes
the safety values and sends the mission. The independent observer then reads the mission from the
flight controller on its own mavp2p output: it must be the record's `wire` items, compared with
the tolerances of `mission_roundtrip_wire.py` for what a firmware stores differently. The list
route returns the same record. The vehicle is never armed.

The link-loss choice is `off`: a later scenario that commands the vehicle without simi-gcs must not
find a GCS failsafe this one left enabled.

Terrain comes from GLO-30 over the online fallback, so the first requests may find the tile still
on its way (`terrain_unknown`, `offline`).
"""

from __future__ import annotations

import json
import math
import time
import urllib.error
import urllib.request

import pytest
from command_basics import _vehicle, gcs_exe  # noqa: F401
from mission_roundtrip_wire import (
    ALT_ABS_M,
    COORD_ABS_E7,
    NAV_COMMANDS,
    _f32,
    _param_close,
)
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
ROUTE_S = 90.0
READY_S = 420.0
RETRY_S = 2.0
# One upload: the next HOME_POSITION, the terrain and the safety reads, the push and the transfer.
UPLOAD_S = 120.0
# Refusals while the vehicle is still being read, or while the terrain tile is still on its way.
NOT_YET = {"params_not_loaded", "param_list_busy", "firmware_version_unknown", "safety_busy",
           "safety_read_failed", "safety_rally_unreadable", "mission_busy", "link_signing_pending",
           "maintenance_blocked", "home_unknown", "terrain_unknown", "profile_unresolved"}
# Metres per degree of latitude.
M_PER_DEG = 111_320.0


def _call(gcs: Gcs, method: str, path: str, body: object | None = None) -> tuple[int, dict]:
    """`Gcs.call` with room for a whole upload."""
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}{path}", data=data, method=method)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    if gcs.cookie:
        request.add_header("Cookie", gcs.cookie)
    try:
        with urllib.request.urlopen(request, timeout=UPLOAD_S) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    return status, json.loads(raw) if raw else {}


def _connect(gcs: Gcs, stack) -> int:
    gcs.first_admin()
    status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
    assert status == 201, link
    sysid = stack.sysids[0]
    _until(lambda: (_vehicle(gcs, sysid) or {}).get("identity", {}).get("state") == "ok",
           ROUTE_S, f"sysid {sysid} trusted")
    return sysid


def _step(id_: str, item: dict) -> dict:
    return {"id": id_, "item": item}


def _waypoint(id_: str, lat: float, lon: float, m: float, frame: str) -> dict:
    return _step(id_, {"kind": "waypoint", "at": {"lat_deg": lat, "lon_deg": lon},
                       "alt": {"m": m, "frame": frame}, "hold_s": 0, "accept_radius_m": 0})


def _north_east(lat: float, lon: float, north_m: float, east_m: float) -> tuple[float, float]:
    return lat + north_m / M_PER_DEG, lon + east_m / (M_PER_DEG * math.cos(math.radians(lat)))


def _plan(name: str, head: list[dict]) -> dict:
    return {
        "version": 1, "name": name, "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [_step("takeoff", {"kind": "takeoff", "alt": {"m": 20.0, "frame": "relative"}}), *head],
        "lanes": [], "tail": [_step("end", {"kind": "rtl"})],
    }


def _hop(name: str, lat: float, lon: float, frame: str = "relative", m: float = 30.0) -> dict:
    """Takeoff, two waypoints about 100 m out, return."""
    return _plan(name, [
        _waypoint("w0", *_north_east(lat, lon, 100.0, 0.0), m, frame),
        _waypoint("w1", *_north_east(lat, lon, 100.0, 100.0), m, frame),
    ])


def _save(gcs: Gcs, plan: dict) -> str:
    status, mission = gcs.call("POST", "/api/ops/v1/missions", {"folder": None, "plan": plan})
    assert status == 200, mission
    assert mission["revision"] == 1, mission
    return mission["key"]


def _request(key: str, acks: list[str]) -> dict:
    return {"library_key": key, "revision": 1, "link_loss": {"action": "off"}, "confirm_link_loss": "off",
            "airspace_unverified_ack": True, "ack_warnings": acks}


def _upload(gcs: Gcs, sysid: int, key: str) -> tuple[int, dict]:
    """One upload. A safety warning the server asks to acknowledge is acknowledged once."""
    acks: list[str] = []
    while True:
        status, answer = _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission", _request(key, acks))
        if status == 200 or answer.get("code") != "warning_ack_required" or acks:
            return status, answer
        acks = list(answer["params"]["warnings"])


def _upload_when_ready(gcs: Gcs, sysid: int, key: str) -> dict:
    """The upload's record once the vehicle is read and its terrain is on this PC."""
    deadline = time.monotonic() + READY_S
    while True:
        status, answer = _upload(gcs, sysid, key)
        if status == 200:
            return answer
        assert answer.get("code") in NOT_YET, (status, answer)
        assert time.monotonic() < deadline, f"upload refused for {READY_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def _uploads(gcs: Gcs, sysid: int) -> list[dict]:
    status, records = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/mission/uploads?limit=20")
    assert status == 200, records
    return records


def _held_differences(name: str, wire: list[dict], observed: list) -> list[str]:
    """Where the flight controller holds something else than the record's `wire`. ArduPilot
    overwrites item 0 with its real home; a firmware may store a NaN parameter as 0 and keeps
    non-navigation items in a frame of its own."""
    if len(wire) != len(observed):
        return [f"{len(wire)} items sent, {len(observed)} held"]
    errors = []
    for sent, held in zip(wire, observed, strict=True):
        seq = sent["seq"]
        if (sent["seq"], sent["command"]) != (held.seq, held.command):
            errors.append(f"item {seq}: command {sent['command']} != {held.command}")
            continue
        if name == "ardupilot" and seq == 0:
            continue
        if sent["command"] in NAV_COMMANDS and sent["frame"] != held.frame:
            errors.append(f"item {seq}: frame {sent['frame']} != {held.frame}")
        params = (held.param1, held.param2, held.param3, held.param4)
        for p, actual in enumerate(params, start=1):
            expected = sent[f"param{p}"]
            if not _param_close(_f32(expected), _f32(actual)):
                errors.append(f"item {seq}: param{p} {expected} != {actual}")
        if abs(sent["x"] - held.x) > COORD_ABS_E7 or abs(sent["y"] - held.y) > COORD_ABS_E7:
            errors.append(f"item {seq}: position {sent['x']},{sent['y']} != {held.x},{held.y}")
        if abs(_f32(sent["z"]) - held.z) > ALT_ABS_M:
            errors.append(f"item {seq}: altitude {sent['z']} != {held.z}")
    return errors


def _check_held(name: str, obs, sysid: int, record: dict) -> None:
    errors = _held_differences(name, record["wire"], obs.mission_items(sysid))
    assert not errors, "the flight controller holds another mission than the record: " + "; ".join(errors)


@pytest.mark.parametrize("name", STACKS)
def test_upload_record_matches_flight_controller(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    home = obs.position(stack.sysids[0])
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        sysid = _connect(gcs, stack)
        key = _save(gcs, _hop("roundtrip", home.lat, home.lon))
        record = _upload_when_ready(gcs, sysid, key)
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
        assert record["sysid"] == sysid and record["library_key"] == key and record["revision"] == 1, record
        assert record["firmware"] == name, record["firmware"]
        assert record["home"]["above_ground_m"] == 0, record["home"]
        # The vehicle's home, where it last armed, not where it stands or the plan starts.
        shown = _vehicle(gcs, sysid)["home"]["position"]
        recorded = record["home"]["position"]
        assert all(abs(recorded[k] - shown[k]) < 1e-7 for k in ("lat_deg", "lon_deg")), (recorded, shown)
        _check_held(name, obs, sysid, record)
        assert _uploads(gcs, sysid)[0] == record, "the list returns the upload's record"
        print(f"{name}: {len(record['wire'])} wire items held as recorded")
    finally:
        gcs.stop()
