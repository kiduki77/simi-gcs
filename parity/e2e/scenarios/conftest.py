"""Fixtures every scenario gets.

`sitl(name)` brings a stack from parity/sitl/stacks up once per session and
returns it; stacks this session started go down at the end (set SIMI_SITL_KEEP=1
to leave them). Stacks on the same host ports take turns: bringing one up takes
the other down first. A stack with `virtual_rc = true` gets a virtual RC transmitter
for the rest of the session, and `virtual_rc(stack)` returns it. A stack with
`rtk_gps = true` gets its RTK receiver from before it boots until it goes down, and
`rtk_gps(stack)` returns it. `observer(stack)`
attaches an independent observer to the stack's own mavp2p output. A missing
precondition fails the test with its reason.

    def test_vehicle_arms(sitl, observer):
        stack = sitl("ardupilot")
        obs = observer(stack)
        ...  # drive simi-gcs over HTTP and WS
        obs.wait_until(lambda: obs.armed(1), ARM_S, "sysid 1 armed")
"""

from __future__ import annotations

import os
from collections.abc import Callable, Iterator

import pytest

from parity.observer.observer import Observer
from parity.observer.rtk_gps import RtkGps
from parity.observer.virtual_rc import VirtualRc
from parity.sitl.cli import HarnessError, Stack, down, load_stack, selected_stack_names, stack_names, up

# One virtual RC per stack that asks for it, streaming from the moment the stack is up until the
# session ends (G4-22 K12).
_VIRTUAL_RC: dict[str, VirtualRc] = {}
# One simulated RTK receiver per stack that asks for it. It listens before the stack boots, so PX4
# has its GNSS from the first ground truth sample it sends.
_RTK_GPS: dict[str, RtkGps] = {}


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    """A test parametrized by stack `name` runs only for the stacks SIMI_SITL_STACKS selects. The rest
    are deselected, which pytest reports, rather than skipped, which the runner counts as failure."""
    unselected = set(stack_names()) - set(selected_stack_names())
    keep, drop = [], []
    for item in items:
        callspec = getattr(item, "callspec", None)
        (drop if callspec and callspec.params.get("name") in unselected else keep).append(item)
    if drop:
        config.hook.pytest_deselected(items=drop)
        items[:] = keep


@pytest.fixture(scope="session")
def sitl() -> Iterator[Callable[[str], Stack]]:
    ready: dict[str, Stack] = {}
    started: list[Stack] = []

    def take_down(stack: Stack) -> None:
        """Two stacks on the same host ports never run at once, whatever SIMI_SITL_KEEP says."""
        if rc := _VIRTUAL_RC.pop(stack.name, None):
            rc.close()
        if gps := _RTK_GPS.pop(stack.name, None):
            gps.close()
        down(stack)
        del ready[stack.name]
        if stack in started:
            started.remove(stack)

    def bring_up(name: str) -> Stack:
        if name in ready:
            return ready[name]
        try:
            stack = load_stack(name)
            for other in [s for s in ready.values() if set(s.host_ports) & set(stack.host_ports)]:
                take_down(other)
            if stack.rtk_gps and name not in _RTK_GPS:
                [sysid] = stack.sysids
                _RTK_GPS[name] = RtkGps(sysid)
            result = up(stack)
        except HarnessError as error:
            if gps := _RTK_GPS.pop(name, None):
                gps.close()
            reason = str(error)
        else:
            print(f"{name}: containers {result.containers_s:.1f} s, ready {result.ready_s:.1f} s")
            if not result.was_up:
                started.append(stack)
            if stack.virtual_rc and stack.observer is not None:
                _VIRTUAL_RC[name] = VirtualRc(stack.observer, stack.sysids)
            ready[name] = stack
            return stack
        pytest.fail(reason, pytrace=False)

    yield bring_up
    for rc in _VIRTUAL_RC.values():
        rc.close()
    _VIRTUAL_RC.clear()
    for gps in _RTK_GPS.values():
        gps.close()
    _RTK_GPS.clear()
    if not os.environ.get("SIMI_SITL_KEEP"):
        for stack in started:
            down(stack)


@pytest.fixture
def virtual_rc() -> Callable[[Stack], VirtualRc]:
    """The stack's virtual RC. A scenario that pauses it resumes it before it ends."""

    def of(stack: Stack) -> VirtualRc:
        rc = _VIRTUAL_RC.get(stack.name)
        if rc is None:
            pytest.fail(f"stack {stack.name} streams no virtual RC (virtual_rc = true)", pytrace=False)
        return rc

    return of


@pytest.fixture
def rtk_gps() -> Callable[[Stack], RtkGps]:
    """The stack's simulated RTK receiver."""

    def of(stack: Stack) -> RtkGps:
        gps = _RTK_GPS.get(stack.name)
        if gps is None:
            pytest.fail(f"stack {stack.name} has no simulated RTK receiver (rtk_gps = true)", pytrace=False)
        return gps

    return of


@pytest.fixture
def observer() -> Iterator[Callable[[Stack], Observer]]:
    attached: list[Observer] = []

    def attach(stack: Stack) -> Observer:
        if stack.observer is None:
            pytest.fail(f"stack {stack.name} has no MAVLink observer endpoint", pytrace=False)
        obs = Observer(stack.observer)
        attached.append(obs)
        return obs

    yield attach
    for obs in attached:
        obs.close()
