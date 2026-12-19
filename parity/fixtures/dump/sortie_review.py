"""Dump sortie review fixtures from the old GCS: terrain clearance along a flown track and the inefficiency segments.

Terrain cases run the old `flown_track_terrain` over synthetic tracks. The terrain read is replaced by a lookup of
the ground height each case records per located fix, so the case pins the clearance arithmetic, the airborne
window, the coverage spans and the bounding boxes, not a raster reader (G4-05 pins that). Inefficiency cases run the
old `analyze_sortie_efficiency` over synthetic tracks and old-shape plan steps.

Times are whole milliseconds from 2026-12-08T00:00:00Z. Outputs carry times as milliseconds since that epoch, as
floats, because the old code interpolates times inside a track.

Usage: python parity/fixtures/dump/sortie_review.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 6005
TERRAIN_CASES = 160
INEFFICIENCY_CASES = 120
DEG_DIGITS = 9
M_DIGITS = 3
EPOCH = datetime(2026, 12, 8, tzinfo=UTC)
M_PER_DEG = 111_320.0


def _at(ms: int) -> datetime:
    return EPOCH + timedelta(milliseconds=ms)


def _ms(at: datetime) -> float:
    return (at - EPOCH) / timedelta(microseconds=1) / 1000.0


def _deg(value: float) -> float:
    return round(value, DEG_DIGITS)


def _m(value: float) -> float:
    return round(value, M_DIGITS)


def _times(rng: random.Random, n: int) -> list[int]:
    step = rng.choice((200, 500, 1000, 1000, 2000))
    at = rng.randrange(0, 3_600_000)
    times = []
    for _ in range(n):
        times.append(at)
        roll = rng.random()
        if roll < 0.03:
            at += step * rng.randint(4, 40)
        elif roll < 0.05:
            at += 0
        else:
            at += step
    return times


def _altitudes(rng: random.Random, n: int) -> list[float]:
    cruise = rng.uniform(15.0, 90.0)
    climb = max(1, int(n * rng.uniform(0.05, 0.2)))
    descend = max(1, int(n * rng.uniform(0.05, 0.2)))
    alts = []
    for i in range(n):
        if i < climb:
            alt = cruise * i / climb
        elif i >= n - descend:
            alt = cruise * (n - 1 - i) / descend
        else:
            alt = cruise + rng.uniform(-1.5, 1.5)
        alts.append(_m(alt))
    if n > 10 and rng.random() < 0.3:
        dip = rng.randrange(n // 3, 2 * n // 3)
        for i in range(dip, min(n, dip + rng.randint(1, 4))):
            alts[i] = _m(rng.uniform(0.5, 2.9))
    return alts


def _ground(lat: float, lon: float, holes: list[tuple[float, float, float, float]]) -> float | None:
    for south, west, north, east in holes:
        if south <= lat <= north and west <= lon <= east:
            return None
    return _m(80.0 + 40.0 * math.sin(lat * 900.0) * math.cos(lon * 700.0) + 15.0 * math.sin(lon * 3100.0))


# --- terrain ------------------------------------------------------------------------------------------------------


def _terrain_case(rng: random.Random, index: int) -> dict[str, Any]:
    n = rng.choice((0, 1, 2, 5, 30, 120, 300))
    times = _times(rng, n)
    alts = _altitudes(rng, n)
    lat, lon = rng.uniform(35.0, 37.7), rng.uniform(126.6, 129.0)
    heading = rng.uniform(0.0, 2 * math.pi)
    fixes = []
    located = rng.random() > 0.05
    for i in range(n):
        if rng.random() < 0.1:
            heading += rng.uniform(-1.0, 1.0)
        step_m = rng.uniform(0.0, 8.0)
        lat += step_m * math.cos(heading) / M_PER_DEG
        lon += step_m * math.sin(heading) / (M_PER_DEG * math.cos(math.radians(lat)))
        has_fix = located and rng.random() > 0.06
        alt: float | None = alts[i]
        if rng.random() < 0.04:
            alt = None
        fixes.append(
            {
                "at_ms": times[i],
                "lat": _deg(lat) if has_fix else None,
                "lon": _deg(lon) if has_fix else None,
                "alt_rel_m": alt,
            }
        )
    holes = []
    positioned = [fix for fix in fixes if fix["lat"] is not None]
    if positioned and rng.random() < 0.5:
        for _ in range(rng.randint(1, 3)):
            centre = rng.choice(positioned)
            half = rng.uniform(0.00002, 0.0003)
            holes.append((centre["lat"] - half, centre["lon"] - half, centre["lat"] + half, centre["lon"] + half))
    if positioned and rng.random() < 0.08:
        first = positioned[0]
        holes.append((first["lat"] - 1e-7, first["lon"] - 1e-7, first["lat"] + 1e-7, first["lon"] + 1e-7))
    for fix in fixes:
        fix["ground_m"] = None if fix["lat"] is None else _ground(fix["lat"], fix["lon"], holes)
    resolution = rng.choice((0.5, 1.0, 5.0, 30.0, 30.922))
    return {"name": f"terrain-{index}", "fixes": fixes, "resolution_m": resolution}


def _terrain_output(fta: Any, terrain_models: Any, case: dict[str, Any]) -> dict[str, Any]:
    from backend.platform.result import Err, Ok

    ground = {(fix["lat"], fix["lon"]): fix["ground_m"] for fix in case["fixes"] if fix["lat"] is not None}

    def fake_sample(_dataset: Any, points: list[tuple[float, float]]) -> Any:
        return Ok([ground[point] for point in points])

    fta.sample_terrain_points_each_sync = fake_sample
    selection = SimpleNamespace(
        datasets=[SimpleNamespace(dataset_id="synthetic")],
        surface_kind=terrain_models.SurfaceKind.DSM,
        worst_resolution_m=case["resolution_m"],
        vertical_datum="EGM2008",
    )
    fixes = [fta.TrackFix(observed_at=_at(f["at_ms"]), lat=f["lat"], lon=f["lon"], alt_rel_m=f["alt_rel_m"]) for f in case["fixes"]]
    out: dict[str, Any] = {}
    profile = fta.profile_flown_track_sync(selection, fixes)
    if isinstance(profile, Err):
        out["profile"] = {"error": profile.error.code}
    else:
        p = profile.value
        out["profile"] = {
            "arm_elevation_m": p.arm_elevation_m,
            "samples": [
                {"at_ms": _ms(s.observed_at), "ground_m": s.ground_m, "clearance_m": s.clearance_m, "airborne": s.airborne}
                for s in p.samples
            ],
            "covered_ratio": p.covered_ratio,
            "uncovered_spans": [{"from_ms": _ms(s.start), "to_ms": _ms(s.end), "seconds": s.seconds} for s in p.uncovered_spans],
            "min_clearance_m": p.min_clearance_m,
            "clearance_uncertainty_m": p.clearance_uncertainty_m,
        }
    for name, kwargs in (
        ("profile_bbox", {}),
        ("grid_bbox", {"margin_fraction": fta.GRID_MARGIN_FRACTION, "min_margin_m": fta.GRID_MIN_MARGIN_M}),
    ):
        box = fta.flown_track_bbox(fixes, **kwargs)
        if isinstance(box, Err):
            out[name] = {"error": box.error.code}
        else:
            west, south, east, north = box.value
            out[name] = {"west": west, "south": south, "east": east, "north": north}
    return out


# --- inefficiency -------------------------------------------------------------------------------------------------


class _Walker:
    """A vehicle flown leg by leg in a local metric frame around an origin."""

    def __init__(self, rng: random.Random, lat: float, lon: float, at_ms: int, step_ms: int) -> None:
        self.rng = rng
        self.lat0, self.lon0 = lat, lon
        self.x = self.y = 0.0
        self.alt = 0.0
        self.at = at_ms
        self.step_ms = step_ms
        self.points: list[dict[str, Any]] = []

    def latlon(self, x: float, y: float) -> tuple[float, float]:
        return self.lat0 + y / M_PER_DEG, self.lon0 + x / (math.cos(math.radians(self.lat0)) * M_PER_DEG)

    def emit(self, speed: float | None, mode: str | None, armed: bool | None = True) -> None:
        lat, lon = self.latlon(self.x, self.y)
        drop = self.rng.random() < 0.03
        self.points.append(
            {
                "at_ms": self.at,
                "lat": None if drop else _deg(lat),
                "lon": None if drop else _deg(lon),
                "alt_rel_m": None if self.rng.random() < 0.02 else _m(self.alt),
                "ground_speed_m_s": None if speed is None or self.rng.random() < 0.02 else _m(speed),
                "armed": armed,
                "mode": mode,
            }
        )
        self.at += self.step_ms
        if self.rng.random() < 0.01:
            self.at += self.step_ms * self.rng.randint(5, 30)

    def go(self, tx: float, ty: float, speed: float, mode: str) -> None:
        dist = math.hypot(tx - self.x, ty - self.y)
        steps = max(1, int(dist / (speed * self.step_ms / 1000.0)))
        sx, sy = (tx - self.x) / steps, (ty - self.y) / steps
        for _ in range(steps):
            self.x += sx + self.rng.uniform(-0.3, 0.3)
            self.y += sy + self.rng.uniform(-0.3, 0.3)
            self.emit(speed + self.rng.uniform(-0.2, 0.2), mode)

    def climb(self, to: float, mode: str) -> None:
        while abs(self.alt - to) > 1.0:
            self.alt += math.copysign(min(2.0, abs(to - self.alt)), to - self.alt)
            self.emit(0.1, mode)

    def hover(self, seconds: float, mode: str) -> None:
        for _ in range(max(1, int(seconds * 1000 / self.step_ms))):
            self.x += self.rng.uniform(-0.4, 0.4)
            self.y += self.rng.uniform(-0.4, 0.4)
            self.emit(self.rng.uniform(0.0, 0.45), mode)

    def churn(self, swings: int, mode: str) -> None:
        base = self.alt
        for k in range(swings):
            target = base + (8.0 if k % 2 == 0 else -2.0)
            while abs(self.alt - target) > 1.0:
                self.alt += math.copysign(1.5, target - self.alt)
                self.x += 1.0
                self.emit(1.2, mode)


def _flight(rng: random.Random) -> tuple[list[dict[str, Any]], list[tuple[float, float]]]:
    lat, lon = rng.uniform(35.0, 37.7), rng.uniform(126.6, 129.0)
    walker = _Walker(rng, lat, lon, rng.randrange(0, 3_600_000), rng.choice((500, 1000, 1000, 2000)))
    for _ in range(rng.randint(0, 4)):
        walker.emit(0.0, "STABILIZE", armed=rng.choice((False, None, True)))
    walker.climb(rng.uniform(20.0, 60.0), "AUTO")
    targets: list[tuple[float, float]] = []
    for _ in range(rng.randint(1, 6)):
        kind = rng.random()
        tx, ty = walker.x + rng.uniform(-200, 200), walker.y + rng.uniform(-200, 200)
        targets.append((tx, ty))
        if kind < 0.2:
            walker.hover(rng.choice((5.0, 15.0, 25.0, 60.0)), rng.choice(("AUTO", "LOITER", "GUIDED")))
        elif kind < 0.35:
            back_x, back_y = walker.x, walker.y
            walker.go(tx, ty, rng.uniform(3.0, 10.0), "AUTO")
            walker.go(back_x, back_y, rng.uniform(3.0, 10.0), rng.choice(("AUTO", "GUIDED", "RTL")))
            continue
        elif kind < 0.45:
            walker.churn(rng.randint(2, 7), "AUTO")
        walker.go(tx, ty, rng.uniform(3.0, 12.0), "AUTO")
    if rng.random() < 0.6:
        walker.go(0.0, 0.0, rng.uniform(4.0, 10.0), "RTL")
    walker.climb(0.0, "LAND")
    for _ in range(rng.randint(0, 3)):
        walker.emit(0.0, "LAND", armed=False)
    points = walker.points
    if rng.random() < 0.1:
        rng.shuffle(points)
    return points, [walker.latlon(x, y) for x, y in targets]


def _plan(rng: random.Random, targets: list[tuple[float, float]]) -> dict[str, Any] | None:
    roll = rng.random()
    if roll < 0.15:
        return None
    if roll < 0.2:
        return {"payload": None}
    if roll < 0.25:
        return {"payload": {"steps": []}}
    steps: list[dict[str, Any]] = [{"kind": "takeoff", "altitude_m": 30}]
    for lat, lon in targets:
        if rng.random() < 0.1:
            lat += rng.uniform(-0.002, 0.002)
        kind = rng.choice(("waypoint", "waypoint", "waypoint", "loiter_time", "change_speed"))
        step: dict[str, Any] = {"kind": kind}
        if kind != "change_speed":
            step["position"] = {"lat": _deg(lat), "lon": _deg(lon)}
        if kind == "waypoint" and rng.random() < 0.2:
            step["hold_s"] = rng.choice((0, 5, 30))
        steps.append(step)
    if rng.random() < 0.05:
        steps.append({"kind": "do_jump", "target": 1, "repeat": 1})
    if rng.random() < 0.6:
        steps.append({"kind": "rtl"})
    return {"payload": {"steps": steps}}


def _inefficiency_case(rng: random.Random, index: int) -> dict[str, Any]:
    if index < 3:
        points: list[dict[str, Any]] = []
        targets: list[tuple[float, float]] = []
    else:
        points, targets = _flight(rng)
    return {"name": f"inefficiency-{index}", "points": points, "plan": _plan(rng, targets)}


def _inefficiency_output(analysis: Any, detail: Any, case: dict[str, Any]) -> dict[str, Any]:
    points = [
        detail.TrackPoint(
            observed_at=_at(p["at_ms"]),
            lat=p["lat"],
            lon=p["lon"],
            alt_rel_m=p["alt_rel_m"],
            ground_speed_m_s=p["ground_speed_m_s"],
            battery_voltage_v=None,
            battery_remaining_pct=None,
            gps_fix_type=None,
            satellites=None,
            packet_loss_pct=None,
            armed=p["armed"],
            mode=p["mode"],
            roll_rad=None,
            pitch_rad=None,
            yaw_rad=None,
        )
        for p in case["points"]
    ]
    plan = None
    if case["plan"] is not None:
        plan = detail.SortiePlan(
            mission=detail.FlownMission(
                mission_key=None,
                firmware="ardupilot",
                item_count=0,
                payload_sha256="",
                uploaded_at=EPOCH,
                payload=case["plan"]["payload"],
            )
        )
    result = analysis.analyze_sortie_efficiency(points, plan)
    return {
        "segments": [
            {
                "kind": s.kind,
                "started_at_ms": _ms(s.started_at),
                "ended_at_ms": _ms(s.ended_at),
                "duration_s": s.duration_s,
                "distance_m": s.distance_m,
                "measure_m": s.measure_m,
                "planned_hold": s.planned_hold,
            }
            for s in result.segments
        ],
        "sample_count": result.sample_count,
        "airborne_s": result.airborne_s,
        "flown_distance_m": result.flown_distance_m,
        "planned_distance_m": result.planned_distance_m,
        "route_check": result.route_check,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "records")
    args = parser.parse_args()
    commit = use_old_backend()

    from backend.flight_records import sortie_detail, sortie_efficiency_analysis
    from backend.missions.terrain import flown_track_terrain, terrain_dataset_models

    rng = random.Random(SEED)
    terrain_cases = []
    for index in range(TERRAIN_CASES):
        case = _terrain_case(rng, index)
        case["expected"] = _terrain_output(flown_track_terrain, terrain_dataset_models, case)
        terrain_cases.append(case)
    write_fixture(
        args.out / "terrain_clearance.json",
        {
            "source": [
                source_of(flown_track_terrain.profile_flown_track_sync),
                source_of(flown_track_terrain.flown_track_bbox),
            ],
            "commit": commit,
            "tolerance": {"m": 1e-6, "ratio": 1e-9, "ms": 1e-3, "deg": 1e-12},
            "generated_by": {"script": "parity/fixtures/dump/sortie_review.py", "seed": SEED},
        },
        terrain_cases,
    )

    ineff_cases = []
    for index in range(INEFFICIENCY_CASES):
        case = _inefficiency_case(rng, index)
        case["expected"] = _inefficiency_output(sortie_efficiency_analysis, sortie_detail, case)
        ineff_cases.append(case)
    write_fixture(
        args.out / "inefficiency.json",
        {
            "source": [source_of(sortie_efficiency_analysis.analyze_sortie_efficiency)],
            "commit": commit,
            "tolerance": {"relative": 1e-6, "m": 1e-6, "ms": 2e-3, "s": 2e-6},
            "generated_by": {
                "script": "parity/fixtures/dump/sortie_review.py",
                "seed": SEED,
                **package_versions("numpy"),
            },
        },
        ineff_cases,
    )


if __name__ == "__main__":
    main()
