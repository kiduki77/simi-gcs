"""Two flight controllers answering as one sysid are blocked, then released (spec A-15, A-26).

Ported from the old GCS's test_sysid_collision. simi-gcs runs as a real process with one TCP link
(L1) to the swarm stack's mavp2p, where ArduCopter SITLs 11, 12 and 13 arrive. An impostor SITL with
sysid 11, homed 200 m north of swarm-1, starts on the stack's network behind its own mavp2p bridge.
The bridge publishes P, the GCS's second link (L2), and Q, a second observer (O2), on 127.0.0.1. The
impostor pins its hostname and /etc/machine-id, so it reports one board id across restarts, and
that id is read on Q before L2 exists.

Once the GCS hears both boards it raises one identity_conflict alert, refuses every normal command
and the parameter fetch, drops sysid 11's telemetry, and still sends LAND to both boards. Each
board is heard alone on its own link, so both boards showing LAND confirms it by telemetry
(issue #130). Removing the impostor leaves the kept board restricted to L1 and the vehicle
takes commands again: fail closed must not become fail stuck. When the impostor comes back the
conflict returns as a new alert, and an admin trusting swarm-1's board sends a command to swarm-1
alone while the impostor still answers on L2.

Before the impostor's first AUTOPILOT_VERSION answer on L2 the GCS counts its telemetry as sysid
11's. No row here depends on that window.

Every wait this file adds ends at its named state, fails at once on a state its row forbids, and
fails as a hang past HANG_GUARD_S. The guard is no speed claim. Reused helpers keep their timeouts.
"""

from __future__ import annotations

import math
import queue
import secrets
import shutil
import subprocess
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any, TypeVar

import pytest
from _honesty import accepted, arm, command
from mission_safety_push import _push
from multi_vehicle_link import Gcs, _build_gcs, _free_port, _tcp_endpoint

from parity.observer.observer import OBSERVER_SYSID, Observer, mavlink
from parity.sitl.cli import Stack

STACK = "swarm"
SYSID = 11
OTHERS = [12, 13]
OPS = "/api/ops/v1"
FLEET = "/api/fleet/v1"
IMPOSTOR = "simi-sysid-collision-impostor"
BRIDGE = "simi-sysid-collision-bridge"
IMPOSTOR_HOSTNAME = "sysid-collision-impostor"
SWARM_1_LAT = 34.611195370122324
SWARM_1_LON = 127.2059363287375
NORTH_M = 200.0
IMPOSTOR_HOME = f"{SWARM_1_LAT + NORTH_M / 111_320.0:.12f},{SWARM_1_LON},10,0"
# Ten times identity ANSWER_WINDOW (30 s), the longest merged timer a wait here crosses. It turns a
# hang into a failure so the scenarios sorted after this one still run.
HANG_GUARD_S = 300.0
POLL_S = 0.5
NEAR_M = 50.0
FAR_M = 150.0
TRUST_KIND = "ops.identity.trust_board"

T = TypeVar("T")


def _step(started: float, name: str) -> None:
    print(f"sysid_collision {name} at {time.monotonic() - started:.1f} s", flush=True)


def _settle(what: str, read: Callable[[], T], done: Callable[[T], bool],
            forbid: Callable[[T], str | None] = lambda _: None) -> T:
    """Polls `read` until `done`. A state `forbid` names fails at once; a hang fails at the guard."""
    started = time.monotonic()
    while True:
        state = read()
        if done(state):
            return state
        why = forbid(state)
        if why is not None:
            pytest.fail(f"{what}: {why}: {state}", pytrace=False)
        if time.monotonic() - started > HANG_GUARD_S:
            pytest.fail(f"{what}: hang guard {HANG_GUARD_S:.0f} s passed, last state {state}", pytrace=False)
        time.sleep(POLL_S)


def _docker(*args: str, check: bool = True) -> str:
    proc = subprocess.run(["docker", *args], capture_output=True, encoding="utf-8", errors="replace", check=False)
    if check and proc.returncode != 0:
        pytest.fail(f"docker {' '.join(args)} exited {proc.returncode}: {proc.stderr.strip()}", pytrace=False)
    return proc.stdout.strip()


class Impostor:
    """A second ArduCopter SITL as sysid 11 and its own mavp2p bridge, on the swarm stack's network.
    Removal is by the two exact container names, never by image. A scenario waits for the
    impostor's GPS position before commanding it: ArduCopter ACKs a mode command that comes before
    its setup ends and then boots into its initial mode anyway."""

    def __init__(self, stack: Stack, machine_id: Path) -> None:
        swarm_1 = _docker("compose", "-p", stack.project, "ps", "-q", "swarm-1")
        bridge = _docker("compose", "-p", stack.project, "ps", "-q", "mavp2p")
        assert swarm_1 and bridge, f"swarm stack containers missing: swarm-1 {swarm_1!r}, mavp2p {bridge!r}"
        self.sitl_image = _docker("inspect", "--format", "{{.Config.Image}}", swarm_1)
        self.bridge_image = _docker("inspect", "--format", "{{.Config.Image}}", bridge)
        self.network = _docker("inspect", "--format",
                               "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}}{{end}}", swarm_1)
        self.machine_id = machine_id
        self.p = _free_port()
        self.q = _free_port()

    def start(self) -> None:
        self.remove()
        _docker("run", "-d", "--name", IMPOSTOR, "--network", self.network, "--hostname", IMPOSTOR_HOSTNAME,
                "--mount", f"type=bind,source={self.machine_id},target=/etc/machine-id,readonly",
                "-w", "/home/docker/ardupilot", "--entrypoint", "/home/docker/ardupilot/build/sitl/bin/arducopter",
                self.sitl_image,
                "-S", "-I0", "--home", IMPOSTOR_HOME, "-w", "--model", "+", "--speedup", "1",
                "--sysid", str(SYSID), "--defaults", "Tools/autotest/default_params/copter.parm")
        _docker("run", "-d", "--name", BRIDGE, "--network", self.network,
                "-p", f"127.0.0.1:{self.p}:{self.p}", "-p", f"127.0.0.1:{self.q}:{self.q}", self.bridge_image,
                f"tcpc:{IMPOSTOR}:5760", f"tcps:0.0.0.0:{self.p}", f"tcps:0.0.0.0:{self.q}")

    def remove(self) -> None:
        _docker("rm", "-f", IMPOSTOR, BRIDGE, check=False)

    def logs(self) -> str:
        def tail(name: str) -> str:
            proc = subprocess.run(["docker", "logs", "--tail", "40", name], stdout=subprocess.PIPE,
                                  stderr=subprocess.STDOUT, encoding="utf-8", errors="replace", check=False)
            return proc.stdout.strip()

        return "\n".join(f"--- {name}\n{tail(name)}" for name in (IMPOSTOR, BRIDGE))

    @property
    def observer_url(self) -> str:
        return f"tcp:127.0.0.1:{self.q}"

    @property
    def endpoint(self) -> dict:
        return _tcp_endpoint(f"tcp:127.0.0.1:{self.p}")


@pytest.fixture
def gcs_exe() -> Path:
    return _build_gcs()


@pytest.fixture
def impostor(sitl, tmp_path) -> Iterator[Impostor]:
    if shutil.which("docker") is None:
        pytest.fail("docker is not on PATH; the scenario starts the impostor SITL", pytrace=False)
    machine_id = tmp_path / "machine-id"
    machine_id.write_text(secrets.token_hex(16) + "\n", encoding="ascii")
    bench = Impostor(sitl(STACK), machine_id)
    bench.remove()
    try:
        yield bench
    finally:
        print(bench.logs())
        bench.remove()


def _board_text(version: Any) -> str | None:
    """The board as the GCS writes it in /links: `uid` when set, else `uid2`, else none."""
    if version.uid:
        return f"uid:{version.uid:016x}"
    uid2 = bytes(version.uid2)
    return f"uid2:{uid2.hex()}" if any(uid2) else None


def _reported_board(obs: Observer, sysid: int) -> str | None:
    """Asks the vehicle on `obs`'s own port for AUTOPILOT_VERSION, as the GCS's link task does."""
    compid = obs._vehicle(sysid).compid
    request = mavlink.MAVLink_command_long_message(
        sysid, compid, mavlink.MAV_CMD_REQUEST_MESSAGE, 0, mavlink.MAVLINK_MSG_ID_AUTOPILOT_VERSION,
        0, 0, 0, 0, 0, 0)
    with obs._subscription() as inbox:
        version = obs._request(inbox, request, lambda m: m.get_type() == "AUTOPILOT_VERSION"
                               and m.get_srcSystem() == sysid, f"AUTOPILOT_VERSION from sysid {sysid}")
    return _board_text(version)


def _links(gcs: Gcs) -> dict:
    return gcs.links()


def _entry(view: dict, sysid: int) -> dict | None:
    return next((v for v in view["vehicles"] if v["sysid"] == sysid), None)


def _identity(view: dict, sysid: int) -> dict:
    entry = _entry(view, sysid)
    return entry["identity"] if entry else {"state": "absent"}


def _link_vehicles(view: dict, link: int) -> list[int]:
    return next((l["vehicles"] for l in view["links"] if l["id"] == link), [])


def _vehicle(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"{OPS}/vehicles/{sysid}")
    assert status == 200, body
    return body["vehicle"]


def _position_at(vehicle: dict) -> int | None:
    position = vehicle["position"]
    return None if position["state"] == "unknown" else position["at"]["mono_ms"]


def _readiness(gcs: Gcs, sysid: int) -> str:
    status, body = gcs.call("GET", f"{OPS}/vehicles/{sysid}/readiness")
    assert status == 200, body
    return body["readiness"]["status"]


def _identity_alerts(gcs: Gcs, sysid: int) -> list[dict]:
    status, body = gcs.call("GET", f"{OPS}/alerts")
    assert status == 200, body
    return [a for a in body["alerts"] if a["kind"] == "identity_conflict" and a["sysid"] == sysid]


def _fetch_state(gcs: Gcs, sysid: int) -> tuple[int, Any]:
    status, body = gcs.call("GET", f"{FLEET}/vehicles/{sysid}/params")
    return status, body["fetch"]["state"] if status == 200 else body


def _shown(obs: Observer, sysid: int, mode: str, after: float, until: float) -> bool:
    """Whether `obs` showed `mode` at any moment from `after` to `until`."""
    modes = obs.timeline(sysid).modes
    before = [m for t, m in modes if t < after]
    return bool(before and before[-1] == mode) or any(m == mode for t, m in modes if after <= t <= until)


def _armed_shown(obs: Observer, sysid: int, after: float, until: float) -> bool:
    """Whether `obs` showed `sysid` armed at any moment from `after` to `until`."""
    changes = obs.timeline(sysid).armed
    before = [a for t, a in changes if t < after]
    return bool(before and before[-1]) or any(a for t, a in changes if after <= t <= until)


def _armed_directly(obs: Observer, sysid: int, armed: bool) -> None:
    """Sends ARM or DISARM straight to `sysid` on `obs`'s own port until the vehicle accepts it, then
    waits until `obs` shows it done. Each copy waits for its answer, so none arrives later. An
    impostor that arms this way would arm on any ARM that reaches it."""
    what = f"S9 the impostor {'armed' if armed else 'disarmed'} by O2"
    request = mavlink.MAVLink_command_long_message(
        sysid, obs._vehicle(sysid).compid, mavlink.MAV_CMD_COMPONENT_ARM_DISARM, 0, 1 if armed else 0,
        0, 0, 0, 0, 0, 0)

    def answer() -> int:
        with obs._subscription() as inbox:
            return obs._request(inbox, request, lambda m: m.get_type() == "COMMAND_ACK"
                                and m.get_srcSystem() == sysid and m.target_system == OBSERVER_SYSID
                                and m.command == mavlink.MAV_CMD_COMPONENT_ARM_DISARM, what).result

    _settle(what, answer, lambda result: result == mavlink.MAV_RESULT_ACCEPTED)
    _settle(what, lambda: obs.armed(sysid), lambda shown: shown == armed)


def _armed_next(obs: Observer, sysid: int) -> bool:
    """Whether `sysid` shows armed in its first HEARTBEAT on `obs` after this call. A board armed
    before the call shows it there, however soon a later DISARM follows."""
    def heartbeat(inbox: queue.Queue) -> Any:
        while not inbox.empty():
            msg = inbox.get_nowait()
            if (msg.get_type() == "HEARTBEAT" and msg.get_srcSystem() == sysid
                    and msg.autopilot == mavlink.MAV_AUTOPILOT_ARDUPILOTMEGA):
                return msg
        return None

    with obs._subscription() as inbox:
        msg = _settle(f"S9 next HEARTBEAT of {sysid} on {obs.url}", lambda: heartbeat(inbox), lambda m: m is not None)
    return bool(msg.base_mode & mavlink.MAV_MODE_FLAG_SAFETY_ARMED)


def _metres(a: tuple[float, float], b: tuple[float, float]) -> float:
    lat = math.radians((a[0] + b[0]) / 2)
    dy = (a[0] - b[0]) * 111_320.0
    dx = (a[1] - b[1]) * 111_320.0 * math.cos(lat)
    return math.hypot(dx, dy)


def _refused(status: int, body: Any, code: str) -> None:
    assert status == 409, (status, body)
    assert body["code"] == code, body


@pytest.mark.parametrize("name", [STACK])
def test_two_boards_on_one_sysid_are_blocked_then_released(name, sitl, observer, impostor, gcs_exe, tmp_path):
    started = time.monotonic()
    stack = sitl(name)
    o1 = observer(stack)
    for sysid in [SYSID, *OTHERS]:
        o1.wait_heartbeat(sysid)
    ground = o1.position(SYSID)
    assert not o1.armed(SYSID), "S1: swarm-1 must start disarmed"
    assert ground.relative_alt_m < 1.0, f"S1: swarm-1 must start on the ground: {ground}"

    gcs = Gcs(gcs_exe, tmp_path / "gcs")
    o2: Observer | None = None
    try:
        gcs.first_admin()
        status, link = gcs.call("POST", f"{OPS}/links", {"endpoint": _tcp_endpoint(stack.server)})
        assert status == 201, link
        l1 = link["id"]

        def s1_ready(view: dict) -> bool:
            entries = [_entry(view, s) for s in [SYSID, *OTHERS]]
            return (all(e and e["identity"]["state"] == "ok" and e["route"]["state"] == "alive" for e in entries)
                    and len(entries[0]["boards"]) == 1)

        def s1_forbid(view: dict) -> str | None:
            for sysid in [SYSID, *OTHERS]:
                entry = _entry(view, sysid)
                if entry and entry["identity"]["state"] != "ok":
                    return f"S1: sysid {sysid} identity is not ok before L2"
            entry = _entry(view, SYSID)
            if entry and entry["route"].get("signed"):
                return "S1: sysid 11's route is signed, so unsigned identity evidence would be ignored"
            if entry and len(entry["boards"]) > 1:
                return "S1: sysid 11 has two boards before L2"
            return None

        view = _settle("S1 vehicles 11, 12, 13 ok on L1", lambda: _links(gcs), s1_ready, s1_forbid)
        assert _entry(view, SYSID)["route"]["signed"] is False, view
        [b1] = _entry(view, SYSID)["boards"]
        _settle("S1 home of 11 known", lambda: _vehicle(gcs, SYSID), lambda v: v["home"] is not None)
        _settle("S1 no param fetch running for 11", lambda: _fetch_state(gcs, SYSID),
                lambda s: s[0] == 200 and s[1] != "fetching")
        if o1.mode(SYSID) != "LOITER":
            accepted(gcs, SYSID, {"verb": "set_mode", "mode": "LOITER"}, o1)
            _settle("S1 swarm-1 in LOITER", lambda: o1.mode(SYSID), lambda m: m == "LOITER")
        _push(gcs, SYSID, {}, "rtl")
        _step(started, "S1")

        impostor.start()
        o2 = Observer(impostor.observer_url)
        o2.position(SYSID)
        b2 = _reported_board(o2, SYSID)
        assert b2, f"S1b: the impostor reports no board id (swarm-1 is {b1})"
        assert b2 != b1, f"S1b: the impostor reports swarm-1's board {b1}; the two boards must differ"
        _step(started, "S1b")

        status, link = gcs.call("POST", f"{OPS}/links", {"endpoint": impostor.endpoint})
        assert status == 201, link
        l2 = link["id"]

        def s2_ready(view: dict) -> bool:
            identity, entry = _identity(view, SYSID), _entry(view, SYSID)
            others = [_entry(view, s) for s in OTHERS]
            return (identity["state"] == "conflict" and identity["links"] == sorted([l1, l2])
                    and set(entry["boards"]) == {b1, b2}
                    and all(o and o["identity"]["state"] == "ok" and o["route"].get("link") == l1 for o in others))

        def s2_forbid(view: dict) -> str | None:
            identity, entry = _identity(view, SYSID), _entry(view, SYSID)
            if identity["state"] == "restricted":
                return "S2: sysid 11 restricted before any conflict was resolved"
            if identity["state"] == "conflict" and not set(entry["boards"]) <= {b1, b2}:
                return f"S2: conflict names boards other than {b1} and {b2}"
            for sysid in OTHERS:
                other = _entry(view, sysid)
                if other and other["identity"]["state"] != "ok":
                    return f"S2: sysid {sysid} lost its identity"
                if other and other["route"]["state"] == "alive" and other["route"]["link"] != l1:
                    return f"S2: sysid {sysid} moved off L1"
            return None

        _settle("S2 conflict on sysid 11", lambda: _links(gcs), s2_ready, s2_forbid)
        _settle("S2 vehicle 11 shows the conflict", lambda: _vehicle(gcs, SYSID),
                lambda v: v["identity"]["state"] == "conflict",
                lambda v: "S2: vehicle 11 restricted" if v["identity"]["state"] == "restricted" else None)
        [alert] = _settle("S2 one identity_conflict alert for 11", lambda: _identity_alerts(gcs, SYSID),
                          lambda alerts: len(alerts) == 1 and alerts[0]["detail_code"] == "two_boards",
                          lambda alerts: "S2: more than one identity alert" if len(alerts) > 1 else
                          "S2: wrong detail_code" if alerts and alerts[0]["detail_code"] != "two_boards" else None)
        first_alert = alert["id"]
        _step(started, "S2")

        frozen_at = _position_at(_vehicle(gcs, SYSID))
        assert frozen_at is not None, "S3: vehicle 11 had a position before the conflict"
        readiness = _readiness(gcs, SYSID)
        assert readiness != "ready", f"S3: readiness {readiness} during the conflict"

        guided_sent = time.monotonic()
        status, body = command(gcs, SYSID, {"verb": "set_mode", "mode": "GUIDED"})
        _refused(status, body, "identity_unverified")
        _step(started, "S4")

        status, body = gcs.call("POST", f"{FLEET}/vehicles/{SYSID}/params/fetch")
        _refused(status, body, "identity_unverified")
        fetch = _fetch_state(gcs, SYSID)
        assert fetch[0] == 200 and fetch[1] != "fetching", f"S5: a refused fetch started: {fetch}"
        _step(started, "S5")

        status, body = command(gcs, SYSID, {"verb": "land"})
        assert (status, body.get("confirmed_by")) == (200, "telemetry"), f"S6: LAND in a conflict: {status} {body}"
        _settle("S6 swarm-1 in LAND", lambda: o1.mode(SYSID), lambda m: m == "LAND")
        _settle("S6 impostor in LAND", lambda: o2.mode(SYSID), lambda m: m == "LAND")
        _step(started, "S6")

        vehicle = _vehicle(gcs, SYSID)
        assert _position_at(vehicle) == frozen_at, f"S3: telemetry merged during the conflict: {vehicle['position']}"
        readiness = _readiness(gcs, SYSID)
        assert readiness != "ready", f"S3: readiness {readiness} during the conflict"
        assert [a["id"] for a in _identity_alerts(gcs, SYSID)] == [first_alert], "S3: the alert changed"
        _step(started, "S3")

        s7_start = time.monotonic()
        assert not _shown(o1, SYSID, "GUIDED", guided_sent, s7_start), "S4: swarm-1 went GUIDED after a refusal"
        assert not _shown(o2, SYSID, "GUIDED", guided_sent, s7_start), "S4: the impostor went GUIDED after a refusal"
        o2.close()
        o2 = None
        impostor.remove()

        def kept_on_l1(view: dict) -> bool:
            identity = _identity(view, SYSID)
            return identity == {"state": "restricted", "kept": b1, "routable": [l1]}

        def kept_forbid(view: dict) -> str | None:
            identity = _identity(view, SYSID)
            if identity["state"] == "ok":
                return "sysid 11 went back to ok, forgetting the conflict"
            if identity["state"] == "restricted" and identity["kept"] != b1:
                return f"sysid 11 kept {identity['kept']}, not swarm-1's {b1}"
            if identity["state"] == "restricted" and l2 in identity["routable"]:
                return "L2 is routable for sysid 11"
            return None

        _settle("S7 sysid 11 kept on L1", lambda: _links(gcs), kept_on_l1, kept_forbid)
        _settle("S7 identity alert for 11 cleared", lambda: _identity_alerts(gcs, SYSID), lambda alerts: not alerts)
        accepted(gcs, SYSID, {"verb": "set_mode", "mode": "GUIDED"}, o1)
        _settle("S7 swarm-1 in GUIDED", lambda: o1.mode(SYSID), lambda m: m == "GUIDED")
        _settle("S7 telemetry of 11 flows again", lambda: _position_at(_vehicle(gcs, SYSID)),
                lambda at: at is not None and at > frozen_at)
        _step(started, "S7")

        impostor.start()
        o2 = Observer(impostor.observer_url)
        o2.position(SYSID)

        def s8_ready(view: dict) -> bool:
            identity, entry = _identity(view, SYSID), _entry(view, SYSID)
            return identity["state"] == "conflict" and set(entry["boards"]) == {b1, b2}

        def s8_forbid(view: dict) -> str | None:
            identity, entry = _identity(view, SYSID), _entry(view, SYSID)
            if identity["state"] == "conflict" and not set(entry["boards"]) <= {b1, b2}:
                return f"S8: conflict names boards other than {b1} and {b2}"
            return kept_forbid(view)

        _settle("S8 conflict again", lambda: _links(gcs), s8_ready, s8_forbid)
        [alert] = _settle("S8 a new identity_conflict alert for 11", lambda: _identity_alerts(gcs, SYSID),
                          lambda alerts: len(alerts) == 1 and alerts[0]["id"] != first_alert,
                          lambda alerts: "S8: the old alert came back" if any(a["id"] == first_alert for a in alerts)
                          else "S8: more than one identity alert" if len(alerts) > 1 else None)
        _step(started, "S8")

        before_trust = _position_at(_vehicle(gcs, SYSID))
        assert before_trust is not None
        status, body = gcs.call("POST", f"{OPS}/vehicles/{SYSID}/identity/trust/{b1}")
        assert status == 204, (status, body)
        _settle("S9 sysid 11 kept on L1 by the admin, L2 still hears it", lambda: _links(gcs),
                lambda view: kept_on_l1(view) and SYSID in _link_vehicles(view, l2), kept_forbid)
        _settle("S9 identity alert for 11 cleared", lambda: _identity_alerts(gcs, SYSID), lambda alerts: not alerts)
        assert o1.mode(SYSID) == "GUIDED" and not o1.armed(SYSID), "S9: swarm-1 must be disarmed in GUIDED from S7"
        _armed_directly(o2, SYSID, True)
        _armed_directly(o2, SYSID, False)
        arm_sent = time.monotonic()
        arm(gcs, o1, SYSID, ardupilot=True)
        assert not _armed_next(o2, SYSID), "S9: the impostor armed with swarm-1"
        status, body = command(gcs, SYSID, {"verb": "disarm"})
        assert status == 200 or (status == 409 and body["code"] == "already_disarmed"), (status, body)
        _settle("S9 swarm-1 disarmed again", lambda: o1.armed(SYSID), lambda armed: not armed)
        _settle("S9 telemetry of 11 after the trust", lambda: _position_at(_vehicle(gcs, SYSID)),
                lambda at: at is not None and at > before_trust)
        shown = _vehicle(gcs, SYSID)["position"]["value"]
        gcs_at = (shown["lat_deg"], shown["lon_deg"])
        real, fake = o1.position(SYSID), o2.position(SYSID)
        assert _metres(gcs_at, (real.lat, real.lon)) < NEAR_M, f"S9: GCS shows {gcs_at}, swarm-1 is at {real}"
        assert _metres(gcs_at, (fake.lat, fake.lon)) > FAR_M, f"S9: GCS shows {gcs_at}, the impostor is at {fake}"
        _step(started, "S9")

        status, history = gcs.call("GET", f"{FLEET}/vehicles/{SYSID}/history?kind={TRUST_KIND}")
        assert status == 200, history
        newest = history["events"][0]
        assert newest["kind"] == TRUST_KIND, newest
        assert newest["actor"] == "user:admin", newest
        assert newest["result"] == "accepted", newest
        assert newest["params"]["sysid"] == str(SYSID), newest
        assert newest["params"]["board"] == b1, newest
        _step(started, "S10")

        assert not _armed_shown(o2, SYSID, arm_sent, time.monotonic()), "S9: the impostor armed"
    finally:
        gcs.stop()
        if o2 is not None:
            o2.close()
