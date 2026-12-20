"""Dump the old GCS oblique camera footprint and the altitude a target GSD needs.

Each case is a camera, the altitude a nadir photo of the target GSD needs (old `altitude_for_gsd`) and a gimbal pitch.
The old `oblique_footprint` gives the lower altitude that keeps the slant range, and the ground band an oblique photo
counts: its narrowest width, its depth, and how far ahead of the vehicle its middle lies. World capture (G4-08) plans
its oblique passes with the same numbers.

Usage: python parity/fixtures/dump/oblique.py [--out DIR]
"""

from __future__ import annotations

import argparse
import random
from pathlib import Path

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture
from survey import CAMERAS

SEED = 9034
CASES = 300
# The pitches world capture accepts for its obliques, ends included.
PITCH_DEG = (-80.0, -20.0)
GSD_M_PER_PX = (0.005, 0.05)


def build_cases(rng: random.Random) -> list[dict]:
    from backend.missions.mission_planning.camera_spacing import CameraSpec
    from backend.missions.mission_planning.oblique_camera_footprint import oblique_footprint
    from backend.missions.mission_planning.survey_profiles import altitude_for_gsd

    cases = []
    for n in range(CASES):
        camera = CAMERAS[n % len(CAMERAS)]
        spec = CameraSpec(
            sensor_width_mm=camera["sensor_width_mm"],
            sensor_height_mm=camera["sensor_height_mm"],
            focal_length_mm=camera["focal_length_mm"],
            image_width_px=camera["image_width_px"],
            image_height_px=camera["image_height_px"],
            front_overlap=0.8,
            side_overlap=0.7,
            label=camera["label"],
        )
        gsd = round(rng.uniform(*GSD_M_PER_PX), 5)
        pitch = PITCH_DEG[n % 2] if n < 8 else round(rng.uniform(*PITCH_DEG), 3)
        nadir = altitude_for_gsd(spec, gsd).value
        footprint = oblique_footprint(spec, nadir, pitch)
        cases.append(
            {
                "camera": camera,
                "gsd_m_per_px": gsd,
                "gimbal_pitch_deg": pitch,
                "nadir_altitude_m": nadir,
                "altitude_m": footprint.altitude_m,
                "across_m": footprint.across_m,
                "along_m": footprint.along_m,
                "ahead_m": footprint.ahead_m,
            }
        )
    return cases


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "survey")
    args = parser.parse_args()
    commit = use_old_backend()
    from backend.missions.mission_planning.oblique_camera_footprint import oblique_footprint
    from backend.missions.mission_planning.survey_profiles import altitude_for_gsd

    header = {
        "source": [source_of(altitude_for_gsd), source_of(oblique_footprint)],
        "commit": commit,
        "tolerance": {"metres": 0.001},
        "generated_by": {"script": "parity/fixtures/dump/oblique.py", "seed": SEED},
    }
    write_fixture(args.out / "oblique_footprint.json", header, build_cases(random.Random(SEED)))


if __name__ == "__main__":
    main()
