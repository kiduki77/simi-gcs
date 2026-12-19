"""Dump corridor planner fixtures from the old GCS.

Each case goes through the old `MissionService.plan` with the `corridor_survey` template, as the old plan request sent
it. Photo points are where the old `photo_coverage` places a photo along the planned route. Each case carries the
request as a Simi `/missions/survey/corridor` body.

The `hostile` cases come from a fuzz of lines drawn to break the offset: saw teeth, dense micro-steps, spirals,
near-closed squares, hairpins and wild multi-scale walks. Each draw is one pass offset; the corridor is as wide as needed
to fly it as its outermost pass. Of the HOSTILE_DRAWS draws the fixture keeps every HOSTILE_STRIDE-th one and every one
where Simi and the old planner disagreed when this generator was written (HOSTILE_DIFFERED).

Usage: python parity/fixtures/dump/corridor.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from pathlib import Path
from typing import Any

from pyproj import Transformer
from shapely.geometry import LineString

from common import FIXTURES_DIR, package_versions, use_old_backend, write_fixture
from survey import CAMERAS, DEGREE_TOLERANCE, METRIC_TOLERANCE_M, M_PER_DEG_LAT, Gen, Old, _deg, old_request, point

SEED = 9025
CASES = 320
HOSTILE_SEED = 7
HOSTILE_DRAWS = 20000
HOSTILE_STRIDE = 50
HOSTILE_DIFFERED = (
    165, 177, 379, 736, 752, 870, 1001, 1138, 1247, 1284, 1363, 1375, 1392, 1712, 1779, 2200, 2291, 2313, 2374,
    2468, 2472, 2502, 2558, 2593, 3119, 3509, 3510, 3530, 3534, 3766, 3777, 3937, 3961, 4079, 4213, 4447, 4514,
    4763, 4790, 4865, 4944, 5107, 5151, 5226, 5367, 5411, 5496, 5520, 5630, 6337, 6444, 6952, 6987, 7220, 7221,
    7486, 7562, 7708, 7751, 7757, 8100, 8186, 8209, 8246, 8324, 8408, 8507, 8584, 8591, 8987, 9241, 9275, 9378,
    9535, 9678, 9808, 9924, 10067, 10224, 10253, 10416, 10461, 10474, 10637, 10658, 10827, 10835, 10852, 11022,
    11029, 11085, 11223, 11264, 11295, 11359, 11525, 11759, 11908, 12165, 12262, 12273, 12613, 12638, 12826, 12908,
    12984, 13046, 13069, 13113, 13302, 13326, 13579, 13682, 13756, 13828, 13838, 13924, 14214, 14373, 14491, 14496,
    14542, 14546, 14582, 14599, 14799, 14858, 15040, 15169, 15224, 15294, 15295, 15368, 15504, 15587, 15702, 15870,
    15876, 15955, 16201, 16280, 16382, 16897, 16955, 17048, 17081, 17272, 17337, 17435, 17536, 17630, 17933, 18258,
    18318, 18341, 18714, 18715, 18745, 18967, 19069, 19268, 19937, 19982,
)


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


class HostileGen:
    """Lines on UTM-K (EPSG:5179) around Seoul, with a pass offset and spacing each."""

    X0, Y0 = 960_000.0, 1_950_000.0

    def __init__(self) -> None:
        self.rng = random.Random(HOSTILE_SEED)

    def walk(self, lengths: list[float], turns: list[float]) -> list[tuple[float, float]]:
        rng = self.rng
        heading = rng.uniform(0, 2 * math.pi)
        x, y = self.X0 + rng.uniform(-1e4, 1e4), self.Y0 + rng.uniform(-1e4, 1e4)
        out = [(x, y)]
        for i, length in enumerate(lengths):
            if i:
                heading += math.radians(turns[i - 1])
            x += length * math.cos(heading)
            y += length * math.sin(heading)
            out.append((x, y))
        return out

    def line(self, kind: str) -> list[tuple[float, float]]:
        rng = self.rng
        n = rng.randint(2, 40)
        if kind == "wild":
            return self.walk([10 ** rng.uniform(-1, 2.7) for _ in range(n)], [rng.uniform(-179, 179) for _ in range(n)])
        if kind == "sharp":
            return self.walk([rng.uniform(5, 300) for _ in range(n)],
                             [rng.choice((-1, 1)) * rng.uniform(120, 179.5) for _ in range(n)])
        if kind == "saw":
            return self.walk([rng.uniform(0.2, 3) for _ in range(n)], [(-1) ** i * rng.uniform(60, 170) for i in range(n)])
        if kind == "spiral":
            return self.walk([rng.uniform(5, 60) * (1 + i * 0.1) for i in range(n)], [rng.uniform(20, 60)] * n)
        if kind == "hairpin":
            gap = 10 ** rng.uniform(-0.5, 2)
            turn = rng.choice((-1, 1)) * rng.uniform(85, 95)
            return self.walk([rng.uniform(50, 300), gap, rng.uniform(50, 300)], [turn, turn * rng.uniform(0.9, 1.1)])
        if kind == "dense":
            return self.walk([rng.uniform(0.05, 2) for _ in range(n)], [rng.uniform(-25, 25) for _ in range(n)])
        if kind == "nearclosed":
            return self.walk([100, 100, 100, rng.uniform(95, 99.9)], [90, 90, 90])
        raise ValueError(kind)

    def draws(self) -> list[tuple[str, list[tuple[float, float]], float, float]]:
        """(kind, metric line, offset, spacing) per draw. Lines that cross themselves or are under 1 m are drawn again."""
        rng = self.rng
        kinds = ["wild", "sharp", "saw", "spiral", "hairpin", "dense", "nearclosed"]
        out = []
        while len(out) < HOSTILE_DRAWS:
            kind = rng.choice(kinds)
            line = self.line(kind)
            center = LineString(line)
            if not center.is_simple or center.length < 1:
                continue
            spacing = 10 ** rng.uniform(-0.5, 2)
            offset = rng.choice((-1, 1)) * rng.choice((0.5, 1, 1.5, 2, 3, 4)) * spacing
            out.append((kind, line, offset, spacing))
        return out


def body(survey_id: str, centerline: list[tuple[float, float]], width: float,
         pattern: dict[str, Any]) -> dict[str, Any]:
    return {"survey_id": survey_id, "centerline": [point(lon, lat) for lon, lat in centerline], "width_m": width,
            "alt_frame": "relative", "pattern": pattern}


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
        survey_id = f"corridor-{len(out) + 1}"
        out.append({"category": category, "input": body(survey_id, centerline, width, pattern),
                    "result": plan(old, survey_id, centerline, width, pattern)})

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

    to_wgs84 = Transformer.from_crs(5179, 4326, always_xy=True)
    keep = set(HOSTILE_DIFFERED)
    for draw, (kind, line, offset, step) in enumerate(HostileGen().draws()):
        if draw % HOSTILE_STRIDE and draw not in keep:
            continue
        centerline = [(_deg(lon), _deg(lat)) for lon, lat in (to_wgs84.transform(x, y) for x, y in line)]
        add("hostile", centerline, 2 * abs(offset) + step, spacing | {"alt_m": 50.0, "line_spacing_m": step})
        out[-1]["hostile"] = {"draw": draw, "kind": kind}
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
