"""Dump three synthetic world capture sites with the old GCS survey profile numbers for each camera.

Each file is one site: its outline, the ground under it (level or falling north) and, for the building site, the
building. Each case is one camera at the site's target GSD. The old `build_survey_plan_inputs` gives the nadir and the
oblique pass a profile combination (G4-33) flies: the altitude, the line spacing and the trigger distance. The Rust
tests combine profiles over these sites and compare their grid passes with the old numbers.

Usage: python parity/fixtures/dump/world_capture.py [--out DIR]
"""

from __future__ import annotations

import argparse
from pathlib import Path

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture
from survey import CAMERAS

FRONT_OVERLAP = 0.8
SIDE_OVERLAP = 0.7
OBLIQUE_PITCH_DEG = -45.0
DEG_DIGITS = 9

# The sites sit north-east of the Rust tests' home (37.5, 127.44), inside their terrain tile.
SITES = {
    "open": {
        "site": [(37.5010, 127.4410), (37.5010, 127.4428), (37.5025, 127.4428), (37.5025, 127.4410)],
        "ground": {"kind": "level", "amsl_m": 100.0},
        "gsd_m_per_px": (0.02, 0.025, 0.03, 0.04),
        "buildings": [],
    },
    "slope": {
        "site": [(37.5010, 127.4410), (37.5010, 127.4425), (37.5024, 127.4430), (37.5026, 127.4412)],
        # 120 m lower one terrain post (1/120 degree) north of home's latitude.
        "ground": {"kind": "falls_north", "amsl_m": 100.0, "from_lat_deg": 37.5, "drop_m_per_deg": 14400.0},
        "gsd_m_per_px": (0.02, 0.025, 0.03, 0.04),
        "buildings": [],
    },
    "buildings": {
        "site": [(37.50046, 127.44132), (37.50046, 127.44336), (37.50190, 127.44336), (37.50190, 127.44132)],
        "ground": {"kind": "level", "amsl_m": 100.0},
        "gsd_m_per_px": (0.02, 0.025, 0.03, 0.04),
        # 30 m east by 20 m north, 20 m tall, drawn by the operator.
        "buildings": [
            {
                "footprint": [(37.50100, 127.44200), (37.50100, 127.44234), (37.50118, 127.44234), (37.50118, 127.44200)],
                "height_m": 20.0,
            }
        ],
    },
}


def point(lat: float, lon: float) -> dict[str, float]:
    return {"lat_deg": round(lat, DEG_DIGITS), "lon_deg": round(lon, DEG_DIGITS)}


def build_cases(name: str) -> list[dict]:
    from backend.missions.mission_planning.camera_spacing import CameraSpec
    from backend.missions.mission_planning.survey_profiles import SurveyProfile, build_survey_plan_inputs

    site = SITES[name]
    cases = []
    for n, camera in enumerate(CAMERAS):
        gsd = site["gsd_m_per_px"][n]
        spec = CameraSpec(
            sensor_width_mm=camera["sensor_width_mm"],
            sensor_height_mm=camera["sensor_height_mm"],
            focal_length_mm=camera["focal_length_mm"],
            image_width_px=camera["image_width_px"],
            image_height_px=camera["image_height_px"],
            front_overlap=FRONT_OVERLAP,
            side_overlap=SIDE_OVERLAP,
            label=camera["label"],
        )
        old = {}
        for kind, pitch in (("nadir", -90.0), ("oblique", OBLIQUE_PITCH_DEG)):
            profile = SurveyProfile(
                name=kind,
                camera=spec,
                target_gsd_m_per_px=gsd,
                min_altitude_m=1.0,
                max_altitude_m=10_000.0,
                gimbal_pitch_deg=pitch,
            )
            inputs = build_survey_plan_inputs(profile).value
            old[kind] = {
                "gimbal_pitch_deg": pitch,
                "altitude_m": inputs.altitude_m,
                "line_spacing_m": inputs.line_spacing_m,
                "trigger_distance_m": inputs.trigger_distance_m,
            }
        cases.append(
            {
                "camera": camera,
                "targets": {
                    "gsd_m_per_px": gsd,
                    "front_overlap": FRONT_OVERLAP,
                    "side_overlap": SIDE_OVERLAP,
                },
                "site": [point(lat, lon) for lat, lon in site["site"]],
                "ground": site["ground"],
                "buildings": [
                    {"footprint": [point(lat, lon) for lat, lon in b["footprint"]], "height_m": b["height_m"]}
                    for b in site["buildings"]
                ],
                "old": old,
            }
        )
    return cases


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "world_capture")
    args = parser.parse_args()
    commit = use_old_backend()
    from backend.missions.mission_planning.survey_profiles import altitude_for_gsd, build_survey_plan_inputs

    header = {
        "source": [source_of(altitude_for_gsd), source_of(build_survey_plan_inputs)],
        "commit": commit,
        "tolerance": {"metres": 0.001},
        "generated_by": {"script": "parity/fixtures/dump/world_capture.py", "seed": None},
    }
    for name in SITES:
        write_fixture(args.out / f"profiles_{name}.json", header, build_cases(name))


if __name__ == "__main__":
    main()
