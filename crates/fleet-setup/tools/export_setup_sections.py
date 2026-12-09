"""Writes assets/setup-sections.json from the old GCS setup catalog (spec FLT-29).

    python crates/fleet-setup/tools/export_setup_sections.py [OLD_GCS]

OLD_GCS defaults to C:/workspace/01_company/gcs/old/dx-sky_gcs. The old repository stays
read-only: no bytecode is written there.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

sys.dont_write_bytecode = True
OLD = Path(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("OLD_GCS", "C:/workspace/01_company/gcs/old/dx-sky_gcs"))
OUT = Path(__file__).resolve().parent.parent / "assets" / "setup-sections.json"

sys.path.insert(0, str(OLD))
from backend.contracts.vehicle_setup_catalog import SETUP_CATALOG  # noqa: E402

catalog = {
    "sections": [
        {
            "key": section.key,
            "groups": [
                {
                    "key": group.key,
                    "items": [
                        {"key": item.key, "ardupilot": list(item.ardupilot), "px4": list(item.px4)}
                        for item in group.items
                    ],
                }
                for group in section.groups
            ],
        }
        for section in SETUP_CATALOG
    ]
}
OUT.write_text(json.dumps(catalog, indent=1) + "\n", encoding="utf-8", newline="\n")
print(f"wrote {OUT}")
