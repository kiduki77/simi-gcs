"""Mission safety settings go to a real autopilot and hold there (G4-22).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. An operator pushes the
safety profile alone (`POST /api/ops/v1/vehicles/{sysid}/mission/safety`) with each link-loss
choice in turn. After each push the independent observer, on its own mavp2p output, reads what the
autopilot holds: the RTL altitude, the always-on RC failsafe rows, the link-loss rows of the
choice, the battery reserve, and the ten rally points. The same push again writes nothing.

On PX4 the stack streams a virtual RC (`parity/observer/virtual_rc.py`) for the whole session.
One scenario arms in MISSION mode and the vehicle flies its mission; another stops the virtual RC
mid-mission and the vehicle returns, which only the push makes it do.
"""

from __future__ import annotations

import os
import struct
import time

import pytest
from command_basics import _accepted, _command, _vehicle, gcs_exe  # noqa: F401
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
PX4 = [n for n in STACKS if n == "px4"]
ROUTE_S = 90.0
PUSH_S = 300.0
RETRY_S = 1.0
ARM_S = 180.0
MODE_S = 30.0
CLIMB_S = 90.0
LANDED_S = 300.0
# Loss detection COM_RC_LOSS_T 2 s + hold COM_FAIL_ACT_T 5 s + 5 s for the 1 Hz observer and CI load.
RC_LOSS_RTL_WITHIN_S = 12.0
UPLOADER_SYSID = 251
REQUEST_S = 2.0
# Refusals while the vehicle is still being read after it connected.
NOT_YET = {"params_not_loaded", "param_list_busy", "firmware_version_unknown", "safety_busy",
           "safety_read_failed", "safety_rally_unreadable", "mission_busy", "link_signing_pending",
           "maintenance_blocked"}
TIMEOUT_S = 10
RTL_ALT_M = 45.0
MIN_PERCENT = 10
CHOICES = ("rtl", "land", "continue", "off")


def _choice(action: str) -> dict:
    return {"action": action} if action in ("off", "keep_vehicle") else {"action": action, "gcs_timeout_s": TIMEOUT_S}


def _rally(home_lat: float, home_lon: float) -> list[dict]:
    return [{"at": {"lat_deg": home_lat + 0.0005 * (i + 1), "lon_deg": home_lon + 0.0003 * i}, "alt_m": 30.0 + i}
            for i in range(10)]


def _clear_rally(url: str, sysid: int) -> int | None:
    """The autopilot's MISSION_ACK result for clearing its rally points, or None when none came."""
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        conn.mav.mission_clear_all_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, mavlink.MAV_MISSION_TYPE_RALLY)
        deadline = time.monotonic() + REQUEST_S
        while time.monotonic() < deadline:
            msg = conn.recv_match(type="MISSION_ACK", blocking=True, timeout=0.5)
            if (msg is not None and msg.get_srcSystem() == sysid and msg.target_system == UPLOADER_SYSID
                    and msg.mission_type == mavlink.MAV_MISSION_TYPE_RALLY):
                return msg.type
        return None
    finally:
        conn.close()


def _push(gcs: Gcs, sysid: int, profile: dict, action: str) -> dict:
    body = {"profile": profile, "link_loss": _choice(action)}
    if action in ("off", "keep_vehicle"):
        body["confirm_link_loss"] = action
    deadline = time.monotonic() + PUSH_S
    while True:
        status, answer = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/mission/safety", body)
        if status == 200:
            return answer
        assert answer["code"] in NOT_YET, (action, status, answer)
        assert time.monotonic() < deadline, f"push {action} refused for {PUSH_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def _refused(gcs: Gcs, sysid: int, profile: dict, action: str) -> dict:
    """The push's refusal once the vehicle is read, retrying while it is not yet."""
    body = {"profile": profile, "link_loss": _choice(action)}
    deadline = time.monotonic() + PUSH_S
    while True:
        status, answer = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/mission/safety", body)
        assert status != 200, (action, answer)
        if answer["code"] not in NOT_YET:
            return answer
        assert time.monotonic() < deadline, f"push {action} not judged for {PUSH_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def _write_param(gcs: Gcs, sysid: int, name: str, value: float) -> None:
    """One G5-16 write (PUT /api/fleet/v1/vehicles/{sysid}/params) against the fetched list."""
    deadline = time.monotonic() + PUSH_S
    while True:
        status, body = gcs.call("GET", f"/api/fleet/v1/vehicles/{sysid}/params")
        if status == 200 and body["fetch"]["state"] == "fetched" and body["list"] is not None:
            status, answer = gcs.call("PUT", f"/api/fleet/v1/vehicles/{sysid}/params",
                                      {"name": name, "value": value, "list_revision": body["list"]["revision"]})
            if status == 200:
                assert _f32(answer["value"]) == _f32(value), answer
                return
        assert time.monotonic() < deadline, f"{name} = {value} not written for {PUSH_S:.0f} s: {status} {body}"
        time.sleep(RETRY_S)


def _f32(value: float) -> bytes:
    return struct.pack("<f", value)


def _has(obs, sysid: int, name: str) -> bool:
    try:
        obs.param(sysid, name)
    except AssertionError:
        return False
    return True


def _check_ardupilot(obs, sysid: int, action: str, before_options: int) -> None:
    if _has(obs, sysid, "RTL_ALT_M"):
        assert _f32(obs.param(sysid, "RTL_ALT_M")) == _f32(RTL_ALT_M)
    else:
        assert obs.param(sysid, "RTL_ALT") == round(RTL_ALT_M * 100)
    assert obs.param(sysid, "FS_THR_ENABLE") == 1
    options = int(obs.param(sysid, "FS_OPTIONS"))
    assert options & 0b001 == 0, f"{action}: FS_OPTIONS bit0 {options:#b}"
    assert options & 0b100 == 0b100, f"{action}: FS_OPTIONS bit2 {options:#b}"
    enable = {"rtl": 1, "land": 5, "continue": 1, "off": 0}[action]
    assert obs.param(sysid, "FS_GCS_ENABLE") == enable, action
    if action == "off":
        assert options & 0b10010 == before_options & 0b10010, f"off leaves the GCS bits: {options:#b}"
    else:
        assert _f32(obs.param(sysid, "FS_GCS_TIMEOUT")) == _f32(TIMEOUT_S)
        assert options & 0b10000 == 0, f"{action}: FS_OPTIONS bit4 {options:#b}"
        assert bool(options & 0b10) == (action == "continue"), f"{action}: FS_OPTIONS bit1 {options:#b}"
    capacity = obs.param(sysid, "BATT_CAPACITY")
    assert _f32(obs.param(sysid, "BATT_LOW_MAH")) == _f32(round(MIN_PERCENT / 100 * capacity))
    assert obs.param(sysid, "BATT_FS_LOW_ACT") == 2


def _check_px4(obs, sysid: int, action: str, before_except: int) -> None:
    assert _f32(obs.param(sysid, "RTL_RETURN_ALT")) == _f32(RTL_ALT_M)
    assert obs.param(sysid, "NAV_RCL_ACT") == 2
    rcl = int(obs.param(sysid, "COM_RCL_EXCEPT"))
    assert rcl & 0b11111 == 0b00110, f"{action}: COM_RCL_EXCEPT {rcl:#b}"
    act = {"rtl": 2, "land": 3, "continue": 2, "off": 0}[action]
    assert obs.param(sysid, "NAV_DLL_ACT") == act, action
    dll = int(obs.param(sysid, "COM_DLL_EXCEPT"))
    if action == "off":
        assert dll & 0b111 == before_except & 0b111, f"off leaves the GCS bits: {dll:#b}"
    else:
        assert obs.param(sysid, "COM_DL_LOSS_T") == TIMEOUT_S
        assert dll & 0b111 == (0b001 if action == "continue" else 0), f"{action}: COM_DLL_EXCEPT {dll:#b}"
    assert _f32(obs.param(sysid, "BAT_CRIT_THR")) == _f32(MIN_PERCENT / 100)
    assert obs.param(sysid, "COM_LOW_BAT_ACT") == 5


def _connect(gcs: Gcs, stack) -> None:
    gcs.first_admin()
    status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
    assert status == 201, link
    sysid = stack.sysids[0]
    _until(lambda: _vehicle(gcs, sysid) is not None and _vehicle(gcs, sysid)["identity"]["state"] == "ok",
           ROUTE_S, f"sysid {sysid} trusted")


@pytest.mark.parametrize("name", STACKS)
def test_safety_push_matches_observer(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    profile = {
        "rtl_alt_m": RTL_ALT_M,
        "rally": _rally(home.lat, home.lon),
        "battery": {"min_percent": MIN_PERCENT, "action": "rtl"},
    }
    ardupilot = name == "ardupilot"
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        _connect(gcs, stack)
        if ardupilot:
            # A26 (Q27): the stack's BATT_FS_CRT_ACT 0 replaces the low action with nothing once
            # critical voltage fires first, so a battery reserve is refused until G5-16 sets 1.
            refused = _refused(gcs, sysid, profile, CHOICES[0])
            assert refused["code"] == "safety_param_unsupported", refused
            assert refused["params"]["param"] == "BATT_FS_CRT_ACT", refused
            assert refused["params"]["value"] == 0, refused
            _write_param(gcs, sysid, "BATT_FS_CRT_ACT", 1)
            assert obs.param(sysid, "BATT_FS_CRT_ACT") == 1
        for action in CHOICES:
            before = int(obs.param(sysid, "FS_OPTIONS" if ardupilot else "COM_DLL_EXCEPT"))
            applied = _push(gcs, sysid, profile, action)
            assert applied["link_loss"]["choice"] == _choice(action), applied["link_loss"]
            if ardupilot:
                _check_ardupilot(obs, sysid, action, before)
            else:
                _check_px4(obs, sysid, action, before)
            rally = obs.rally_items(sysid)
            assert len(rally) == 10, rally
            assert [item.x for item in rally] == [round(p["at"]["lat_deg"] * 1e7) for p in profile["rally"]]

        # P2: the same push again writes nothing and still reads everything back.
        again = _push(gcs, sysid, profile, CHOICES[-1])
        assert not any(param["wrote"] for param in again["params"]), again["params"]
        assert again["rally"]["wrote"] is False, again["rally"]
        assert again["firmware_version"], again
    finally:
        gcs.stop()
        # Later scenarios on this stack must not inherit the rally points: PX4 RTL_TYPE 1 lands at the closest one.
        obs.wait_until(lambda: _clear_rally(stack.observer, sysid) == mavlink.MAV_MISSION_ACCEPTED
                       and not obs.rally_items(sysid), MODE_S, f"sysid {sysid} has no rally points")


@pytest.mark.parametrize("name", PX4)
def test_harness_streams_virtual_rc(name, sitl, observer, virtual_rc):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    rc = virtual_rc(stack)
    assert rc.streaming
    sent = rc.sent
    time.sleep(1.0)
    assert rc.sent - sent >= 8, f"about 10 Hz: {rc.sent - sent} frames in 1 s"
    assert obs.param(sysid, "COM_RC_IN_MODE") == 2
    assert _f32(obs.param(sysid, "COM_RC_LOSS_T")) == _f32(2.0)


def _px4_float(value: int) -> float:
    return struct.unpack("<f", struct.pack("<i", value))[0]


def _set_px4_int(url: str, sysid: int, name: str, value: int) -> None:
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            conn.mav.param_set_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, name.encode(), _px4_float(value),
                                    mavlink.MAV_PARAM_TYPE_INT32)
            answered = time.monotonic() + REQUEST_S
            while time.monotonic() < answered:
                msg = conn.recv_match(type="PARAM_VALUE", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == sysid and msg.param_id == name
                        and _f32(msg.param_value) == _f32(_px4_float(value))):
                    return
        pytest.fail(f"sysid {sysid}: {name} not set to {value}", pytrace=False)
    finally:
        conn.close()


def _px4_mission(home_lat: float, home_lon: float, far_m: float) -> list:
    """Take off, fly `far_m` north and back over two waypoints, land. No RTL item."""
    rel = mavlink.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT
    lat, lon = int(home_lat * 1e7), int(home_lon * 1e7)
    north = int((home_lat + far_m / 111_320.0) * 1e7)
    return [
        (rel, mavlink.MAV_CMD_NAV_TAKEOFF, lat, lon, 20.0),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, north, lon, 20.0),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, lat, lon, 20.0),
        (rel, mavlink.MAV_CMD_NAV_LAND, lat, lon, 0.0),
    ]


def _upload(url: str, sysid: int, items: list) -> None:
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        sent_count = 0.0
        deadline = time.monotonic() + 60.0
        while time.monotonic() < deadline:
            if time.monotonic() - sent_count > REQUEST_S:
                conn.mav.mission_count_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, len(items),
                                            mavlink.MAV_MISSION_TYPE_MISSION)
                sent_count = time.monotonic()
            msg = conn.recv_match(type=["MISSION_REQUEST_INT", "MISSION_REQUEST", "MISSION_ACK"],
                                  blocking=True, timeout=0.5)
            if msg is None or msg.get_srcSystem() != sysid or msg.target_system != UPLOADER_SYSID:
                continue
            if msg.get_type() == "MISSION_ACK":
                assert msg.type == mavlink.MAV_MISSION_ACCEPTED, f"sysid {sysid} refused the mission: {msg}"
                return
            frame, command, x, y, z = items[msg.seq]
            conn.mav.mission_item_int_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, msg.seq, frame, command,
                                           0, 1, 0, 0, 0, 0, x, y, z, mavlink.MAV_MISSION_TYPE_MISSION)
            sent_count = time.monotonic()
        pytest.fail(f"sysid {sysid}: mission upload did not finish", pytrace=False)
    finally:
        conn.close()


def _arm_retrying(gcs: Gcs, obs, sysid: int) -> None:
    deadline = time.monotonic() + ARM_S
    while True:
        status, answer = _command(gcs, sysid, {"verb": "arm"})
        if status == 200:
            obs.wait_until(lambda: obs.armed(sysid), MODE_S, f"sysid {sysid} armed after a 200")
            return
        assert answer["code"] in {"vehicle_rejected", "ack_timeout", "observation_unknown", "observation_stale"}, answer
        assert not obs.armed(sysid), f"the server answered {answer['code']} but the vehicle armed"
        assert time.monotonic() < deadline, f"sysid {sysid} not armed within {ARM_S:.0f} s: {answer}"
        time.sleep(2.0)


def _land_and_disarm(gcs: Gcs, obs, sysid: int) -> None:
    if obs.armed(sysid):
        _command(gcs, sysid, {"verb": "land"})
    obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")


@pytest.mark.parametrize("name", PX4)
def test_px4_arm_in_mission_flies_mission(name, sitl, observer, virtual_rc, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    assert rc.streaming, "the vehicle arms with RC present"
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    _upload(stack.observer, sysid, _px4_mission(home.lat, home.lon, 150.0))
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        _connect(gcs, stack)
        _push(gcs, sysid, {}, "rtl")
        _accepted(gcs, sysid, {"verb": "set_mode", "mode": "MISSION"})
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        _arm_retrying(gcs, obs, sysid)
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > 5.0, CLIMB_S,
                       f"sysid {sysid} took off into its mission")
        assert "MISSION" in obs.mode(sysid), obs.mode(sysid)
        _accepted(gcs, sysid, {"verb": "rtl"})
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned and disarmed")
    finally:
        _land_and_disarm(gcs, obs, sysid)
        gcs.stop()


@pytest.mark.parametrize("name", PX4)
def test_px4_rc_loss_mid_mission_returns(name, sitl, observer, virtual_rc, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    rc = virtual_rc(stack)
    sysid = stack.sysids[0]
    home = obs.position(sysid)
    # PX4's default already acts on RC loss in a mission; set bit0 so only the push can clear it.
    _set_px4_int(stack.observer, sysid, "COM_RCL_EXCEPT", 0b00001)
    # 1.5 km out at the default cruise speed: the mission cannot end within the pause.
    _upload(stack.observer, sysid, _px4_mission(home.lat, home.lon, 1500.0))
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        _connect(gcs, stack)
        _push(gcs, sysid, {}, "rtl")
        assert int(obs.param(sysid, "COM_RCL_EXCEPT")) & 0b1 == 0, "the push cleared the mission exception"
        _accepted(gcs, sysid, {"verb": "set_mode", "mode": "MISSION"})
        _arm_retrying(gcs, obs, sysid)
        obs.wait_until(lambda: obs.position(sysid).relative_alt_m > 10.0, CLIMB_S,
                       f"sysid {sysid} climbing in its mission")
        assert "MISSION" in obs.mode(sysid), f"in the mission when the RC goes: {obs.mode(sysid)}"
        rc.pause()
        try:
            obs.wait_until(lambda: "RTL" in obs.mode(sysid), RC_LOSS_RTL_WITHIN_S,
                           f"sysid {sysid} returns on RC loss")
        finally:
            rc.resume()
        obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} returned and disarmed")
    finally:
        rc.resume()
        _land_and_disarm(gcs, obs, sysid)
        gcs.stop()
