"""Dump QGroundControl .plan export fixtures from the old GCS plan screen (qgc_plan_export.ts).

The old screen built the .plan file itself from the same expansion it uploaded. This dump runs that module in
place with Node (old_frontend.mjs) on plans made by mission_plan.py's generator. Each case carries the plan
twice, `old_plan` as the old screen stored it and `plan` as a Simi `MissionPlan` v1, plus the fences the
plan is flown under and the file the old screen wrote (or the reason it refused).

Usage: python parity/fixtures/dump/qgc_plan.py [--out DIR]
"""

from __future__ import annotations

import argparse
import os
import random
import shutil
import subprocess
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, use_old_backend, write_fixture
from mission_plan import BASE, Gen, add_jumps, add_survey, fences_for, merged_jump_targets, run_old_frontend, to_new_plan

SEED = 7101


def old_geofence(fence: dict[str, Any]) -> dict[str, Any]:
    return {
        "id": fence["name"], "name": fence["name"],
        "type": "inclusion" if fence["kind"] == "keep_in" else "exclusion",
        "area": [[vertex["lon"], vertex["lat"]] for vertex in fence["vertices"]], "vehicleIds": None,
    }


def build_cases(gen: Gen) -> list[tuple[dict[str, Any], str | None, list[dict[str, Any]], str]]:
    rng = gen.rng
    cases = []
    for _ in range(80):
        plan = gen.valid_plan(rng.choice((0, 0, 1, 2, 3)))
        category = "valid"
        if rng.random() < 0.4:
            add_survey(gen, plan, with_basis=rng.random() < 0.5)
            category = "survey"
        if rng.random() < 0.25:
            add_jumps(gen, plan)
            category = "jump"
        fences = fences_for(gen, plan) if rng.random() < 0.5 else []
        for lane in [lane["id"] for lane in plan["lanes"]] or [None]:
            cases.append((plan, lane, fences, category))
    no_home = {"commonStart": [gen.command("takeoff")], "lanes": [], "commonEnd": [gen.command("rtl")]}
    cases.append((no_home, None, [], "no_home"))
    return cases


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "mission")
    args = parser.parse_args(argv)
    commit = use_old_backend()
    old_root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))

    gen = Gen(random.Random(SEED))
    cases = build_cases(gen)
    vehicle = {"lat": BASE[0], "lon": BASE[1]}
    answers = run_old_frontend(old_root, {
        "expand": [],
        "validate": [{"plan": plan, "vehicle": vehicle} for plan, _, _, _ in cases],
        "qgc": [{"plan": plan, "laneId": lane, "geofences": [old_geofence(f) for f in fences]}
                for plan, lane, fences, _ in cases],
    })

    out = []
    for (plan, lane, fences, category), checked, exported in zip(cases, answers["validate"], answers["qgc"], strict=True):
        case: dict[str, Any] = {
            "category": category, "lane": lane,
            "plan": to_new_plan(plan, merged_jump_targets(checked["jumpTargets"]), [f["name"] for f in fences]),
            "old_plan": plan, "fences": fences,
        }
        if "rejected" in exported:
            case["rejected"] = exported["rejected"]
        else:
            case["file"] = exported["file"]
        out.append(case)

    node_version = subprocess.run([shutil.which("node") or "node", "--version"], capture_output=True, text=True,
                                  check=True).stdout.strip()
    write_fixture(args.out / "qgc_plan.json", {
        "source": ["frontend/src/plan/qgc_plan_export.ts exportQgcPlan"],
        "commit": commit, "tolerance": "exact",
        "generated_by": {"script": "parity/fixtures/dump/qgc_plan.py", "seed": SEED, "node": node_version},
    }, out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
