"""Dump geo fixtures from the old backend: 4326<->5179 point pairs and goto fence clamp cases.

Usage: python parity/fixtures/dump/geo.py [--out DIR]
"""

from __future__ import annotations

import argparse
import asyncio
import math
import random
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 5179
TM_FORWARD = 1000
TM_INVERSE = 1000
DEG_DIGITS = 9
METRIC_DIGITS = 3

# Korea's extent, Dokdo and Baengnyeong-do included.
KOREA_LON = (124.5, 131.9)
KOREA_LAT = (33.0, 38.7)
KOREA_X = (740_000.0, 1_350_000.0)
KOREA_Y = (1_460_000.0, 2_090_000.0)
# Fences sit over the mainland, where operations happen.
FENCE_LON = (126.5, 129.0)
FENCE_LAT = (34.8, 37.8)

TM_ANCHORS = (
    (127.5, 38.0),  # UTM-K false origin, (1000000, 2000000)
    (126.978, 37.5665),
    (126.5312, 33.4996),
    (131.8697, 37.2412),
    (124.7155, 37.967),
    (126.2672, 33.1167),
)
TM_INVERSE_ANCHORS = ((1_000_000.0, 2_000_000.0),)

# 1 mm in degrees of latitude is about 9e-9. 1e-8 is about 1.1 mm in latitude and 0.9 mm in longitude at 38N.
DEGREE_TOLERANCE = 1e-8
METRIC_TOLERANCE_M = 0.001

# Cases keep this far from a decision line (margin line, 1 m travel threshold) so that a port within
# tolerance cannot land on the other side of it.
DECISION_CLEARANCE_M = 0.01


def _ll(lon: float, lat: float) -> dict[str, float]:
    return {"lat": round(lat, DEG_DIGITS), "lon": round(lon, DEG_DIGITS)}


def tm_cases(rng: random.Random, to_metric: Any, from_metric: Any) -> list[dict[str, Any]]:
    forward = list(TM_ANCHORS)
    forward += [(rng.uniform(*KOREA_LON), rng.uniform(*KOREA_LAT)) for _ in range(TM_FORWARD - len(forward))]
    inverse = list(TM_INVERSE_ANCHORS)
    inverse += [(rng.uniform(*KOREA_X), rng.uniform(*KOREA_Y)) for _ in range(TM_INVERSE - len(inverse))]

    cases = []
    for lon, lat in forward:
        lon, lat = round(lon, DEG_DIGITS), round(lat, DEG_DIGITS)
        x, y = to_metric((lon, lat))
        cases.append({"fn": "to_metric", "lon": lon, "lat": lat, "x": x, "y": y})
    for x, y in inverse:
        x, y = round(x, METRIC_DIGITS), round(y, METRIC_DIGITS)
        lon, lat = from_metric((x, y))
        cases.append({"fn": "from_metric", "x": x, "y": y, "lon": lon, "lat": lat})
    return cases


@dataclass(frozen=True)
class Frame:
    """A rotated local metric frame. u runs toward the fence side the case is built against."""

    cx: float
    cy: float
    cos: float
    sin: float

    def at(self, u: float, v: float) -> tuple[float, float]:
        return (self.cx + u * self.cos - v * self.sin, self.cy + u * self.sin + v * self.cos)


@dataclass(frozen=True)
class FenceSpec:
    name: str
    kind: str
    vertices: list[dict[str, float]]
    vehicle_ids: list[int] | None = None


@dataclass(frozen=True)
class ClampSpec:
    category: str
    fences: list[FenceSpec]
    frm: dict[str, float] | None
    to: dict[str, float]
    vehicle_id: int = 1
    fences_loaded: bool = True


class ClampBuilder:
    """Builds clamp inputs in a local metric frame and converts them to WGS84 with the old from_metric."""

    def __init__(self, rng: random.Random, to_metric: Any, from_metric: Any, margin: float, min_travel: float) -> None:
        self.rng = rng
        self.to_metric = to_metric
        self.from_metric = from_metric
        self.m = margin
        self.min_travel = min_travel

    def frame(self) -> Frame:
        cx, cy = self.to_metric((self.rng.uniform(*FENCE_LON), self.rng.uniform(*FENCE_LAT)))
        theta = self.rng.uniform(0.0, math.pi * 2)
        return Frame(cx, cy, math.cos(theta), math.sin(theta))

    def ll(self, frame: Frame, u: float, v: float) -> dict[str, float]:
        lon, lat = self.from_metric(frame.at(u, v))
        return _ll(lon, lat)

    def fence(
        self, name: str, kind: str, frame: Frame, local: list[tuple[float, float]], vehicle_ids: list[int] | None = None
    ) -> FenceSpec:
        return FenceSpec(name, kind, [self.ll(frame, u, v) for u, v in local], vehicle_ids)

    def rect(self, lo: float = 80.0, hi: float = 1500.0) -> tuple[Frame, float, float, list[tuple[float, float]]]:
        a, b = self.rng.uniform(lo, hi), self.rng.uniform(lo, hi)
        return self.frame(), a, b, [(-a, -b), (a, -b), (a, b), (-a, b)]

    def u(self, lo: float, hi: float) -> float:
        return self.rng.uniform(lo, hi)

    def inner_v(self, b: float) -> float:
        """A v well clear of the rectangle's corners and their buffer arcs."""
        return self.rng.uniform(-(b - self.m - 10), b - self.m - 10)

    def interior(self, frame: Frame, a: float, b: float) -> dict[str, float]:
        return self.ll(frame, self.u(-(a - self.m - 10), a - self.m - 10), self.inner_v(b))

    def anywhere(self, frame: Frame, a: float, b: float) -> dict[str, float]:
        return self.ll(frame, self.u(-2 * a, 2 * a), self.u(-2 * b, 2 * b))


def clamp_specs(cb: ClampBuilder) -> list[ClampSpec]:
    m, eps = cb.m, DECISION_CLEARANCE_M
    specs: list[ClampSpec] = []

    def add(n: int, make: Any) -> None:
        specs.extend(make() for _ in range(n))

    def inside() -> ClampSpec:
        f, a, b, local = cb.rect()
        return ClampSpec("inside", [cb.fence("keep-in", "keep_in", f, local)], cb.interior(f, a, b), cb.interior(f, a, b))

    def outside_keep_in() -> ClampSpec:
        f, a, b, local = cb.rect()
        return ClampSpec(
            "outside", [cb.fence("keep-in", "keep_in", f, local)], cb.interior(f, a, b), cb.ll(f, a + cb.u(1, 500), cb.inner_v(b))
        )

    def outside_keep_out() -> ClampSpec:
        f, a, b, local = cb.rect()
        frm = cb.ll(f, -(a + m + cb.u(10, 300)), cb.u(-b, b))
        to = cb.ll(f, cb.u(-(a + m) + 1, a + 300), cb.u(-b, b))
        return ClampSpec("outside", [cb.fence("keep-out", "keep_out", f, local)], frm, to)

    def near_edge(lo: float, hi: float) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            to = cb.ll(f, a - m + cb.u(lo, hi), cb.inner_v(b))
            return ClampSpec("near_edge", [cb.fence("keep-in", "keep_in", f, local)], cb.interior(f, a, b), to)

        return make

    def short_move_keep_in(lo: float, hi: float) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            v = cb.inner_v(b)
            frm = cb.ll(f, a - m - cb.u(lo, hi), v)
            return ClampSpec("sub_1m", [cb.fence("keep-in", "keep_in", f, local)], frm, cb.ll(f, a + cb.u(1, 200), v))

        return make

    def short_move_keep_out(lo: float, hi: float) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            v = cb.u(-(b - 1), b - 1)
            frm = cb.ll(f, -(a + m + cb.u(lo, hi)), v)
            return ClampSpec("sub_1m", [cb.fence("keep-out", "keep_out", f, local)], frm, cb.ll(f, cb.u(-a, a), v))

        return make

    def no_fence(with_position: bool) -> Any:
        def make() -> ClampSpec:
            f, a, b, _ = cb.rect()
            return ClampSpec("no_fence", [], cb.anywhere(f, a, b) if with_position else None, cb.anywhere(f, a, b))

        return make

    def already_outside(kind: str, u_of: Any) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            frm = cb.ll(f, u_of(a), cb.inner_v(b))
            return ClampSpec("already_outside", [cb.fence(kind, kind, f, local)], frm, cb.anywhere(f, a, b))

        return make

    def no_position(kind: str, to_of: Any) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            return ClampSpec("no_position", [cb.fence(kind, kind, f, local)], None, to_of(f, a, b))

        return make

    def corner(r_lo: float, r_hi: float) -> Any:
        def to_of(f: Frame, a: float, b: float) -> dict[str, float]:
            r, phi = cb.u(r_lo, r_hi), cb.u(0.05, math.pi / 2 - 0.05)
            return cb.ll(f, a + r * math.cos(phi), b + r * math.sin(phi))

        return to_of

    def vehicle_filter(applies: bool) -> Any:
        def make() -> ClampSpec:
            f, a, b, local = cb.rect()
            vehicle = cb.rng.randint(1, 255)
            others = sorted(cb.rng.sample([s for s in range(1, 256) if s != vehicle], cb.rng.randint(1, 3)))
            ids = sorted([*others, vehicle]) if applies else others
            fence = cb.fence("keep-in", "keep_in", f, local, ids)
            return ClampSpec("vehicle_filter", [fence], cb.interior(f, a, b), cb.ll(f, a + cb.u(10, 300), cb.inner_v(b)), vehicle)

        return make

    def fences_unknown() -> ClampSpec:
        f, a, b, local = cb.rect()
        fences = [cb.fence("keep-in", "keep_in", f, local)] if cb.rng.random() < 0.5 else []
        frm = cb.interior(f, a, b) if cb.rng.random() < 0.5 else None
        return ClampSpec("fences_unknown", fences, frm, cb.anywhere(f, a, b), fences_loaded=False)

    def nested_keep_out() -> ClampSpec:
        f, a, b, local = cb.rect(600, 1500)
        ia, ib = a * cb.u(0.15, 0.4), b * cb.u(0.15, 0.4)
        hole = [(-ia, -ib), (ia, -ib), (ia, ib), (-ia, ib)]
        fences = [cb.fence("keep-in", "keep_in", f, local), cb.fence("keep-out", "keep_out", f, hole)]
        return ClampSpec("multi_shape", fences, cb.interior(f, a, b), cb.anywhere(f, a, b))

    def l_shape() -> ClampSpec:
        f, s = cb.frame(), cb.u(150, 800)
        local = [(-s, -s), (s, -s), (s, 0), (0, 0), (0, s), (-s, s)]
        u, v = cb.u(-s + m + 10, s - m - 10), cb.u(-s + m + 10, -m - 10)
        to = cb.ll(f, cb.u(-1.5 * s, 1.5 * s), cb.u(-1.5 * s, 1.5 * s))
        return ClampSpec("multi_shape", [cb.fence("keep-in", "keep_in", f, local)], cb.ll(f, u, v), to)

    def hexagon_with_crossing_keep_out() -> ClampSpec:
        f, r = cb.frame(), cb.u(300, 1200)
        hexagon = [(r * math.cos(k * math.pi / 3), r * math.sin(k * math.pi / 3)) for k in range(6)]
        w = r * 0.2
        bar = [(0.6 * r, -w), (1.3 * r, -w), (1.3 * r, w), (0.6 * r, w)]
        fences = [cb.fence("keep-in", "keep_in", f, hexagon), cb.fence("keep-out", "keep_out", f, bar)]
        frm = cb.ll(f, cb.u(-0.5 * r, 0.3 * r), cb.u(-0.5 * r, 0.5 * r))
        return ClampSpec("multi_shape", fences, frm, cb.ll(f, cb.u(-1.2 * r, 1.4 * r), cb.u(-1.2 * r, 1.2 * r)))

    add(40, inside)
    add(25, outside_keep_in)
    add(25, outside_keep_out)
    add(15, near_edge(eps, m - eps))
    add(10, near_edge(m + eps, m + 2))
    add(15, near_edge(-0.5, -eps))
    travel_hi = cb.min_travel - 0.05
    add(10, short_move_keep_in(0.05, travel_hi))
    add(10, short_move_keep_out(0.05, travel_hi))
    add(5, short_move_keep_in(cb.min_travel + 0.05, 3))
    add(5, short_move_keep_out(cb.min_travel + 0.05, 3))
    add(10, no_fence(True))
    add(10, no_fence(False))
    add(10, already_outside("keep_in", lambda a: a + cb.u(1, 300)))
    add(10, already_outside("keep_in", lambda a: a - m + cb.u(0.05, m - 0.05)))
    add(10, already_outside("keep_out", lambda a: cb.u(-(a - 1), a - 1)))
    add(10, already_outside("keep_out", lambda a: -(a + m) + cb.u(0.05, m - 0.05)))
    add(8, no_position("keep_in", lambda f, a, b: cb.interior(f, a, b)))
    add(8, no_position("keep_in", lambda f, a, b: cb.ll(f, a - m + cb.u(0.05, m - 0.05), cb.inner_v(b))))
    add(7, no_position("keep_in", lambda f, a, b: cb.ll(f, a + cb.u(1, 300), cb.inner_v(b))))
    add(4, no_position("keep_out", corner(0.5, m - 0.1)))
    add(3, no_position("keep_out", corner(m + 0.5, 20)))
    add(7, vehicle_filter(True))
    add(8, vehicle_filter(False))
    add(10, fences_unknown)
    add(10, nested_keep_out)
    add(8, l_shape)
    add(7, hexagon_with_crossing_keep_out)
    return specs


class _UnloadedStore:
    """A store that was attached but never loaded, which makes the old monitor answer fences_unknown."""


def run_clamp(spec: ClampSpec, geofence: Any) -> dict[str, Any]:
    monitor = geofence.GeofenceMonitor()
    for fence in spec.fences:
        model = geofence.Fence(
            name=fence.name,
            kind=geofence.FenceKind(fence.kind),
            vertices=[(p["lat"], p["lon"]) for p in fence.vertices],
            vehicle_ids=frozenset(fence.vehicle_ids) if fence.vehicle_ids is not None else None,
        )
        result = asyncio.run(monitor.upsert(model))
        if not isinstance(result, geofence.Ok):
            raise RuntimeError(f"old backend rejected generated fence {fence}: {result}")
    if not spec.fences_loaded:
        monitor.use_store(_UnloadedStore())

    frm = (spec.frm["lat"], spec.frm["lon"]) if spec.frm is not None else None
    to = (spec.to["lat"], spec.to["lon"])
    clamp = monitor.clamp_destination(spec.vehicle_id, frm, to)
    # Same mapping as backend.commands.dispatch.CommandDispatcher._gate_goto.
    if clamp.point is None:
        outcome = "geofence_unknown" if clamp.fences_unknown else "geofence_blocked"
    elif clamp.point == to:
        outcome = "unchanged"
    else:
        outcome = "clamped"
    point = {"lat": clamp.point[0], "lon": clamp.point[1]} if clamp.point is not None else None
    return {"outcome": outcome, "point": point, "fence": clamp.fence, "detail": clamp.detail}


def clamp_cases(specs: list[ClampSpec], geofence: Any) -> list[dict[str, Any]]:
    cases = []
    seq: Counter[str] = Counter()
    for spec in specs:
        seq[spec.category] += 1
        cases.append(
            {
                "id": f"{spec.category}-{seq[spec.category]:03d}",
                "category": spec.category,
                "vehicle_id": spec.vehicle_id,
                "fences_loaded": spec.fences_loaded,
                "fences": [{"name": f.name, "kind": f.kind, "vertices": f.vertices, "vehicle_ids": f.vehicle_ids} for f in spec.fences],
                "from": spec.frm,
                "to": spec.to,
                "result": run_clamp(spec, geofence),
            }
        )
    return cases


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "geo")
    args = parser.parse_args()

    commit = use_old_backend()
    import pyproj
    import shapely
    from backend.spatial import geofence, query

    generated_by = {
        "script": "parity/fixtures/dump/geo.py",
        "seed": SEED,
        "packages": {**package_versions("pyproj", "shapely"), "proj": pyproj.proj_version_str, "geos": shapely.geos_version_string},
    }
    rng = random.Random(SEED)

    tm = tm_cases(rng, query.to_metric, query.from_metric)
    write_fixture(
        args.out / "tm_pairs.json",
        {
            "source": [source_of(query.to_metric), source_of(query.from_metric)],
            "commit": commit,
            "tolerance": {"metric_m": METRIC_TOLERANCE_M, "degree": DEGREE_TOLERANCE},
            "generated_by": generated_by,
        },
        tm,
    )

    builder = ClampBuilder(rng, query.to_metric, query.from_metric, geofence.DESTINATION_MARGIN_M, geofence.MIN_TRAVEL_M)
    clamp = clamp_cases(clamp_specs(builder), geofence)
    write_fixture(
        args.out / "fence_clamp.json",
        {
            "source": [source_of(geofence.GeofenceMonitor.clamp_destination)],
            "commit": commit,
            "tolerance": {"point_degree": DEGREE_TOLERANCE, "outcome": "exact", "fence": "exact"},
            "generated_by": generated_by,
        },
        clamp,
    )

    summary = Counter((c["category"], c["result"]["outcome"]) for c in clamp)
    print(f"tm_pairs: {len(tm)} cases, fence_clamp: {len(clamp)} cases", file=sys.stderr)
    for (category, outcome), n in sorted(summary.items()):
        print(f"  {category:16} {outcome:18} {n}", file=sys.stderr)


if __name__ == "__main__":
    main()
