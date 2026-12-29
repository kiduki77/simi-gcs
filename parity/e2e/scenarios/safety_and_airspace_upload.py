"""An upload's airspace, altitude and safety checks hold on a real autopilot (G4-17, spec C-6, C-8, C-9).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. An admin adds the link,
approves an operator's signup and reads the audit; the operator uploads. Every hop's plan safety
is the RTL altitude `RTL_ALT_M` and the battery reserve `MIN_PERCENT`, and every upload chooses link
loss `continue` after `TIMEOUT_S`, so the merged checkers of `mission_safety_push.py` judge what the
independent observer reads on its own mavp2p output against the plan and the spec, never against
the record under test.

- A1. With no airspace kept, an upload without the operator's acknowledgement is 409
  `airspace_unverified` (`no_data`), and nothing changed: the vehicle's mission, safety values and
  rally points, the uploads list and the override audit.
- A2. With the acknowledgement it is 200, the record keeps the reasons, one
  `ops.mission.airspace_override` row names the operator and the sysid, and the vehicle holds
  the record's `wire`.
- A3. The scenario keeps one region, complete and fetched a day ago, with one control zone over
  H1's far leg, by writing `gcs.db` on its own connection while simi-gcs runs. The product reads it
  back before any later row relies on it.
- A4. H1 is 409 `airspace_prohibited` naming the zone, and nothing changed.
- A5. With a permit number H1 is 200; the record and a new override row carry the number and the
  zone; the observer reads the RTL altitude, the C-8 link-loss and RC rows, the battery reserve and
  the plan's two rally points in order.
- A6. H2, 200 m above home, is 409 `altitude_above_limit` against the 150 m limit, and nothing
  changed. With an altitude permit it is 200, and the record and an
  `ops.mission.altitude_override` row carry the number, the highest altitude and the limit.
- A7. Another tool (pymavlink, sysid 251) changes the RTL altitude. Entering the mission mode is
  409 `safety_unverified` `differs` naming that parameter, and the vehicle never enters it.
- A8. H2 again writes that parameter back, and the checkers pass again.

The vehicle is never armed. Every wait ends at a named state; `HANG_GUARD_S` only stops a stalled
run. At the end the link-loss choice goes back to `off`, `BATT_FS_CRT_ACT` to the value found, and
the vehicle's rally points are cleared.
"""

from __future__ import annotations

import json
import math
import os
import sqlite3
import time
from dataclasses import astuple, dataclass
from pathlib import Path

import pytest
from command_basics import _command, gcs_exe  # noqa: F401
from mission_roundtrip import (
    M_PER_DEG,
    NOT_YET,
    _call,
    _check_held,
    _connect,
    _hop,
    _north_east,
    _plan,
    _save,
    _waypoint,
)
from mission_safety_push import (
    MIN_PERCENT,
    MODE_S,
    RTL_ALT_M,
    UPLOADER_SYSID,
    _check_ardupilot,
    _check_px4,
    _choice,
    _clear_rally,
    _push,
    _write_param,
)
from mission_start_verbs import (
    HANG_GUARD_S,
    MISSION_MODE,
    _audit,
    _hold_mode,
    _override_ids,
    _rtl_param,
    _safety_names,
    _safety_values,
    _wait,
)
from multi_vehicle_link import PASSWORD, Gcs

from parity.observer.observer import MissionItem
from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
OPERATOR = "operator-g4-17"
OPERATOR_ACTOR = f"user:{OPERATOR}"
RETRY_S = 2.0
AIRSPACE_OVERRIDE = "ops.mission.airspace_override"
ALTITUDE_OVERRIDE = "ops.mission.altitude_override"
LIMIT_M = 150.0
H2_M = 200.0
# The region box reaches this far from home on every side; the zone is a square of `ZONE_SIDE_M`
# centred on H1's far leg, 100 m north and 50 m east of home.
REGION_M = 500.0
ZONE_SIDE_M = 60.0
ZONE_NORTH_M = 100.0
ZONE_EAST_M = 50.0
ZONE_ID = "g4-17-ctr"
ZONE_LABEL = "SIMI G4-17 CTR"
ZONE_LAYER = "LT_C_AISCTRC"
# Every airspace layer of crates/ops-mission/src/vworld/layers.rs, blocking ones first.
BLOCKING_LAYERS = ("LT_C_AISPRHC", "LT_C_AISRESC", "LT_C_AISCTRC", "LT_C_AISDNGC")
ADVISORY_LAYERS = ("LT_C_AISALTC", "LT_C_AISUAC", "LT_C_AISATZC", "LT_C_AISMOAC", "LT_C_AISPCA",
                   "LT_C_AISFLDC", "LT_P_AISHCSTRIP")
DAY_MS = 86_400_000
SEED_BUSY_S = 30.0
FOREIGN_RTL_M = 52.0
AIRSPACE_PERMIT = {"number": "KARI-AS-2026-0417", "note": "G4-17 control zone crossing"}
ALTITUDE_PERMIT = {"number": "KARI-ALT-2026-0418", "note": "G4-17 200 m"}


class _Account:
    """Another signed-in user on the same simi-gcs, with a session cookie of its own."""

    call = Gcs.call

    def __init__(self, port: int) -> None:
        self.port = port
        self.cookie: str | None = None


def _operator(gcs: Gcs) -> _Account:
    """An operator account from a signup the admin approves, signed in."""
    op = _Account(gcs.port)
    status, body = op.call("POST", "/api/auth/v1/signup", {
        "username": OPERATOR, "password": PASSWORD, "name": "G4-17 operator", "organization": "",
        "contact": "operator@example.invalid"})
    assert status == 201, body
    status, directory = gcs.call("GET", "/api/auth/v1/users")
    assert status == 200, directory
    [request] = [r for r in directory["signup_requests"] if r["username"] == OPERATOR]
    status, user = gcs.call("POST", f"/api/auth/v1/signup-requests/{request['id']}/approve")
    assert status == 201 and user["role"] == "operator", user
    status, body = op.call("POST", "/api/auth/v1/login", {"username": OPERATOR, "password": PASSWORD})
    assert status == 200 and op.cookie, body
    return op


def _safety(rally: list[dict]) -> dict:
    return {"rtl_alt_m": RTL_ALT_M, "rally": rally, "battery": {"min_percent": MIN_PERCENT, "action": "rtl"}}


def _rally(lat: float, lon: float) -> list[dict]:
    """Two points south of home, away from the zone."""
    points = []
    for east_m in (-30.0, 30.0):
        at_lat, at_lon = _north_east(lat, lon, -30.0, east_m)
        points.append({"at": {"lat_deg": at_lat, "lon_deg": at_lon}, "alt_m": 30.0})
    return points


def _h1(lat: float, lon: float) -> dict:
    plan = _hop("airspace H1", lat, lon)
    plan["safety"] = _safety(_rally(lat, lon))
    return plan


def _h2(lat: float, lon: float) -> dict:
    """South and west of home, away from the zone, at `H2_M` above home."""
    plan = _plan("altitude H2", [
        _waypoint("w0", *_north_east(lat, lon, -100.0, 0.0), H2_M, "relative"),
        _waypoint("w1", *_north_east(lat, lon, -100.0, -100.0), H2_M, "relative"),
    ])
    plan["safety"] = _safety([])
    return plan


def _body(key: str, *, ack: bool, airspace_permit: dict | None = None,
          altitude_permit: dict | None = None) -> dict:
    body = {"library_key": key, "revision": 1, "link_loss": _choice("continue"),
            "airspace_unverified_ack": ack, "ack_warnings": []}
    if airspace_permit is not None:
        body["airspace_permit"] = airspace_permit
    if altitude_permit is not None:
        body["altitude_permit"] = altitude_permit
    return body


def _upload(op: _Account, sysid: int, body: dict) -> tuple[int, dict]:
    """The upload's answer once the vehicle is read and its terrain is here. `NOT_YET` refusals are
    retried; a safety warning the server asks to acknowledge is acknowledged once."""
    stalled = time.monotonic() + HANG_GUARD_S
    acks: list[str] = []
    while True:
        status, answer = _call(op, "POST", f"/api/ops/v1/vehicles/{sysid}/mission", {**body, "ack_warnings": acks})
        code = answer.get("code")
        if code == "warning_ack_required" and not acks:
            acks = list(answer["params"]["warnings"])
            continue
        if status == 200 or code not in NOT_YET:
            return status, answer
        assert time.monotonic() < stalled, f"stalled in the upload: {answer}"
        time.sleep(RETRY_S)


def _uploads(op: _Account, sysid: int) -> list[int]:
    status, records = op.call("GET", f"/api/ops/v1/vehicles/{sysid}/mission/uploads?limit=20")
    assert status == 200, records
    return [record["id"] for record in records]


def _new_rows(gcs: Gcs, kind: str, before: list[int]) -> list[dict]:
    return [event for event in _audit(gcs, kind) if event["id"] not in before]


@dataclass(frozen=True)
class _Held:
    """What a refused upload must leave as it found."""

    mission: tuple[tuple, ...]
    values: tuple[tuple[str, float | int], ...]
    rally: tuple[tuple, ...]
    uploads: tuple[int, ...]
    overrides: tuple[int, ...]


def _items(items: list[MissionItem]) -> tuple[tuple, ...]:
    """Items as plain tuples with NaN as None: NaN never equals itself, and PX4 reports an unset yaw as NaN."""
    return tuple(tuple(None if isinstance(v, float) and math.isnan(v) else v for v in astuple(item))
                 for item in items)


def _held(gcs: Gcs, op: _Account, obs, sysid: int, names: tuple[str, ...]) -> _Held:
    return _Held(_items(obs.mission_items(sysid)), _safety_values(obs, sysid, names), _items(obs.rally_items(sysid)),
                 tuple(_uploads(op, sysid)), tuple(_override_ids(gcs)))


def _check_safety(obs, sysid: int, name: str) -> None:
    """The merged checkers with `continue`: the observer's values against the plan and spec C-8."""
    if name == "ardupilot":
        _check_ardupilot(obs, sysid, "continue", int(obs.param(sysid, "FS_OPTIONS")))
    else:
        _check_px4(obs, sysid, "continue", int(obs.param(sysid, "COM_DLL_EXCEPT")))


def _box(lat: float, lon: float, north_m: float, east_m: float, half_m: float) -> tuple[float, float, float, float]:
    """`west, south, east, north` of a square of side 2 `half_m` centred `north_m`, `east_m` from lat, lon."""
    centre_lat, centre_lon = _north_east(lat, lon, north_m, east_m)
    dlat = half_m / M_PER_DEG
    dlon = half_m / (M_PER_DEG * math.cos(math.radians(centre_lat)))
    return centre_lon - dlon, centre_lat - dlat, centre_lon + dlon, centre_lat + dlat


def _seed(db: Path, lat: float, lon: float) -> tuple[int, tuple[float, float, float, float]]:
    """Keeps one region with every airspace layer complete and fetched a day ago, and one control
    zone over H1's far leg, in one transaction on a connection of the scenario's own."""
    assert sqlite3.sqlite_version_info >= (3, 37, 0), f"STRICT tables need SQLite 3.37, not {sqlite3.sqlite_version}"
    region = _box(lat, lon, 0.0, 0.0, REGION_M)
    west, south, east, north = zone = _box(lat, lon, ZONE_NORTH_M, ZONE_EAST_M, ZONE_SIDE_M / 2)
    ring = [[west, south], [east, south], [east, north], [west, north], [west, south]]
    now_ms = int(time.time() * 1000)
    fetched_at = now_ms - DAY_MS
    conn = sqlite3.connect(db, timeout=SEED_BUSY_S, isolation_level=None)
    try:
        conn.execute("BEGIN IMMEDIATE")
        region_id = conn.execute(
            "INSERT INTO spatial_regions (name, west, south, east, north, created_by, created_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?)", ("G4-17 home", *region, "g4-17 scenario", now_ms)).lastrowid
        for layer in (*BLOCKING_LAYERS, *ADVISORY_LAYERS):
            conn.execute(
                "INSERT INTO spatial_layer_fetches (region_id, layer, fetched_at, source_updated_at, feature_count, "
                "status) VALUES (?, ?, ?, NULL, ?, 'complete')",
                (region_id, layer, fetched_at, int(layer == ZONE_LAYER)))
        conn.execute(
            "INSERT INTO spatial_features (region_id, layer, feature_id, geometry, properties_json, west, south, "
            "east, north) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (region_id, ZONE_LAYER, ZONE_ID, json.dumps({"type": "Polygon", "coordinates": [ring]}),
             json.dumps({"ctr_lbl_1": ZONE_LABEL}), *zone))
        conn.execute("COMMIT")
    finally:
        conn.close()
    return region_id, zone


def _set_foreign(url: str, sysid: int, name: str, value: float) -> None:
    """Sets one parameter as another ground station would, with no simi-gcs in the way."""
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        ptype = mavlink.MAV_PARAM_TYPE_INT32 if name == "RTL_ALT" else mavlink.MAV_PARAM_TYPE_REAL32
        conn.mav.param_set_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, name.encode(), float(value), ptype)
    finally:
        conn.close()


@pytest.mark.parametrize("name", STACKS)
def test_airspace_and_safety_hold_on_upload(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    ardupilot = name == "ardupilot"
    crt_act = None
    connected = False
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        assert _connect(gcs, stack) == sysid
        connected = True
        op = _operator(gcs)
        if ardupilot and obs.param(sysid, "BATT_FS_CRT_ACT") == 0:
            crt_act = 0
            _write_param(gcs, sysid, "BATT_FS_CRT_ACT", 1)
            assert obs.param(sysid, "BATT_FS_CRT_ACT") == 1
        rtl = _rtl_param(obs, sysid, name)
        names = _safety_names(obs, sysid, name)
        h1_plan = _h1(home.lat, home.lon)
        h1 = _save(op, h1_plan)
        h2 = _save(op, _h2(home.lat, home.lon))

        # A1. No airspace kept, no acknowledgement.
        before = _held(gcs, op, obs, sysid, names)
        status, answer = _upload(op, sysid, _body(h1, ack=False))
        assert (status, answer.get("code")) == (409, "airspace_unverified"), (status, answer)
        assert {"reason": "no_data"} in answer["params"]["reasons"], answer["params"]
        assert _held(gcs, op, obs, sysid, names) == before, "a refused upload changed something"
        print(f"A1 {name}: {status} {answer['code']} {answer['params']['reasons']}")

        # A2. The acknowledgement.
        audited = [e["id"] for e in _audit(gcs, AIRSPACE_OVERRIDE)]
        status, record = _upload(op, sysid, _body(h1, ack=True))
        assert status == 200, record
        unverified = record["airspace"]["unverified"]
        assert unverified, record["airspace"]
        [row] = _new_rows(gcs, AIRSPACE_OVERRIDE, audited)
        assert row["actor"] == OPERATOR_ACTOR, row
        assert row["params"]["sysid"] == sysid and row["params"]["unverified"] == unverified, row
        _check_held(name, obs, sysid, record)
        print(f"A2 {name}: upload {record['id']} with unverified {unverified}, audit row {row['id']}")

        # A3. The kept airspace, read back through the product.
        region_id, zone = _seed(tmp_path / "var" / "gcs.db", home.lat, home.lon)
        status, regions = op.call("GET", "/api/ops/v1/spatial/regions")
        assert status == 200, regions
        [region] = [r for r in regions["regions"] if r["id"] == region_id]
        blocking = [layer for layer in region["layers"] if layer["kind"] == "airspace_blocking"]
        assert sorted(layer["layer"] for layer in blocking) == sorted(BLOCKING_LAYERS), blocking
        assert all((layer["state"], layer["status"], layer["freshness"]) == ("fetched", "complete", "fresh")
                   for layer in blocking), blocking
        bbox = ",".join(map(str, zone))
        status, features = op.call("GET", f"/api/ops/v1/spatial/features?kind=airspace_blocking&bbox={bbox}")
        assert status == 200, features
        assert [(f["layer"], f["feature_id"]) for f in features["features"]] == [(ZONE_LAYER, ZONE_ID)], features
        print(f"A3 {name}: region {region_id} kept, zone {ZONE_ID} listed")

        # A4. The zone without a permit.
        before = _held(gcs, op, obs, sysid, names)
        status, answer = _upload(op, sysid, _body(h1, ack=False))
        assert (status, answer.get("code")) == (409, "airspace_prohibited"), (status, answer)
        zones = answer["params"]["zones"]
        assert [z["feature_id"] for z in zones] == [ZONE_ID] and zones[0]["zone_name"] == ZONE_LABEL, zones
        assert _held(gcs, op, obs, sysid, names) == before, "a refused upload changed something"
        print(f"A4 {name}: {status} {answer['code']} {[z['feature_id'] for z in zones]}")

        # A5. The permit; the safety values and rally points the observer reads.
        audited = [e["id"] for e in _audit(gcs, AIRSPACE_OVERRIDE)]
        status, record = _upload(op, sysid, _body(h1, ack=False, airspace_permit=AIRSPACE_PERMIT))
        assert status == 200, record
        assert record["airspace"]["permit"]["number"] == AIRSPACE_PERMIT["number"], record["airspace"]
        assert [z["feature_id"] for z in record["airspace"]["zones"]] == [ZONE_ID], record["airspace"]
        [row] = _new_rows(gcs, AIRSPACE_OVERRIDE, audited)
        assert row["actor"] == OPERATOR_ACTOR and row["params"]["sysid"] == sysid, row
        assert row["params"]["permit"]["number"] == AIRSPACE_PERMIT["number"], row
        assert [z["feature_id"] for z in row["params"]["zones"]] == [ZONE_ID], row
        _check_held(name, obs, sysid, record)
        _check_safety(obs, sysid, name)
        rally = obs.rally_items(sysid)
        planned = [(round(p["at"]["lat_deg"] * 1e7), round(p["at"]["lon_deg"] * 1e7))
                   for p in h1_plan["safety"]["rally"]]
        assert [(item.x, item.y) for item in rally] == planned, rally
        print(f"A5 {name}: upload {record['id']} with permit, audit row {row['id']}, {len(rally)} rally points held")

        # A6. Above the altitude limit, then with its permit.
        before = _held(gcs, op, obs, sysid, names)
        status, answer = _upload(op, sysid, _body(h2, ack=False))
        assert (status, answer.get("code")) == (409, "altitude_above_limit"), (status, answer)
        assert answer["params"]["limit_m"] == LIMIT_M and answer["params"]["agl_m"] > LIMIT_M, answer["params"]
        assert _held(gcs, op, obs, sysid, names) == before, "a refused upload changed something"
        audited = [e["id"] for e in _audit(gcs, ALTITUDE_OVERRIDE)]
        status, record = _upload(op, sysid, _body(h2, ack=False, altitude_permit=ALTITUDE_PERMIT))
        assert status == 200, record
        [row] = _new_rows(gcs, ALTITUDE_OVERRIDE, audited)
        for kept in (record["altitude"], row["params"]):
            assert kept["sysid"] == sysid and kept["permit"]["number"] == ALTITUDE_PERMIT["number"], kept
            assert kept["max_agl_m"] > LIMIT_M and kept["limit_m"] == LIMIT_M, kept
        assert row["actor"] == OPERATOR_ACTOR, row
        _check_held(name, obs, sysid, record)
        print(f"A6 {name}: {answer['code']} at {answer['params']['agl_m']:.0f} m, then upload {record['id']} "
              f"with permit, audit row {row['id']}")

        # A7. A foreign change blocks the mission mode.
        planned_rtl = obs.param(sysid, rtl)
        foreign = FOREIGN_RTL_M * 100 if rtl == "RTL_ALT" else FOREIGN_RTL_M
        _hold_mode(gcs, obs, sysid, name)
        mark = time.monotonic()
        _wait(obs, sysid, f"{rtl} {foreign} set by another tool",
              lambda: _set_foreign(stack.observer, sysid, rtl, foreign) or obs.param(sysid, rtl) == foreign)
        mission = MISSION_MODE[name]
        status, answer = _command(op, sysid, {"verb": "set_mode", "mode": mission})
        assert (status, answer.get("code")) == (409, "safety_unverified"), (status, answer)
        assert answer["params"]["cause"] == "differs" and answer["params"]["name"] == rtl, answer["params"]
        assert not obs.armed(sysid), "a refused mission entry armed the vehicle"
        modes = [m for t, m in obs.timeline(sysid).modes if t >= mark]
        assert mission not in modes and obs.mode(sysid) != mission, f"entered {mission}: {modes}"
        print(f"A7 {name}: {rtl} {planned_rtl} -> {foreign}, set_mode {mission} {status} {answer['code']}")

        # A8. The next upload writes it back.
        status, record = _upload(op, sysid, _body(h2, ack=False, altitude_permit=ALTITUDE_PERMIT))
        assert status == 200, record
        written = [p for p in record["safety"]["params"] if p["name"] == rtl]
        assert written and written[0]["wrote"] is True, record["safety"]["params"]
        _check_safety(obs, sysid, name)
        print(f"A8 {name}: upload {record['id']} wrote {rtl} back to {obs.param(sysid, rtl)}")
    finally:
        try:
            if connected:
                _push(gcs, sysid, {}, "off")
                if crt_act is not None:
                    _write_param(gcs, sysid, "BATT_FS_CRT_ACT", crt_act)
            obs.wait_until(lambda: _clear_rally(stack.observer, sysid) == mavlink.MAV_MISSION_ACCEPTED
                           and not obs.rally_items(sysid), MODE_S, f"sysid {sysid} has no rally points")
        finally:
            gcs.stop()

