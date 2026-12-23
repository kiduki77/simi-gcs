from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

DUMP_DIR = Path(__file__).resolve().parents[1] / "dump"
DUMPS = {
    "geo.py": ("tm_pairs.json", "fence_clamp.json"),
    "float_repr.py": ("float_repr.json",),
    "jcs.py": ("jcs.json",),
    "mavlink.py": ("modes.json", "commands.json", "params.json"),
    "mission.py": ("mission_codec.json",),
    "mission_plan.py": ("plan_expand.json", "plan_validate.json"),
    "qgc_plan.py": ("qgc_plan.json",),
    "survey.py": ("area.json", "split.json", "separation.json"),
    "oblique.py": ("oblique_footprint.json",),
    "world_capture.py": ("profiles_open.json", "profiles_slope.json", "profiles_buildings.json"),
    "fleet_survey.py": ("fleet_run.json",),
    "corridor.py": ("corridor.json",),
    "accounts.py": ("scrypt.json",),
    "drone_release.py": ("drone_release.json",),
    "telemetry.py": ("merge.json",),
    "readiness.py": ("readiness.json",),
    "terrain.py": ("elevations.json", "glo30_N37E127.tif", "area_lzw_nodata.tif", "int16_tiled.tif"),
    "fleet_readiness.py": ("fleet_readiness.json",),
    "fleet_ai_status.py": ("ai_status.json",),
    "assistant_speech.py": ("speech_mel.json",),
    "setup_wizard.py": ("preview.json",),
    "sortie_review.py": ("terrain_clearance.json", "inefficiency.json"),
    "judgment_geometry.py": ("judgment_geometry.json",),
    "judgment_ledger.py": ("judgment_ledger.json",),
    "judgment_ground_photos.py": ("judgment_ground_photos.json",),
    "judgment_assembly.py": ("judgment_assembly.json",),
    "backup_bundle.py": ("sealed.json",),
}


def _dump(script: str, out: Path) -> None:
    subprocess.run([sys.executable, str(DUMP_DIR / script), "--out", str(out)], check=True)


@pytest.mark.needs_old_repo
def test_dump_is_deterministic(tmp_path: Path) -> None:
    for script, files in DUMPS.items():
        first, second = tmp_path / script / "1", tmp_path / script / "2"
        _dump(script, first)
        _dump(script, second)
        for name in files:
            a, b = (first / name).read_bytes(), (second / name).read_bytes()
            assert a, f"{script} wrote an empty {name}"
            assert a == b, f"{script} wrote different bytes for {name} on a second run"
