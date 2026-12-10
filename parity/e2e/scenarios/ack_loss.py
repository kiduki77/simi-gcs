"""Every COMMAND_ACK toward the GCS is lost, and the GCS still confirms what the vehicle did (spec A-19).

simi-gcs runs as a real process whose only link goes through `_ack_drop`, a 127.0.0.1 proxy in
front of the stack's mavp2p. The vehicle must become ready through it. ACKs pass until the vehicle
has armed once with them and disarmed, so its pre-arm checks are known to pass; then the proxy drops
every COMMAND_ACK toward the GCS.

From then on each command whose outcome telemetry shows (mode changes, arm, disarm, PX4 takeoff)
must answer 200 `confirmed_by: telemetry`, and the independent observer must show the same state.
ArduCopter takeoff has no telemetry proof, so its lost ACK is an honest 504 `ack_timeout`; the
observer then sees the vehicle climb, because only the ACK was lost. A non-200 the observer
contradicts fails the run (`_honesty`). An arm the observer never saw happen is retried at most
three times, since a transient refusal is invisible without ACKs. A non-emergency command waits
3.5 s after the last answer on its MAVLink key, past the link's quarantine, and `request_in_flight`
anywhere fails the run. After each command the server's snapshot of the vehicle is still fresh and
its identity `ok`.
"""

from __future__ import annotations

import os
import time

import pytest
from _ack_drop import AckDrop
from _honesty import ARM_S, MODE_S, REFUSALS, RETRY_S, dishonest, requested_state
from command_basics import _command, _ready, _shown_disarmed, _vehicle, gcs_exe  # noqa: F401
from multi_vehicle_link import Gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

os.environ.setdefault("MAVLINK20", "1")

from pymavlink import mavutil  # noqa: E402

mavlink = mavutil.mavlink

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
TAKEOFF_M = 15.0
ROUTE_S = 60.0
CLIMB_S = 60.0
LANDED_S = 240.0
AUDIT_S = 5.0
KEY_SPACING_S = 3.5
DROPPED_ARM_ATTEMPTS = 3
AUDIT = "/api/platform/v1/audit?kind=ops.vehicle.command&limit=20"
MAV_CMD = {
    "arm": mavlink.MAV_CMD_COMPONENT_ARM_DISARM,
    "disarm": mavlink.MAV_CMD_COMPONENT_ARM_DISARM,
    "takeoff": mavlink.MAV_CMD_NAV_TAKEOFF,
    "land": mavlink.MAV_CMD_NAV_LAND,
    "rtl": mavlink.MAV_CMD_NAV_RETURN_TO_LAUNCH,
    "set_mode": mavlink.MAV_CMD_DO_SET_MODE,
}
EMERGENCY = {mavlink.MAV_CMD_NAV_RETURN_TO_LAUNCH, mavlink.MAV_CMD_NAV_LAND, mavlink.MAV_CMD_DO_SET_MODE,
             mavlink.MAV_CMD_DO_CHANGE_SPEED}


class Operator:
    """Sends commands the way the scenario requires and checks what each answer left behind."""

    def __init__(self, gcs: Gcs, obs, sysid: int) -> None:
        self.gcs, self.obs, self.sysid = gcs, obs, sysid
        self.answered: dict[int, float] = {}
        self.sent: set[int] = set()

    def send(self, body: dict) -> tuple[int, dict, float]:
        key = MAV_CMD[body["verb"]]
        if key not in EMERGENCY and key in self.answered:
            time.sleep(max(0.0, self.answered[key] + KEY_SPACING_S - time.monotonic()))
        sent = time.monotonic()
        status, answer = _command(self.gcs, self.sysid, body)
        answered = time.monotonic()
        self.answered[key] = answered
        self.sent.add(key)
        assert answer.get("code") != "request_in_flight", (body, answer)
        verdict = dishonest(body, status, answer, self.obs.timeline(self.sysid), sent, answered)
        assert verdict is None, verdict
        vehicle = _vehicle(self.gcs, self.sysid)
        assert vehicle is not None, f"the server lost sysid {self.sysid} after {body}"
        assert vehicle["identity"]["state"] == "ok", (body, vehicle["identity"])
        for field in ("armed", "mode"):
            assert vehicle[field]["state"] == "fresh", (body, field, vehicle[field])
        return status, answer, sent

    def shows(self, body: dict, sent: float) -> None:
        requested = requested_state(body, self.obs.timeline(self.sysid).autopilot)
        self.obs.wait_until(
            lambda: requested.since(self.obs.timeline(self.sysid), sent, time.monotonic()) is not None,
            MODE_S, f"sysid {self.sysid} shows {requested} after {body['verb']}")

    def accepted(self, body: dict) -> None:
        status, answer, sent = self.send(body)
        assert status == 200, (body, status, answer)
        self.shows(body, sent)

    def confirmed(self, body: dict) -> None:
        status, answer, sent = self.send(body)
        assert (status, answer.get("confirmed_by")) == (200, "telemetry"), (body, status, answer)
        self.shows(body, sent)

    def arm_with_acks(self) -> None:
        deadline = time.monotonic() + ARM_S
        while True:
            status, answer, sent = self.send({"verb": "arm"})
            if status == 200:
                self.shows({"verb": "arm"}, sent)
                return
            assert answer["code"] in REFUSALS, answer
            assert time.monotonic() < deadline, f"sysid {self.sysid} not armed within {ARM_S:.0f} s: {answer}"
            time.sleep(RETRY_S)

    def arm_without_acks(self) -> int:
        """Arms with every ACK lost and returns the audit id the confirmed arm's row comes after."""
        for _ in range(DROPPED_ARM_ATTEMPTS):
            mark = _newest_audit_id(self.gcs)
            status, answer, sent = self.send({"verb": "arm"})
            if status == 200:
                assert answer["confirmed_by"] == "telemetry", answer
                self.shows({"verb": "arm"}, sent)
                return mark
            assert answer["code"] == "ack_timeout", answer
            assert not self.obs.armed(self.sysid), f"the vehicle armed only after its arm's {answer['code']}"
        pytest.fail(f"sysid {self.sysid} not armed in {DROPPED_ARM_ATTEMPTS} attempts without ACKs", pytrace=False)


def _newest_audit_id(gcs: Gcs) -> int:
    status, page = gcs.call("GET", AUDIT)
    assert status == 200, page
    return max((event["id"] for event in page["events"]), default=0)


def _audited_outcome(gcs: Gcs, after_id: int, verb: str) -> dict:
    deadline = time.monotonic() + AUDIT_S
    while True:
        status, page = gcs.call("GET", AUDIT)
        assert status == 200, page
        rows = [e for e in page["events"] if e["id"] > after_id and e["params"].get("body", {}).get("verb") == verb]
        if rows and rows[-1]["result"] != "result_unknown":
            return rows[-1]["params"].get("outcome")
        assert time.monotonic() < deadline, f"no closed audit row for {verb} after id {after_id}: {page}"
        time.sleep(0.2)


@pytest.mark.parametrize("name", STACKS)
def test_lost_acks_are_confirmed_by_telemetry(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    ardupilot = name == "ardupilot"
    obs.position(sysid)
    server = _tcp_endpoint(stack.server)

    with AckDrop((server["host"], server["port"])) as proxy:
        gcs = Gcs(gcs_exe, tmp_path)
        try:
            gcs.first_admin()
            status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": proxy.endpoint})
            assert status == 201, link
            _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted with home known through the proxy")
            operator = Operator(gcs, obs, sysid)

            if ardupilot and obs.mode(sysid) != "GUIDED":
                operator.accepted({"verb": "set_mode", "mode": "GUIDED"})
            operator.arm_with_acks()
            arm_acks = proxy.forwarded()[(mavlink.MAV_CMD_COMPONENT_ARM_DISARM, mavlink.MAV_RESULT_ACCEPTED)]
            assert arm_acks >= 1, f"the proxy forwarded no ACK of the arm: {proxy.forwarded()}"
            operator.accepted({"verb": "disarm"})

            proxy.drop(True)
            operator.sent.clear()
            if ardupilot:
                operator.confirmed({"verb": "set_mode", "mode": "LOITER"})
                operator.confirmed({"verb": "set_mode", "mode": "GUIDED"})
            mark = operator.arm_without_acks()
            outcome = _audited_outcome(gcs, mark, "arm")
            assert outcome == {"confirmed_by": "telemetry", "ack": "ack_timeout"}, outcome
            operator.confirmed({"verb": "disarm"})
            operator.arm_without_acks()

            takeoff = {"verb": "takeoff", "alt_m": TAKEOFF_M}
            if ardupilot:
                status, answer, _ = operator.send(takeoff)
                assert (status, answer.get("code")) == (504, "ack_timeout"), answer
            else:
                operator.confirmed(takeoff)
            obs.wait_until(lambda: obs.position(sysid).relative_alt_m > TAKEOFF_M * 0.6, CLIMB_S,
                           f"sysid {sysid} climbing toward {TAKEOFF_M:.0f} m")

            operator.confirmed({"verb": "rtl"})
            operator.confirmed({"verb": "land"})
            obs.wait_until(lambda: not obs.armed(sysid), LANDED_S, f"sysid {sysid} landed and disarmed")
            _until(lambda: _shown_disarmed(gcs, sysid), MODE_S, "the server shows the vehicle disarmed")

            dropped = proxy.dropped()
            missing = [c for c in operator.sent if dropped[(c, mavlink.MAV_RESULT_ACCEPTED)] < 1]
            assert not missing, f"no ACCEPTED ACK dropped for MAV_CMD {missing}: {dropped}"
        finally:
            gcs.stop()
