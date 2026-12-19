"""Dump automatic survey fixtures from the old GCS: the fleet survey planner over generated sites.

Each case runs the old `plan_fleet_survey` (the engine behind `/api/v1/fleet-survey/runs`) on a request built the way
the old route's `engine_request` builds it, and records the result as the old route's `plan_json` reports it, in the
Simi field names. Terrain cases hand the engine a synthetic terrain window, written into the case so Rust reads the
same heights. Each case carries the request as a Simi `POST /missions/survey/runs` body.

Usage: python parity/fixtures/dump/fleet_survey.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 4404

CAMERAS = (
    {"label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0, "focal_length_mm": 12.29,
     "image_width_px": 5280, "image_height_px": 3956},
    {"label": "Phantom 4 RTK", "sensor_width_mm": 13.2, "sensor_height_mm": 8.8, "focal_length_mm": 8.8,
     "image_width_px": 5472, "image_height_px": 3648},
    {"label": "a6100 16mm", "sensor_width_mm": 23.5, "sensor_height_mm": 15.6, "focal_length_mm": 16.0,
     "image_width_px": 6000, "image_height_px": 4000},
)
NAMES = ("alpha", "bravo", "charlie", "delta")

# Mainland Korea, where surveys are flown.
SITE_LON = (126.8, 128.8)
SITE_LAT = (35.2, 37.6)


class Old:
    def __init__(self) -> None:
        from backend.missions.mission_planning import fleet_survey_planner
        from backend.missions.mission_planning.boundary_time_separation import TimeMargin
        from backend.missions.mission_planning.camera_spacing import CameraSpec
        from backend.missions.mission_planning.multirotor_flight_time import FlightDynamics
        from backend.missions.mission_planning.survey_profiles import SurveyProfile
        from backend.missions.mission_planning.survey_terrain import SurveyTerrain
        from backend.missions.terrain.terrain_dataset_models import TerrainWindow
        from backend.spatial import from_metric, to_metric

        self.planner = fleet_survey_planner
        self.TimeMargin = TimeMargin
        self.CameraSpec = CameraSpec
        self.FlightDynamics = FlightDynamics
        self.SurveyProfile = SurveyProfile
        self.SurveyTerrain = SurveyTerrain
        self.TerrainWindow = TerrainWindow
        self.to_metric = to_metric
        self.from_metric = from_metric


def point(lonlat: tuple[float, float]) -> dict[str, float]:
    return {"lat_deg": lonlat[1], "lon_deg": lonlat[0]}


class Site:
    """A local metric frame around a random place: x east, y north, metres."""

    def __init__(self, old: Old, rng: random.Random) -> None:
        self.old = old
        lon, lat = rng.uniform(*SITE_LON), rng.uniform(*SITE_LAT)
        self.ox, self.oy = old.to_metric((lon, lat))

    def lonlat(self, x: float, y: float) -> tuple[float, float]:
        lon, lat = self.old.from_metric((self.ox + x, self.oy + y))
        return (lon, lat)


def convex_area(rng: random.Random, rx: float, ry: float) -> list[tuple[float, float]]:
    n = rng.randint(4, 7)
    turn = rng.uniform(0, 2 * math.pi)
    angles = [2 * math.pi * (k + rng.uniform(-0.3, 0.3)) / n for k in range(n)]
    out = []
    for a in angles:
        r = rng.uniform(0.8, 1.0)
        x, y = rx * r * math.cos(a), ry * r * math.sin(a)
        out.append((x * math.cos(turn) - y * math.sin(turn), x * math.sin(turn) + y * math.cos(turn)))
    return out


def l_area(rng: random.Random, w: float, h: float) -> list[tuple[float, float]]:
    cut_w, cut_h = w * rng.uniform(0.35, 0.6), h * rng.uniform(0.35, 0.6)
    pts = [(0, 0), (w, 0), (w, h - cut_h), (w - cut_w, h - cut_h), (w - cut_w, h), (0, h)]
    turn = rng.uniform(0, math.pi)
    return [(x * math.cos(turn) - y * math.sin(turn) - w / 2, x * math.sin(turn) + y * math.cos(turn) - h / 2)
            for x, y in pts]


def u_area(rng: random.Random, w: float, h: float) -> list[tuple[float, float]]:
    notch_w, notch_h = w * rng.uniform(0.25, 0.4), h * rng.uniform(0.4, 0.6)
    left = (w - notch_w) / 2
    pts = [(0, 0), (w, 0), (w, h), (left + notch_w, h), (left + notch_w, h - notch_h), (left, h - notch_h),
           (left, h), (0, h)]
    return [(x - w / 2, y - h / 2) for x, y in pts]


def homes_near(rng: random.Random, area: list[tuple[float, float]], count: int, gap: float) -> list[tuple[float, float]]:
    xs, ys = [p[0] for p in area], [p[1] for p in area]
    side = rng.choice(("south", "west", "east", "north"))
    off = rng.uniform(20, 120)
    if side == "south":
        x0, y0, dx, dy = rng.uniform(min(xs), max(xs)), min(ys) - off, 1.0, 0.0
    elif side == "north":
        x0, y0, dx, dy = rng.uniform(min(xs), max(xs)), max(ys) + off, 1.0, 0.0
    elif side == "west":
        x0, y0, dx, dy = min(xs) - off, rng.uniform(min(ys), max(ys)), 0.0, 1.0
    else:
        x0, y0, dx, dy = max(xs) + off, rng.uniform(min(ys), max(ys)), 0.0, 1.0
    return [(x0 + k * gap * dx, y0 + k * gap * dy) for k in range(count)]


def road_strip(rng: random.Random, area: list[tuple[float, float]], width: float) -> list[tuple[float, float]]:
    """A straight road band right across the area, as a rectangle."""
    xs, ys = [p[0] for p in area], [p[1] for p in area]
    cx, cy = rng.uniform(min(xs) * 0.5, max(xs) * 0.5), rng.uniform(min(ys) * 0.5, max(ys) * 0.5)
    heading = rng.uniform(0, math.pi)
    reach = max(max(xs) - min(xs), max(ys) - min(ys))
    ux, uy = math.cos(heading), math.sin(heading)
    vx, vy = -uy * width / 2, ux * width / 2
    a = (cx - ux * reach, cy - uy * reach)
    b = (cx + ux * reach, cy + uy * reach)
    return [(a[0] + vx, a[1] + vy), (b[0] + vx, b[1] + vy), (b[0] - vx, b[1] - vy), (a[0] - vx, a[1] - vy)]


def square_zone(rng: random.Random, area: list[tuple[float, float]], side: float) -> list[tuple[float, float]]:
    xs, ys = [p[0] for p in area], [p[1] for p in area]
    cx, cy = rng.uniform(min(xs) * 0.4, max(xs) * 0.4), rng.uniform(min(ys) * 0.4, max(ys) * 0.4)
    h = side / 2
    return [(cx - h, cy - h), (cx + h, cy - h), (cx + h, cy + h), (cx - h, cy + h)]


def gsd_for(camera: dict[str, Any], alt: float) -> float:
    return alt * camera["sensor_width_mm"] / (camera["focal_length_mm"] * camera["image_width_px"])


def terrain_window(old: Old, site: Site, rng: random.Random, kind: str) -> dict[str, Any]:
    """A synthetic surface window around the site, 1 arc-second posts, as the old engine reads one."""
    step = 1.0 / 3600.0
    west_lon, south_lat = site.lonlat(-900, -900)
    east_lon, north_lat = site.lonlat(900, 900)
    cols = int((east_lon - west_lon) / step) + 1
    rows = int((north_lat - south_lat) / step) + 1
    base = rng.uniform(20, 300)
    tilt_x, tilt_y = rng.uniform(-0.03, 0.03), rng.uniform(-0.03, 0.03)
    heights = []
    for r in range(rows):
        row = []
        for c in range(cols):
            x, y = c * 30.0 - 900, 900 - r * 30.0
            h = base + tilt_x * x + tilt_y * y + 6 * math.sin(x / 140) * math.cos(y / 170)
            if kind == "hill":
                h += 75 * math.exp(-((x - 60) ** 2 + (y + 40) ** 2) / (2 * 90.0**2))
            row.append(round(h, 2))
        heights.append(row)
    return {"west": west_lon, "north": north_lat, "step_lon": step, "step_lat": step, "rows": rows, "cols": cols,
            "heights": [h for row in heights for h in row], "source": "fixture · DSM · 30 m", "surface_kind": "dsm",
            "resolution_m": 30.0}


def survey_terrain(old: Old, window: dict[str, Any]) -> Any:
    import numpy as np

    heights = np.array(window["heights"], dtype=float).reshape(window["rows"], window["cols"])
    return old.SurveyTerrain(
        window=old.TerrainWindow(west=window["west"], north=window["north"], step_lon=window["step_lon"],
                                 step_lat=window["step_lat"], heights=heights),
        source=window["source"], surface_kind=window["surface_kind"], resolution_m=window["resolution_m"],
    )


def body(site: Site, area, homes, camera, overlap, gsd, *, min_alt=20.0, max_alt=120.0, gimbal=-90.0, cruise=10.0,
         objective="fastest", purpose="ortho", datum=None, battery=None, zones=()) -> dict[str, Any]:
    return {
        "area": [point(site.lonlat(*p)) for p in area],
        "vehicles": [{"name": NAMES[i], "home": point(site.lonlat(*h))} for i, h in enumerate(homes)],
        "camera": camera,
        "overlap": {"front": overlap[0], "side": overlap[1]},
        "target_gsd_m_per_px": gsd,
        "min_alt_m": min_alt,
        "max_alt_m": max_alt,
        "gimbal_pitch_deg": gimbal,
        "cruise_speed_ms": cruise,
        "objective": objective,
        "purpose": purpose,
        "pattern": {"kind": "parallel"} if datum is None else {"kind": "expanding_square",
                                                               "datum": point(site.lonlat(*datum))},
        "battery_minutes": battery,
        "avoid_zones": [[point(site.lonlat(*p)) for p in zone] for zone in zones],
    }


def engine_request(old: Old, request: dict[str, Any], terrain: Any) -> Any:
    """As the old route's `engine_request`."""
    cam = request["camera"]
    lonlat = lambda p: (p["lon_deg"], p["lat_deg"])  # noqa: E731
    pattern = request["pattern"]
    return old.planner.FleetSurveyRequest(
        area=tuple(lonlat(p) for p in request["area"]),
        homes=tuple(lonlat(v["home"]) for v in request["vehicles"]),
        names=tuple(v["name"] for v in request["vehicles"]),
        profile=old.SurveyProfile(
            "survey",
            old.CameraSpec(cam["sensor_width_mm"], cam["sensor_height_mm"], cam["focal_length_mm"],
                           cam["image_width_px"], cam["image_height_px"], request["overlap"]["front"],
                           request["overlap"]["side"], cam["label"]),
            request["target_gsd_m_per_px"],
            request["min_alt_m"],
            request["max_alt_m"],
            request["gimbal_pitch_deg"],
        ),
        dynamics=old.FlightDynamics(cruise_speed_ms=request["cruise_speed_ms"]),
        objective=request["objective"],
        purpose=request["purpose"],
        pattern=pattern["kind"],
        datum=lonlat(pattern["datum"]) if pattern["kind"] == "expanding_square" else None,
        battery_minutes=request["battery_minutes"],
        soft_zones=tuple(tuple(lonlat(p) for p in zone) for zone in request["avoid_zones"] if len(zone) >= 3),
        terrain=terrain,
    )


def ll(p: tuple[float, ...]) -> dict[str, float]:
    return {"lat_deg": p[1], "lon_deg": p[0]}


def plan_json(plan: Any) -> dict[str, Any]:
    """The old route's `plan_json`, in Simi names. `input_hash` and the basis' `survey_id` are the old request's hash
    and are left out: they hash the old request shape."""
    checks = plan.checks
    vehicles = []
    for v in plan.vehicles:
        basis = None
        if v.survey is not None:
            s = v.survey
            basis = {"target_gsd_m_per_px": s.target_gsd_m_per_px, "front_overlap": s.front_overlap,
                     "side_overlap": s.side_overlap, "gimbal_pitch_deg": s.gimbal_pitch_deg,
                     "trigger_distance_m": s.trigger_distance_m, "line_first": s.line_first,
                     "line_last": s.line_last, "line_total": s.line_total,
                     "camera": None if s.camera is None else s.camera.model_dump(mode="json")}
        vehicles.append({
            "index": v.index, "name": v.name, "first_line": v.first_line, "last_line": v.last_line, "cells": v.cells,
            "layer_m": v.layer_m, "slope_in": v.slope_in, "slope_out": v.slope_out, "flight_s": v.flight_seconds,
            "survey_length_m": v.survey_length_m, "soft_zone_m": v.soft_zone_m,
            "survey_route": [ll(p) for p in v.survey_route],
            "flight_path": [{**ll(p), "alt_m": p[2]} for p in v.flight_path],
            "rally": ll(v.rally), "home_offset_m": v.home_offset_m, "basis": basis,
        })
    return {
        "engine_version": plan.engine_version,
        "sweep_deg": plan.sweep_deg,
        "alt_m": plan.altitude_m,
        "line_spacing_m": plan.line_spacing_m,
        "trigger_distance_m": plan.trigger_distance_m,
        "gsd_m_per_px": plan.gsd_m_per_px,
        "line_count": plan.line_count,
        "makespan_s": plan.makespan_seconds,
        "fastest_feasible_s": plan.fastest_feasible_seconds,
        "launch_order": list(plan.launch_order),
        "landing_order": list(plan.landing_order),
        "candidates_considered": plan.candidates_considered,
        "time_separated_boundary": plan.time_separated_boundary,
        "launch_spread_s": plan.launch_spread_s,
        "cruise_speed_ms": plan.cruise_speed_ms,
        "terrain": None if plan.terrain is None else {"source": plan.terrain.source,
                                                      "surface_kind": plan.terrain.surface_kind,
                                                      "min_clearance_m": plan.terrain.min_clearance_m},
        "vehicles": vehicles,
        "checks": {
            "approaches": [{"a": a.a_name, "b": a.b_name, "horizontal_m": round(a.horizontal_m, 1),
                            "vertical_m": round(a.vertical_m, 1), "at": {"lat_deg": a.lat, "lon_deg": a.lon},
                            "conflict": a.conflict} for a in checks.approaches],
            "boundary_timings": [{"first": t.first, "second": t.second, "worst_gap_s": round(t.worst_gap_s),
                                  "ok": t.ok} for t in checks.boundary_timings],
            "coverage": {"seen_once_pct": round(checks.coverage.seen_once * 100, 2),
                         "multi_view_pct": round(checks.coverage.multi_view * 100, 2),
                         "photos": checks.coverage.photos},
            "outside_area_m": checks.outside_area_m,
            "soft_zone_m": checks.soft_zone_m,
            "horizontal_margin_m": checks.horizontal_margin_m,
        },
    }


def run(old: Old, request: dict[str, Any], window: dict[str, Any] | None) -> dict[str, Any]:
    terrain = None if window is None else survey_terrain(old, window)
    result = old.planner.plan_fleet_survey(engine_request(old, request, terrain), workers=1)
    if isinstance(result, old.planner.FleetSurveyRejected):
        return {"status": "rejected", "rejection": {"code": result.code, "params": dict(result.facts)}}
    return {"status": "done", "plan": plan_json(result)}


def cases(old: Old) -> list[dict[str, Any]]:
    rng = random.Random(SEED)
    out: list[dict[str, Any]] = []

    def add(name: str, site: Site, request: dict[str, Any], window: dict[str, Any] | None = None) -> None:
        out.append({"name": name, "request": request, "terrain": window, "expect": run(old, request, window)})

    def camera() -> tuple[dict[str, Any], tuple[float, float]]:
        return rng.choice(CAMERAS), (round(rng.uniform(0.7, 0.8), 2), round(rng.uniform(0.6, 0.7), 2))

    # Plain ortho surveys, one to four vehicles, convex and concave sites.
    for i in range(14):
        site = Site(old, rng)
        shape = ("convex", "convex", "l", "u")[i % 4]
        if shape == "convex":
            area = convex_area(rng, rng.uniform(140, 260), rng.uniform(110, 220))
        elif shape == "l":
            area = l_area(rng, rng.uniform(260, 420), rng.uniform(220, 360))
        else:
            area = u_area(rng, rng.uniform(300, 420), rng.uniform(220, 320))
        n = 1 + i % 4
        cam, overlap = camera()
        alt = rng.uniform(45, 95)
        if n == 4:
            # Four transit layers fit under 120 m only from a low survey; a wide spacing keeps them in space.
            alt, overlap = rng.uniform(45, 52), (overlap[0], 0.5)
        add(f"ortho_{shape}_{n}v_{i}", site,
            body(site, area, homes_near(rng, area, n, rng.uniform(8, 20)), cam, overlap, gsd_for(cam, alt),
                 objective="max_separation" if i % 5 == 4 else "fastest"))

    # Narrow spacing: lines closer than the horizontal minimum, so survey stretches are separated in time.
    for i in range(5):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(320, 420), rng.uniform(150, 220))
        cam, overlap = CAMERAS[0], (0.8, 0.75)
        n = 2 + i % 2
        add(f"boundary_time_{n}v_{i}", site,
            body(site, area, homes_near(rng, area, n, 10.0), cam, overlap, gsd_for(cam, rng.uniform(40, 60))))

    # Search: one sweep is enough, frames are counted along the whole path.
    for i in range(3):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(160, 260), rng.uniform(140, 220))
        cam, overlap = camera()
        n = 1 + i
        add(f"search_{n}v_{i}", site,
            body(site, area, homes_near(rng, area, n, 12.0), cam, overlap, gsd_for(cam, rng.uniform(50, 90)),
                 purpose="search"))

    # Avoid zones: road bands and blocks cut out of the sweep, transit pays for crossing them.
    for i in range(6):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(180, 280), rng.uniform(150, 240))
        zones = [road_strip(rng, area, rng.uniform(12, 25))]
        if i % 2 == 1:
            zones.append(square_zone(rng, area, rng.uniform(40, 70)))
        cam, overlap = camera()
        n = 1 + i % 3
        add(f"zones_{n}v_{i}", site,
            body(site, area, homes_near(rng, area, n, 12.0), cam, overlap, gsd_for(cam, rng.uniform(50, 90)),
                 zones=zones))

    # Oblique gimbal: the footprint leans ahead, lines lead in further.
    for i in range(2):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(150, 230), rng.uniform(130, 200))
        cam, overlap = camera()
        add(f"oblique_{i}", site,
            body(site, area, homes_near(rng, area, 1 + i, 12.0), cam, overlap, gsd_for(cam, rng.uniform(60, 90)),
                 gimbal=rng.choice((-60.0, -45.0))))

    # Terrain: the window gives each home's ground, the clearance and the ceiling.
    for i, kind in enumerate(("plane", "hill", "hill")):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(150, 230), rng.uniform(130, 200))
        cam, overlap = camera()
        window = terrain_window(old, site, rng, kind)
        add(f"terrain_{kind}_{i}", site,
            body(site, area, homes_near(rng, area, 1 + i, 12.0), cam, overlap, gsd_for(cam, rng.uniform(45, 70))),
            window)

    # 3D model: a second grid square to the first, inside each vehicle's own block.
    for i in range(3):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(180, 260), rng.uniform(150, 220))
        cam, overlap = camera()
        add(f"model3d_{i}", site,
            body(site, area, homes_near(rng, area, 1 + i % 2, 12.0), cam, overlap, gsd_for(cam, rng.uniform(55, 85)),
                 purpose="model3d"))

    # Expanding square search from a datum, the spiral cut by length between vehicles.
    for i in range(3):
        site = Site(old, rng)
        area = convex_area(rng, rng.uniform(150, 220), rng.uniform(150, 220))
        cam, overlap = camera()
        # Homes off one line: a spiral leg parallel to a row of homes is equally near each of them, and which pad the
        # refusal names would come down to the last bits of the projection.
        homes = [(x + 1.1 * k, y + 1.3 * k) for k, (x, y) in enumerate(homes_near(rng, area, 1 + i, 12.0))]
        add(f"expanding_square_{i}", site,
            body(site, area, homes, cam, overlap, gsd_for(cam, rng.uniform(55, 85)),
                 purpose="search", datum=(rng.uniform(-30, 30), rng.uniform(-30, 30))))

    # Refusals the input alone decides, and the battery after the search.
    site = Site(old, rng)
    area = convex_area(rng, 200, 160)
    cam, overlap = CAMERAS[0], (0.75, 0.65)
    gsd = gsd_for(cam, 70)
    add("reject_homes_too_close", site, body(site, area, homes_near(rng, area, 2, 3.0), cam, overlap, gsd))
    far = [(6000.0, 0.0)]
    add("reject_home_too_far", site, body(site, area, far, cam, overlap, gsd))
    add("reject_altitude_out_of_range", site, body(site, area, homes_near(rng, area, 1, 10.0), cam, overlap,
                                                   gsd_for(cam, 200)))
    add("reject_transit_layers_short", site, body(site, area, homes_near(rng, area, 2, 10.0), cam, overlap, gsd,
                                                  max_alt=80.0))
    add("reject_vehicle_count", site, body(site, area, [], cam, overlap, gsd))
    add("reject_battery", site, body(site, area, homes_near(rng, area, 1, 10.0), cam, overlap, gsd, battery=3.0))
    big = [(-400.0, -400.0), (400.0, -400.0), (400.0, 400.0), (-400.0, 400.0)]
    add("reject_all_excluded", site, body(site, area, homes_near(rng, area, 1, 10.0), cam, overlap, gsd,
                                          zones=[big]))
    add("reject_area_invalid", site, body(site, [(0.0, 0.0), (100.0, 100.0), (100.0, 0.0), (0.0, 100.0)],
                                          [(-50.0, -50.0)], cam, overlap, gsd))
    return out


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "survey")
    args = parser.parse_args()
    commit = use_old_backend()
    old = Old()
    header = {
        "source": source_of(old.planner.plan_fleet_survey),
        "commit": commit,
        "tolerance": {"degree": 1e-8, "metre": 0.001, "rounded": "one unit of the old rounding",
                      "versions": package_versions("shapely", "numpy", "pyproj")},
        "generated_by": "parity/fixtures/dump/fleet_survey.py",
    }
    write_fixture(args.out / "fleet_run.json", header, cases(old))


if __name__ == "__main__":
    main()
