"""An administrator sets up a new ArduCopter SITL vehicle with the setup wizard alone (G5-18).

simi-gcs runs as a real process over one TCP link to the stack's mavp2p. Once the vehicle is
trusted and its list is fetched, the wizard is previewed with battery and failsafe answers, and
every other visible question takes the vehicle's current answer or `unknown`, as an operator who
keeps what is there would. The administrator applies the previewed plan with its digest. The
independent observer, on its own mavp2p output, reads each answered parameter: it holds the
wizard's value, bit for bit as float32. The vehicle then arms through the command API and disarms,
which shows the wizard left it flyable. Last, the batch is reverted, and the observer sees the old
values again.

No step has a time budget of its own beyond the shared retry windows.
"""

from __future__ import annotations

import struct
import time

import pytest
from _honesty import accepted as _accepted
from _honesty import arm as _arm
from multi_vehicle_link import Gcs, _build_gcs, _tcp_endpoint, _until

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "ardupilot"]
ROUTE_S = 90.0
FETCH_S = 300.0
WRITE_S = 60.0
DISARM_S = 20.0
RETRY_S = 1.0
# Refusals while the armed state is not fresh yet, or while the automatic fetch runs.
NOT_YET = {"vehicle_armed", "param_list_busy", "param_write_busy", "params_not_loaded", "link_signing_pending"}
# The answers this scenario gives and the ArduCopter parameter each one sets.
ANSWERS = {
    "low_battery_action": ("return", "BATT_FS_LOW_ACT", 2.0),
    "battery_capacity": ("5200", "BATT_CAPACITY", 5200.0),
    "gcs_loss_action": ("return", "FS_GCS_ENABLE", 1.0),
    "fence_action": ("land", "FENCE_ACTION", 2.0),
}
MAX_ROUNDS = 8


@pytest.fixture
def gcs_exe():
    return _build_gcs()


def _vehicle(gcs: Gcs, sysid: int) -> dict | None:
    status, body = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}")
    return body["vehicle"] if status == 200 else None


def _ready(gcs: Gcs, sysid: int) -> bool:
    vehicle = _vehicle(gcs, sysid)
    return (vehicle is not None and vehicle["identity"]["state"] == "ok"
            and vehicle["profile"]["state"] == "resolved" and vehicle["armed"]["state"] == "fresh"
            and vehicle["home"] is not None)


def _shown_disarmed(gcs: Gcs, sysid: int) -> bool:
    armed = _vehicle(gcs, sysid)["armed"]
    return armed["state"] == "fresh" and armed["value"]["armed"] is False


def _list(gcs: Gcs, sysid: int) -> dict:
    deadline = time.monotonic() + FETCH_S
    while True:
        status, body = gcs.call("GET", f"/api/fleet/v1/vehicles/{sysid}/params")
        if status == 200 and body["fetch"]["state"] == "fetched" and body["list"] is not None:
            return body["list"]
        assert status != 200 or body["fetch"]["state"] != "failed", body
        assert time.monotonic() < deadline, f"no list within {FETCH_S:.0f} s: {body}"
        time.sleep(0.5)


def _retrying(gcs: Gcs, method: str, path: str, body: dict) -> dict:
    deadline = time.monotonic() + WRITE_S
    while True:
        status, answer = gcs.call(method, path, body)
        if status == 200:
            return answer
        assert answer["code"] in NOT_YET, (status, answer)
        assert time.monotonic() < deadline, f"{path} refused for {WRITE_S:.0f} s: {answer}"
        time.sleep(RETRY_S)


def _f32(value: float) -> bytes:
    return struct.pack("<f", value)


def _holds(obs, sysid: int, name: str, value: float) -> None:
    seen = obs.param(sysid, name)
    assert _f32(seen) == _f32(value), f"{name}: observer {seen}, expected {value}"


def _answer_everything(gcs: Gcs, sysid: int) -> tuple[dict, dict]:
    """The scenario's answers, every other visible question at its current answer or `unknown`,
    and every prefill pinned, so the apply re-plans exactly what the preview showed."""
    path = f"/api/fleet/v1/vehicles/{sysid}/setup-wizard/preview"
    answers = {"setup_mode": "review"} | {key: answer for key, (answer, _, _) in ANSWERS.items()}
    for _ in range(MAX_ROUNDS):
        preview = _retrying(gcs, "POST", path, {"answers": answers})
        assert preview["invalid_answers"] == [], preview
        if not preview["unanswered"]:
            for question in preview["questions"]:
                if isinstance(question.get("answer"), str):
                    answers.setdefault(question["key"], question["answer"])
            preview = _retrying(gcs, "POST", path, {"answers": answers})
            assert preview["complete"] is True, preview
            return answers, preview
        by_key = {q["key"]: q for q in preview["questions"]}
        for key in preview["unanswered"]:
            current = by_key[key].get("current_answer")
            answers[key] = current if isinstance(current, str) else "unknown"
    raise AssertionError(f"the wizard still has unanswered questions after {MAX_ROUNDS} rounds")


@pytest.mark.parametrize("name", STACKS)
def test_wizard_makes_the_vehicle_flyable(name, sitl, observer, gcs_exe, tmp_path):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.position(sysid)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", "/api/ops/v1/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        _until(lambda: _ready(gcs, sysid), ROUTE_S, f"sysid {sysid} trusted with armed state and home known")
        listed = _list(gcs, sysid)
        assert listed["metadata"]["support"] == "supported", "the wizard must be able to write here"
        before = {p["name"]: p["value"] for p in listed["params"]}

        answers, preview = _answer_everything(gcs, sysid)
        assert preview["editable"] is True, preview
        planned = {row["name"]: row for row in preview["plan"]["rows"]}
        for _, parameter, value in ANSWERS.values():
            if _f32(before[parameter]) != _f32(value):
                assert parameter in planned, (parameter, preview["plan"])
        assert planned, f"the answers change nothing on this vehicle: {preview['plan']}"

        applied = _retrying(gcs, "POST", f"/api/fleet/v1/vehicles/{sysid}/setup-wizard/apply",
                            {"answers": answers, "plan_digest": preview["plan"]["plan_digest"]})
        batch = applied["batch"]
        assert batch["state"] == "applied", applied
        for _, parameter, value in ANSWERS.values():
            _holds(obs, sysid, parameter, value)

        _arm(gcs, obs, sysid, ardupilot=True)
        _accepted(gcs, sysid, {"verb": "disarm"}, obs)
        obs.wait_until(lambda: not obs.armed(sysid), DISARM_S, f"sysid {sysid} disarmed")
        _until(lambda: _shown_disarmed(gcs, sysid), DISARM_S, "the server shows the vehicle disarmed")

        reverted = _retrying(gcs, "POST", f"/api/fleet/v1/vehicles/{sysid}/params/batch/{batch['id']}/revert", {})
        assert reverted["complete"] is True, reverted
        for parameter in planned:
            _holds(obs, sysid, parameter, before[parameter])
    finally:
        gcs.stop()
