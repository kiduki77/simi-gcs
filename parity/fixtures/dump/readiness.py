"""Dump the old backend's alert thresholds, SYS_STATUS sensor reading, and failsafe parameter table.

Three case kinds, each from the old code itself:
- `alert`: one vehicle state through `AlertEvaluator._on_telemetry` with its default thresholds, from no alert
  standing. The result is which of `low_battery` and `gps_loss` it raised.
- `sensors`: SYS_STATUS present, enabled and health bitmasks through the old decoder's `_sensor_health_of`.
- `failsafe_rule`: the setup wizard's `SAFETY_PARAMETER_RULES` rows for the link-loss and low-battery failsafes.

Usage: python parity/fixtures/dump/readiness.py [--out DIR]
"""

from __future__ import annotations

import argparse
import asyncio
import os
import random
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

os.environ.setdefault("MAVLINK20", "1")

from common import (
    FIXTURES_DIR,
    package_versions,
    source_of,
    use_old_backend,
    write_fixture,
)

SEED = 1912
SENSOR_BITS = (1, 2, 4, 8, 32, 65536, 2097152, 268435456)
BATTERY_EDGES = (None, 0.0, 5.0, 19.0, 19.5, 19.99, 20.0, 20.01, 21.0, 24.0, 25.0, 50.0, 100.0)
FIX_TYPES = (None, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9)


class OneVehicleStore:
    def __init__(self, state: Any) -> None:
        self._state = state

    def get(self, vehicle_id: int) -> Any:
        return self._state if vehicle_id == self._state.vehicle_id else None


def alert_case(evaluator_type: Any, battery: float | None, fix: int | None) -> dict[str, Any]:
    state = SimpleNamespace(vehicle_id=1, armed=False, battery_remaining=battery, gps_fix_type=fix)
    evaluator = evaluator_type(OneVehicleStore(state))
    event = SimpleNamespace(telemetry=SimpleNamespace(vehicle_id=1, t_mono=1.0))
    asyncio.run(evaluator._on_telemetry(event))
    raised = sorted(str(alert.kind) for alert in evaluator.active())
    return {"kind": "alert", "battery_remaining": battery, "gps_fix_type": fix, "raised": raised}


def sensor_case(health_of: Any, present: int, enabled: int, health: int) -> dict[str, Any]:
    msg = SimpleNamespace(onboard_control_sensors_present=present, onboard_control_sensors_enabled=enabled,
                          onboard_control_sensors_health=health)
    states = {sensor.name: sensor.state for sensor in health_of(msg)}
    return {"kind": "sensors", "present": present, "enabled": enabled, "health": health, "states": states}


def sensor_masks(rng: random.Random) -> list[tuple[int, int, int]]:
    masks = []
    for bit in SENSOR_BITS:
        for combo in range(8):
            masks.append(tuple(bit if combo & (1 << i) else 0 for i in range(3)))
    every = sum(SENSOR_BITS)
    for _ in range(100):
        masks.append(tuple(rng.getrandbits(32) & every for _ in range(3)))
    return masks


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "telemetry")
    args = parser.parse_args()
    commit = use_old_backend()

    from backend.contracts.vehicle_setup_wizard import SAFETY_PARAMETER_RULES
    from backend.telemetry.mavlink_telemetry_decoder import _sensor_health_of
    from backend.telemetry.vehicle_alerts import AlertEvaluator

    rng = random.Random(SEED)
    batteries = [*BATTERY_EDGES, *(round(rng.uniform(0.0, 100.0), 2) for _ in range(40))]
    cases = [alert_case(AlertEvaluator, battery, fix) for battery in batteries for fix in FIX_TYPES]
    cases += [sensor_case(_sensor_health_of, *masks) for masks in sensor_masks(rng)]
    for rule in ("gcs_loss_action", "low_battery_action"):
        for firmware, candidates in sorted(SAFETY_PARAMETER_RULES[rule].items()):
            for param, values in candidates:
                cases.append({"kind": "failsafe_rule", "rule": rule, "firmware": firmware, "param": param,
                              "values": values})
    header = {
        "source": [source_of(f) for f in (AlertEvaluator._on_telemetry, _sensor_health_of)]
        + ["backend.contracts.vehicle_setup_wizard.SAFETY_PARAMETER_RULES"],
        "commit": commit,
        "tolerance": {"discrete": "exact"},
        "generated_by": {"script": "parity/fixtures/dump/readiness.py", "seed": SEED,
                         "packages": package_versions("pymavlink")},
    }
    write_fixture(args.out / "readiness.json", header, cases)
    print(f"wrote {len(cases)} cases to {args.out / 'readiness.json'}", file=sys.stderr)


if __name__ == "__main__":
    main()
