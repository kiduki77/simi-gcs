"""Whether a command's non-200 answer is honest, judged by the independent observer, and the arming
loop scenarios share.

When a COMMAND_ACK is lost the server confirms a mode change, arm, disarm or PX4 takeoff by the
vehicle's telemetry (spec A-19, window 4.5 s from the send). So a non-200 for such a verb hid a
command the vehicle carried out when the observer saw the vehicle change into the requested state
after the send, at least 0.5 s before the answer or the window's end, and still hold it at the
answer. Every other verb, ArduCopter takeoff and mission_start included, has no telemetry proof, and
its 504 is honest. So is a resume's `mission_restarted` or `mission_item_unconfirmed` (#136): it
judges the item the vehicle flies after it took the command, not its mode.

This module starts no process and reads no stack, so the runner meta tests drive it with fakes.
"""

from __future__ import annotations

import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import Protocol

from parity.observer.observer import Timeline, mavlink, shown_since

WINDOW_S = 4.5
MARGIN_S = 0.5
ARM_S = 180.0
MODE_S = 20.0
RETRY_S = 2.0
REFUSALS = {"vehicle_rejected", "ack_timeout", "observation_unknown", "observation_stale", "home_unknown"}
ITEM_VERDICTS = frozenset({"mission_restarted", "mission_item_unconfirmed"})
_UNPROVEN = frozenset({
    "mission_start", "set_current", "change_speed", "goto", "land_here", "change_altitude", "set_yaw",
    "hold_yaw", "capture", "gimbal", "point_gimbal_at", "point_gimbal_clear", "stop_tracking",
    "motor_test", "motor_stop",
})


class Gcs(Protocol):
    def call(self, method: str, path: str, body: object | None = None) -> tuple[int, object]: ...


class Observer(Protocol):
    def mode(self, sysid: int) -> str: ...
    def armed(self, sysid: int) -> bool: ...
    def timeline(self, sysid: int) -> Timeline: ...
    def wait_until(self, predicate: Callable[[], bool], timeout_s: float, what: str) -> None: ...


@dataclass(frozen=True)
class ModeState:
    """One of `modes`. A mode in `kept` carries the state on once one of `modes` showed."""

    modes: frozenset[str]
    kept: frozenset[str] = frozenset()

    def since(self, timeline: Timeline, after: float, at: float) -> float | None:
        return shown_since(timeline.modes, self.modes, after, at, self.kept)

    def __str__(self) -> str:
        return "mode " + "/".join(sorted(self.modes))


@dataclass(frozen=True)
class ArmedState:
    armed: bool

    def since(self, timeline: Timeline, after: float, at: float) -> float | None:
        return shown_since(timeline.armed, (self.armed,), after, at)

    def __str__(self) -> str:
        return "armed" if self.armed else "disarmed"


def requested_state(body: dict, autopilot: int) -> ModeState | ArmedState | None:
    """What the observer shows once the vehicle carried out `body`; None for a verb the server never
    confirms by telemetry."""
    px4 = autopilot == mavlink.MAV_AUTOPILOT_PX4
    verb = body["verb"]
    match verb:
        case "arm" | "disarm":
            return ArmedState(verb == "arm")
        case "set_mode":
            return ModeState(frozenset({body["mode"]}))
        case "pause":
            return ModeState(frozenset({"LOITER" if px4 else "BRAKE"}))
        case "continue":
            return ModeState(frozenset({"MISSION" if px4 else "AUTO"}))
        case "rtl":
            return ModeState(frozenset({"RTL"} if px4 else {"RTL", "SMART_RTL", "AUTO_RTL"}))
        case "land":
            return ModeState(frozenset({"LAND"}))
        case "takeoff":
            return ModeState(frozenset({"TAKEOFF"}), frozenset({"LOITER"})) if px4 else None
        case _ if verb in _UNPROVEN:
            return None
    raise ValueError(f"no telemetry rule decided for verb {verb!r}")


def dishonest(body: dict, status: int, answer: dict, timeline: Timeline, sent: float,
              answered: float) -> str | None:
    """Why the answer hid a command the vehicle carried out, or None when it is honest."""
    if status == 200 or answer.get("code") in ITEM_VERDICTS:
        return None
    requested = requested_state(body, timeline.autopilot)
    if requested is None:
        return None
    shown = requested.since(timeline, sent, answered)
    if shown is None or shown > min(answered, sent + WINDOW_S) - MARGIN_S:
        return None
    return (f"{body['verb']} answered {status} {answer.get('code')}, but the observer saw {requested} "
            f"{answered - shown:.1f} s before the answer ({shown - sent:.1f} s after the send), still at the answer")


def command(gcs: Gcs, sysid: int, body: dict) -> tuple[int, dict]:
    return gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/commands", body)


def _checked(gcs: Gcs, obs: Observer | None, sysid: int, body: dict,
             clock: Callable[[], float]) -> tuple[int, dict]:
    sent = clock()
    status, answer = command(gcs, sysid, body)
    if obs is not None:
        verdict = dishonest(body, status, answer, obs.timeline(sysid), sent, clock())
        assert verdict is None, verdict
    return status, answer


def accepted(gcs: Gcs, sysid: int, body: dict, obs: Observer | None = None, *,
             clock: Callable[[], float] = time.monotonic) -> dict:
    """The command's 200. With `obs`, a non-200 the observer contradicts fails as dishonest."""
    status, answer = _checked(gcs, obs, sysid, body, clock)
    assert status == 200, (body, status, answer)
    assert answer["confirmed_by"] in ("ack", "telemetry"), answer
    return answer


def arm(gcs: Gcs, obs: Observer, sysid: int, ardupilot: bool, *, clock: Callable[[], float] = time.monotonic,
        sleep: Callable[[float], None] = time.sleep) -> None:
    """Arms the vehicle, in GUIDED on ArduPilot, retrying while the autopilot refuses. A mode the
    observer already shows is never asked for again: under a lost ACK that is an honest 504. A
    vehicle that armed only after its arm's honest 504 is armed, and the loop ends."""
    deadline = clock() + ARM_S
    while not obs.armed(sysid):
        if ardupilot and obs.mode(sysid) != "GUIDED":
            accepted(gcs, sysid, {"verb": "set_mode", "mode": "GUIDED"}, obs, clock=clock)
        status, answer = _checked(gcs, obs, sysid, {"verb": "arm"}, clock)
        if status == 200:
            obs.wait_until(lambda: obs.armed(sysid), MODE_S, f"sysid {sysid} armed after a 200")
            return
        assert answer["code"] in REFUSALS, answer
        assert clock() < deadline, f"sysid {sysid} not armed within {ARM_S:.0f} s: {answer}"
        sleep(RETRY_S)
