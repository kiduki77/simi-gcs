"""The release end check: install, first run, operation, backup and restore on another PC (G8-07).

One ordered test on a fresh Windows runner, with ArduCopter SITL built for Windows behind mavp2p
(stack `windows-ardupilot`). The real MSI installs the `SimiGCS` service. The first-run wizard runs
over HTTP alone and adds the stack's mavp2p as the one fixed link. Sysid 1 is registered by name,
flies a saved mission (takeoff, one waypoint, loiter unlimited) and, while it is armed, a backup, a
restore, the upgrader's check and the shell's quit check are all held back. After the vehicle
returns and disarms, a backup is exported with a password and the state it holds is recorded. The
service stops, the MSI uninstalls, the whole install folder goes and the MSI installs again: that
empty install stands in for another PC. The export is restored there from loopback with the install
token, and the restored GCS must equal the recorded state, with the same vehicle back on its link.

The independent observer, on mavp2p's own output, judges every vehicle state. No step has a clock
budget: a wait polls until the workflow step's timeout ends the job.

This test installs a service and deletes `C:\\Program Files\\Simi GCS`. `guard` runs before
anything else and refuses unless `SIMI_RELEASE_FULL=1` and the PC holds no install and no service.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol, TypeVar

import pytest

from parity.observer.observer import Observer, ObserverTimeout, mavlink
from parity.sitl.cli import HarnessError, Stack

STACK = "windows-ardupilot"
OPT_IN_ENV = "SIMI_RELEASE_FULL"
RELEASE_DIR_ENV = "SIMI_RELEASE_DIR"
INSTALL_DIR = Path(r"C:\Program Files\Simi GCS")
SERVICE = "SimiGCS"
BASE = "http://127.0.0.1:8000"
SYSID = 1
VEHICLE_NAME = "release-1"
ADMIN = "admin"
PASSWORD = "correct horse battery staple"
BACKUP_PASSWORD = "release backup passphrase"
WRONG_PASSWORD = "not the backup passphrase"
RETRY_S = 2.0
ALT_M = 20.0
LEG_M = 60.0
# Metres per degree of latitude.
M_PER_DEG = 111_320.0
NO_SUCH_SERVICE = 1060
# Refusals while the vehicle is still being read, or while the terrain tile is still on its way.
UPLOAD_NOT_YET = {"params_not_loaded", "param_list_busy", "firmware_version_unknown", "safety_busy",
                  "safety_read_failed", "safety_rally_unreadable", "mission_busy", "link_signing_pending",
                  "maintenance_blocked", "home_unknown", "terrain_unknown", "profile_unresolved"}
# Refusals while the autopilot is not ready yet, or an ACK was lost.
COMMAND_NOT_YET = {"vehicle_rejected", "ack_timeout", "observation_unknown", "observation_stale", "home_unknown"}
NAV_COMMANDS = {mavlink.MAV_CMD_NAV_WAYPOINT, mavlink.MAV_CMD_NAV_LOITER_UNLIM, mavlink.MAV_CMD_NAV_LOITER_TURNS,
                mavlink.MAV_CMD_NAV_LOITER_TIME, mavlink.MAV_CMD_NAV_RETURN_TO_LAUNCH, mavlink.MAV_CMD_NAV_LAND,
                mavlink.MAV_CMD_NAV_TAKEOFF}
MISSION_NAV = [mavlink.MAV_CMD_NAV_TAKEOFF, mavlink.MAV_CMD_NAV_WAYPOINT, mavlink.MAV_CMD_NAV_LOITER_UNLIM]
LINK = {"transport": "tcp_client", "host": "127.0.0.1", "port": 5760}

T = TypeVar("T")


@dataclass(frozen=True)
class ServiceState:
    """`sc queryex SimiGCS`."""

    state: str
    pid: int
    win32_exit: int


class Machine(Protocol):
    """The PC the release installs on."""

    install_dir: Path

    def service(self) -> ServiceState | None:
        """`None` when no `SimiGCS` service exists."""

    def msiexec(self, action: str, log_name: str) -> int:
        """`msiexec <action> <the release MSI> /qn`; its exit code."""

    def stop_service(self) -> int:
        """`sc stop SimiGCS`; its exit code."""

    def wipe(self) -> None:
        """Deletes the whole install folder."""


def guard(env: Mapping[str, str], machine: Machine) -> None:
    """Raises HarnessError, naming the reason, unless `env` has SIMI_RELEASE_FULL=1 and the PC has
    neither `machine.install_dir` nor the `SimiGCS` service. Touches nothing."""
    if env.get(OPT_IN_ENV) != "1":
        raise HarnessError(f"set {OPT_IN_ENV}=1 to run the release scenario: it installs the {SERVICE} service "
                           f"and deletes {machine.install_dir}, so it runs only on a throwaway Windows runner")
    if machine.install_dir.exists():
        raise HarnessError(f"{machine.install_dir} already exists; this PC holds an install and its data, "
                           "so the release scenario will not touch it")
    if (state := machine.service()) is not None:
        raise HarnessError(f"the {SERVICE} service already exists ({state.state}); this PC holds an install, "
                           "so the release scenario will not touch it")


class WindowsMachine:
    """This PC, as the release scenario drives it. Runs as an administrator."""

    def __init__(self, install_dir: Path = INSTALL_DIR) -> None:
        self.install_dir = install_dir

    def service(self) -> ServiceState | None:
        proc = subprocess.run(["sc.exe", "queryex", SERVICE], capture_output=True, encoding="utf-8",
                              errors="replace", check=False)
        if proc.returncode == NO_SUCH_SERVICE:
            return None
        assert proc.returncode == 0, proc.stdout + proc.stderr
        fields = {}
        for line in proc.stdout.splitlines():
            key, colon, value = line.partition(":")
            if colon:
                fields[key.strip()] = value.strip()
        return ServiceState(fields["STATE"].split()[1], int(fields["PID"]), int(fields["WIN32_EXIT_CODE"].split()[0]))

    def msiexec(self, action: str, log_name: str) -> int:
        release = Path(os.environ[RELEASE_DIR_ENV])
        [msi] = [p for p in release.iterdir() if p.suffix.lower() == ".msi"]
        log = Path(tempfile.gettempdir()) / f"simi-{log_name}.log"
        return subprocess.run(["msiexec", action, str(msi), "/qn", "/l*v", str(log)], check=False).returncode

    def stop_service(self) -> int:
        return subprocess.run(["sc.exe", "stop", SERVICE], capture_output=True, check=False).returncode

    def wipe(self) -> None:
        try:
            shutil.rmtree(self.install_dir)
        except PermissionError:
            subprocess.run(["takeown", "/f", str(self.install_dir), "/r", "/d", "y"], capture_output=True, check=True)
            subprocess.run(["icacls", str(self.install_dir), "/grant", "*S-1-5-32-544:F", "/t", "/c", "/q"],
                           capture_output=True, check=True)
            shutil.rmtree(self.install_dir)


class Api:
    """The installed service's HTTP API, with the session cookie of the last login."""

    def __init__(self) -> None:
        self.cookie: str | None = None

    def request(self, method: str, path: str, data: bytes | None = None,
                headers: Mapping[str, str] | None = None) -> tuple[int, bytes]:
        request = urllib.request.Request(f"{BASE}{path}", data=data, method=method, headers=dict(headers or {}))
        if self.cookie:
            request.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(request) as response:
                status, raw, answer_headers = response.status, response.read(), response.headers
        except urllib.error.HTTPError as error:
            status, raw, answer_headers = error.code, error.read(), error.headers
        if cookie := answer_headers.get("Set-Cookie"):
            self.cookie = cookie.split(";", 1)[0]
        return status, raw

    def call(self, method: str, path: str, body: object | None = None) -> tuple[int, dict]:
        data = None if body is None else json.dumps(body).encode()
        status, raw = self.request(method, path, data, {"Content-Type": "application/json"} if data else None)
        return status, json.loads(raw) if raw else {}

    def form(self, path: str, fields: list[tuple[str, str | bytes]],
             headers: Mapping[str, str] | None = None) -> tuple[int, dict]:
        """A multipart POST with `fields` in order. A bytes value is a file part."""
        boundary = uuid.uuid4().hex
        body = b""
        for name, value in fields:
            body += f"--{boundary}\r\n".encode()
            if isinstance(value, bytes):
                body += (f'Content-Disposition: form-data; name="{name}"; filename="{name}.dxsbak"\r\n'
                         "Content-Type: application/octet-stream\r\n\r\n").encode() + value + b"\r\n"
            else:
                body += f'Content-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode()
        body += f"--{boundary}--\r\n".encode()
        status, raw = self.request("POST", path, body,
                                   {**(headers or {}), "Content-Type": f"multipart/form-data; boundary={boundary}"})
        return status, json.loads(raw) if raw else {}


@dataclass(frozen=True)
class Snapshot:
    """What a backup holds, read from the install it was taken on."""

    key: bytes
    gcs_id: str
    me: dict
    registry: list
    missions: list
    links: list
    first_run: dict


def _until(predicate: Callable[[], bool], what: str) -> None:
    polls = 0
    while not predicate():
        polls += 1
        if polls % 60 == 0:
            print(f"still waiting: {what}", flush=True)
        time.sleep(RETRY_S)


def _value(get: Callable[[], T | None], what: str) -> T:
    found: list[T] = []

    def got() -> bool:
        value = get()
        if value is not None:
            found.append(value)
        return value is not None

    _until(got, what)
    return found[0]


def _observed(read: Callable[[], T]) -> Callable[[], T | None]:
    def attempt() -> T | None:
        try:
            return read()
        except ObserverTimeout:
            return None

    return attempt


def _var(machine: Machine, name: str) -> Path:
    return machine.install_dir / "var" / name


def _running(machine: Machine, other_than: int | None = None) -> int:
    def pid() -> int | None:
        state = machine.service()
        if state is None or state.state != "RUNNING" or state.pid in (0, other_than):
            return None
        return state.pid

    return _value(pid, f"{SERVICE} running" + (f" with a PID other than {other_than}" if other_than else ""))


def _live(api: Api) -> None:
    def answers() -> bool:
        try:
            return api.request("GET", "/api/platform/v1/health/live")[0] == 200
        except OSError:
            return False

    _until(answers, "the service answers /health/live")


def _admin_needed(api: Api) -> bool:
    status, body = api.call("GET", "/api/auth/v1/first-admin")
    assert status == 200, body
    return body["needed"]


def _vehicle(api: Api) -> dict | None:
    status, body = api.call("GET", f"/api/ops/v1/vehicles/{SYSID}")
    return body["vehicle"] if status == 200 else None


def _fresh_in_fleet(api: Api) -> bool:
    status, body = api.call("GET", "/api/ops/v1/vehicles")
    assert status == 200, body
    vehicle = next((v for v in body["vehicles"] if v["sysid"] == SYSID), None)
    return vehicle is not None and vehicle["position"]["state"] == "fresh"


def _links(api: Api) -> list:
    status, body = api.call("GET", "/api/ops/v1/links")
    assert status == 200, body
    return [(link["origin"], link["endpoint"]) for link in body["links"]]


def _command(api: Api, body: dict) -> tuple[int, dict]:
    return api.call("POST", f"/api/ops/v1/vehicles/{SYSID}/commands", body)


def _arm(api: Api, obs: Observer) -> None:
    """Arms sysid 1 in GUIDED, repeating while the autopilot is not ready."""
    while not obs.armed(SYSID):
        if obs.mode(SYSID) != "GUIDED":
            status, answer = _command(api, {"verb": "set_mode", "mode": "GUIDED"})
            if status == 200:
                _until(lambda: obs.mode(SYSID) == "GUIDED", "GUIDED after a 200")
            else:
                assert answer["code"] in COMMAND_NOT_YET, answer
                time.sleep(RETRY_S)
            continue
        status, answer = _command(api, {"verb": "arm"})
        if status == 200:
            _until(lambda: obs.armed(SYSID), "armed after a 200")
            return
        assert answer["code"] in COMMAND_NOT_YET, answer
        time.sleep(RETRY_S)


def _backup(api: Api) -> dict:
    """A person backup of a disarmed fleet, run to its end."""

    def started() -> dict | None:
        status, answer = api.call("POST", "/api/platform/v1/backups", {})
        if status == 202:
            return answer
        assert status == 409 and answer["code"] in ("maintenance_blocked", "backup_in_progress"), (status, answer)
        return None

    run = _value(started, "a backup starts")

    def ended() -> dict | None:
        status, view = api.call("GET", "/api/platform/v1/backups")
        assert status == 200, view
        mine = next(r for r in view["runs"] if r["id"] == run["id"])
        return None if mine["outcome"] == "running" else mine

    return _value(ended, f"backup {run['id']} ends")


def _restore(api: Api, fields: list[tuple[str, str | bytes]],
             headers: Mapping[str, str] | None = None) -> tuple[int, dict]:
    """`POST /restore`, repeated while the links are still settling."""
    while True:
        status, answer = api.form("/api/platform/v1/restore", fields, headers)
        if (status, answer.get("code")) != (409, "links_settling"):
            return status, answer
        time.sleep(answer["params"]["retry_after_s"])


def _snapshot(api: Api, machine: Machine, gcs_id: str) -> Snapshot:
    status, me = api.call("GET", "/api/auth/v1/me")
    assert status == 200, me
    status, registry = api.call("GET", "/api/fleet/v1/vehicles")
    assert status == 200, registry
    status, missions = api.call("GET", "/api/ops/v1/missions")
    assert status == 200, missions
    status, first_run = api.call("GET", "/api/platform/v1/first-run")
    assert status == 200, first_run
    return Snapshot(_var(machine, "gcs-identity.key").read_bytes(), gcs_id, me, registry["vehicles"],
                    missions["missions"], _links(api), first_run)


def _north(lat: float, lon: float, metres: float) -> dict:
    return {"lat_deg": lat + metres / M_PER_DEG, "lon_deg": lon}


def _mission(lat: float, lon: float) -> dict:
    """Takeoff, one waypoint, then loiter there until told otherwise, so the vehicle stays armed."""
    alt = {"m": ALT_M, "frame": "relative"}
    point = _north(lat, lon, LEG_M)
    return {
        "version": 1, "name": "release-full", "fences": [], "safety": {"rtl_alt_m": ALT_M + 10},
        "head": [
            {"id": "takeoff", "item": {"kind": "takeoff", "alt": alt}},
            {"id": "w0", "item": {"kind": "waypoint", "at": point, "alt": alt, "hold_s": 0, "accept_radius_m": 0}},
        ],
        "lanes": [],
        "tail": [{"id": "hold", "item": {"kind": "loiter_unlimited", "at": point, "alt": alt}}],
    }


def _upload(api: Api, key: str) -> dict:
    """The upload's record once the vehicle is read and its terrain is on this PC. A safety warning
    the server asks to acknowledge is acknowledged."""
    acks: list[str] = []

    def uploaded() -> dict | None:
        nonlocal acks
        body = {"library_key": key, "revision": 1, "link_loss": {"action": "off"}, "confirm_link_loss": "off",
                "airspace_unverified_ack": True, "ack_warnings": acks}
        status, answer = api.call("POST", f"/api/ops/v1/vehicles/{SYSID}/mission", body)
        if status == 200:
            return answer
        if answer.get("code") == "warning_ack_required" and not acks:
            acks = list(answer["params"]["warnings"])
            return None
        assert answer.get("code") in UPLOAD_NOT_YET, (status, answer)
        return None

    return _value(uploaded, "the mission uploads")


def install(machine: Machine) -> None:
    """RF1."""
    assert machine.msiexec("/i", "rf1-install") == 0
    _running(machine)
    api = Api()
    _live(api)
    assert _admin_needed(api) is True
    assert _var(machine, "install-token").is_file()


def first_run(api: Api, machine: Machine, obs: Observer) -> None:
    """RF2."""
    token = _var(machine, "install-token").read_text(encoding="utf-8").strip()
    status, me = api.call("POST", "/api/auth/v1/first-admin",
                          {"username": ADMIN, "password": PASSWORD, "install_token": token})
    assert status == 201, me

    status, progress = api.call("GET", "/api/platform/v1/first-run")
    assert status == 200, progress
    bodies = {
        "admin": {"security_acknowledged": True},
        "network": {"listen": "127.0.0.1", "hostnames": []},
        "link": {"endpoints": [LINK]},
        "video": {"enabled": False, "advertise_address": None},
        "map": {"vworld_key": None},
        "done": {},
    }
    while progress["next"] is not None:
        step = progress["next"]
        status, answer = api.call("POST", f"/api/platform/v1/first-run/{step}", bodies[step])
        assert status == 200, (step, status, answer)
        progress = answer["progress"] if step == "map" else answer
        assert progress["restart_required"] is False, (step, progress)

    assert _links(api) == [("fixed", LINK)]
    _until(lambda: _fresh_in_fleet(api), f"sysid {SYSID} fresh in the fleet snapshot")
    _until(lambda: SYSID in obs.vehicles(), f"the observer hears sysid {SYSID}")


def operate(api: Api, obs: Observer) -> int:
    """RF3. Returns the id of backup B0, kept from before the vehicle armed."""
    status, row = api.call("PATCH", f"/api/fleet/v1/vehicles/{SYSID}", {"name": VEHICLE_NAME})
    assert status == 200, row
    _until(lambda: (v := _vehicle(api)) is not None and v["identity"]["state"] == "ok" and v["home"] is not None,
           f"sysid {SYSID} trusted with its home known")

    home = _value(_observed(lambda: obs.position(SYSID)), f"sysid {SYSID} position")
    status, mission = api.call("POST", "/api/ops/v1/missions", {"folder": None, "plan": _mission(home.lat, home.lon)})
    assert status == 200, mission
    assert mission["revision"] == 1, mission
    record = _upload(api, mission["key"])
    assert record["outcome"] == {"state": "uploaded"}, record["outcome"]

    held = _value(_observed(lambda: obs.mission_items(SYSID)), "the flight controller's mission")
    assert [(i.seq, i.command) for i in held] == [(w["seq"], w["command"]) for w in record["wire"]], (held, record)
    assert [i.command for i in held[1:] if i.command in NAV_COMMANDS] == MISSION_NAV, held

    b0 = _backup(api)
    assert b0["outcome"] == "done", b0

    while obs.mode(SYSID) != "AUTO":
        _arm(api, obs)
        status, answer = _command(api, {"verb": "mission_start"})
        if status != 200:
            assert answer["code"] in COMMAND_NOT_YET | {"vehicle_in_mission_mode"}, answer
        time.sleep(RETRY_S)
    _until(lambda: any(seq >= 2 for seq in obs.items_reached(SYSID)), "an item past the first reached")
    assert obs.armed(SYSID) and obs.mode(SYSID) == "AUTO", (obs.armed(SYSID), obs.mode(SYSID))
    return b0["id"]


def guards_hold_while_armed(api: Api, machine: Machine, obs: Observer, b0: int) -> None:
    """RF4."""
    assert obs.armed(SYSID), "armed before the first request"
    pid = machine.service().pid

    status, answer = api.call("POST", "/api/platform/v1/backups", {})
    assert (status, answer.get("code")) == (409, "maintenance_blocked"), (status, answer)
    assert [b["sysid"] for b in answer["params"]["blockers"]] == [SYSID], answer

    status, answer = _restore(api, [("backup_id", str(b0))])
    assert (status, answer.get("code")) == (409, "maintenance_blocked"), (status, answer)
    assert answer["params"]["blockers"] == [{"sysid": SYSID, "reason": "armed"}], answer
    assert not _var(machine, "restore/pending.json").exists()

    status, check = api.call("GET", "/api/platform/v1/upgrade-check")
    assert status == 200, check
    assert check["verdict"] == "blocked" and [b["sysid"] for b in check["blockers"]] == [SYSID], check

    status, check = api.call("GET", "/api/platform/v1/quit-check")
    assert status == 200, check
    assert check["verdict"] == "confirm" and [b["sysid"] for b in check["blockers"]] == [SYSID], check

    assert machine.service().pid == pid, "the service never restarted"
    assert obs.armed(SYSID), "armed after the last request"


def backup_and_export(api: Api, machine: Machine, obs: Observer, workdir: Path) -> tuple[Snapshot, Path]:
    """RF5. Returns the recorded state and the exported file."""
    while obs.mode(SYSID) not in ("RTL", "LAND") and obs.armed(SYSID):
        status, answer = _command(api, {"verb": "rtl"})
        if status != 200:
            assert answer["code"] in COMMAND_NOT_YET, answer
        time.sleep(RETRY_S)
    _until(lambda: not obs.armed(SYSID), f"sysid {SYSID} returned, landed and disarmed")

    run = _backup(api)
    assert run["outcome"] == "done" and run["sha256"], run
    status, sealed = api.request("POST", f"/api/platform/v1/backups/{run['id']}/export",
                                 json.dumps({"password": BACKUP_PASSWORD, "destination": "download"}).encode(),
                                 {"Content-Type": "application/json"})
    assert status == 200, sealed[:500]
    bundle = workdir / "release-full.dxsbak"
    bundle.write_bytes(sealed)
    assert sealed and bundle.read_bytes() == sealed

    with tarfile.open(_var(machine, f"backups/{run['file_name']}")) as kept:
        manifest = json.load(kept.extractfile("manifest.json"))
    snapshot = _snapshot(api, machine, manifest["gcs_id"])
    assert snapshot.me["username"] == ADMIN, snapshot.me
    assert [(v["sysid"], v["name"]) for v in snapshot.registry] == [(SYSID, VEHICLE_NAME)], snapshot.registry
    assert [(m["name"], m["revision"]) for m in snapshot.missions] == [("release-full", 1)], snapshot.missions
    assert snapshot.links == [("fixed", LINK)], snapshot.links
    assert snapshot.first_run["next"] is None, snapshot.first_run
    return snapshot, bundle


def other_pc_is_empty(machine: Machine, snapshot: Snapshot) -> None:
    """RF6."""
    assert machine.stop_service() == 0
    stopped = _value(lambda: s if (s := machine.service()) is not None and s.state == "STOPPED" else None,
                     f"{SERVICE} stopped")
    assert stopped.win32_exit == 0, stopped
    assert machine.msiexec("/x", "rf6-uninstall") == 0
    machine.wipe()
    assert not machine.install_dir.exists()
    assert machine.msiexec("/i", "rf6-reinstall") == 0
    _running(machine)
    api = Api()
    _live(api)
    assert _admin_needed(api) is True
    key = _value(lambda: p.read_bytes() if (p := _var(machine, "gcs-identity.key")).is_file() else None,
                 "the new install's identity key")
    assert key != snapshot.key, "the other PC has an identity of its own"


def restore_on_other_pc(machine: Machine, snapshot: Snapshot, bundle: Path) -> None:
    """RF7."""
    api = Api()
    token = {"X-Setup-Token": _var(machine, "install-token").read_text(encoding="utf-8").strip()}
    sealed = bundle.read_bytes()
    pid = machine.service().pid

    status, answer = _restore(api, [("password", WRONG_PASSWORD), ("file", sealed)], token)
    assert (status, answer.get("code")) == (422, "wrong_password"), (status, answer)
    assert not _var(machine, "restore/pending.json").exists()
    assert machine.service().pid == pid

    status, accepted = _restore(api, [("password", BACKUP_PASSWORD), ("file", sealed)], token)
    assert status == 202, accepted
    assert accepted["gcs_id"] == snapshot.gcs_id, (accepted, snapshot.gcs_id)
    _running(machine, other_than=pid)
    _live(api)
    last = json.loads(_var(machine, "restore/last.json").read_text(encoding="utf-8"))
    assert (last["restore_id"], last["outcome"]) == (accepted["restore_id"], "applied"), last


def restored_state_equals_backup(machine: Machine, obs: Observer, snapshot: Snapshot) -> None:
    """RF8."""
    api = Api()
    assert _admin_needed(api) is False
    status, me = api.call("POST", "/api/auth/v1/login", {"username": ADMIN, "password": PASSWORD})
    assert status == 200, me
    restored = _snapshot(api, machine, snapshot.gcs_id)
    assert restored.key == snapshot.key, "the identity key is the backup's"
    assert restored.me == snapshot.me
    assert restored.registry == snapshot.registry
    assert restored.missions == snapshot.missions
    assert restored.links == snapshot.links
    assert restored.first_run == snapshot.first_run
    _until(lambda: _fresh_in_fleet(api), f"sysid {SYSID} fresh in the fleet snapshot again")
    _until(lambda: SYSID in obs.vehicles(), f"a new observer hears sysid {SYSID}")


def run(machine: Machine, sitl: Callable[[str], Stack], observer: Callable[[Stack], Observer],
        env: Mapping[str, str], workdir: Path) -> None:
    guard(env, machine)
    stack = sitl(STACK)
    obs = observer(stack)
    install(machine)
    api = Api()
    first_run(api, machine, obs)
    b0 = operate(api, obs)
    guards_hold_while_armed(api, machine, obs, b0)
    snapshot, bundle = backup_and_export(api, machine, obs, workdir)
    other_pc_is_empty(machine, snapshot)
    restore_on_other_pc(machine, snapshot, bundle)
    restored_state_equals_backup(machine, observer(stack), snapshot)


@pytest.mark.parametrize("name", [STACK])
def test_release_full(name, sitl, observer, tmp_path):
    run(WindowsMachine(), sitl, observer, os.environ, tmp_path)
