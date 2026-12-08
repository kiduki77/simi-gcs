"""Fixtures every scenario gets.

`sitl(name)` brings a stack from parity/sitl/stacks up once per session and
returns it; stacks this session started go down at the end (set SIMI_SITL_KEEP=1
to leave them). `observer(stack)` attaches an independent observer to the
stack's own mavp2p output. A missing precondition fails the test with its reason.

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
from parity.sitl.cli import HarnessError, Stack, down, load_stack, selected_stack_names, stack_names, up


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

    def bring_up(name: str) -> Stack:
        if name in ready:
            return ready[name]
        try:
            stack = load_stack(name)
            result = up(stack)
        except HarnessError as error:
            reason = str(error)
        else:
            print(f"{name}: containers {result.containers_s:.1f} s, ready {result.ready_s:.1f} s")
            if not result.was_up:
                started.append(stack)
            ready[name] = stack
            return stack
        pytest.fail(reason, pytrace=False)

    yield bring_up
    if not os.environ.get("SIMI_SITL_KEEP"):
        for stack in started:
            down(stack)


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
