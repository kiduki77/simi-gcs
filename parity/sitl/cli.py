"""Bring SITL stacks up and down for parity scenarios.

    python parity/sitl/cli.py up ardupilot      # returns once every vehicle sends HEARTBEAT
    python parity/sitl/cli.py status
    python parity/sitl/cli.py down              # every stack

A stack is one file in parity/sitl/stacks/. Images come from parity/pins.toml.
Each stack runs as compose project `simi-sitl-<name>`, so `up` on a running stack
only waits for it to be ready again. A service with `image = "drone"` runs the
dx-sky_drone companion image, built from SIMI_DRONE_REPO at the pinned commit.
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import subprocess
import sys
import time
import tomllib
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit

REPO = Path(__file__).resolve().parents[2]
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))

from parity.observer.observer import HEARTBEAT_S, Observer, ObserverTimeout  # noqa: E402

STACKS_DIR = REPO / "parity" / "sitl" / "stacks"
PINS = REPO / "parity" / "pins.toml"
PROJECT_PREFIX = "simi-sitl-"
SELECT_ENV = "SIMI_SITL_STACKS"
DRONE_REPO_ENV = "SIMI_DRONE_REPO"
# Stack image key for the companion image built from the dx-sky_drone checkout, not a pins.toml image.
DRONE_IMAGE = "drone"
AGENT_S = 60.0

_SERVICE_DEFAULTS = {
    "init": True,
    "stop_grace_period": "3s",
    "logging": {"driver": "json-file", "options": {"max-size": "10m", "max-file": "3"}},
}


class HarnessError(Exception):
    """A precondition or deadline the harness could not meet. The message is the reason."""


@dataclass(frozen=True)
class HostPort:
    port: int
    proto: str

    def __str__(self) -> str:
        return f"{self.port}/{self.proto}"


@dataclass(frozen=True)
class DroneCompose:
    repo_env: str
    path: str
    # Compose service settings layered over the drone repo's file, as a second `-f`.
    services: dict = field(default_factory=dict)


@dataclass(frozen=True)
class Stack:
    name: str
    description: str
    sysids: tuple[int, ...]
    server: str | None
    observer: str | None
    rtsp: str | None
    # host:port of the companion agent's TLS-only HTTP port. Its compose service is named `agent`.
    agent: str | None
    host_ports: tuple[HostPort, ...]
    compose: dict | DroneCompose
    builds_drone_image: bool
    # The harness streams MANUAL_CONTROL to every vehicle while the stack is up (G4-22 K12).
    virtual_rc: bool = False
    # The harness answers the vehicle's SIH ground truth with RTK fixed HIL_GPS while the stack is
    # up, from before it boots (parity/observer/rtk_gps.py, G4-35).
    rtk_gps: bool = False

    @property
    def project(self) -> str:
        return PROJECT_PREFIX + self.name


def stack_names() -> list[str]:
    return sorted(p.stem for p in STACKS_DIR.glob("*.toml"))


def selected_stack_names() -> list[str]:
    raw = os.environ.get(SELECT_ENV, "")
    return [n.strip() for n in raw.split(",") if n.strip()] or stack_names()


def load_stack(name: str, stacks_dir: Path = STACKS_DIR) -> Stack:
    path = stacks_dir / f"{name}.toml"
    if not path.is_file():
        raise HarnessError(f"unknown stack {name!r}; stacks are {', '.join(stack_names())}")
    raw = tomllib.loads(path.read_text(encoding="utf-8"))
    allowed = {"description", "sysids", "server", "observer", "rtsp", "agent", "host_ports", "services",
               "compose_file", "virtual_rc", "rtk_gps"}
    if unknown := set(raw) - allowed:
        raise HarnessError(f"{path.name}: unknown keys {sorted(unknown)}")
    if ("services" in raw) == ("compose_file" in raw):
        raise HarnessError(f"{path.name}: give exactly one of [services] or [compose_file]")
    if raw.get("sysids") and not raw.get("observer"):
        raise HarnessError(f"{path.name}: sysids need an observer endpoint")

    if "services" in raw:
        images = {**_pins()["images"], DRONE_IMAGE: _drone_image_tag()}
        compose: dict | DroneCompose = _render(raw["services"], images, path.name)
        host_ports = _published_ports(compose)
        builds_drone_image = any(spec.get("image") == DRONE_IMAGE for spec in raw["services"].values())
    else:
        compose = DroneCompose(**raw["compose_file"])
        host_ports = tuple(_parse_host_port(p) for p in raw.get("host_ports", []))
        builds_drone_image = False
    return Stack(
        name=name,
        description=raw["description"],
        sysids=tuple(raw.get("sysids", ())),
        server=raw.get("server"),
        observer=raw.get("observer"),
        rtsp=raw.get("rtsp"),
        agent=raw.get("agent"),
        host_ports=host_ports,
        compose=compose,
        builds_drone_image=builds_drone_image,
        virtual_rc=bool(raw.get("virtual_rc", False)),
        rtk_gps=bool(raw.get("rtk_gps", False)),
    )


@dataclass(frozen=True)
class UpResult:
    was_up: bool
    containers_s: float
    ready_s: float


def up(stack: Stack) -> UpResult:
    """Start the stack, or find it running, and wait until it is ready."""
    _require_docker()
    running_before = _project_containers(stack.project)
    if not running_before:
        _check_ports(stack)

    started = time.monotonic()
    if isinstance(stack.compose, DroneCompose):
        compose_file, env = _drone_compose(stack.compose)
        _docker(["compose", "-p", stack.project, "-f", str(compose_file), "-f", "-", "up", "-d", "--build",
                 "--remove-orphans"], stdin=json.dumps({"services": stack.compose.services}), env=env,
                what=f"up {stack.name}")
    else:
        if stack.builds_drone_image:
            _build_drone_image()
        _docker(["compose", "-p", stack.project, "-f", "-", "up", "-d", "--remove-orphans", "--quiet-pull"],
                stdin=json.dumps(stack.compose), what=f"up {stack.name}")
    containers_s = time.monotonic() - started
    _wait_ready(stack)
    return UpResult(bool(running_before), containers_s, time.monotonic() - started)


def down(stack: Stack) -> None:
    _require_docker()
    _docker(["compose", "-p", stack.project, "down", "--remove-orphans", "--volumes", "--timeout", "5"],
            what=f"down {stack.name}")


def open_pairing(stack: Stack) -> dict:
    """Open a pairing offer on the stack's agent as `sudo dxsky pair` does on a vehicle. Returns the
    CLI's JSON: device_id, pairing_code, expires_at. `--replace` lets a kept stack pair again."""
    if stack.agent is None:
        raise HarnessError(f"stack {stack.name} has no companion agent")
    out = _docker(["compose", "-p", stack.project, "exec", "-T", "-u", "root", "agent",
                   "python", "-m", "dxsky_setup", "pair", "--json", "--replace"], what=f"pair on {stack.name}")
    return json.loads(out)


def agent_answers(address: str, timeout_s: float = 3.0) -> bool:
    """True once the agent's TLS-only port refuses plain HTTP with 426, which only the agent sends."""
    host, _, port = address.rpartition(":")
    with socket.create_connection((host, int(port)), timeout=timeout_s) as sock:
        sock.sendall(b"GET /health HTTP/1.1\r\nHost: agent\r\n\r\n")
        return sock.recv(64).startswith(b"HTTP/1.1 426 ")


def rtsp_describe(url: str, timeout_s: float = 3.0) -> str:
    """Send RTSP DESCRIBE and return the SDP body. Raises OSError or HarnessError."""
    parts = urlsplit(url)
    request = f"DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n".encode()
    with socket.create_connection((parts.hostname, parts.port or 554), timeout=timeout_s) as sock:
        sock.sendall(request)
        data = b""
        while b"\r\n\r\n" not in data:
            chunk = sock.recv(4096)
            if not chunk:
                break
            data += chunk
        head, _, body = data.partition(b"\r\n\r\n")
        status = head.split(b"\r\n", 1)[0].decode(errors="replace")
        if " 200 " not in status + " ":
            raise HarnessError(f"RTSP DESCRIBE {url}: {status or 'no answer'}")
        length = next((int(line.split(b":", 1)[1]) for line in head.split(b"\r\n")
                       if line.lower().startswith(b"content-length:")), 0)
        while len(body) < length:
            chunk = sock.recv(4096)
            if not chunk:
                break
            body += chunk
        return body.decode(errors="replace")


def _wait_ready(stack: Stack) -> None:
    if stack.sysids:
        try:
            with Observer(stack.observer) as obs:
                for sysid in stack.sysids:
                    obs.wait_heartbeat(sysid, HEARTBEAT_S)
        except ObserverTimeout as error:
            raise HarnessError(f"{stack.name}: {error}\n{_logs_tail(stack)}") from None
    if stack.agent:
        deadline = time.monotonic() + AGENT_S
        reason: object = "no answer"
        while time.monotonic() < deadline:
            try:
                if agent_answers(stack.agent):
                    break
                reason = "an answer that is not the agent's 426"
            except OSError as error:
                reason = error
            time.sleep(1.0)
        else:
            raise HarnessError(f"{stack.name}: agent at {stack.agent} not answering within {AGENT_S:.0f} s: {reason}\n"
                               f"{_logs_tail(stack)}")
    if stack.rtsp:
        deadline = time.monotonic() + HEARTBEAT_S
        last: Exception | None = None
        while time.monotonic() < deadline:
            try:
                rtsp_describe(stack.rtsp)
                return
            except (OSError, HarnessError) as error:
                last = error
                time.sleep(1.0)
        raise HarnessError(f"{stack.name}: {stack.rtsp} not playable within {HEARTBEAT_S:.0f} s: {last}\n"
                           f"{_logs_tail(stack)}")


def _render(services: dict, images: dict[str, str], source: str) -> dict:
    rendered = {}
    for name, spec in services.items():
        key = spec.get("image")
        if key not in images:
            raise HarnessError(f"{source}: service {name} names image {key!r}, not a key of pins.toml [images]")
        rendered[name] = {**_SERVICE_DEFAULTS, **spec, "image": images[key]}
    return {"services": rendered}


def _published_ports(compose: dict) -> tuple[HostPort, ...]:
    ports = []
    for spec in compose["services"].values():
        for mapping in spec.get("ports", []):
            target, _, proto = mapping.partition("/")
            ports.append(HostPort(int(target.split(":")[-2]), proto or "tcp"))
    return tuple(ports)


def _parse_host_port(text: str) -> HostPort:
    port, _, proto = text.partition("/")
    return HostPort(int(port), proto or "tcp")


def _pins() -> dict:
    return tomllib.loads(PINS.read_text(encoding="utf-8"))


def _drone_repo(repo_env: str) -> tuple[Path, str]:
    """The dx-sky_drone checkout named by `repo_env` and its commit, which must be the pinned one."""
    repo_text = os.environ.get(repo_env)
    if not repo_text:
        raise HarnessError(f"set {repo_env} to a local dx-sky_drone checkout; its images are not in any registry")
    repo = Path(repo_text)
    head = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"],
                          capture_output=True, encoding="utf-8", errors="replace", check=False).stdout.strip()
    pinned = _pins()["drone_commit"]
    if head != pinned:
        raise HarnessError(f"{repo} is at {head or 'no commit'}, parity/pins.toml drone_commit is {pinned}; "
                           "check out the pinned commit or move the pin in its own commit")
    return repo, pinned


def _drone_compose(spec: DroneCompose) -> tuple[Path, dict[str, str]]:
    repo, pinned = _drone_repo(spec.repo_env)
    compose_file = repo / spec.path
    if not compose_file.is_file():
        raise HarnessError(f"{spec.repo_env}={repo}: {spec.path} not found")
    tag = pinned[:12]
    return compose_file, {**os.environ, "DXSKY_IMAGE_TAG": tag, "DXSKY_PX4_TAG": tag, "BUILD_SHA": pinned,
                          "PX4_VERSION": _pins()["drone_px4_version"]}


def _drone_image_tag() -> str:
    """The tag docker-compose-sitl.yml gives the companion image under _drone_compose's environment."""
    return f"dx-sky-drone:{_pins()['drone_commit'][:12]}"


def _build_drone_image() -> None:
    """Build the companion image as docker-compose-sitl.yml does. Docker's layer cache makes a rebuild
    of an unchanged checkout take seconds."""
    repo, pinned = _drone_repo(DRONE_REPO_ENV)
    _docker(["build", "-q", "-t", _drone_image_tag(), "--build-arg", f"BUILD_SHA={pinned}", str(repo)],
            what="build the dx-sky_drone image")


def _require_docker() -> None:
    try:
        proc = subprocess.run(["docker", "info", "--format", "{{.ServerVersion}}"],
                              capture_output=True, encoding="utf-8", errors="replace", timeout=30, check=False)
    except FileNotFoundError:
        raise HarnessError("Docker is not available: no docker CLI on PATH") from None
    except subprocess.TimeoutExpired:
        raise HarnessError("Docker is not available: docker info did not answer in 30 s") from None
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip().splitlines()
        raise HarnessError(f"Docker is not available: {detail[-1] if detail else 'docker info failed'}")


def _docker(args: list[str], what: str, stdin: str | None = None, env: dict | None = None) -> str:
    proc = subprocess.run(["docker", *args], input=stdin, capture_output=True, encoding="utf-8", errors="replace",
                          env=env, check=False)
    if proc.returncode != 0:
        raise HarnessError(f"docker {what} failed: {proc.stderr.strip() or proc.stdout.strip()}")
    return proc.stdout


def _project_containers(project: str) -> list[str]:
    out = _docker(["ps", "--filter", f"label=com.docker.compose.project={project}", "--format", "{{json .}}"],
                  what="ps")
    return [json.loads(line)["Names"] for line in out.splitlines()]


def _ports_in(text: str) -> set[HostPort]:
    """Host ports from `docker ps` text such as `127.0.0.1:5760->5760/tcp`."""
    found = set()
    for entry in text.split(","):
        host, arrow, target = entry.strip().partition("->")
        if arrow:
            found.add(HostPort(int(host.rsplit(":", 1)[1]), target.partition("/")[2] or "tcp"))
    return found


def _check_ports(stack: Stack) -> None:
    busy = []
    for hp in stack.host_ports:
        if error := _bind_error(hp):
            busy.append(f"{hp} ({_port_owner(hp) or error})")
    if busy:
        raise HarnessError(f"{stack.name}: host ports in use: {', '.join(busy)}")


def _bind_error(hp: HostPort) -> str | None:
    kind = socket.SOCK_STREAM if hp.proto == "tcp" else socket.SOCK_DGRAM
    for address in ("127.0.0.1", "0.0.0.0"):
        with socket.socket(socket.AF_INET, kind) as sock:
            try:
                sock.bind((address, hp.port))
            except OSError as error:
                return f"cannot bind {address}:{hp.port}: {error.strerror or error}"
    return None


def _port_owner(hp: HostPort) -> str | None:
    out = _docker(["ps", "--format", "{{.Names}}\t{{.Ports}}"], what="ps")
    for line in out.splitlines():
        name, _, ports = line.partition("\t")
        if hp in _ports_in(ports):
            return f"held by container {name}"
    return None


def _logs_tail(stack: Stack) -> str:
    proc = subprocess.run(["docker", "compose", "-p", stack.project, "logs", "--no-color", "--tail", "15"],
                          capture_output=True, encoding="utf-8", errors="replace", check=False)
    return f"last log lines of {stack.project}:\n{proc.stdout.strip() or proc.stderr.strip()}"


def _status_line(stack: Stack) -> str:
    containers = _project_containers(stack.project)
    if not containers:
        return f"{stack.name:14} down"
    seen = ""
    if stack.sysids:
        try:
            with Observer(stack.observer, connect_timeout_s=5) as obs:
                time.sleep(3)
                seen = f", vehicles seen {obs.vehicles()} of {list(stack.sysids)}"
        except ObserverTimeout as error:
            seen = f", observer: {error}"
    endpoints = ", ".join(f"{k} {v}" for k, v in (("server", stack.server), ("observer", stack.observer),
                                                   ("rtsp", stack.rtsp), ("agent", stack.agent)) if v)
    return f"{stack.name:14} up ({len(containers)} containers){seen}; {endpoints}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="parity/sitl/cli.py", description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    up_cmd = sub.add_parser("up", help="start stacks and wait for HEARTBEAT (or RTSP, or the agent)")
    up_cmd.add_argument("stacks", nargs="+", choices=stack_names())
    down_cmd = sub.add_parser("down", help="stop stacks (all when none named)")
    down_cmd.add_argument("stacks", nargs="*", choices=stack_names())
    sub.add_parser("status", help="show which stacks run and which vehicles the observer sees")
    args = parser.parse_args(argv)

    try:
        if args.command == "up":
            for name in args.stacks:
                stack = load_stack(name)
                result = up(stack)
                print(f"{name}: containers {result.containers_s:.1f} s, ready {result.ready_s:.1f} s; "
                      + ", ".join(f"{k} {v}" for k, v in
                                  (("server", stack.server), ("observer", stack.observer), ("rtsp", stack.rtsp),
                                   ("agent", stack.agent)) if v))
        elif args.command == "down":
            for name in args.stacks or stack_names():
                down(load_stack(name))
                print(f"{name}: down")
        else:
            _require_docker()
            for name in stack_names():
                print(_status_line(load_stack(name)))
    except HarnessError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
