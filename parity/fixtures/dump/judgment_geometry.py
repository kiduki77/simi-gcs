"""Dump the capture judgment geometry of the old GCS: the local metric frame, the camera ground projection,
the principal-axis grid and its GDAL rasterization, plan lines, the judgment extent, footprint overlap counts and
the group refusals.

Cases are synthetic. Plans are old-shape step dicts (lawnmower surveys, fleet blocks, reinspection flights, broken
plans). Grids carry the polygon coordinates the old code saw, so the Rust grid is checked on the same input. Masks and
counts are written as row runs `[row, col_start, col_stop]` (counts add the value).

Usage: python parity/fixtures/dump/judgment_geometry.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 6009
FRAME_CASES = 40
CAMERA_CASES = 200
GRID_CASES = 120
PLAN_CASES = 160
EXTENT_CASES = 160
GROUP_CASES = 60
DEG_DIGITS = 9
M_DIGITS = 3
M_PER_DEG = 111_320.0


def _deg(value: float) -> float:
    return round(value, DEG_DIGITS)


def _m(value: float) -> float:
    return round(value, M_DIGITS)


def _xy(point: Any) -> list[float]:
    return [float(point[0]), float(point[1])]


def _runs(array: Any, valued: bool) -> list[list[int]]:
    out: list[list[int]] = []
    for row in range(array.shape[0]):
        values = array[row]
        col = 0
        while col < values.shape[0]:
            value = int(values[col])
            if value == 0:
                col += 1
                continue
            stop = col
            while stop < values.shape[0] and int(values[stop]) == value:
                stop += 1
            out.append([row, col, stop, value] if valued else [row, col, stop])
            col = stop
    return out


def _grid_json(grid: Any) -> dict[str, Any]:
    return {
        "angle_rad": grid.angle_rad,
        "u0": grid.u0,
        "v0": grid.v0,
        "resolution_m": grid.resolution_m,
        "nx": grid.nx,
        "ny": grid.ny,
    }


def _polygons_json(geometry: Any) -> list[dict[str, Any]]:
    """Every polygon part with its exterior and holes, in the coordinates the old code holds."""
    from shapely.geometry import Polygon

    parts = [geometry] if isinstance(geometry, Polygon) else list(getattr(geometry, "geoms", ()))
    out = []
    for part in parts:
        if not isinstance(part, Polygon) or part.is_empty:
            continue
        out.append(
            {
                "exterior": [_xy(p) for p in part.exterior.coords],
                "holes": [[_xy(p) for p in ring.coords] for ring in part.interiors],
            }
        )
    return out


def _quaternion(rng: random.Random, max_tilt_deg: float) -> list[float]:
    roll = math.radians(rng.uniform(-max_tilt_deg, max_tilt_deg))
    pitch = math.radians(rng.uniform(-max_tilt_deg, max_tilt_deg))
    yaw = math.radians(rng.uniform(-180, 180))
    cr, sr = math.cos(roll / 2), math.sin(roll / 2)
    cp, sp = math.cos(pitch / 2), math.sin(pitch / 2)
    cy, sy = math.cos(yaw / 2), math.sin(yaw / 2)
    q = [cr * cp * cy + sr * sp * sy, sr * cp * cy - cr * sp * sy, cr * sp * cy + sr * cp * sy, cr * cp * sy - sr * sp * cy]
    return [round(c, 12) for c in q]


def _camera(rng: random.Random, projection: Any) -> Any:
    hfov = round(rng.uniform(40, 95), 3)
    vfov = round(hfov * rng.uniform(0.55, 0.8), 3)
    return projection.CaptureCamera(
        hfov_deg=hfov,
        vfov_deg=vfov,
        image_width_px=rng.choice((None, 4000, 5472)),
        mount=rng.choice(("gimbal", "fixed")),
        source="registry",
    )


def _camera_json(camera: Any) -> dict[str, Any]:
    return {"hfov_deg": camera.hfov_deg, "vfov_deg": camera.vfov_deg, "mount": camera.mount}


# ---- frame ----


def _frame_case(rng: random.Random, index: int, frame_mod: Any) -> dict[str, Any]:
    lat, lon = _deg(rng.uniform(33.0, 38.6)), _deg(rng.uniform(124.5, 131.0))
    if index == 0:
        lat, lon = 0.0, 0.0
    frame = frame_mod.LocalMetricFrame(lat, lon)
    points = [{"lat": _deg(lat + rng.uniform(-0.02, 0.02)), "lon": _deg(lon + rng.uniform(-0.02, 0.02))} for _ in range(6)]
    offsets = [[_m(rng.uniform(-2000, 2000)), _m(rng.uniform(-2000, 2000))] for _ in range(6)]
    return {
        "name": f"frame-{index}",
        "kind": "frame",
        "origin": {"lat": lat, "lon": lon},
        "points": points,
        "offsets": offsets,
        "expected": {
            "xy": [_xy(frame.xy(p["lat"], p["lon"])) for p in points],
            "lonlat": [_xy(frame.lonlat(x, y)) for x, y in offsets],
        },
    }


# ---- camera ----


def _camera_case(rng: random.Random, index: int, projection: Any, material: Any) -> dict[str, Any]:
    camera = None if rng.random() < 0.1 else _camera(rng, projection)
    vehicle_q = _quaternion(rng, rng.choice((3, 15, 40)))
    gimbal = None
    gimbal_measured = rng.random() < 0.5
    if gimbal_measured or rng.random() < 0.3:
        if rng.random() < 0.85:
            # A gimbal looking down at -90..-20 degrees of pitch.
            pitch = math.radians(rng.uniform(-90, -20))
            roll = math.radians(rng.uniform(-5, 5))
            yaw = math.radians(rng.uniform(-180, 180))
            cr, sr = math.cos(roll / 2), math.sin(roll / 2)
            cp, sp = math.cos(pitch / 2), math.sin(pitch / 2)
            cy, sy = math.cos(yaw / 2), math.sin(yaw / 2)
            q = [cr * cp * cy + sr * sp * sy, sr * cp * cy - cr * sp * sy, cr * sp * cy + sr * cp * sy, cr * cp * sy - sr * sp * cy]
            gimbal = material.GimbalAttitude(tuple(round(c, 12) for c in q), rng.choice(("earth", "mixed", "unknown")), None)
    pose = material.CameraPose(
        lat=0.0, lon=0.0, alt_rel_m=0.0, vehicle_q=tuple(vehicle_q), body_rate_rad_s=None, speed_m_s=None, gimbal=gimbal
    )
    height = rng.choice((_m(rng.uniform(5, 150)), 0.0, -3.0)) if index % 10 == 9 else _m(rng.uniform(5, 150))
    pointing = projection.camera_pointing(camera, gimbal_measured=gimbal_measured)
    axes = projection.camera_axes(pose, pointing)
    expected: dict[str, Any] = {"pointing": pointing, "axes": None}
    pixels = [[round(rng.random(), 6), round(rng.random(), 6), round(rng.uniform(0.5, 2.0), 6)] for _ in range(3)]
    if axes is not None:
        expected["axes"] = {
            "boresight": [float(v) for v in axes.boresight],
            "right": [float(v) for v in axes.right],
            "up": [float(v) for v in axes.up],
            "off_nadir_deg": axes.off_nadir_deg,
        }
        if camera is not None:
            corners = projection.footprint_offsets(axes, camera, height)
            expected["footprint"] = None if corners is None else [_xy(c) for c in corners]
            expected["pixel_rays"] = [[float(v) for v in projection.pixel_ray(axes, camera, *p)] for p in pixels]
            rays = [projection.pixel_ray(axes, camera, *p) for p in pixels]
            expected["pixel_ground"] = [None if (g := projection.ground_offset(r, height)) is None else _xy(g) for r in rays]
    if camera is not None:
        expected["nadir_size"] = _xy(projection.nadir_footprint_size_m(camera, height))
    expected["euler"] = list(projection.euler_zyx(tuple(vehicle_q)))
    return {
        "name": f"camera-{index}",
        "kind": "camera",
        "camera": None if camera is None else _camera_json(camera),
        "vehicle_q": vehicle_q,
        "gimbal": None if gimbal is None else {"q": list(gimbal.q), "frame": gimbal.frame},
        "gimbal_measured": gimbal_measured,
        "height_m": height,
        "pixels": pixels,
        "expected": expected,
    }


# ---- grid ----


def _area(rng: random.Random, kind: str) -> Any:
    from shapely import affinity
    from shapely.geometry import MultiPolygon, Point, Polygon, box

    cx, cy = _m(rng.uniform(-300, 300)), _m(rng.uniform(-300, 300))
    if kind == "aligned":
        # Integer corners on a 0.5 m grid: edges fall on cell edges and cell centres.
        w, h = rng.randint(4, 120), rng.randint(4, 80)
        x0, y0 = math.floor(cx), math.floor(cy)
        return box(x0, y0, x0 + w, y0 + h)
    if kind == "rotated":
        w, h = rng.uniform(20, 400), rng.uniform(10, 200)
        shape = affinity.rotate(box(-w / 2, -h / 2, w / 2, h / 2), rng.uniform(0, 360), origin=(0, 0))
        return Polygon([(_m(x + cx), _m(y + cy)) for x, y in shape.exterior.coords])
    if kind == "hull":
        points = [(_m(cx + rng.uniform(-200, 200)), _m(cy + rng.uniform(-120, 120))) for _ in range(rng.randint(3, 30))]
        hull = Polygon(points).convex_hull
        return hull if isinstance(hull, Polygon) else Point(cx, cy).buffer(10)
    if kind == "lshape":
        a, b = rng.uniform(40, 200), rng.uniform(40, 200)
        t = rng.uniform(10, 40)
        shape = Polygon([(0, 0), (a, 0), (a, t), (t, t), (t, b), (0, b)])
        shape = affinity.rotate(shape, rng.uniform(0, 360), origin=(0, 0))
        return Polygon([(_m(x + cx), _m(y + cy)) for x, y in shape.exterior.coords])
    if kind == "holed":
        w, h = rng.uniform(80, 300), rng.uniform(80, 300)
        outer = [(-w / 2, -h / 2), (w / 2, -h / 2), (w / 2, h / 2), (-w / 2, h / 2)]
        inner = [(-w / 5, -h / 5), (-w / 5, h / 5), (w / 5, h / 5), (w / 5, -h / 5)]
        angle = math.radians(rng.uniform(0, 180))
        c, s = math.cos(angle), math.sin(angle)

        def place(ring: list[tuple[float, float]]) -> list[tuple[float, float]]:
            return [(_m(cx + c * x - s * y), _m(cy + s * x + c * y)) for x, y in ring]

        return Polygon(place(outer), [place(inner)])
    if kind == "multi":
        parts = []
        for k in range(rng.randint(2, 3)):
            w, h = rng.uniform(20, 120), rng.uniform(20, 120)
            parts.append(box(_m(cx + 250 * k), _m(cy + rng.uniform(-50, 50)), _m(cx + 250 * k + w), _m(cy + h)))
        return MultiPolygon(parts)
    if kind == "large":
        w, h = rng.uniform(1500, 2600), rng.uniform(900, 1400)
        shape = affinity.rotate(box(-w / 2, -h / 2, w / 2, h / 2), rng.uniform(0, 180), origin=(0, 0))
        return Polygon([(_m(x + cx), _m(y + cy)) for x, y in shape.exterior.coords])
    raise ValueError(kind)


def _footprints(rng: random.Random, area: Any, kind: str, projection: Any, material: Any) -> list[Any]:
    from shapely.geometry import Polygon

    minx, miny, maxx, maxy = area.bounds
    out = []
    for _ in range(rng.randint(1, 12)):
        x, y = rng.uniform(minx - 20, maxx + 20), rng.uniform(miny - 20, maxy + 20)
        if kind == "aligned":
            # Corners on cell centres and cell edges of a 0.5 m grid.
            x, y = round(x * 4) / 4, round(y * 4) / 4
            w, h = rng.randint(1, 80) / 4, rng.randint(1, 80) / 4
            out.append((Polygon([(x, y), (x + w, y), (x + w, y + h), (x, y + h)]), (x + w / 2, y + h / 2)))
            continue
        camera = _camera(rng, projection)
        q = _quaternion(rng, 12)
        pose = material.CameraPose(0.0, 0.0, 0.0, tuple(q), None, None, None)
        axes = projection.camera_axes(pose, "body_fixed")
        corners = projection.footprint_offsets(axes, camera, rng.uniform(10, 80))
        if corners is None:
            continue
        out.append((Polygon([(_m(x + dx), _m(y + dy)) for dx, dy in corners]), (_m(x), _m(y))))
    return out


def _grid_case(rng: random.Random, index: int, grid_mod: Any, analysis: Any, projection: Any, material: Any) -> dict[str, Any]:
    kind = ("aligned", "rotated", "hull", "lshape", "holed", "multi", "large")[index % 7]
    area = _area(rng, kind)
    visit = rng.choice((0.0, 0.0, rng.uniform(0, 5e6), rng.uniform(1e7, 9e7)))
    margin = rng.choice((0.0, 0.0, _m(rng.uniform(0, 40))))
    grid = grid_mod.grid_along(area, visit, margin_m=margin)
    footprints = _footprints(rng, area, kind, projection, material) if kind != "large" else []
    bounds = []
    for footprint, nadir in footprints:
        sigma = rng.choice((0.0, 1.0, 3.0))
        h_acc = rng.choice((None, 0.02, 1.5))
        yaw_unknown = rng.random() < 0.15
        upper = rng.random() < 0.5
        photo = SimpleNamespace(
            footprint=footprint, nadir=nadir, alt_rel_m=_m(rng.uniform(10, 80)), gnss=SimpleNamespace(h_acc_m=h_acc)
        )
        bound = analysis._bound(photo, sigma, yaw_unknown, upper=upper)
        bounds.append(
            {
                "footprint": [_xy(p) for p in footprint.exterior.coords][:-1],
                "nadir": _xy(nadir),
                "height_m": photo.alt_rel_m,
                "h_acc_m": h_acc,
                "sigma_deg": sigma,
                "yaw_unknown": yaw_unknown,
                "upper": upper,
                "area_m2": bound.area,
                "geometry": bound,
            }
        )
    nominal = analysis._count(grid, [f for f, _ in footprints])
    bounded = analysis._count(grid, [b["geometry"] for b in bounds])
    probes = [(rng.uniform(*area.bounds[0::2]), rng.uniform(*area.bounds[1::2])) for _ in range(8)]
    import numpy as np

    windows = []
    for _ in range(4):
        xs = [rng.uniform(area.bounds[0] - 30, area.bounds[2] + 30) for _ in range(3)]
        ys = [rng.uniform(area.bounds[1] - 30, area.bounds[3] + 30) for _ in range(3)]
        window = grid.window_of(np.array(xs), np.array(ys))
        windows.append(
            {
                "xs": xs,
                "ys": ys,
                "window": None if window is None else [window[0].start, window[0].stop, window[1].start, window[1].stop],
            }
        )
    for b in bounds:
        del b["geometry"]
    return {
        "name": f"grid-{index}-{kind}",
        "kind": "grid",
        "area": _polygons_json(area),
        "visit_m2": visit,
        "margin_m": margin,
        "footprints": [{"corners": [_xy(p) for p in f.exterior.coords][:-1]} for f, _ in footprints],
        "bounds": bounds,
        "probes": [list(p) for p in probes],
        "windows": windows,
        "expected": {
            "principal_angle": grid_mod.principal_angle(area),
            "grid": _grid_json(grid),
            "mask": _runs(grid.mask(area), False),
            "nominal_counts": _runs(nominal, True),
            "bound_counts": _runs(bounded, True),
            "cell_visits": grid.cell_visits,
            "cells_of": [None if (c := grid.cell_of(x, y)) is None else list(c) for x, y in probes],
            "centres": [list(grid.centre(r, c)) for r, c in ((0, 0), (grid.ny - 1, grid.nx - 1), (grid.ny // 2, grid.nx // 3))],
        },
    }


# ---- plans ----


def _survey(rng: random.Random, frame: Any, *, lines: int, heading: float, spacing: float, length: float, alt: float,
            trigger: float, start_offset: int, per_line_spans: bool, reverse: bool, connector_tilt: float = 0.0,
            alt_slope: float = 0.0, altitude_reference: str = "relative_home", shift: tuple[float, float] = (0.0, 0.0),
            pitch: float | None = -90.0, speed: float | None = None) -> list[dict[str, Any]]:
    """Old-shape steps of a lawnmower over `lines` lines, the first at offset `start_offset` lines from the origin."""
    h = math.radians(heading)
    along = (math.sin(h), math.cos(h))
    across = (math.cos(h), -math.sin(h))
    steps: list[dict[str, Any]] = [{"kind": "takeoff", "alt_m": alt}]
    if speed is not None:
        steps.append({"kind": "change_speed", "speed_m_s": speed})
    if pitch is not None:
        steps.append({"kind": "gimbal_pitch_yaw", "pitch_deg": pitch, "yaw_deg": 0.0})
    order = list(range(lines))
    if reverse:
        order.reverse()

    def waypoint(t: float, k: int, a: float) -> dict[str, Any]:
        x = shift[0] + along[0] * t + across[0] * (start_offset + k) * spacing
        y = shift[1] + along[1] * t + across[1] * (start_offset + k) * spacing
        lon, lat = frame.lonlat(x, y)
        return {"kind": "waypoint", "position": {"lat": _deg(lat), "lon": _deg(lon), "alt_m": _m(a), "altitude_reference": altitude_reference}}

    if not per_line_spans:
        steps.append({"kind": "camera_trigger_distance", "distance_m": trigger})
    for rank, k in enumerate(order):
        forward = rank % 2 == 0
        t0, t1 = (0.0, length) if forward else (length, 0.0)
        a0, a1 = alt + alt_slope * k, alt + alt_slope * k + rng.choice((0.0, 0.0, 2.0))
        if per_line_spans:
            steps.append(waypoint(t0, k, a0))
            steps.append({"kind": "camera_trigger_distance", "distance_m": trigger})
            steps.append(waypoint(t1, k, a1))
            steps.append({"kind": "camera_trigger_distance", "distance_m": 0})
        else:
            if rank > 0 and connector_tilt:
                steps.append(waypoint(t0 + connector_tilt, k, a0))
            steps.append(waypoint(t0, k, a0))
            steps.append(waypoint(t1, k, a1))
    if not per_line_spans:
        steps.append({"kind": "camera_trigger_distance", "distance_m": 0})
    steps.append({"kind": "rtl"})
    return steps


def _plan(steps: list[dict[str, Any]] | None, survey: dict[str, Any] | None = None, mission_key: str | None = None,
          firmware: str = "ardupilot") -> Any:
    payload: dict[str, Any] = {"steps": steps}
    if survey is not None:
        payload["survey"] = survey
    return SimpleNamespace(mission=SimpleNamespace(payload=payload, mission_key=mission_key, firmware=firmware))


def _plan_json(plan: Any) -> Any:
    if plan is None:
        return None
    if plan.mission is None:
        return {"mission": None}
    payload = plan.mission.payload
    return {"steps": payload.get("steps"), "survey": payload.get("survey"), "mission_key": plan.mission.mission_key}


def _intent(rng: random.Random, survey_id: str, first: int, last: int, total: int, side: float = 0.7) -> dict[str, Any]:
    return {
        "survey_id": survey_id,
        "target_gsd_m_per_px": 0.02,
        "front_overlap": 0.8,
        "side_overlap": side,
        "gimbal_pitch_deg": -90.0,
        "line_first": first,
        "line_last": last,
        "line_total": total,
        "georeferencing": rng.choice(("gcp", "rtk_no_gcp")),
    }


def _random_survey_plan(rng: random.Random, frame: Any, camera: Any, *, block: tuple[int, int, int] | None = None,
                        survey_id: str = "s1", heading: float | None = None, spacing: float | None = None,
                        length: float | None = None, alt: float | None = None) -> Any:
    heading = rng.uniform(0, 180) if heading is None else heading
    alt = _m(rng.uniform(30, 90)) if alt is None else alt
    width = 2 * alt * math.tan(math.radians(camera.hfov_deg) / 2)
    spacing = width * rng.uniform(0.25, 0.6) if spacing is None else spacing
    length = width * rng.uniform(1.2, 3.5) if length is None else length
    if block is None:
        lines = rng.randint(1, 6)
        first, last, total = 1, lines, lines
    else:
        first, last, total = block
        lines = last - first + 1
    steps = _survey(
        rng,
        frame,
        lines=lines,
        heading=heading,
        spacing=spacing,
        length=length,
        alt=alt,
        trigger=_m(rng.uniform(4, 20)),
        start_offset=first - 1,
        per_line_spans=rng.random() < 0.5,
        reverse=block is not None and rng.random() < 0.5,
        connector_tilt=rng.choice((0.0, 0.0, 3.0)),
        alt_slope=rng.choice((0.0, 0.0, 1.5)),
        pitch=rng.choice((-90.0, -90.0, None)),
        speed=rng.choice((None, 8.0)),
    )
    survey = _intent(rng, survey_id, first, last, total) if block is not None or rng.random() < 0.4 else None
    return _plan(steps, survey)


def _plan_lines_json(result: Any) -> Any:
    if isinstance(result, str):
        return result
    units = []
    for unit in result.units:
        units.append(
            {
                "spacing_m": unit.spacing_m,
                "photo_width_m": unit.photo_width_m,
                "photo_length_m": unit.photo_length_m,
                "altitude_m": unit.altitude_m,
                "off_nadir_deg": unit.off_nadir_deg,
                "cruise_speed_m_s": unit.cruise_speed_m_s,
                "end_reach_m": unit.end_reach_m,
                "band_m": unit.band_m,
                "intent": None if unit.intent is None else {"survey_id": unit.intent.survey_id, "line_first": unit.intent.line_first,
                                                          "line_last": unit.intent.line_last, "line_total": unit.intent.line_total,
                                                          "georeferencing": unit.intent.georeferencing,
                                                          "side_overlap": unit.intent.side_overlap},
            }
        )
    try:
        oblique: Any = result.oblique
    except ValueError:
        oblique = "mixed"
    return {
        "lines": [
            {
                "number": line.number,
                "unit": line.unit,
                "plan_number": line.plan_number,
                "start": list(line.start),
                "end": list(line.end),
                "start_step": line.start_step,
                "end_step": line.end_step,
                "start_alt_m": line.start_alt_m,
                "end_alt_m": line.end_alt_m,
                "trigger_m": line.trigger_m,
            }
            for line in result.lines
        ],
        "units": units,
        "spacing_m": result.spacing_m,
        "oblique": oblique,
        "surveys_closed": result.surveys_closed,
        "angles_deg": [result.angle_deg_of(u) for u in range(len(result.units))],
        "sides": [
            {
                "line": number,
                "left": [j.number for j in sides.left],
                "right": [j.number for j in sides.right],
                "left_m": sides.left_m,
                "right_m": sides.right_m,
            }
            for number, sides in sorted(result.sides.items())
        ],
    }


def _broken_plan(rng: random.Random, index: int, frame: Any, camera: Any) -> Any:
    good = _random_survey_plan(rng, frame, camera)
    steps = good.mission.payload["steps"]
    match index % 7:
        case 0:
            return None
        case 1:
            return SimpleNamespace(mission=None)
        case 2:
            return _plan(steps[:2] + [{"kind": "do_jump", "target": 1}] + steps[2:])
        case 3:
            return _plan([s for s in steps if s["kind"] != "camera_trigger_distance"])
        case 4:
            for s in steps:
                if s["kind"] == "waypoint":
                    s["position"]["altitude_reference"] = "amsl"
            return _plan(steps)
        case 5:
            return _plan([])
        case _:
            # Triggers only on legs shorter than a photo.
            return _plan(
                _survey(rng, frame, lines=2, heading=30.0, spacing=5.0, length=3.0, alt=60.0, trigger=2.0, start_offset=0,
                        per_line_spans=True, reverse=False)
            )


def _layout(rng: random.Random, plan_mod: Any) -> Any:
    return plan_mod.ReinspectionLayout(rng.choice((None, _m(rng.uniform(5, 30)))))


def _plan_case(rng: random.Random, index: int, frame_mod: Any, extent_mod: Any, projection: Any) -> dict[str, Any]:
    frame = frame_mod.LocalMetricFrame(_deg(rng.uniform(34, 38)), _deg(rng.uniform(126, 129)))
    camera = _camera(rng, projection)
    layout = None
    if index % 8 == 7:
        plan = _broken_plan(rng, index // 8, frame, camera)
    elif index % 8 == 6:
        total = rng.randint(4, 12)
        first = rng.randint(1, total)
        last = rng.randint(first, total)
        plan = _random_survey_plan(rng, frame, camera, block=(first, last, total), heading=rng.choice((0.0, 179.99, 90.0, rng.uniform(0, 180))))
    else:
        plan = _random_survey_plan(rng, frame, camera)
        if index % 5 == 0:
            layout = _layout(rng, extent_mod)
            plan.mission.mission_key = "reinspect~dev1~s1~a"
    result = extent_mod.plan_lines(plan, camera, frame, layout)
    return {
        "name": f"plan-{index}",
        "kind": "plan_lines",
        "frame": {"lat": frame.lat, "lon": frame.lon},
        "camera": _camera_json(camera),
        "plan": _plan_json(plan),
        "layout": None if layout is None else {"spacing_m": layout.spacing_m},
        "expected": _plan_lines_json(result),
    }


# ---- extents ----


def _attempt(rng: random.Random, lines: Any, unit: int, steps: int) -> dict[str, Any]:
    mine = [line for line in lines.lines if line.unit == unit]
    cut = rng.choice((len(mine), len(mine), rng.randint(0, len(mine))))
    partial = rng.random() < 0.4
    reached: list[int] = []
    if rng.random() < 0.8:
        last_step = steps - 1 if cut >= len(mine) else mine[cut].start_step if cut < len(mine) else steps - 1
        reached = [s for s in range(0, last_step + 1) if rng.random() > 0.12]
    points: list[list[float]] = []
    for k, line in enumerate(mine):
        if k > cut:
            break
        stop = line.length_m if k < cut or not partial else line.length_m * rng.uniform(0.1, 0.9)
        if k == cut and not partial:
            break
        t = 0.0
        while t <= stop and len(points) < 400:
            x, y = line.point_at(t)
            jitter = rng.uniform(-2, 2)
            dx, dy = (line.end[1] - line.start[1]) / max(line.length_m, 1e-9), -(line.end[0] - line.start[0]) / max(line.length_m, 1e-9)
            points.append([_m(x + jitter * dx), _m(y + jitter * dy)])
            t += line.trigger_m if line.trigger_m > 0 else 10.0
    if rng.random() < 0.3:
        points.append([_m(rng.uniform(-500, 500)), _m(rng.uniform(-500, 500))])
    return {"reached_steps": reached, "shutter_points": points}


GRID_SIZE_M = 1e-9


class _snapped_overlay:
    """GEOS overlays in floating precision drop whole strips when strips nearly share an edge (unary
    and pairwise unions alike, 8 of 160 extents here). Inside this block the old extent code runs its
    unions and differences on a 1e-9 m precision grid, where GEOS snap-rounds and is robust. Cases
    where the floating result differs record its area as evidence."""

    def __init__(self, module: Any) -> None:
        self.module = module

    def __enter__(self) -> None:
        import shapely
        from shapely.geometry.base import BaseGeometry

        names = {name: getattr(shapely, name) for name in dir(shapely) if not name.startswith("__")}
        floating = shapely.union_all

        def union_all(geometries: Any) -> Any:
            parts = list(geometries)
            # Lines are only united to find their centroid; that stays as the old code computed it.
            polygonal = all(part.geom_type in ("Polygon", "MultiPolygon") for part in parts)
            return floating(parts, grid_size=GRID_SIZE_M) if polygonal else floating(parts)

        names["union_all"] = union_all
        self.module.shapely = SimpleNamespace(**names)
        self.saved = (BaseGeometry.union, BaseGeometry.difference)
        BaseGeometry.union = lambda a, b, grid_size=None: shapely.union(a, b, grid_size=GRID_SIZE_M)
        BaseGeometry.difference = lambda a, b, grid_size=None: shapely.difference(a, b, grid_size=GRID_SIZE_M)

    def __exit__(self, *_: Any) -> None:
        import shapely
        from shapely.geometry.base import BaseGeometry

        self.module.shapely = shapely
        BaseGeometry.union, BaseGeometry.difference = self.saved


def _same_areas(a: Any, b: Any) -> bool:
    def areas(extent: Any) -> list[float]:
        return [extent.area.area, *(u.area for u in extent.unit_areas), *(n.area.area for n in extent.not_flown)]

    x, y = areas(a), areas(b)
    return len(x) == len(y) and all(abs(p - q) <= 1e-6 * max(abs(q), 1.0) for p, q in zip(x, y, strict=True))


def _extent_case(rng: random.Random, index: int, frame_mod: Any, extent_mod: Any, merge_mod: Any, grid_mod: Any,
                 projection: Any) -> dict[str, Any] | None:
    frame = frame_mod.LocalMetricFrame(_deg(rng.uniform(34, 38)), _deg(rng.uniform(126, 129)))
    shape = index % 6
    plans, cameras, layouts = [], [], []
    if shape in (0, 1, 2):
        camera = _camera(rng, projection)
        plans.append(_random_survey_plan(rng, frame, camera))
        cameras.append(camera)
        layouts.append(_layout(rng, extent_mod) if shape == 2 else None)
    elif shape in (3, 4):
        # Fleet blocks of one survey, side by side.
        total = rng.randint(4, 10)
        cut = sorted(rng.sample(range(1, total), rng.randint(1, min(2, total - 1))))
        bounds = list(zip([1, *[c + 1 for c in cut]], [*cut, total], strict=True))
        heading = rng.uniform(0, 180)
        alt = _m(rng.uniform(40, 80))
        base = _camera(rng, projection)
        width = 2 * alt * math.tan(math.radians(base.hfov_deg) / 2)
        spacing, length = width * 0.4, width * rng.uniform(1.5, 3.0)
        if shape == 4 and len(bounds) > 1:
            bounds = bounds[:-1]
        for first, last in bounds:
            camera = base if rng.random() < 0.7 else _camera(rng, projection)
            plans.append(_random_survey_plan(rng, frame, camera, block=(first, last, total), heading=heading, spacing=spacing,
                                             length=length, alt=alt))
            cameras.append(camera)
            layouts.append(None)
    else:
        camera = _camera(rng, projection)
        total = rng.randint(3, 8)
        first = rng.randint(1, total)
        plans.append(_random_survey_plan(rng, frame, camera, block=(first, rng.randint(first, total), total)))
        cameras.append(camera)
        layouts.append(None)
    parts = [extent_mod.plan_lines(p, c, frame, l) for p, c, l in zip(plans, cameras, layouts, strict=True)]
    if any(isinstance(p, str) for p in parts):
        return None
    lines = merge_mod.merge_plan_lines(parts)
    attempts_json = []
    for unit, plan in enumerate(plans):
        steps = len(plan.mission.payload["steps"])
        attempts_json.append([_attempt(rng, lines, unit, steps) for _ in range(rng.randint(1, 2))])
    attempts = [
        [extent_mod.SortieAttempt(a["reached_steps"], [tuple(p) for p in a["shutter_points"]]) for a in unit]
        for unit in attempts_json
    ]
    geos_extent = extent_mod.judgment_extent(lines, attempts)
    with _snapped_overlay(extent_mod):
        extent = extent_mod.judgment_extent(lines, attempts)
    expected: dict[str, Any] = {
        "attempted": [[span.line.number, span.until_m] for span in extent.attempted],
        "area_m2": extent.area.area,
        "area": _polygons_json(extent.area),
        "seam_m2": None if extent.seam is None else extent.seam.area,
        "single_line": extent.single_line,
        "unit_areas_m2": [a.area for a in extent.unit_areas],
        "not_flown": [[n.line_first, n.line_last, n.unit, n.area.area] for n in extent.not_flown],
        "span_strips_m2": [extent_mod.span_strip(lines, span).area for span in extent.attempted],
        "planned_shutters": [[_xy(p) for p in extent_mod.planned_shutters(span)] for span in extent.attempted],
        "photo_reach": [list(extent_mod.photo_reach_m(lines, span)) for span in extent.attempted],
    }
    if not _same_areas(geos_extent, extent):
        expected["floating_overlay_area_m2"] = geos_extent.area.area
    if not extent.area.is_empty:
        grid = grid_mod.grid_along(extent.area, 0.0)
        expected["grid"] = _grid_json(grid)
        expected["mask"] = _runs(grid.mask(extent.area), False)
        expected["seam_mask"] = None if extent.seam is None else _runs(grid.mask(extent.seam), False)
        expected["not_flown_masks"] = [_runs(grid.mask(n.area), False) for n in extent.not_flown]
    return {
        "name": f"extent-{index}",
        "kind": "extent",
        "frame": {"lat": frame.lat, "lon": frame.lon},
        "units": [
            {"plan": _plan_json(p), "camera": _camera_json(c), "layout": None if l is None else {"spacing_m": l.spacing_m}}
            for p, c, l in zip(plans, cameras, layouts, strict=True)
        ],
        "attempts": attempts_json,
        "expected": expected,
    }


# ---- group refusals ----


def _group_case(rng: random.Random, index: int, frame_mod: Any, analysis: Any, projection: Any) -> dict[str, Any]:
    lat, lon = _deg(rng.uniform(34, 38)), _deg(rng.uniform(126, 129))
    frame = frame_mod.LocalMetricFrame(lat, lon)
    units = []
    for k in range(rng.randint(1, 3)):
        camera = None if rng.random() < 0.12 else _camera(rng, projection)
        roll = rng.random()
        if roll < 0.05:
            plan = None
        elif roll < 0.1:
            plan = _plan([{"kind": "do_jump"}])
        else:
            plan = _random_survey_plan(rng, frame, camera or _camera(rng, projection), block=(k + 1, k + 1, 3))
            if rng.random() < 0.4:
                for step in plan.mission.payload["steps"]:
                    if step["kind"] == "gimbal_pitch_yaw":
                        step["pitch_deg"] = -55.0
            if rng.random() < 0.15:
                plan.mission.mission_key = "reinspect~dev1~s9~b"
        units.append((plan, camera))
    group = SimpleNamespace(
        units=[
            SimpleNamespace(plan=plan, camera=camera, sorties=[SimpleNamespace(material=SimpleNamespace(path=[SimpleNamespace(lat=lat, lon=lon)], shutters=()))])
            for plan, camera in units
        ]
    )
    refusal = analysis.group_refusal(group)
    return {
        "name": f"group-{index}",
        "kind": "group",
        "frame": {"lat": lat, "lon": lon},
        "units": [{"plan": _plan_json(p), "camera": None if c is None else _camera_json(c)} for p, c in units],
        "expected": None if refusal is None else list(refusal),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "records")
    parser.add_argument("--seed", type=int, default=SEED, help="another seed for a wider local sweep; the fixture uses the default")
    args = parser.parse_args()
    commit = use_old_backend()

    from backend.flight_records import (
        camera_ground_projection,
        judgment_extent,
        local_metric_frame,
        merged_plan_lines,
        principal_axis_grid,
        sortie_capture_check_analysis,
        sortie_capture_material,
    )

    rng = random.Random(args.seed)
    cases: list[dict[str, Any]] = []
    cases += [_frame_case(rng, i, local_metric_frame) for i in range(FRAME_CASES)]
    cases += [_camera_case(rng, i, camera_ground_projection, sortie_capture_material) for i in range(CAMERA_CASES)]
    cases += [
        _grid_case(rng, i, principal_axis_grid, sortie_capture_check_analysis, camera_ground_projection, sortie_capture_material)
        for i in range(GRID_CASES)
    ]
    cases += [_plan_case(rng, i, local_metric_frame, judgment_extent, camera_ground_projection) for i in range(PLAN_CASES)]
    extents = 0
    index = 0
    while extents < EXTENT_CASES:
        case = _extent_case(rng, index, local_metric_frame, judgment_extent, merged_plan_lines, principal_axis_grid, camera_ground_projection)
        index += 1
        if case is not None:
            cases.append(case)
            extents += 1
    cases += [_group_case(rng, i, local_metric_frame, sortie_capture_check_analysis, camera_ground_projection) for i in range(GROUP_CASES)]

    write_fixture(
        args.out / "judgment_geometry.json",
        {
            "source": [
                source_of(local_metric_frame.LocalMetricFrame.xy),
                source_of(camera_ground_projection.camera_axes),
                source_of(camera_ground_projection.footprint_offsets),
                source_of(principal_axis_grid.grid_along),
                source_of(principal_axis_grid.PrincipalAxisGrid.mask),
                source_of(judgment_extent.plan_lines),
                source_of(merged_plan_lines.merge_plan_lines),
                source_of(judgment_extent.judgment_extent),
                "shapely overlays on a 1e-9 m grid (see _snapped_overlay)",
                source_of(sortie_capture_check_analysis._bound),
                source_of(sortie_capture_check_analysis._count),
                source_of(sortie_capture_check_analysis.group_refusal),
            ],
            "commit": commit,
            "tolerance": {"m": 1e-6, "relative": 1e-6, "area_relative": 1e-6, "rad": 1e-12, "cells": "exact"},
            "generated_by": {
                "script": "parity/fixtures/dump/judgment_geometry.py",
                "seed": args.seed,
                **package_versions("numpy", "shapely", "rasterio", "pyproj"),
            },
        },
        cases,
    )


if __name__ == "__main__":
    main()
