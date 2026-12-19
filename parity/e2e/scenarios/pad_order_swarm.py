"""Three vehicles fly their missions in a pad order: lower layers wait on the way up, higher ones on
the way down (spec FLT-11, A-22, G2-18).

The swarm stack's SITLs 11, 12 and 13 each get a mission straight from pymavlink: take off to
their layer (50 m, 35 m, 20 m), fly over home and land. simi-gcs runs as a real process and holds
the order with a 15 m vertical minimum. The independent observer checks the order the vehicles kept:

- a lower vehicle is braked near its layer and leaves BRAKE only once every higher one is 15 m
  above that layer;
- while 13 is braked, a mission_start to it is refused as pad_order_held naming the vehicle it waits
  for, and nothing reaches it;
- the top vehicle is braked over home at its mission end and lands only after 13, the lowest, is
  at its own end.

Before the order starts, each vehicle gets its safety settings pushed (G4-22), since a mission
starts only on a vehicle whose settings Simi verified.

All three land and disarm.
"""

from __future__ import annotations

import os
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass

import pytest
from command_basics import _accepted, _arm, _command, _shown_disarmed, _vehicle, gcs_exe  # noqa: F401
from mission_safety_push import _push
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n == "swarm"]
LAYERS = {11: 50.0, 12: 35.0, 13: 20.0}
VERTICAL_MINIMUM_M = 15.0
ROUTE_S = 60.0
ORDER_S = 180.0
LANDED_S = 300.0
UPLOADER_SYSID = 251
REQUEST_S = 2.0
DISARM_DELAY_S = 10
SAMPLE_S = 0.2


def _mission(home_lat: float, home_lon: float, layer_m: float) -> list:
    lat, lon = int(home_lat * 1e7), int(home_lon * 1e7)
    rel = mavlink.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT
    return [
        (mavlink.MAV_FRAME_GLOBAL_INT, mavlink.MAV_CMD_NAV_WAYPOINT, lat, lon, 0.0),
        (rel, mavlink.MAV_CMD_NAV_TAKEOFF, lat, lon, layer_m),
        (rel, mavlink.MAV_CMD_NAV_WAYPOINT, lat, lon, layer_m),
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


@dataclass(frozen=True)
class Change:
    at: float
    sysid: int
    mode: str
    alts: dict[int, float]
    probe: object


class Recorder:
    """Samples every vehicle's mode and altitude from the observer and keeps each mode change."""

    def __init__(self, obs, sysids, probe: Callable[[], object]) -> None:
        self.obs = obs
        self.probe = probe
        self.sysids = list(sysids)
        self.history: list[Change] = []
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="pad order recorder", daemon=True)

    def __enter__(self) -> Recorder:
        self._thread.start()
        return self

    def __exit__(self, *_: object) -> None:
        self._stop.set()
        self._thread.join(timeout=5)

    def _run(self) -> None:
        modes: dict[int, str] = {}
        while not self._stop.is_set():
            now = time.monotonic()
            alts = {s: self.obs.position(s).relative_alt_m for s in self.sysids}
            for sysid in self.sysids:
                mode = self.obs.mode(sysid)
                if modes.get(sysid) != mode:
                    modes[sysid] = mode
                    with self._lock:
                        self.history.append(Change(now, sysid, mode, alts, self.probe()))
            time.sleep(SAMPLE_S)

    def brakes(self, sysid: int) -> list[tuple[Change, Change | None]]:
        """Each stretch in BRAKE: the change into it and the change out of it, if any."""
        with self._lock:
            mine = [c for c in self.history if c.sysid == sysid]
        spans = []
        for i, change in enumerate(mine):
            if change.mode == "BRAKE":
                spans.append((change, mine[i + 1] if i + 1 < len(mine) else None))
        return spans

    def released_above(self, sysid: int, alt_m: float) -> Change | None:
        """The change out of the first BRAKE `sysid` entered above `alt_m`."""
        return next((out for into, out in self.brakes(sysid) if into.alts[sysid] > alt_m and out), None)


def _set_param(url: str, sysid: int, name: str, value: float) -> None:
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            conn.mav.param_set_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, name.encode(), float(value),
                                    mavlink.MAV_PARAM_TYPE_INT16)
            answered = time.monotonic() + REQUEST_S
            while time.monotonic() < answered:
                msg = conn.recv_match(type="PARAM_VALUE", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == sysid and msg.param_id == name
                        and msg.param_value == value):
                    return
        pytest.fail(f"sysid {sysid}: {name} not set to {value}", pytrace=False)
    finally:
        conn.close()


def _pad_order(gcs: Gcs, sysid: int) -> dict | None:
    return _vehicle(gcs, sysid)["pending"]["pad_order"]


@pytest.mark.parametrize("name", STACKS)
def test_pad_order_keeps_layers_apart(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    assert tuple(sorted(LAYERS)) == stack.sysids

    def alt(sysid: int) -> float:
        return obs.position(sysid).relative_alt_m

    def braked(sysid: int) -> bool:
        return obs.mode(sysid) == "BRAKE"

    for sysid, layer in LAYERS.items():
        home = obs.position(sysid)
        _upload(stack.observer, sysid, _mission(home.lat, home.lon, layer))
        # Armed on the ground, ArduCopter disarms itself after DISARM_DELAY seconds.
        _set_param(stack.observer, sysid, "DISARM_DELAY", 0)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        for sysid in LAYERS:
            _until(lambda sysid=sysid: _vehicle(gcs, sysid) is not None, ROUTE_S, f"sysid {sysid} seen")
        # A mission starts only on a vehicle whose safety settings Simi pushed and verified (G4-22).
        for sysid in LAYERS:
            _push(gcs, sysid, {}, "rtl")

        # A mode change is the operator flying the vehicle and would release it from the order.
        for sysid in LAYERS:
            _accepted(gcs, sysid, {"verb": "set_mode", "mode": "GUIDED"})
        status, answer = gcs.call("POST", "/api/ops/v1/pad-orders", {
            "vehicles": [{"sysid": s, "layer_m": layer} for s, layer in LAYERS.items()],
            "vertical_minimum_m": VERTICAL_MINIMUM_M,
        })
        assert status == 201, answer
        order = answer["id"]
        for sysid in LAYERS:
            _until(lambda sysid=sysid: _pad_order(gcs, sysid) is not None, 5.0, f"sysid {sysid} in the order")

        # Arm and mission_start keep a vehicle in the order. A vehicle still on the ground is in no
        # one's way, so all three are armed before any starts; each may take minutes to arm.
        for sysid in LAYERS:
            _arm(gcs, obs, sysid, ardupilot=False)
            _until(lambda sysid=sysid: not _shown_disarmed(gcs, sysid), 5.0, f"sysid {sysid} shown armed")
        with Recorder(obs, LAYERS, lambda: (obs.armed(13), _vehicle(gcs, 13)["mission"])) as recorder:
            for sysid in LAYERS:
                _accepted(gcs, sysid, {"verb": "mission_start"})
            for sysid in LAYERS:
                assert _pad_order(gcs, sysid) is not None, f"sysid {sysid} left the order"

            # On the way up: 13 waits for 12 and 11 to pass 35 m, 12 for 11 to pass 50 m.
            obs.wait_until(lambda: braked(13), ORDER_S, "sysid 13 braked below its layer")
            waiting = _pad_order(gcs, 13)
            assert waiting["hold"] == "held" and waiting["waiting_for"]["sysid"] in (11, 12), waiting
            status, refused = _command(gcs, 13, {"verb": "mission_start"})
            assert (status, refused["code"]) == (409, "pad_order_held"), refused
            assert refused["params"]["waiting_for"] in (11, 12), refused
            assert braked(13), "a refused mission_start reached the vehicle"

            # On the way down: 11 waits over home for 13 to reach its mission end.
            top = LAYERS[11] - 5.0
            obs.wait_until(lambda: recorder.released_above(11, top) is not None, ORDER_S,
                           "sysid 11 braked at its mission end and released")
            armed_13, mission_13 = recorder.released_above(11, top).probe
            assert not armed_13 or (mission_13["state"] == "fresh" and mission_13["value"]["seq"] >= 2),                 f"sysid 11 landed before 13 reached its mission end: {mission_13}"

        for low in (12, 13):
            clear = LAYERS[low] + VERTICAL_MINIMUM_M
            braking = recorder.brakes(low)
            assert braking, f"sysid {low} was never braked on the way up: {recorder.history}"
            entered, left = braking[0]
            assert entered.alts[low] > LAYERS[low] - 3.0 - 1.0, entered
            assert left is not None, f"sysid {low} never left BRAKE"
            for high in (s for s, layer in LAYERS.items() if layer > LAYERS[low]):
                assert left.alts[high] >= clear - 0.5, f"sysid {low} released with {high} below {clear:.0f} m: {left}"

        for sysid in LAYERS:
            obs.wait_until(lambda sysid=sysid: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
        _until(lambda: all(_pad_order(gcs, s) is None for s in LAYERS), 10.0, "the order finished")
        for sysid in LAYERS:
            _set_param(stack.observer, sysid, "DISARM_DELAY", DISARM_DELAY_S)
        status, _ = gcs.call("DELETE", f"/api/ops/v1/pad-orders/{order}")
        assert status in (204, 404)
    finally:
        gcs.stop()
