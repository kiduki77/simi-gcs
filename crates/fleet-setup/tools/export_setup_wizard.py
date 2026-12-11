"""Writes assets/setup-wizard.json and assets/airframe-baselines/*.json from the old GCS (spec FLT-34, FLT-35).

    python crates/fleet-setup/tools/export_setup_wizard.py [OLD_GCS]

OLD_GCS defaults to C:/workspace/01_company/gcs/old/dx-sky_gcs and must be a clean checkout of the pinned commit,
so the data matches what parity/fixtures/fleet/setup_wizard/preview.json was dumped from. The old repository stays
read-only: no bytecode is written there.

setup-wizard.json holds the question bank, the battery inputs, the rules that turn a safety answer into a parameter
value, and the safety parameter names. Ordered maps become lists, because the old code reads them in order.

A baseline's `match.vehicle_type` is dropped. The GCS keeps no MAV_TYPE for a vehicle whose profile resolved, and
a resolved profile is a multirotor, so every shipped baseline must name MAV_TYPE 2 (quadrotor) and its
`match.parameters`, kept in order as a list, pin the frame.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

PINNED = "5bd79025bcedf13f6cf532cebe77bb729cc9e802"
MAV_TYPE_QUADROTOR = 2

sys.dont_write_bytecode = True
OLD = Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("OLD_GCS", "C:/workspace/01_company/gcs/old/dx-sky_gcs"))
ASSETS = Path(__file__).resolve().parent.parent / "assets"


def git(*args: str) -> str:
    return subprocess.run(["git", "-C", str(OLD), *args], check=True, capture_output=True, text=True).stdout.strip()


if git("rev-parse", "HEAD") != PINNED or git("status", "--porcelain", "--untracked-files=no"):
    raise SystemExit(f"{OLD} must be a clean checkout of {PINNED}")

sys.path.insert(0, str(OLD))
from backend.contracts.safety_parameters import BLOCKED_NAMES, BLOCKED_PREFIXES  # noqa: E402
from backend.contracts.vehicle_setup_wizard import BATTERY_INPUTS, SAFETY_PARAMETER_RULES, WIZARD_QUESTIONS  # noqa: E402


def write(path: Path, document: object) -> None:
    path.write_text(json.dumps(document, indent=1, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {path}")


bank = {
    "questions": [
        {
            "key": question.key,
            "section": question.section,
            "options": list(question.options),
            "conditions": [{"question": c.question, "answers": list(c.answers)} for c in question.conditions],
            "firmware": list(question.firmware),
            "managed": question.managed,
        }
        for question in WIZARD_QUESTIONS
    ],
    "battery_inputs": [
        {
            "question": question,
            "firmware": firmware,
            "parameter": parameter,
            "min": low,
            "max": high,
            "unit": unit,
            "integer": integer,
        }
        for question, by_firmware in BATTERY_INPUTS.items()
        for firmware, (parameter, low, high, unit, integer) in by_firmware.items()
    ],
    "safety_rules": [
        {
            "question": question,
            "firmware": firmware,
            "candidates": [{"parameter": name, "values": [[option, value] for option, value in values.items()]} for name, values in rule],
        }
        for question, by_firmware in SAFETY_PARAMETER_RULES.items()
        for firmware, rule in by_firmware.items()
    ],
    "safety_parameters": {"prefixes": list(BLOCKED_PREFIXES), "names": sorted(BLOCKED_NAMES)},
}
write(ASSETS / "setup-wizard.json", bank)

out = ASSETS / "airframe-baselines"
out.mkdir(exist_ok=True)
for source in sorted((OLD / "backend" / "contracts" / "airframe_baselines").glob("*.json")):
    document = json.loads(source.read_text(encoding="utf-8"))
    match = document["match"]
    if match.pop("vehicle_type") != MAV_TYPE_QUADROTOR:
        raise SystemExit(f"{source.name}: only quadrotor baselines can be matched without MAV_TYPE")
    match["parameters"] = [[name, value] for name, value in match["parameters"].items()]
    write(out / source.name, document)
