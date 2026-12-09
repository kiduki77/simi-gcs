"""Dump survey planner fixtures from the old GCS: area surveys, split surveys and leg separation.

Area and split cases go through the old `MissionService.plan` and `MissionService.plan_shares` with the request the
old plan screen and survey dialog sent. Photo points are where the old `photo_coverage` places a photo along the
planned route. Separation cases build old-shape plans, take each lane's leg with the old screen's `buildLegPaths`
(old_frontend_survey.mjs) and measure them with the old `MissionService.leg_separation`. Each case carries the
request as a Simi `/missions/survey/*` body, or the plan as a Simi `MissionPlan` v1.

Usage: python parity/fixtures/dump/survey.py [--out DIR]
"""

from __future__ import annotations

import argparse
import json
import math
import os
import random
import shutil
import subprocess
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture
from mission_plan import LABELS, to_new_plan

SEED = 9011
DUMP_DIR = Path(__file__).resolve().parent
AREA_CASES = 400
SPLIT_CASES = 100
SEPARATION_CASES = 120
DEG_DIGITS = 9

# Mainland Korea, where surveys are flown.
SITE_LON = (126.6, 129.0)
SITE_LAT = (35.0, 37.7)
M_PER_DEG_LAT = 111_000.0

CAMERAS = (
    {"label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0, "focal_length_mm": 12.29,
     "image_width_px": 5280, "image_height_px": 3956},
    {"label": "Phantom 4 RTK", "sensor_width_mm": 13.2, "sensor_height_mm": 8.8, "focal_length_mm": 8.8,
     "image_width_px": 5472, "image_height_px": 3648},
    {"label": "a6100 16mm", "sensor_width_mm": 23.5, "sensor_height_mm": 15.6, "focal_length_mm": 16.0,
     "image_width_px": 6000, "image_height_px": 4000},
    {"label": "P1 35mm", "sensor_width_mm": 35.9, "sensor_height_mm": 24.0, "focal_length_mm": 35.0,
     "image_width_px": 8192, "image_height_px": 5460},
)

PROVENANCE = {"vehicle_id": "fixture", "gcs_software_version": "fixture-dump", "created_by": "plan-ui",
              "created_at_iso": "2026-01-01T00:00:00.000Z"}
SAFETY = {"geofence_id": None, "altitude_limits": {"max_agl_m": 120, "min_water_surface_m": 8},
          "abort_on_geofence_breach": False}

# A case keeps every photo's count and at most this many photo positions, evenly strided, to keep the file small.
PHOTO_SAMPLES = 120

# 1 mm in degrees, as geo.py.
DEGREE_TOLERANCE = 1e-8
METRIC_TOLERANCE_M = 0.001


def _deg(value: float) -> float:
    return round(value, DEG_DIGITS)


def point(lon: float, lat: float) -> dict[str, float]:
    return {"lat_deg": lat, "lon_deg": lon}


class Gen:
    def __init__(self, rng: random.Random) -> None:
        self.rng = rng

    def site(self) -> tuple[float, float]:
        return (self.rng.uniform(*SITE_LON), self.rng.uniform(*SITE_LAT))

    def ring(self, centre: tuple[float, float], radius_m: float, kind: str) -> list[tuple[float, float]]:
        """Vertices as (lon, lat), not closed."""
        rng = self.rng
        lon0, lat0 = centre
        m_per_deg_lon = M_PER_DEG_LAT * math.cos(math.radians(lat0))
        if kind == "rectangle":
            w, h = radius_m, radius_m * rng.uniform(0.3, 1.0)
            turn = math.radians(rng.uniform(0, 180))
            local = [(-w, -h), (w, -h), (w, h), (-w, h)]
            offsets = [(x * math.cos(turn) - y * math.sin(turn), x * math.sin(turn) + y * math.cos(turn)) for x, y in local]
        elif kind == "u_shape":
            w, h, t = radius_m, radius_m * rng.uniform(0.6, 1.0), radius_m * rng.uniform(0.25, 0.4)
            local = [(-w, -h), (w, -h), (w, h), (w - t, h), (w - t, -h + t), (-w + t, -h + t), (-w + t, h), (-w, h)]
            turn = math.radians(rng.uniform(0, 360))
            offsets = [(x * math.cos(turn) - y * math.sin(turn), x * math.sin(turn) + y * math.cos(turn)) for x, y in local]
        else:
            n = rng.randint(3, 12)
            angles = sorted(rng.uniform(0, 2 * math.pi) for _ in range(n))
            low = 0.75 if kind == "convex" else 0.35
            offsets = [(radius_m * rng.uniform(low, 1.0) * math.cos(a), radius_m * rng.uniform(low, 1.0) * math.sin(a))
                       for a in angles]
        return [(_deg(lon0 + x / m_per_deg_lon), _deg(lat0 + y / M_PER_DEG_LAT)) for x, y in offsets]

    def angle(self) -> float:
        rng = self.rng
        r = rng.random()
        if r < 0.15:
            return float(rng.choice((0, 45, 90, 180, 270)))
        if r < 0.25:
            return round(rng.uniform(-180, 540), 3)
        return round(rng.uniform(0, 360), 3)

    def camera(self) -> dict[str, Any]:
        return dict(self.rng.choice(CAMERAS))

    def pattern(self) -> dict[str, Any]:
        rng = self.rng
        kind = rng.choice(("spacing", "spacing", "camera", "gsd"))
        overlap = {"front": rng.choice((0.6, 0.7, 0.75, 0.8, 0.85)), "side": rng.choice((0.6, 0.65, 0.7, 0.75))}
        if kind == "spacing":
            photo = rng.choice((None, None, 8.0, 15.0, round(rng.uniform(5, 40), 2)))
            return {"kind": "spacing", "alt_m": float(rng.choice((30, 45, 60, 80, 100, 120))),
                    "line_spacing_m": round(rng.uniform(8, 60), 2), "photo_distance_m": photo}
        if kind == "camera":
            return {"kind": "camera", "camera": self.camera(), "overlap": overlap,
                    "height": {"kind": "altitude", "alt_m": float(rng.choice((40, 60, 80, 100, 120)))}}
        return {"kind": "camera", "camera": self.camera(), "overlap": overlap,
                "height": {"kind": "gsd", "m_per_px": rng.choice((0.008, 0.01, 0.012, 0.015, 0.02, 0.025)),
                           "min_alt_m": 20.0, "max_alt_m": 120.0}}


def old_request(mission_id: str, ring: list[tuple[float, float]], angle: float, pattern: dict[str, Any]) -> dict[str, Any]:
    params: dict[str, Any] = {"polygon": [[lat, lon] for lon, lat in ring], "angle_deg": angle}
    request: dict[str, Any] = {"mission_id": mission_id, "template": "area_survey", "provenance": PROVENANCE,
                               "safety": SAFETY, "params": params}
    if pattern["kind"] == "spacing":
        params["altitude_m"] = pattern["alt_m"]
        params["line_spacing_m"] = pattern["line_spacing_m"]
        if pattern["photo_distance_m"] is not None:
            params["camera_trigger_distance_m"] = pattern["photo_distance_m"]
        return request
    camera = {k: v for k, v in pattern["camera"].items() if k != "label"}
    camera |= {"front_overlap": pattern["overlap"]["front"], "side_overlap": pattern["overlap"]["side"]}
    height = pattern["height"]
    if height["kind"] == "altitude":
        params["altitude_m"] = height["alt_m"]
        params["camera"] = camera
    else:
        request["survey_profile"] = {"name": pattern["camera"]["label"],
                                     "camera": camera | {"label": pattern["camera"]["label"]},
                                     "target_gsd_m_per_px": height["m_per_px"],
                                     "min_altitude_m": height["min_alt_m"], "max_altitude_m": height["max_alt_m"]}
    return request


def new_body(survey_id: str, ring: list[tuple[float, float]], angle: float, pattern: dict[str, Any]) -> dict[str, Any]:
    return {"survey_id": survey_id, "area": [point(lon, lat) for lon, lat in ring], "angle_deg": angle,
            "pattern": pattern}


class Old:
    def __init__(self) -> None:
        from backend.missions.mission_application import mission_service as service_module
        from backend.missions.mission_application.mission_request_models import (
            LegSeparationRequest,
            MissionPlanRequest,
            SharedMissionPlanRequest,
        )
        from backend.missions.mission_planning import survey_photo_coverage
        from backend.missions.mission_planning.camera_spacing import CameraSpec, compute_camera_spacing
        from backend.platform.result import Err
        from backend.spatial import from_metric, to_metric

        self.service = service_module.MissionService()
        self.MissionPlanRequest = MissionPlanRequest
        self.SharedMissionPlanRequest = SharedMissionPlanRequest
        self.LegSeparationRequest = LegSeparationRequest
        self.coverage = survey_photo_coverage
        self.CameraSpec = CameraSpec
        self.compute_camera_spacing = compute_camera_spacing
        self.Err = Err
        self.to_metric = to_metric
        self.from_metric = from_metric
        self.sources = [source_of(self.service.plan), source_of(self.service.plan_shares),
                        source_of(survey_photo_coverage.photo_coverage), source_of(self.service.leg_separation)]

    def photos(self, waypoints: list[tuple[float, float]], trigger_m: float) -> list[tuple[float, float]]:
        """Where photo_coverage puts a photo along the route. Its footprint is made larger than the route so every
        photo builds a footprint polygon, whose centre is the photo position."""
        from shapely.geometry import Polygon

        route = [self.to_metric(p) for p in waypoints]
        x0, y0 = route[0]
        probe = Polygon([(x0, y0), (x0 + 4, y0), (x0 + 4, y0 + 4), (x0, y0 + 4)])
        centres: list[tuple[float, float]] = []

        def recording(corners: Any) -> Any:
            centres.append((sum(c[0] for c in corners) / 4, sum(c[1] for c in corners) / 4))
            return Polygon(corners)

        real = self.coverage.Polygon
        self.coverage.Polygon = recording
        try:
            result = self.coverage.photo_coverage(probe, [route], trigger_distance_m=trigger_m,
                                                  footprint_across_m=1.0e7, footprint_along_m=1.0e7)
        finally:
            self.coverage.Polygon = real
        if result.photos != len(centres):
            raise SystemExit(f"photo_coverage counted {result.photos} photos, recorded {len(centres)}")
        return [self.from_metric(c) for c in centres]

    def spacing_of(self, pattern: dict[str, Any], planned: Any) -> float:
        if pattern["kind"] == "spacing":
            return pattern["line_spacing_m"]
        if pattern["height"]["kind"] == "gsd":
            return planned.survey_profile.line_spacing_m
        camera = {k: v for k, v in pattern["camera"].items() if k != "label"}
        spec = self.CameraSpec(**camera, front_overlap=pattern["overlap"]["front"], side_overlap=pattern["overlap"]["side"])
        return self.compute_camera_spacing(spec, pattern["height"]["alt_m"]).value.line_spacing_m

    def planned(self, mission: Any, pattern: dict[str, Any], planned: Any) -> dict[str, Any]:
        steps = mission.steps
        waypoints = [(s.position.lon, s.position.lat) for s in steps if s.kind == "waypoint"]
        alts = {s.position.alt_m for s in steps if s.kind == "waypoint"}
        refs = {s.position.altitude_reference.value for s in steps if s.kind == "waypoint"}
        assert len(alts) == 1 and refs == {"relative_home"}, (alts, refs)
        triggers = [s.distance_m for s in steps if s.kind == "camera_trigger_distance"]
        trigger = triggers[0] if triggers else None
        photos = self.photos(waypoints, trigger) if trigger is not None else []
        stride = max(1, math.ceil(len(photos) / PHOTO_SAMPLES))
        survey = mission.survey
        basis = None
        if survey is not None:
            camera = survey.camera
            basis = {"survey_id": survey.survey_id, "target_gsd_m_per_px": survey.target_gsd_m_per_px,
                     "front_overlap": survey.front_overlap, "side_overlap": survey.side_overlap,
                     "gimbal_pitch_deg": survey.gimbal_pitch_deg, "trigger_distance_m": survey.trigger_distance_m,
                     "line_first": survey.line_first, "line_last": survey.line_last, "line_total": survey.line_total,
                     "georeferencing": survey.georeferencing,
                     "camera": None if camera is None else camera.model_dump()}
        return {"outcome": "planned", "alt_m": alts.pop(), "line_spacing_m": self.spacing_of(pattern, planned),
                "photo_distance_m": trigger, "item_count": len(steps),
                "waypoints": [point(lon, lat) for lon, lat in waypoints],
                "photo_count": len(photos), "photo_stride": stride,
                "photos": [point(lon, lat) for lon, lat in photos[::stride]], "basis": basis}

    def area(self, survey_id: str, ring: list[tuple[float, float]], angle: float, pattern: dict[str, Any]) -> dict[str, Any]:
        request = self.MissionPlanRequest(**old_request(survey_id, ring, angle, pattern))
        result = self.service.plan(request)
        if isinstance(result, self.Err):
            return {"outcome": "rejected", "code": result.error.code, "detail": result.error.message}
        return self.planned(result.value.mission, pattern, result.value)

    def split(self, survey_id: str, ring: list[tuple[float, float]], angle: float, pattern: dict[str, Any],
              count: int, shape: str) -> dict[str, Any]:
        request = self.SharedMissionPlanRequest(**old_request(survey_id, ring, angle, pattern),
                                                split={"count": count, "shape": shape})
        result = self.service.plan_shares(request)
        if isinstance(result, self.Err):
            return {"outcome": "rejected", "code": result.error.code, "detail": result.error.message}
        shares = []
        for share in result.value:
            planned = self.planned(share.plan.mission, pattern, share.plan)
            del planned["outcome"]
            shares.append({"index": share.index, "area_m2": share.area_m2,
                           "polygon": [point(p.lon, p.lat) for p in share.polygon], **planned})
        return {"outcome": "planned", "shares": shares}

    def separation(self, legs: list[dict[str, Any]], horizontal: float, vertical: float) -> list[dict[str, Any]]:
        request = self.LegSeparationRequest(
            legs=[{"id": leg["id"], "name": leg["name"],
                   "points": [{"lon": p[0], "lat": p[1], "alt_m": p[2]} for p in leg["points"]]} for leg in legs],
            horizontal_minimum_m=horizontal, vertical_minimum_m=vertical)
        return [{"a": {"id": a.a_id, "name": a.a_name}, "b": {"id": a.b_id, "name": a.b_name},
                 "horizontal_m": a.horizontal_m, "vertical_m": a.vertical_m,
                 "at": point(a.lon, a.lat), "conflict": a.conflict}
                for a in self.service.leg_separation(request)]


AREA_CATEGORIES = (
    # (category, count, ring kind, radius range m)
    ("convex", 150, "convex", (40, 700)),
    ("concave", 120, "concave", (60, 700)),
    ("rectangle", 60, "rectangle", (30, 600)),
    ("u_shape", 40, "u_shape", (80, 500)),
)


def area_cases(gen: Gen, old: Old) -> list[dict[str, Any]]:
    rng = gen.rng
    cases: list[dict[str, Any]] = []
    for category, count, kind, radius in AREA_CATEGORIES:
        for _ in range(count):
            ring = gen.ring(gen.site(), rng.uniform(*radius), kind)
            angle, pattern = gen.angle(), gen.pattern()
            survey_id = f"area-{len(cases) + 1}"
            cases.append({"category": category, "input": new_body(survey_id, ring, angle, pattern),
                          "result": old.area(survey_id, ring, angle, pattern)})

    def edge(category: str, ring: list[tuple[float, float]], pattern: dict[str, Any], angle: float = 0.0) -> None:
        survey_id = f"area-{len(cases) + 1}"
        cases.append({"category": category, "input": new_body(survey_id, ring, angle, pattern),
                      "result": old.area(survey_id, ring, angle, pattern)})

    base = (127.3845, 36.3504)
    spacing = {"kind": "spacing", "alt_m": 60.0, "line_spacing_m": 20.0, "photo_distance_m": None}
    square = gen.ring(base, 200, "rectangle")
    edge("too_large", square, spacing | {"line_spacing_m": 0.5})
    edge("too_large", gen.ring(base, 600, "u_shape"), spacing | {"line_spacing_m": 2.2})
    edge("zero_coverage", gen.ring(base, 15, "rectangle"), spacing | {"line_spacing_m": 200.0})
    edge("invalid_value", square, spacing | {"line_spacing_m": 0.0})
    edge("invalid_value", square, spacing | {"alt_m": -5.0})
    edge("invalid_value", square, spacing | {"photo_distance_m": 0.0})
    camera = {"kind": "camera", "camera": dict(CAMERAS[1]), "overlap": {"front": 0.8, "side": 0.7},
              "height": {"kind": "gsd", "m_per_px": 0.2, "min_alt_m": 20.0, "max_alt_m": 120.0}}
    edge("gsd_out_of_range", square, camera)
    edge("gsd_out_of_range", square, camera | {"height": {"kind": "gsd", "m_per_px": 0.001, "min_alt_m": 20.0,
                                                          "max_alt_m": 120.0}})
    edge("invalid_value", square, camera | {"overlap": {"front": 1.0, "side": 0.7},
                                            "height": {"kind": "altitude", "alt_m": 60.0}})
    lon, lat = base
    edge("invalid_area", [(lon, lat), (_deg(lon + 0.002), _deg(lat + 0.002)), (_deg(lon + 0.002), lat),
                          (lon, _deg(lat + 0.002))], spacing)
    edge("invalid_area", [(lon, lat), (_deg(lon + 0.001), lat), (_deg(lon + 0.002), lat)], spacing)
    edge("invalid_area", [(lon, lat), (_deg(lon + 0.001), lat)], spacing)
    while len(cases) < AREA_CASES:
        ring = gen.ring(gen.site(), rng.uniform(40, 500), "convex")
        edge("convex", ring, gen.pattern(), gen.angle())
    return cases


def split_cases(gen: Gen, old: Old) -> list[dict[str, Any]]:
    rng = gen.rng
    cases: list[dict[str, Any]] = []

    def add(category: str, ring: list[tuple[float, float]], angle: float, pattern: dict[str, Any], count: int,
            shape: str) -> None:
        survey_id = f"split-{len(cases) + 1}"
        body = new_body(survey_id, ring, angle, pattern) | {"split": {"count": count, "shape": shape}}
        cases.append({"category": category, "input": body,
                      "result": old.split(survey_id, ring, angle, pattern, count, shape)})

    for _ in range(40):
        add("columns", gen.ring(gen.site(), rng.uniform(150, 600), rng.choice(("convex", "rectangle"))), gen.angle(),
            gen.pattern(), rng.randint(1, 6), "columns")
    for _ in range(20):
        add("rows", gen.ring(gen.site(), rng.uniform(150, 600), rng.choice(("convex", "rectangle"))), gen.angle(),
            gen.pattern(), rng.randint(2, 6), "rows")
    for _ in range(15):
        add("grid", gen.ring(gen.site(), rng.uniform(250, 700), rng.choice(("convex", "rectangle"))), gen.angle(),
            gen.pattern(), rng.choice((4, 6, 8, 9, 12)), "grid")
    for _ in range(12):
        add("concave", gen.ring(gen.site(), rng.uniform(200, 600), rng.choice(("concave", "u_shape"))), gen.angle(),
            gen.pattern(), rng.randint(2, 5), rng.choice(("columns", "rows")))
    for _ in range(5):
        add("too_thin", gen.ring(gen.site(), rng.uniform(20, 40), "rectangle"), gen.angle(), gen.pattern(),
            rng.randint(6, 16), "columns")
    add("grid_prime", gen.ring(gen.site(), 300, "rectangle"), 0.0, gen.pattern(), 7, "grid")
    add("too_many", gen.ring(gen.site(), 300, "rectangle"), 0.0, gen.pattern(), 17, "columns")
    while len(cases) < SPLIT_CASES:
        add("columns", gen.ring(gen.site(), rng.uniform(150, 600), "convex"), gen.angle(), gen.pattern(),
            rng.randint(2, 4), rng.choice(("columns", "rows")))
    return cases


class PlanGen:
    """Old-shape plans with two to four lanes near one place, so legs come close."""

    def __init__(self, gen: Gen, old: Old) -> None:
        self.gen = gen
        self.old = old
        self.counter = 0

    def next_id(self) -> str:
        self.counter += 1
        return f"c{self.counter}"

    def command(self, kind: str, **fields: Any) -> dict[str, Any]:
        return {"id": self.next_id(), "kind": kind, "label": LABELS[kind], **fields}

    def near(self, base: tuple[float, float], spread_m: float) -> list[float]:
        rng = self.gen.rng
        lon0, lat0 = base
        m_per_deg_lon = M_PER_DEG_LAT * math.cos(math.radians(lat0))
        return [_deg(lon0 + rng.uniform(-spread_m, spread_m) / m_per_deg_lon),
                _deg(lat0 + rng.uniform(-spread_m, spread_m) / M_PER_DEG_LAT)]

    def altitude(self) -> int:
        return self.gen.rng.choice((20, 30, 40, 45, 50, 60, 75, 90, 120))

    def survey(self, base: tuple[float, float]) -> dict[str, Any]:
        rng = self.gen.rng
        planned: dict[str, Any] = {"outcome": "rejected"}
        while planned["outcome"] != "planned":
            centre = tuple(self.near(base, 150))
            ring = self.gen.ring(centre, rng.uniform(40, 150), rng.choice(("convex", "rectangle", "concave")))
            angle = self.gen.angle()
            alt = self.altitude()
            spacing = round(rng.uniform(15, 40), 2)
            pattern = {"kind": "spacing", "alt_m": float(alt), "line_spacing_m": spacing, "photo_distance_m": None}
            planned = self.old.area("sep", ring, angle, pattern)
        return self.command(
            "survey_preview", altitude=alt,
            params={"area": [[lon, lat] for lon, lat in ring], "lineSpacingM": spacing, "angleDeg": angle,
                    "capture": {"photo": "off", "video": False}},
            planStatus="planned",
            plannedWaypoints=[[p["lon_deg"], p["lat_deg"]] for p in planned["waypoints"]],
        )

    def positioned(self, base: tuple[float, float], spread_m: float) -> dict[str, Any]:
        rng = self.gen.rng
        kind = rng.choice(("waypoint", "waypoint", "waypoint", "loiter_time", "loiter_turns", "loiter_to_alt"))
        fields: dict[str, Any] = {"position": self.near(base, spread_m), "altitude": self.altitude()}
        if kind == "loiter_time":
            fields["loiterTime"] = 10
        if kind == "loiter_turns":
            fields["turns"] = 1
        return self.command(kind, **fields)

    def lane_commands(self, base: tuple[float, float]) -> list[dict[str, Any]]:
        rng = self.gen.rng
        commands: list[dict[str, Any]] = []
        for _ in range(rng.randint(0, 4)):
            r = rng.random()
            if r < 0.3:
                commands.append(self.survey(base))
            elif r < 0.4:
                commands.append(self.command("change_speed", speed=8))
            elif r < 0.45:
                commands.append(self.command("set_roi", position=self.near(base, 200), altitude=0))
            else:
                commands.append(self.positioned(base, 250))
        return commands

    def plan(self) -> dict[str, Any]:
        rng = self.gen.rng
        base = self.gen.site()
        start = [self.command("takeoff", altitude=self.altitude())]
        if rng.random() < 0.25:
            start.append(self.positioned(base, 100))
        end: list[dict[str, Any]] = []
        if rng.random() < 0.2:
            end.append(self.positioned(base, 100))
        end.append(self.command(rng.choice(("rtl", "land"))))
        lanes = [{"id": f"lane_{i}", "name": f"Vehicle {i + 1}", "commands": self.lane_commands(base)}
                 for i in range(rng.choice((1, 2, 2, 3, 3, 4)))]
        return {"commonStart": start, "lanes": lanes, "commonEnd": end}


def run_old_frontend(old_root: Path, plans: list[dict[str, Any]]) -> list[list[dict[str, Any]]]:
    node = shutil.which("node")
    if node is None:
        raise SystemExit("node is not on PATH; the old plan screen code needs Node 22.13 or later")
    result = subprocess.run([node, str(DUMP_DIR / "old_frontend_survey.mjs"), str(old_root)], input=json.dumps(plans),
                            capture_output=True, text=True, encoding="utf-8", check=False)
    if result.returncode != 0:
        raise SystemExit(f"old_frontend_survey.mjs failed:\n{result.stderr}")
    return json.loads(result.stdout)


def separation_cases(gen: Gen, old: Old, old_root: Path) -> list[dict[str, Any]]:
    rng = gen.rng
    plans_gen = PlanGen(gen, old)
    plans = [plans_gen.plan() for _ in range(SEPARATION_CASES)]
    minimums = [(rng.choice((30.0, 30.0, 20.0, 50.0, round(rng.uniform(10, 80), 1))),
                 rng.choice((15.0, 15.0, 10.0, 20.0, round(rng.uniform(5, 30), 1)))) for _ in plans]
    legs_of = run_old_frontend(old_root, plans)
    cases = []
    for plan, legs, (horizontal, vertical) in zip(plans, legs_of, minimums, strict=True):
        approaches = old.separation(legs, horizontal, vertical)
        cases.append({"category": f"lanes_{len(plan['lanes'])}", "plan": to_new_plan(plan, {}, []), "old_plan": plan,
                      "horizontal_minimum_m": horizontal, "vertical_minimum_m": vertical,
                      "legs": legs, "approaches": approaches})
    return cases


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "survey")
    args = parser.parse_args(argv)
    commit = use_old_backend()
    old_root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))
    old = Old()
    gen = Gen(random.Random(SEED))

    area = area_cases(gen, old)
    split = split_cases(gen, old)
    separation = separation_cases(gen, old, old_root)

    versions = package_versions("pyproj", "shapely", "numpy")
    from pyproj import proj_version_str
    from shapely import geos_version_string

    node_version = subprocess.run([shutil.which("node") or "node", "--version"], capture_output=True, text=True,
                                  check=True).stdout.strip()
    generated_by = {"script": "parity/fixtures/dump/survey.py", "seed": SEED, "PROJ": proj_version_str,
                    "GEOS": geos_version_string, **versions}
    tolerance = {"degrees": DEGREE_TOLERANCE, "metres": METRIC_TOLERANCE_M, "counts": "exact", "codes": "exact"}
    write_fixture(args.out / "area.json", {"source": old.sources[:3], "commit": commit, "tolerance": tolerance,
                                           "generated_by": generated_by}, area)
    write_fixture(args.out / "split.json", {"source": old.sources[:3], "commit": commit, "tolerance": tolerance,
                                            "generated_by": generated_by}, split)
    write_fixture(args.out / "separation.json", {
        "source": ["frontend/src/plan/plan_separation.ts buildLegPaths", old.sources[3]], "commit": commit,
        "tolerance": {"degrees": DEGREE_TOLERANCE, "metres": METRIC_TOLERANCE_M, "conflict": "exact"},
        "generated_by": generated_by | {"node": node_version}}, separation)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
