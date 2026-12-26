"""Native SITL stacks: they load on every host, start only on their own OS, and `down` ends exactly
the process tree its own `up` started (G8-07 NS1-NS3).

A stand-in stack in a temp directory runs this Python as its one program. The program starts a
child, and both connect to a socket the test listens on and say who they are. A process that ends
closes its connection, so the test learns that both ended from the end of their streams, never from
a clock. A bystander of the same image answers the test after `down`, so it still runs.
"""

from __future__ import annotations

import json
import os
import signal
import socket
import subprocess
import sys
from pathlib import Path

import pytest

from parity.sitl.cli import REPO, HarnessError, down, load_stack, stack_names, up

HOST_OS = "windows" if sys.platform == "win32" else "linux"
OTHER_OS = "linux" if HOST_OS == "windows" else "windows"
DIR_ENV = "SIMI_NATIVE_STANDIN_DIR"
STANDIN = "standin"
RELEASE_FULL = REPO / "parity" / "e2e" / "scenarios" / "release_full.py"
RELEASE_TEST = "release_full.py::test_release_full[windows-ardupilot]"

PROGRAM = """\
import os, socket, subprocess, sys
port, role = int(sys.argv[1]), sys.argv[2]
if role == "program":
    subprocess.Popen([sys.executable, __file__, str(port), "child"])
sock = socket.create_connection(("127.0.0.1", port))
sock.sendall(f"{role} {os.getpid()}\\n".encode())
while sock.recv(16):
    if role == "bystander":
        sock.sendall(b"!")
"""

COLLECTOR = """\
import json, os

class Collector:
    def __init__(self):
        self.collected, self.deselected, self.skipped = [], [], []

    def pytest_deselected(self, items):
        self.deselected += [item.nodeid for item in items]

    def pytest_collectreport(self, report):
        if report.skipped:
            self.skipped.append(report.nodeid)

    def pytest_collection_finish(self, session):
        self.collected = [item.nodeid for item in session.items]

    def pytest_unconfigure(self, config):
        with open(os.environ["COLLECTOR_OUT"], "w", encoding="utf-8") as out:
            json.dump({"collected": self.collected, "deselected": self.deselected, "skipped": self.skipped}, out)

def pytest_configure(config):
    config.pluginmanager.register(Collector(), "g8_07_collected")
"""


def _standin(tmp_path: Path, os_name: str, port: int) -> Path:
    script = tmp_path / "standin_program.py"
    script.write_text(PROGRAM, encoding="utf-8")
    (tmp_path / f"{STANDIN}.toml").write_text(
        'description = "stand-in native stack for test_native_stack.py"\n\n'
        "[native]\n"
        f'os = "{os_name}"\n'
        f'dir_env = "{DIR_ENV}"\n'
        "host_ports = []\n"
        f"programs = [{{ name = \"standin\", exe = '{Path(sys.executable).name}', "
        f"args = ['{script}', \"{port}\", \"program\"] }}]\n",
        encoding="utf-8",
    )
    return script


def _listener() -> socket.socket:
    server = socket.socket()
    server.bind(("127.0.0.1", 0))
    server.listen(8)
    return server


def _hello(server: socket.socket) -> tuple[str, int, socket.socket]:
    conn, _ = server.accept()
    line = b""
    while not line.endswith(b"\n"):
        chunk = conn.recv(64)
        assert chunk, f"a stand-in process hung up before saying who it is: {line!r}"
        line += chunk
    role, pid = line.decode().split()
    return role, int(pid), conn


def _ended(conn: socket.socket) -> bool:
    """Blocks until the process on `conn` ends. True once its end of the connection is closed."""
    try:
        return conn.recv(16) == b""
    except ConnectionResetError:
        return True


def test_native_stack_loads_everywhere(tmp_path, monkeypatch):
    names = stack_names()
    assert "windows-ardupilot" in names, names
    stacks = {name: load_stack(name) for name in names}
    windows, linux = stacks["windows-ardupilot"], stacks["ardupilot"]
    assert (windows.sysids, windows.server, windows.observer) == (linux.sysids, linux.server, linux.observer)

    monkeypatch.setenv(DIR_ENV, str(Path(sys.executable).parent))
    with _listener() as server:
        _standin(tmp_path, OTHER_OS, server.getsockname()[1])
        with pytest.raises(HarnessError) as refused:
            up(load_stack(STANDIN, tmp_path))
    assert OTHER_OS in str(refused.value), refused.value

    if HOST_OS == "linux":
        with pytest.raises(HarnessError) as refused:
            up(windows)
        assert "windows" in str(refused.value), refused.value


def test_down_stops_only_its_own_pids(tmp_path, monkeypatch):
    monkeypatch.setenv(DIR_ENV, str(Path(sys.executable).parent))
    started: dict[str, int] = {}
    with _listener() as server:
        script = _standin(tmp_path, HOST_OS, server.getsockname()[1])
        bystander = subprocess.Popen([sys.executable, str(script), str(server.getsockname()[1]), "bystander"])
        try:
            stack = load_stack(STANDIN, tmp_path)
            role, pid, bystander_conn = _hello(server)
            assert (role, pid) == ("bystander", bystander.pid)
            up(stack)
            conns = {}
            for _ in range(2):
                role, pid, conn = _hello(server)
                started[role], conns[role] = pid, conn
            assert sorted(started) == ["child", "program"], started

            down(stack)
            assert _ended(conns["program"]), "the program still runs after down"
            assert _ended(conns["child"]), "the program's child still runs after down"
            bystander_conn.sendall(b"?")
            assert bystander_conn.recv(1) == b"!", "the bystander of the same image was stopped"
            assert bystander.poll() is None
        finally:
            for pid in started.values():
                try:
                    os.kill(pid, signal.SIGTERM)
                except OSError:
                    pass
            bystander.kill()
            bystander.wait()


def test_release_full_deselected_on_ubuntu(tmp_path):
    (tmp_path / "g8_07_collector.py").write_text(COLLECTOR, encoding="utf-8")
    out = tmp_path / "collected.json"
    env = {**os.environ, "SIMI_SITL_STACKS": "ardupilot", "COLLECTOR_OUT": str(out),
           "PYTHONPATH": os.pathsep.join(filter(None, [str(tmp_path), os.environ.get("PYTHONPATH")]))}
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", str(RELEASE_FULL), "--collect-only", "-q", "--rootdir",
         str(REPO / "parity" / "e2e"), "-p", "no:cacheprovider", "-p", "g8_07_collector"],
        cwd=REPO, env=env, capture_output=True, encoding="utf-8", errors="replace", check=False)
    assert out.is_file(), proc.stdout + proc.stderr
    seen = json.loads(out.read_text(encoding="utf-8"))
    assert seen["collected"] == [], seen
    assert seen["skipped"] == [], seen
    assert [nodeid.rpartition("/")[2] for nodeid in seen["deselected"]] == [RELEASE_TEST], seen
