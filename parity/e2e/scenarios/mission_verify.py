"""The verify route reads the flight controller's mission and tells our upload from another's (G4-10).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. An operator uploads plans
that carry every item kind the planner sends to this firmware, then verifies
(`POST /api/ops/v1/vehicles/{sysid}/mission/verify`): the flight controller holds our upload, so the
verdict is `match`, and the upload row keeps it as `last_verify`. This is what measures
`STORAGE_REWRITES` in `ops-mission/src/upload/verify.rs`: a rewrite the table lacks shows here as
`differs`, and the failure prints every item the record and the read disagree on.

Then a bare pymavlink client plays another ground station and uploads the same mission with one
waypoint 50 m further north. The verify must answer `differs` at that waypoint's seq, with the
read being what the other station uploaded. The mission is cleared at the end; the vehicle is never
armed.
"""

from __future__ import annotations

import math

import pytest
from command_basics import _vehicle, gcs_exe  # noqa: F401
from mission_roundtrip import (
    _call,
    _connect,
    _north_east,
    _save,
    _step,
    _upload_when_ready,
    _uploads,
    _waypoint,
)
from multi_vehicle_link import Gcs
from observer_reads import _clear, _upload, mavlink

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
# 50 m north in 1e-7 degrees.
FIFTY_M_E7 = 4_492
WAYPOINT = 16


def _at(lat: float, lon: float, north_m: float, east_m: float) -> dict:
    lat, lon = _north_east(lat, lon, north_m, east_m)
    return {"lat_deg": lat, "lon_deg": lon}


def _alt(m: float) -> dict:
    return {"m": m, "frame": "relative"}


def _plan(name: str, head: list[dict], tail: dict) -> dict:
    return {
        "version": 1, "name": name, "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [_step("takeoff", {"kind": "takeoff", "alt": _alt(20.0)}), *head],
        "lanes": [], "tail": [_step("end", tail)],
    }


def _plans(name: str, lat: float, lon: float) -> list[dict]:
    """Plans that together carry every command `support.rs` lets the planner send to `name`. A
    plan has one end command, so each other end gets a short plan of its own."""
    at = lambda north_m, east_m: _at(lat, lon, north_m, east_m)  # noqa: E731
    w0 = _waypoint("w0", *_north_east(lat, lon, 80.0, 0.0), 30.0, "relative")
    w1 = _waypoint("w1", *_north_east(lat, lon, 80.0, 80.0), 30.0, "relative")
    speed = _step("speed", {"kind": "change_speed", "speed_type": "groundspeed", "speed_mps": 5.0})
    loiter = _step("loiter", {"kind": "loiter_time", "at": at(100.0, 40.0), "alt": _alt(30.0), "time_s": 5.0})
    if name == "ardupilot":
        head = [
            speed, w0, loiter,
            _step("turns", {"kind": "loiter_turns", "at": at(120.0, 40.0), "alt": _alt(30.0),
                            "turns": 2.0, "radius_m": 15.0}),
            _step("to_alt", {"kind": "loiter_to_alt", "at": at(120.0, 60.0), "alt": _alt(35.0),
                             "heading_required": True}),
            _step("delay", {"kind": "delay", "delay_s": 3.0}),
            _step("yaw", {"kind": "condition_yaw", "angle_deg": 90.0, "rate_deg_s": 20.0,
                          "direction": "clockwise", "relative": False}),
            _step("roi", {"kind": "set_roi", "at": at(100.0, 100.0), "alt": _alt(0.0)}),
            w1,
            _step("no_roi", {"kind": "clear_roi"}),
            _step("again", {"kind": "jump", "target": "w0", "repeat": 1}),
        ]
    else:
        area = [at(100.0, 0.0), at(100.0, 60.0), at(160.0, 60.0), at(160.0, 0.0)]
        geometry = {"area": area, "alt": _alt(40.0), "line_spacing_m": 30.0, "angle_deg": 0.0}
        survey = {"kind": "survey", "geometry": geometry,
                  # The px4 stack has no companion, so the capture gate (spec C-2) refuses a
                  # survey that photographs or films. Restoring them waits for px4-companion.
                  "capture": {"photo": {"kind": "off"}, "video": False},
                  "path": {"planned_for": geometry,
                           "waypoints": [at(110.0, 10.0), at(150.0, 10.0), at(150.0, 50.0), at(110.0, 50.0)]},
                  "basis": None}
        head = [
            speed, w0, loiter,
            _step("gimbal", {"kind": "gimbal", "pitch_deg": -90.0, "yaw_deg": 0.0}),
            _step("survey", {"kind": "intent", "intent": survey}),
            w1,
        ]
    return [
        _plan(f"verify-{name}-all", head, {"kind": "rtl"}),
        _plan(f"verify-{name}-land", [w0], {"kind": "land"}),
        _plan(f"verify-{name}-loiter", [w0], {"kind": "loiter_unlimited", "at": at(80.0, 40.0), "alt": _alt(30.0)}),
    ]


def _verify(gcs: Gcs, sysid: int) -> dict:
    status, body = _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission/verify")
    assert status == 200, body
    return body


def _cells(item: dict) -> tuple:
    return tuple(item[k] for k in ("seq", "frame", "command", "autocontinue", "param1", "param2", "param3",
                                   "param4", "x", "y", "z"))


def _disagreements(record: dict, read: list[dict]) -> str:
    """Every item the record's wire and the read differ on, for adding a measured rewrite."""
    lines = [f"{len(record['wire'])} sent, {len(read)} read"]
    for sent, held in zip(record["wire"], read, strict=False):
        if _cells(sent) != _cells(held):
            lines.append(f"sent {_cells(sent)} read {_cells(held)}")
    return "; ".join(lines)


def _number(value: float | None) -> float:
    return math.nan if value is None else value


@pytest.mark.parametrize("name", STACKS)
def test_verify_matches_own_upload(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    home = obs.position(stack.sysids[0])
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        sysid = _connect(gcs, stack)
        # Every plan runs before the first assertion, so one run measures every rewrite.
        verified = []
        for plan in _plans(name, home.lat, home.lon):
            record = _upload_when_ready(gcs, sysid, _save(gcs, plan))
            verified.append((plan, record, _verify(gcs, sysid), _uploads(gcs, sysid)[0]["last_verify"]))
        differing = [f"{plan['name']}: {body['result']}: {_disagreements(record, body['read']['wire'])}"
                     for plan, record, body, _ in verified if body["result"] != {"state": "match"}]
        assert not differing, " | ".join(differing)
        for plan, record, body, last in verified:
            assert body["upload"]["id"] == record["id"], body["upload"]
            assert body["recorded"] is True, body
            assert body["read"]["decode_error"] is None, body["read"]
            assert last["result"] == {"state": "match"}, last
            print(f"{name}: {plan['name']} {len(record['wire'])} wire items verified")
    finally:
        gcs.stop()
        _clear(stack.server, stack.sysids[0], mavlink.MAV_MISSION_TYPE_MISSION)


@pytest.mark.parametrize("name", STACKS)
def test_verify_detects_foreign_upload(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    home = obs.position(stack.sysids[0])
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        sysid = _connect(gcs, stack)
        record = _upload_when_ready(gcs, sysid, _save(gcs, _plans(name, home.lat, home.lon)[1]))
        wire = record["wire"]
        k = next(item["seq"] for item in wire[1:] if item["command"] == WAYPOINT)
        foreign = [
            (item["frame"], item["command"], tuple(_number(item[f"param{p}"]) for p in range(1, 5)),
             (item["x"] + (FIFTY_M_E7 if item["seq"] == k else 0), item["y"]), _number(item["z"]))
            for item in wire
        ]
        _upload(stack.server, sysid, mavlink.MAV_MISSION_TYPE_MISSION, foreign)
        held = obs.mission_items(sysid)

        body = _verify(gcs, sysid)

        assert body["result"] == {"state": "differs", "first_seq": k}, body["result"]
        read = body["read"]["wire"]
        assert [(i["seq"], i["command"], i["x"], i["y"]) for i in read] == [
            (i.seq, i.command, i.x, i.y) for i in held], "the read is what the other station uploaded"
        assert read[k]["x"] == wire[k]["x"] + FIFTY_M_E7, read[k]
        assert _uploads(gcs, sysid)[0]["last_verify"]["result"] == body["result"]
    finally:
        gcs.stop()
        _clear(stack.server, stack.sysids[0], mavlink.MAV_MISSION_TYPE_MISSION)
