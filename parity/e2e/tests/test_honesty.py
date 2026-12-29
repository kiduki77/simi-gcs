"""The honesty check and the shared arming loop over synthetic observer timelines.

Times are seconds on an injected clock; the command is sent at 0 unless a test says otherwise. A
fake observer shows only what happened up to the clock's now, and a fake GCS answers from a script
and moves the clock by the time each answer takes.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scenarios"))

import _honesty  # noqa: E402
from _honesty import accepted, arm, dishonest  # noqa: E402

from parity.observer.observer import Timeline, mavlink  # noqa: E402

ARDUPILOT = mavlink.MAV_AUTOPILOT_ARDUPILOTMEGA
PX4 = mavlink.MAV_AUTOPILOT_PX4
LOST = (504, {"code": "ack_timeout"})


def _timeline(autopilot: int = ARDUPILOT, modes=((-30.0, "LOITER"),), armed=((-30.0, False),)) -> Timeline:
    return Timeline(autopilot, tuple(modes), tuple(armed))


def _verdict(body: dict, timeline: Timeline, answered: float = 4.5, answer=LOST, sent: float = 0.0) -> str | None:
    status, payload = answer
    return dishonest(body, status, payload, timeline, sent, answered)


GUIDED = {"verb": "set_mode", "mode": "GUIDED"}


def test_honesty_fails_a_504_for_a_state_the_vehicle_showed_in_time():
    verdict = _verdict(GUIDED, _timeline(modes=[(-30.0, "LOITER"), (1.0, "GUIDED")]))
    assert verdict is not None
    assert "set_mode answered 504 ack_timeout" in verdict and "mode GUIDED" in verdict
    assert "3.5 s before the answer" in verdict


def test_honesty_fails_a_refusal_the_observer_contradicts():
    verdict = _verdict({"verb": "arm"}, _timeline(armed=[(-30.0, False), (0.6, True)]), answered=1.5,
                       answer=(409, {"code": "vehicle_rejected"}))
    assert verdict is not None and "arm answered 409 vehicle_rejected" in verdict


def test_honesty_bound_is_half_a_second_before_the_answer_or_the_window_end():
    def shown_at(t: float, answered: float) -> str | None:
        return _verdict(GUIDED, _timeline(modes=[(-30.0, "LOITER"), (t, "GUIDED")]), answered=answered)

    assert shown_at(4.0, answered=4.5) is not None, "shown after the last copy, 0.5 s before the answer"
    assert shown_at(4.01, answered=4.5) is None
    assert shown_at(2.5, answered=3.0) is not None
    assert shown_at(2.6, answered=3.0) is None, "shown less than 0.5 s before an early answer"
    assert shown_at(3.9, answered=9.0) is not None, "a slow answer: the window bounds it"
    assert shown_at(4.2, answered=9.0) is None, "shown after the server's window"


def test_honesty_accepts_a_state_held_before_the_send():
    assert _verdict(GUIDED, _timeline(modes=[(-30.0, "GUIDED")])) is None
    assert _verdict(GUIDED, _timeline(modes=[(-30.0, "GUIDED"), (0.5, "LOITER"), (1.0, "GUIDED")])) is None
    rtl = _timeline(modes=[(-30.0, "SMART_RTL"), (1.0, "RTL")])
    assert _verdict({"verb": "rtl"}, rtl) is None
    assert _verdict({"verb": "arm"}, _timeline(armed=[(-30.0, True)])) is None


def test_honesty_accepts_a_state_shown_and_left_before_the_answer():
    flicker = _timeline(armed=[(-30.0, False), (0.5, True), (2.0, False)])
    assert _verdict({"verb": "arm"}, flicker) is None
    failsafe = _timeline(modes=[(-30.0, "LOITER"), (0.5, "GUIDED"), (1.5, "RTL")])
    assert _verdict(GUIDED, failsafe) is None


def test_honesty_accepts_a_200_whatever_the_observer_saw():
    shown = _timeline(modes=[(-30.0, "LOITER"), (1.0, "GUIDED")])
    assert _verdict(GUIDED, shown, answer=(200, {"confirmed_by": "telemetry"})) is None


def test_honesty_accepts_a_mission_item_answer():
    """#136 R25. A resume answered mission_restarted or mission_item_unconfirmed judged the item the
    vehicle flies, not its mode: AUTO shown in time does not make the answer dishonest."""
    auto = _timeline(modes=[(-30.0, "BRAKE"), (1.0, "AUTO")])
    answers = [
        (504, {"code": "mission_restarted", "params": {"expected_item": 5, "item": 1}}),
        (504, {"code": "mission_item_unconfirmed", "params": {"expected_item": 5}}),
        (504, {"code": "mission_item_unconfirmed", "params": {"expected_item": None}}),
    ]
    for body in ({"verb": "continue"}, {"verb": "set_mode", "mode": "AUTO"}):
        for answer in answers:
            assert _verdict(body, auto, answer=answer) is None, (body, answer)
        assert _verdict(body, auto) is not None, f"{body}: a lost ACK AUTO contradicts is still dishonest"


def test_honesty_requested_state_per_verb():
    proven = [
        (ARDUPILOT, {"verb": "arm"}, {"armed": [(-30.0, False), (1.0, True)]}, {"armed": [(-30.0, False)]}),
        (PX4, {"verb": "disarm"}, {"armed": [(-30.0, True), (1.0, False)]}, {"armed": [(-30.0, True)]}),
        (ARDUPILOT, {"verb": "set_mode", "mode": "LOITER"}, {"modes": [(-30.0, "GUIDED"), (1.0, "LOITER")]},
         {"modes": [(-30.0, "GUIDED"), (1.0, "BRAKE")]}),
        (PX4, {"verb": "set_mode", "mode": "POSCTL"}, {"modes": [(-30.0, "LOITER"), (1.0, "POSCTL")]},
         {"modes": [(-30.0, "LOITER"), (1.0, "ALTCTL")]}),
        (ARDUPILOT, {"verb": "pause"}, {"modes": [(-30.0, "AUTO"), (1.0, "BRAKE")]},
         {"modes": [(-30.0, "AUTO"), (1.0, "LOITER")]}),
        (PX4, {"verb": "pause"}, {"modes": [(-30.0, "MISSION"), (1.0, "LOITER")]},
         {"modes": [(-30.0, "MISSION"), (1.0, "RTL")]}),
        (ARDUPILOT, {"verb": "continue"}, {"modes": [(-30.0, "BRAKE"), (1.0, "AUTO")]},
         {"modes": [(-30.0, "BRAKE"), (1.0, "GUIDED")]}),
        (PX4, {"verb": "continue"}, {"modes": [(-30.0, "LOITER"), (1.0, "MISSION")]},
         {"modes": [(-30.0, "LOITER"), (1.0, "POSCTL")]}),
        (ARDUPILOT, {"verb": "rtl"}, {"modes": [(-30.0, "GUIDED"), (1.0, "RTL")]},
         {"modes": [(-30.0, "GUIDED"), (1.0, "LAND")]}),
        (ARDUPILOT, {"verb": "rtl"}, {"modes": [(-30.0, "GUIDED"), (1.0, "SMART_RTL")]},
         {"modes": [(-30.0, "GUIDED"), (1.0, "BRAKE")]}),
        (ARDUPILOT, {"verb": "rtl"}, {"modes": [(-30.0, "AUTO"), (1.0, "AUTO_RTL")]},
         {"modes": [(-30.0, "AUTO"), (1.0, "LOITER")]}),
        (PX4, {"verb": "rtl"}, {"modes": [(-30.0, "LOITER"), (1.0, "RTL")]},
         {"modes": [(-30.0, "LOITER"), (1.0, "SMART_RTL")]}),
        (ARDUPILOT, {"verb": "land"}, {"modes": [(-30.0, "RTL"), (1.0, "LAND")]},
         {"modes": [(-30.0, "RTL"), (1.0, "BRAKE")]}),
        (PX4, {"verb": "land"}, {"modes": [(-30.0, "RTL"), (1.0, "LAND")]},
         {"modes": [(-30.0, "RTL"), (1.0, "LOITER")]}),
        (PX4, {"verb": "takeoff", "alt_m": 15.0}, {"modes": [(-30.0, "LOITER"), (0.8, "TAKEOFF")]},
         {"modes": [(-30.0, "LOITER"), (0.8, "POSCTL")]}),
        (PX4, {"verb": "takeoff", "alt_m": 1.8}, {"modes": [(-30.0, "LOITER"), (0.8, "TAKEOFF"), (2.2, "LOITER")]},
         {"modes": [(-30.0, "LOITER"), (0.8, "TAKEOFF"), (2.0, "LAND")]}),
        (PX4, {"verb": "takeoff", "alt_m": 15.0}, {"modes": [(-30.0, "POSCTL"), (0.8, "TAKEOFF")]},
         {"modes": [(-30.0, "TAKEOFF")]}),
        (PX4, {"verb": "takeoff", "alt_m": 15.0}, {"modes": [(-30.0, "LOITER"), (0.8, "TAKEOFF"), (1.2, "LOITER")]},
         {"modes": [(-30.0, "LOITER"), (0.8, "TAKEOFF"), (1.0, "LAND"), (1.2, "LOITER")]}),
    ]
    for autopilot, body, shown, other in proven:
        assert _verdict(body, _timeline(autopilot, **shown)) is not None, (autopilot, body, shown)
        assert _verdict(body, _timeline(autopilot, **other)) is None, (autopilot, body, other)

    climbing = _timeline(ARDUPILOT, modes=[(-30.0, "GUIDED")], armed=[(-30.0, False), (-5.0, True)])
    assert _verdict({"verb": "takeoff", "alt_m": 15.0}, climbing) is None, "ArduCopter takeoff has no proof"
    assert _verdict({"verb": "takeoff", "alt_m": 15.0}, _timeline(ARDUPILOT, modes=[(-30.0, "GUIDED"), (1.0, "THROW")])) is None
    assert _verdict({"verb": "mission_start"}, _timeline(ARDUPILOT, modes=[(-30.0, "GUIDED"), (0.6, "AUTO")])) is None
    assert _verdict({"verb": "mission_start"}, _timeline(PX4, modes=[(-30.0, "LOITER"), (0.6, "MISSION")])) is None
    everything = _timeline(ARDUPILOT, modes=[(-30.0, "LOITER"), (1.0, "GUIDED")], armed=[(-30.0, False), (1.0, True)])
    for verb in _honesty._UNPROVEN:
        assert _verdict({"verb": verb}, everything) is None, verb
    with pytest.raises(ValueError, match="no telemetry rule"):
        _verdict({"verb": "self_destruct"}, everything)


class Clock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class FakeObserver:
    def __init__(self, clock: Clock, modes: list, armed: list) -> None:
        self.clock, self.modes, self.armed_changes = clock, modes, armed

    def _seen(self, changes: list) -> tuple:
        return tuple((t, v) for t, v in changes if t <= self.clock.now)

    def timeline(self, sysid: int) -> Timeline:
        return Timeline(ARDUPILOT, self._seen(self.modes), self._seen(self.armed_changes))

    def mode(self, sysid: int) -> str:
        return self._seen(self.modes)[-1][1]

    def armed(self, sysid: int) -> bool:
        return self._seen(self.armed_changes)[-1][1]

    def wait_until(self, predicate, timeout_s: float, what: str) -> None:
        deadline = self.clock.now + timeout_s
        while not predicate():
            assert self.clock.now < deadline, what
            self.clock.sleep(0.2)


class FakeGcs:
    """Answers each command from `script`: (the body it expects, seconds the answer takes, status, answer)."""

    def __init__(self, clock: Clock, script: list) -> None:
        self.clock, self.script, self.sent = clock, list(script), []

    def call(self, method: str, path: str, body: object | None = None) -> tuple[int, object]:
        assert (method, path) == ("POST", "/api/ops/v1/vehicles/1/commands")
        expected, takes, status, answer = self.script.pop(0)
        self.sent.append(body)
        assert body == expected, (body, expected)
        self.clock.sleep(takes)
        return status, answer


ARM = {"verb": "arm"}
TELEMETRY = {"confirmed_by": "telemetry"}


def _arm(clock: Clock, obs: FakeObserver, gcs: FakeGcs) -> None:
    arm(gcs, obs, 1, ardupilot=True, clock=clock, sleep=clock.sleep)


def test_arm_returns_when_the_vehicle_armed_late():
    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "GUIDED")], armed=[(-30.0, False), (6.0, True)])
    gcs = FakeGcs(clock, [(ARM, 4.5, *LOST)])
    _arm(clock, obs, gcs)
    assert gcs.sent == [ARM], "no second arm once the vehicle shows armed"


def test_honesty_arm_fails_a_504_the_vehicle_armed_in_time():
    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "GUIDED")], armed=[(-30.0, False), (1.0, True)])
    gcs = FakeGcs(clock, [(ARM, 4.5, *LOST)])
    with pytest.raises(AssertionError, match="arm answered 504 ack_timeout"):
        _arm(clock, obs, gcs)


def test_arm_sends_no_mode_the_vehicle_already_shows():
    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "GUIDED")], armed=[(-30.0, False), (0.3, True)])
    gcs = FakeGcs(clock, [(ARM, 3.01, 200, TELEMETRY)])
    _arm(clock, obs, gcs)
    assert gcs.sent == [ARM]

    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "LOITER"), (0.5, "GUIDED")], armed=[(-30.0, False), (7.4, True)])
    gcs = FakeGcs(clock, [
        (GUIDED, 3.01, 200, TELEMETRY),
        (ARM, 0.1, 409, {"code": "vehicle_rejected"}),
        (ARM, 3.01, 200, TELEMETRY),
    ])
    _arm(clock, obs, gcs)
    assert gcs.sent == [GUIDED, ARM, ARM], "the retry after a refusal asks for no GUIDED the vehicle shows"


def test_honesty_accepted_names_a_dishonest_answer():
    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "LOITER"), (1.0, "GUIDED")], armed=[(-30.0, False)])
    gcs = FakeGcs(clock, [(GUIDED, 4.5, *LOST)])
    with pytest.raises(AssertionError, match="but the observer saw mode GUIDED"):
        accepted(gcs, 1, GUIDED, obs, clock=clock)

    clock = Clock()
    obs = FakeObserver(clock, modes=[(-30.0, "LOITER")], armed=[(-30.0, False)])
    gcs = FakeGcs(clock, [(GUIDED, 4.5, *LOST)])
    with pytest.raises(AssertionError) as honest:
        accepted(gcs, 1, GUIDED, obs, clock=clock)
    assert "observer saw" not in str(honest.value), "an honest 504 still fails, as not accepted"
