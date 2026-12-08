"""Missions and fences go up through the link manager and come back as planned.

For each case, ops-link's `mission_roundtrip` example uploads the planned items with
`LinkManager::upload_mission` or `upload_fence`, downloads them again, and prints the planned
items, the decoded items and the raw items it read. The raw items must equal what the independent
observer downloads from the flight controller, bit for bit. The decoded items must match the
planned ones within the old GCS's tolerances (dx-sky_gcs tests/e2e/mission_roundtrip_wire.py).
The vehicle is never armed, and the mission and fence are cleared at the end.

The PX4 cases are what lets `PX4_VERIFIED_RELEASES` in simi-mavlink list the pinned PX4 release.
"""

from __future__ import annotations

import json
import math
import shutil
import struct
import subprocess

import pytest

from parity.sitl.cli import REPO, selected_stack_names

CASES = {
    "ardupilot": ("core", "flow", "loiter", "roi_yaw", "fence"),
    "px4": ("core", "loiter", "fence"),
}
# The loiter radius (item 1, param3) is not stored the way it was sent.
UNCHECKED_PARAMS = {"loiter": {(1, 2)}}
NAV_COMMANDS = {16, 17, 19, 21, 22}
PARAM_ABS = 1e-2
COORD_ABS_E7 = 20
ALT_ABS_M = 0.5
# The first run compiles the example.
RUN_S = 900

STACKS = [name for name in selected_stack_names() if name in CASES]


def _f32(value: float | None) -> float:
    if value is None or math.isnan(value):
        return math.nan
    return struct.unpack("<f", struct.pack("<f", value))[0]


def _run(stack, sysid: int, case: str) -> dict:
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.fail("cargo is not on PATH; the round trip runs ops-link's example", pytrace=False)
    scheme, host, port = stack.server.split(":")
    assert scheme == "tcp", f"stack {stack.name} serves {stack.server}, not TCP"
    proc = subprocess.run(
        [cargo, "run", "--quiet", "-p", "ops-link", "--example", "mission_roundtrip", "--", host, port, str(sysid), case],
        cwd=REPO, capture_output=True, encoding="utf-8", errors="replace", timeout=RUN_S, check=False,
    )
    assert proc.returncode == 0, f"{case}: {proc.stderr.strip()}"
    return json.loads(proc.stdout.strip().splitlines()[-1])


def _wire_key(item: dict) -> tuple:
    params = tuple(struct.pack("<f", _f32(p)) for p in item["params"])
    return item["seq"], item["frame"], item["command"], params, item["x"], item["y"], struct.pack("<f", _f32(item["z"]))


def _observed_key(item) -> tuple:
    params = tuple(struct.pack("<f", p) for p in (item.param1, item.param2, item.param3, item.param4))
    return item.seq, item.frame, item.command, params, item.x, item.y, struct.pack("<f", item.z)


def _px4_stored(item: dict) -> dict:
    """What PX4 stores for a planned item (spec A-24): INT frames, NAV_TAKEOFF without pitch, current 0."""
    params = list(item["params"])
    if item["command"] == 22:
        params[0] = 0.0
    return {**item, "frame": {3: 6, 0: 5}.get(item["frame"], item["frame"]), "params": params, "current": 0}


def _param_close(expected: float, actual: float) -> bool:
    if math.isnan(expected):
        return math.isnan(actual) or actual == 0.0
    return abs(expected - actual) <= PARAM_ABS


def _mission_diff(case: str, logical: list[dict], decoded: list[dict]) -> list[str]:
    if len(logical) != len(decoded):
        return [f"{len(logical)} items planned, {len(decoded)} decoded"]
    unchecked = UNCHECKED_PARAMS.get(case, set())
    errors = []
    for i, (e, a) in enumerate(zip(logical, decoded, strict=True)):
        if e["command"] != a["command"]:
            errors.append(f"item {i}: command {e['command']} != {a['command']}")
            continue
        if e["command"] in NAV_COMMANDS and e["frame"] != a["frame"]:
            errors.append(f"item {i}: frame {e['frame']} != {a['frame']}")
        for field in ("current", "autocontinue"):
            if e[field] != a[field]:
                errors.append(f"item {i}: {field} {e[field]} != {a[field]}")
        for p, (pe, pa) in enumerate(zip(e["params"], a["params"], strict=True)):
            if (i, p) not in unchecked and not _param_close(_f32(pe), _f32(pa)):
                errors.append(f"item {i}: param{p + 1} {pe} != {pa}")
        if abs(e["x"] - a["x"]) > COORD_ABS_E7 or abs(e["y"] - a["y"]) > COORD_ABS_E7:
            errors.append(f"item {i}: position moved")
        if abs(e["z"] - a["z"]) > ALT_ABS_M:
            errors.append(f"item {i}: altitude {e['z']} != {a['z']}")
    return errors


@pytest.mark.parametrize("name", STACKS)
def test_uploads_read_back_as_planned(name, sitl, observer):
    stack = sitl(name)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.wait_heartbeat(sysid)
    try:
        for case in CASES[name]:
            result = _run(stack, sysid, case)
            observed = obs.fence_items(sysid) if result["kind"] == "fence" else obs.mission_items(sysid)
            assert [_wire_key(item) for item in result["wire"]] == [_observed_key(item) for item in observed], (
                f"{case}: the items the GCS read differ from what the observer read"
            )
            decoded = result["decoded"]
            assert isinstance(decoded, list), f"{case}: the read items did not decode: {decoded}"
            if result["kind"] == "fence":
                assert decoded == result["logical"], f"{case}: the fence read back differs"
            else:
                planned = [_px4_stored(i) for i in result["logical"]] if name == "px4" else result["logical"]
                errors = _mission_diff(case, planned, decoded)
                assert not errors, f"{case}: " + "; ".join(errors)
            print(f"{name} {case}: {len(result['wire'])} items stored and read back")
    finally:
        _run(stack, sysid, "clear")
    assert obs.mission_items(sysid) == [], "the mission was not cleared"
    assert obs.fence_items(sysid) == [], "the fence was not cleared"
