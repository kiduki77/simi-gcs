"""The release scenario refuses before it touches a PC that did not opt in or already holds an install
(G8-07 RG1, RG2).

`release_full.run` drives a fake PC: a temp folder for `C:\\Program Files\\Simi GCS`, a scripted
`sc query`, and an `msiexec`, `sc stop` and wipe that only record that they were asked. A stack
that comes up or an observer that attaches is recorded the same way.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scenarios"))

import release_full  # noqa: E402
from release_full import SERVICE, ServiceState  # noqa: E402

from parity.sitl.cli import HarnessError  # noqa: E402

KEPT = b"operator data that must survive"


class Touched(Exception):
    """The scenario went past its guard."""


class FakePc:
    def __init__(self, install_dir: Path, service: ServiceState | None = None) -> None:
        self.install_dir = install_dir
        self._service = service
        self.asked: list[tuple] = []

    def service(self) -> ServiceState | None:
        return self._service

    def msiexec(self, action: str, log_name: str) -> int:
        self.asked.append(("msiexec", action))
        raise Touched(f"msiexec {action}")

    def stop_service(self) -> int:
        self.asked.append(("sc stop",))
        raise Touched("sc stop")

    def wipe(self) -> None:
        self.asked.append(("wipe",))
        raise Touched("wipe")

    def sitl(self, name: str):
        self.asked.append(("sitl up", name))
        raise Touched(f"stack {name} up")

    def observer(self, stack):
        self.asked.append(("observer",))
        raise Touched("observer")


def _refusal(pc: FakePc, env: dict[str, str], workdir: Path) -> str:
    with pytest.raises(HarnessError) as refused:
        release_full.run(pc, pc.sitl, pc.observer, env, workdir)
    assert pc.asked == [], f"the scenario touched the PC before refusing: {pc.asked}"
    return str(refused.value)


@pytest.mark.parametrize("opt_in", [None, "", "0", "true", "yes", " 1"])
def test_refuses_without_opt_in(tmp_path, opt_in):
    install_dir = tmp_path / "Simi GCS"
    env = {} if opt_in is None else {release_full.OPT_IN_ENV: opt_in}
    reason = _refusal(FakePc(install_dir), env, tmp_path / "work")
    assert release_full.OPT_IN_ENV in reason, reason
    assert not install_dir.exists(), "nothing was created"


@pytest.mark.parametrize("found", ["install folder", "service"])
def test_refuses_a_used_pc(tmp_path, found):
    install_dir = tmp_path / "Simi GCS"
    kept = install_dir / "var" / "gcs.db"
    service = None
    if found == "install folder":
        kept.parent.mkdir(parents=True)
        kept.write_bytes(KEPT)
    else:
        service = ServiceState("RUNNING", 4242, 0)
    reason = _refusal(FakePc(install_dir, service), {release_full.OPT_IN_ENV: "1"}, tmp_path / "work")
    if found == "install folder":
        assert str(install_dir) in reason, reason
        assert kept.read_bytes() == KEPT, "nothing was deleted"
    else:
        assert SERVICE in reason, reason
        assert not install_dir.exists(), "nothing was created"
