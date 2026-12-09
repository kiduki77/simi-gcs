"""Dump corridor planner fixtures from the old GCS.

Each case goes through the old `MissionService.plan` with the `corridor_survey` template, as the old plan request sent
it. Photo points are where the old `photo_coverage` places a photo along the planned route. Each case carries the
request as a Simi `/missions/survey/corridor` body.

Usage: python parity/fixtures/dump/corridor.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, use_old_backend, write_fixture
from survey import CAMERAS, DEGREE_TOLERANCE, METRIC_TOLERANCE_M, M_PER_DEG_LAT, Gen, Old, _deg, old_request, point

SEED = 9025
CASES = 320


class LineGen:
    def __init__(self, gen: Gen) -> None:
        self.gen = gen
        self.rng = gen.rng

    def walk(self, lengths: list[float], turns: list[float]) -> list[tuple[float, float]]:
        """A centreline from a random site: one length per segment, one turn (degrees, left positive) per inner
        vertex. Vertices as (lon, lat)."""
        lon0, lat0 = self.gen.site()
        m_per_deg_lon = M_PER_DEG_LAT * math.cos(math.radians(lat0))
        heading = self.rng.uniform(0, 2 * math.pi)
        x = y = 0.0
        out = [(lon0, lat0)]
        for i, length in enumerate(lengths):
            if i > 0:
                heading += math.radians(turns[i - 1])
            x += length * math.cos(heading)
            y += length * math.sin(heading)
            out.append((lon0 + x / m_per_deg_lon, lat0 + y / M_PER_DEG_LAT))
        return [(_deg(lon), _deg(lat)) for lon, lat in out]

    def line(self, kind: str) -> list[tuple[float, float]]:
        rng = self.rng
        sign = lambda: rng.choice((-1, 1))  # noqa: E731
        if kind == "straight":
            return self.walk([rng.uniform(30, 2000)], [])
        if kind == "gentle":
            n = rng.randint(2, 7)
            return self.walk([rng.uniform(60, 600) for _ in range(n)], [sign() * rng.uniform(0, 45) for _ in range(n)])
        if kind == "sharp":
            n = rng.randint(2, 5)
            return self.walk([rng.uniform(80, 600) for _ in range(n)], [sign() * rng.uniform(45, 150) for _ in range(n)])
        if kind == "zigzag":
            n = rng.randint(3, 7)
            first = sign()
            return self.walk([rng.uniform(60, 400) for _ in range(n)],
                             [first * (-1) ** i * rng.uniform(30, 120) for i in range(n)])
        if kind == "dense":
            n = rng.randint(6, 30)
            return self.walk([rng.uniform(0.3, 5) for _ in range(n)], [sign() * rng.uniform(0, 12) for _ in range(n)])
        if kind == "hairpin":
            return self.walk([rng.uniform(100, 300), rng.uniform(10, 60), rng.uniform(100, 300)],
                             [sign() * rng.uniform(80, 95)] * 2)
        if kind == "short_leg":
            turn = sign() * rng.uniform(40, 120)
            return self.walk([rng.uniform(150, 400), rng.uniform(2, 15), rng.uniform(150, 400)],
                             [turn, turn * rng.uniform(0.5, 1.2)])
        raise ValueError(kind)


def body(centerline: list[tuple[float, float]], width: float, pattern: dict[str, Any]) -> dict[str, Any]:
    return {"centerline": [point(lon, lat) for lon, lat in centerline], "width_m": width, "alt_frame": "relative",
            "pattern": pattern}


def corridor_request(mission_id: str, centerline: list[tuple[float, float]], width: float,
                     pattern: dict[str, Any]) -> dict[str, Any]:
    request = old_request(mission_id, centerline, 0.0, pattern)
    params = request["params"]
    params["centerline"] = params.pop("polygon")
    del params["angle_deg"]
    params["corridor_width_m"] = width
    request["template"] = "corridor_survey"
    return request


def plan(old: Old, mission_id: str, centerline: list[tuple[float, float]], width: float,
         pattern: dict[str, Any]) -> dict[str, Any]:
    request = old.MissionPlanRequest(**corridor_request(mission_id, centerline, width, pattern))
    result = old.service.plan(request)
    if isinstance(result, old.Err):
        return {"outcome": "rejected", "code": result.error.code, "detail": result.error.message}
    planned = old.planned(result.value.mission, pattern, result.value)
    planned["pass_count"] = max(1, math.ceil(width / planned["line_spacing_m"]))
    return planned


CATEGORIES = (
    # (category, count, width range m)
    ("straight", 50, (10, 200)),
    ("gentle", 80, (10, 200)),
    ("sharp", 50, (10, 150)),
    ("zigzag", 30, (10, 120)),
    ("dense", 25, (10, 120)),
    ("hairpin", 20, (20, 200)),
    ("short_leg", 25, (20, 200)),
)


def cases(gen: Gen, old: Old) -> list[dict[str, Any]]:
    rng = gen.rng
    lines = LineGen(gen)
    out: list[dict[str, Any]] = []

    def add(category: str, centerline: list[tuple[float, float]], width: float, pattern: dict[str, Any]) -> None:
        out.append({"category": category, "input": body(centerline, width, pattern),
                    "result": plan(old, f"corridor-{len(out) + 1}", centerline, width, pattern)})

    for category, count, widths in CATEGORIES:
        for _ in range(count):
            add(category, lines.line(category), round(rng.uniform(*widths), 2), gen.pattern())

    spacing = {"kind": "spacing", "alt_m": 60.0, "line_spacing_m": 20.0, "photo_distance_m": None}
    lon, lat = 127.3845, 36.3504
    straight = lines.walk([400.0], [])
    bent = lines.walk([300.0, 300.0], [70.0])
    add("too_large", bent, 200.0, spacing | {"line_spacing_m": 0.5})
    add("too_large", lines.walk([200.0] * 10, [20.0, -20.0] * 5), 150.0, spacing | {"line_spacing_m": 3.0})
    add("too_large", straight, 600.0, spacing | {"line_spacing_m": 1.6, "photo_distance_m": 10.0})
    add("invalid_value", straight, 0.0, spacing)
    add("invalid_value", straight, 50.0, spacing | {"line_spacing_m": 0.0})
    add("invalid_value", straight, 50.0, spacing | {"alt_m": -5.0})
    add("invalid_value", straight, 50.0, spacing | {"photo_distance_m": 0.0})
    camera = {"kind": "camera", "camera": dict(CAMERAS[1]), "overlap": {"front": 0.8, "side": 0.7},
              "height": {"kind": "gsd", "m_per_px": 0.2, "min_alt_m": 20.0, "max_alt_m": 120.0}}
    add("gsd_out_of_range", straight, 50.0, camera)
    add("invalid_value", straight, 50.0, camera | {"overlap": {"front": 1.0, "side": 0.7},
                                                   "height": {"kind": "altitude", "alt_m": 60.0}})
    add("invalid_centerline", [(lon, lat)], 50.0, spacing)
    add("invalid_centerline", [(lon, lat), (_deg(lon + 0.000005), lat)], 50.0, spacing)
    add("invalid_centerline", [(lon, lat), (_deg(lon + 0.002), _deg(lat + 0.002)), (_deg(lon + 0.002), lat),
                               (lon, _deg(lat + 0.002))], 50.0, spacing)
    add("closed", [(lon, lat), (_deg(lon + 0.003), lat), (_deg(lon + 0.003), _deg(lat + 0.003)), (lon, lat)], 40.0,
        spacing)
    add("collapse", lines.walk([300.0, 300.0], [175.0]), 120.0, spacing)
    add("collapse", lines.walk([300.0, 30.0, 300.0], [80.0, 80.0]), 160.0, spacing)
    while len(out) < CASES:
        add("gentle", lines.line("gentle"), round(rng.uniform(10, 200), 2), gen.pattern())
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "corridor")
    args = parser.parse_args(argv)
    commit = use_old_backend()
    old = Old()
    gen = Gen(random.Random(SEED))
    corridor = cases(gen, old)

    from pyproj import proj_version_str
    from shapely import geos_version_string

    generated_by = {"script": "parity/fixtures/dump/corridor.py", "seed": SEED, "PROJ": proj_version_str,
                    "GEOS": geos_version_string, **package_versions("pyproj", "shapely", "numpy")}
    tolerance = {"degrees": DEGREE_TOLERANCE, "metres": METRIC_TOLERANCE_M, "counts": "exact", "codes": "exact"}
    write_fixture(args.out / "corridor.json", {"source": [old.sources[0], old.sources[2]], "commit": commit,
                                               "tolerance": tolerance, "generated_by": generated_by}, corridor)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
