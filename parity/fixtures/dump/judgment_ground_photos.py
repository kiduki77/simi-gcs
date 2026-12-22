"""Dump the photos on the ground of the old GCS capture judgment: the ground surface (filled heights, sampling, the arm
reference, the terrain reading, the terrain box), where each photo lands on the terrain and which cells it saw, which
photos are usable and why, and the overlaps measured from the photo masks.

Cases are synthetic. `surface` cases run the ground surface functions alone on small random rasters. `scene` cases fly
one to three sorties over random plan lines and terrain and run the old pipeline in the order of
`sortie_capture_check_analysis._geometry`: judge the photos, place them on the ground, read and rule the line photos,
flag them, block or drop RTK-unfixed photos, project the usable ones on the cell grid, and measure the overlaps. The
old engine's photo quality step (photo metrics) is skipped: Simi has no photo metrics yet.

Arrays are written row-major and run-length encoded as `[value, count]` pairs; a NaN float is `null`. Float cell
arrays (ground height, sigma, GSD) are written at sampled cells with their NaN count and sum, because every cell holds
another value. Times are microseconds since the Unix epoch.

Usage: python parity/fixtures/dump/judgment_ground_photos.py [--out DIR] [--seed N]
"""

from __future__ import annotations

import argparse
import math
import random
import statistics
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 6093
SURFACE_CASES = 60
SCENE_CASES = 80
SAMPLED_CELLS = 160
MAX_RASTER_SIDE = 32
BASE_TIME = datetime(2026, 12, 8, tzinfo=UTC)
EPOCH = datetime(1970, 1, 1, tzinfo=UTC)


def _plain(value: Any) -> Any:
    if isinstance(value, bool):
        return value
    if hasattr(value, "item"):
        value = value.item()
    if isinstance(value, float) and math.isnan(value):
        return None
    return value


def _rle(array: Any) -> list[list[Any]]:
    out: list[list[Any]] = []
    for value in array.reshape(-1).tolist():
        value = _plain(value)
        if out and out[-1][0] == value:
            out[-1][1] += 1
        else:
            out.append([value, 1])
    return out


def _sampled(np: Any, rng: random.Random, array: Any) -> dict[str, Any]:
    flat = array.reshape(-1)
    picks = sorted(rng.sample(range(flat.size), min(SAMPLED_CELLS, flat.size)))
    finite = flat[~np.isnan(flat)]
    return {
        "cells": [[k, _plain(flat[k])] for k in picks],
        "nan": int(np.isnan(flat).sum()),
        "sum": float(finite.astype(np.float64).sum()),
    }


def _digest(np: Any, rng: random.Random, array: Any, samples: int = 48) -> dict[str, Any]:
    """An exact fingerprint of an integer or boolean cell array (SHA-256 of its little-endian bytes, row-major) with
    its sum and sampled cells to point at a difference."""
    import hashlib

    flat = array.reshape(-1)
    data = flat.astype(np.uint8) if flat.dtype == np.bool_ else flat.astype(flat.dtype.newbyteorder("<"))
    picks = sorted(rng.sample(range(flat.size), min(samples, flat.size)))
    return {
        "sha256": hashlib.sha256(data.tobytes()).hexdigest(),
        "sum": int(flat.astype(np.int64).sum()),
        "cells": [[k, _plain(flat[k])] for k in picks],
    }


def _us(at: datetime) -> int:
    return (at - EPOCH) // timedelta(microseconds=1)


def _xy(p: Any) -> list[float]:
    return [float(p[0]), float(p[1])]


def _region(geometry: Any) -> list[dict[str, Any]]:
    parts = list(geometry.geoms) if hasattr(geometry, "geoms") else [geometry]
    return [
        {"exterior": [_xy(c) for c in part.exterior.coords[:-1]], "holes": [[_xy(c) for c in ring.coords[:-1]] for ring in part.interiors]}
        for part in parts
        if not part.is_empty
    ]


def _quaternion(roll: float, pitch: float, yaw: float) -> tuple[float, float, float, float]:
    cr, sr = math.cos(roll / 2), math.sin(roll / 2)
    cp, sp = math.cos(pitch / 2), math.sin(pitch / 2)
    cy, sy = math.cos(yaw / 2), math.sin(yaw / 2)
    return (
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    )


# ---- inputs as JSON ----


def _camera_json(camera: Any) -> dict[str, Any]:
    return {
        "hfov_deg": camera.hfov_deg,
        "vfov_deg": camera.vfov_deg,
        "image_width_px": camera.image_width_px,
        "focal_length_mm": camera.focal_length_mm,
        "mount": camera.mount,
    }


def _raster_json(raster: Any) -> dict[str, Any] | None:
    if raster is None:
        return None
    return {
        "surface": raster.surface,
        "dataset_id": raster.dataset_id,
        "dataset_version": raster.dataset_version,
        "resolution_m": raster.resolution_m,
        "sigma_m": raster.sigma_m,
        "south": raster.south,
        "west": raster.west,
        "north": raster.north,
        "east": raster.east,
        "rows": int(raster.heights.shape[0]),
        "cols": int(raster.heights.shape[1]),
        "heights": [_plain(v) for v in raster.heights.reshape(-1).tolist()],
    }


def _gnss_json(gnss: Any) -> dict[str, Any] | None:
    if gnss is None:
        return None
    return {"fix_type": gnss.fix_type, "h_acc_m": gnss.h_acc_m, "v_acc_m": gnss.v_acc_m}


def _pose_json(pose: Any) -> dict[str, Any] | None:
    if pose is None:
        return None
    gimbal = pose.gimbal
    return {
        "lat": pose.lat,
        "lon": pose.lon,
        "alt_rel_m": pose.alt_rel_m,
        "vehicle_q": list(pose.vehicle_q),
        "gimbal": None if gimbal is None else {"q": list(gimbal.q), "frame": gimbal.frame, "rate_rad_s": None if gimbal.rate_rad_s is None else list(gimbal.rate_rad_s)},
    }


def _material_json(material: Any) -> dict[str, Any]:
    return {
        "arm_alt_amsl_m": material.arm_alt_amsl_m,
        "path": [{"at_us": _us(s.at), "lat": s.lat, "lon": s.lon} for s in material.path],
        "shutters": None
        if isinstance(material.shutters, str)
        else [
            {"number": s.number, "at_us": _us(s.at), "seq": s.seq, "time_method": s.time_method, "pose": _pose_json(s.pose), "gnss": _gnss_json(s.gnss)}
            for s in material.shutters
        ],
    }


def _lines_json(lines: Any) -> dict[str, Any]:
    return {
        "lines": [
            {
                "number": line.number,
                "unit": line.unit,
                "plan_number": line.plan_number,
                "start": _xy(line.start),
                "end": _xy(line.end),
                "start_step": line.start_step,
                "end_step": line.end_step,
                "start_alt_m": line.start_alt_m,
                "end_alt_m": line.end_alt_m,
                "trigger_m": line.trigger_m,
            }
            for line in lines.lines
        ],
        "units": [
            {
                "camera": _camera_json(unit.camera),
                "spacing_m": unit.spacing_m,
                "photo_width_m": unit.photo_width_m,
                "photo_length_m": unit.photo_length_m,
                "altitude_m": unit.altitude_m,
                "off_nadir_deg": unit.off_nadir_deg,
                "end_reach_m": unit.end_reach_m,
            }
            for unit in lines.units
        ],
    }


# ---- outputs as JSON ----


def _arm_json(arm: Any) -> dict[str, Any] | None:
    if arm is None:
        return None
    return {"elevation_m": arm.elevation_m, "sigma_m": arm.sigma_m, "source": arm.source, "inconsistent": arm.inconsistent}


def _terrain_json(reading: Any) -> dict[str, Any]:
    return {
        "state": reading.state,
        "reason": reading.reason,
        "surface_kind": reading.surface_kind,
        "resolution_m": reading.resolution_m,
        "datasets": [list(d) for d in reading.datasets],
    }


def _photo_json(photo: Any) -> dict[str, Any]:
    return {
        "number": photo.number,
        "issue": photo.issue,
        "value": photo.value,
        "excluded": photo.excluded,
        "held": photo.held,
        "alt_rel_m": photo.alt_rel_m,
        "footprint": None if photo.footprint is None else [_xy(c) for c in photo.footprint.exterior.coords[:-1]],
        "nadir": None if photo.nadir is None else _xy(photo.nadir),
        "gimbal_pitch_deg": photo.gimbal_pitch_deg,
        "usable": photo.usable,
    }


def _reading_json(r: Any) -> dict[str, Any]:
    return {
        "sortie": r.sortie,
        "number": r.number,
        "line": r.line,
        "x": r.x,
        "y": r.y,
        "height_m": r.height_m,
        "sigma_h_m": r.sigma_h_m,
        "h_acc_m": r.h_acc_m,
        "sigma_att_deg": r.sigma_att_deg,
        "certain": r.certain,
        "deviations": {metric: [d.signed, d.margin] for metric, d in r.deviations.items()},
    }


def _rulings_json(rulings: Any) -> dict[str, Any]:
    return {
        "flags": [
            {
                "sortie": f.sortie,
                "number": f.number,
                "line": f.line,
                "metric": f.metric,
                "value": f.value,
                "limit": f.limit,
                "excluded": f.excluded,
                "violates": f.violates,
                "painted": f.painted,
                "held": f.held,
            }
            for f in rulings.flags
        ],
        "systematic": [{"metric": s.metric, "blocks": s.blocks, "value": s.value, "limit": s.limit} for s in rulings.systematic],
        "skewed": [{"line": s.line, "metric": s.metric, "value": s.value, "limit": s.limit} for s in rulings.skewed],
    }


def _window_json(window: Any) -> list[int]:
    return [window[0].start, window[0].stop, window[1].start, window[1].stop]


def _cells_json(np: Any, rng: random.Random, cells: Any) -> dict[str, Any]:
    grid = cells.grid
    upper, nominal, lower, any_upper = cells.counts
    return {
        "grid": {"angle_rad": grid.angle_rad, "u0": grid.u0, "v0": grid.v0, "resolution_m": grid.resolution_m, "nx": grid.nx, "ny": grid.ny},
        "cell_visits": grid.cell_visits,
        "inside": _rle(cells.inside),
        "terrain_known": _rle(cells.terrain_known),
        "terrain_filled": _rle(cells.terrain_filled),
        "ground_m": _sampled(np, rng, cells.ground_m),
        "sigma_m": _sampled(np, rng, cells.sigma_m),
        "counts": {name: _digest(np, rng, a) for name, a in (("upper", upper), ("nominal", nominal), ("lower", lower), ("any_upper", any_upper))},
        "gsd_cm": None if cells.gsd_cm is None else {name: _sampled(np, rng, a) for name, a in zip(("best", "nominal", "worst"), cells.gsd_cm, strict=True)},
        "gsd_seen": None if cells.gsd_cm is None else _digest(np, rng, ~np.isnan(cells.gsd_cm[1])),
        "sights": [
            {"sortie": s.sortie, "number": s.number, "usable": s.usable, "window": _window_json(s.window), "seen": _digest(np, rng, s.seen, 6)} for s in cells.sights
        ],
    }


def _band_json(np: Any, rng: random.Random, band: Any) -> dict[str, Any] | None:
    if band is None:
        return None
    return {name: _digest(np, rng, getattr(band, name)) for name in ("state", "nominal", "lower", "upper")}


def _measured_json(m: Any) -> list[float] | None:
    return None if m is None else [m.value, m.margin]


# ---- surface cases ----


def _heights(np: Any, rng: random.Random, rows: int, cols: int, holes: bool) -> Any:
    base = rng.uniform(20, 400)
    tilt_r, tilt_c = rng.uniform(-3, 3), rng.uniform(-3, 3)
    rr, cc = np.meshgrid(np.arange(rows), np.arange(cols), indexing="ij")
    h = base + tilt_r * rr + tilt_c * cc
    for _ in range(rng.randint(0, 4)):
        r0, c0 = rng.uniform(0, rows), rng.uniform(0, cols)
        size, amp = rng.uniform(1, max(rows, cols) / 2), rng.uniform(-30, 60)
        h = h + amp * np.exp(-((rr - r0) ** 2 + (cc - c0) ** 2) / (2 * size * size))
    h = h + np.array([[rng.uniform(-1, 1) for _ in range(cols)] for _ in range(rows)])
    # Quarter metres: exact in float32 and short in JSON.
    h = (np.round(h * 4) / 4).astype(np.float32)
    if holes:
        for _ in range(rng.randint(1, 5)):
            r0, c0 = rng.randrange(rows), rng.randrange(cols)
            hr, hc = rng.randint(0, max(1, rows // 3)), rng.randint(0, max(1, cols // 3))
            h[r0 : r0 + hr + 1, c0 : c0 + hc + 1] = np.nan
        if rng.random() < 0.15:
            h[:, :] = np.nan
            h[rng.randrange(rows), rng.randrange(cols)] = np.float32(base)
    return h


def _raster(np: Any, rng: random.Random, surface_mod: Any, surface: str, bbox: tuple[float, float, float, float], holes: bool) -> Any:
    west, south, east, north = bbox
    height_m = (north - south) * 111_320.0
    resolution = rng.choice((1.0, 2.0, 5.0, 5.0, 10.0, 10.0, 12.0, 30.0))
    rows = max(2, min(MAX_RASTER_SIDE, round(height_m / resolution) + 1))
    width_m = (east - west) * 111_320.0 * math.cos(math.radians((north + south) / 2))
    cols = max(2, min(MAX_RASTER_SIDE, round(width_m / resolution) + 1))
    return surface_mod.GroundRaster(
        surface=surface,
        dataset_id=f"{surface}-{rng.randrange(100)}",
        dataset_version=f"v{rng.randrange(1, 4)}",
        resolution_m=max(resolution, height_m / (rows - 1)),
        sigma_m=rng.choice((0.3, 1.0, 2.4)),
        south=south,
        west=west,
        north=north,
        east=east,
        heights=_heights(np, rng, rows, cols, holes),
    )


def _bare_material(material_mod: Any, path: list[Any], shutters: Any, arm_alt: float | None) -> Any:
    return material_mod.CaptureMaterial(
        bundle_digest="d",
        sysid=1,
        armed_at=BASE_TIME,
        ended_at=None,
        shutters=shutters,
        path=tuple(path),
        detections="no_detection_file",
        videos=(),
        gimbal_measured=False,
        arm_alt_amsl_m=arm_alt,
    )


def _surface_case(rng: random.Random, index: int, np: Any, surface_mod: Any, material_mod: Any) -> dict[str, Any]:
    lat, lon = rng.uniform(33.5, 38.0), rng.uniform(126.0, 129.5)
    span = rng.uniform(0.001, 0.01)
    bbox = (lon - span, lat - span * 0.8, lon + span, lat + span * 0.8)
    rasters = {s: _raster(np, rng, surface_mod, s, bbox, rng.random() < 0.6) if rng.random() < 0.7 else None for s in ("dem", "dsm")}
    if rasters["dem"] is None and rasters["dsm"] is None:
        rasters["dem"] = _raster(np, rng, surface_mod, "dem", bbox, rng.random() < 0.6)
    ground = surface_mod.GroundSurface(dem=rasters["dem"], dsm=rasters["dsm"])
    fill_radius = rng.choice((0.0, 5.0, 20.0, 60.0, 200.0))
    heights = surface_mod.ground_heights(ground.projection, fill_radius)
    lats = [rng.uniform(bbox[1] - span * 0.2, bbox[3] + span * 0.2) for _ in range(40)]
    lons = [rng.uniform(bbox[0] - span * 0.2, bbox[2] + span * 0.2) for _ in range(40)]
    lats[0], lons[0] = bbox[1], bbox[0]
    lats[1], lons[1] = bbox[3], bbox[2]
    height, sigma, filled = heights.sample(np.array(lats), np.array(lons))
    materials = []
    for k in range(rng.randint(1, 3)):
        path = []
        if rng.random() < 0.9:
            path = [material_mod.PathSample(BASE_TIME, rng.uniform(bbox[1], bbox[3]) if rng.random() < 0.9 else bbox[3] + span, rng.uniform(bbox[0], bbox[2]), None)]
        shutters: Any = []
        if rng.random() < 0.1:
            shutters = "no_shutter_events"
        else:
            for n in range(rng.randint(0, 6)):
                gnss = None
                if rng.random() < 0.8:
                    gnss = material_mod.GnssFix("rtk_fixed", 0.02, rng.choice((None, rng.uniform(0.02, 3.0))), None, None)
                pose = None
                if rng.random() < 0.8:
                    pose = material_mod.CameraPose(
                        lat=rng.uniform(bbox[1], bbox[3]),
                        lon=rng.uniform(bbox[0], bbox[2]),
                        alt_rel_m=rng.uniform(10, 150),
                        vehicle_q=(1.0, 0.0, 0.0, 0.0),
                        body_rate_rad_s=None,
                        speed_m_s=None,
                        gimbal=None,
                    )
                shutters.append(material_mod.Shutter(n + 1, BASE_TIME, pose, gnss=gnss))
            shutters = tuple(shutters)
        terrain = None
        if path:
            dem = ground.dem or ground.dsm
            sampled = dem.heights[~np.isnan(dem.heights)]
            terrain = float(sampled.mean()) if sampled.size else 100.0
        arm_alt = None if rng.random() < 0.2 or terrain is None else terrain + rng.choice((0.0, rng.uniform(-3, 3), rng.uniform(-40, 40)))
        materials.append(_bare_material(material_mod, path, shutters, arm_alt))
    arms = [surface_mod.arm_reference(m, ground) for m in materials]
    known = np.array([rng.random() < 0.7 for _ in range(30)])
    if rng.random() < 0.15:
        known[:] = False
    filled_cells = np.array([rng.random() < 0.1 for _ in range(30)])
    absent = rng.random() < 0.1
    reading = surface_mod.read_terrain(None if absent else ground, arms, known, filled_cells)
    hfov = rng.uniform(40, 90)
    box = surface_mod.terrain_bbox(materials, hfov)
    return {
        "name": f"surface-{index}",
        "kind": "surface",
        "dem": _raster_json(ground.dem),
        "dsm": _raster_json(ground.dsm),
        "fill_radius_m": fill_radius,
        "points": [[a, b] for a, b in zip(lats, lons, strict=True)],
        "materials": [_material_json(m) for m in materials],
        "known": [bool(v) for v in known],
        "filled": [bool(v) for v in filled_cells],
        "absent": absent,
        "hfov_deg": hfov,
        "expected": {
            "heights": _rle(heights.heights),
            "sigma": _rle(heights.sigma),
            "filled": _rle(heights.filled),
            "sample": [[_plain(h), _plain(s), bool(f)] for h, s, f in zip(height, sigma, filled, strict=True)],
            "arms": [_arm_json(a) for a in arms],
            "terrain": _terrain_json(reading),
            "terrain_bbox": None if box is None else list(box),
        },
    }


# ---- scene cases ----


def _unit_plan(rng: random.Random, projection: Any, extent_mod: Any, u: int, first_number: int, origin: tuple[float, float], heading: float) -> tuple[list[Any], Any, dict[str, Any]]:
    hfov = rng.uniform(45, 85)
    aspect = rng.choice((0.75, 0.667, 0.5625))
    vfov = math.degrees(2 * math.atan(math.tan(math.radians(hfov) / 2) * aspect))
    camera = projection.CaptureCamera(
        hfov_deg=hfov,
        vfov_deg=vfov,
        image_width_px=None if rng.random() < 0.15 else rng.choice((4000, 5472, 8192)),
        mount="fixed" if rng.random() < 0.25 else "gimbal",
        source="registry",
        focal_length_mm=None if rng.random() < 0.3 else rng.choice((4.5, 8.8, 24.0, 35.0)),
    )
    altitude = rng.uniform(30, 110)
    width, length_photo = projection.nadir_footprint_size_m(camera, altitude)
    side, front = rng.uniform(0.6, 0.8), rng.uniform(0.7, 0.85)
    spacing = width * (1 - side)
    trigger = length_photo * (1 - front)
    count = rng.choice((1, 2, 3, 3, 4, 5))
    length = rng.uniform(50, 150)
    slope = rng.uniform(-8, 8) if rng.random() < 0.15 else 0.0
    dx, dy = math.cos(heading), math.sin(heading)
    nx, ny = -dy, dx
    lines = []
    for k in range(count):
        base = (origin[0] + nx * spacing * k, origin[1] + ny * spacing * k)
        far = (base[0] + dx * length, base[1] + dy * length)
        start, end = (base, far) if k % 2 == 0 else (far, base)
        start_alt, end_alt = (altitude, altitude + slope) if k % 2 == 0 else (altitude + slope, altitude)
        lines.append(
            extent_mod.PlanLine(
                number=first_number + k,
                unit=u,
                plan_number=k + 1,
                start=start,
                end=end,
                start_step=2 * k,
                end_step=2 * k + 1,
                start_alt_m=start_alt,
                end_alt_m=end_alt,
                trigger_m=trigger,
            )
        )
    off_nadir = rng.choice((0.0, 0.0, 0.0, 5.0))
    reinspection = rng.random() < 0.1
    values = extent_mod.PlanUnitValues(
        camera=camera,
        spacing_m=spacing if count > 1 else None,
        photo_width_m=width,
        photo_length_m=length_photo,
        altitude_m=altitude,
        off_nadir_deg=off_nadir,
        intent=None,
        cruise_speed_m_s=None,
        end_reach_m=length_photo / 2 if reinspection else 0.0,
    )
    return lines, values, {"spacing": spacing, "length": length, "heading": heading}


def _fly(
    rng: random.Random, np: Any, frame: Any, material_mod: Any, lines: list[Any], values: Any, pointing: str, start_at: datetime, ground_at: Any, bias: float
) -> tuple[Any, datetime]:
    """One sortie over its lines: path samples every second and shutters every trigger distance, with noise and outliers."""
    speed = rng.uniform(4, 10)
    at = start_at
    path: list[Any] = []
    shutters: list[Any] = []
    number = 0
    seq = rng.randint(0, 40)
    home = (lines[0].start[0] - 15.0, lines[0].start[1] - 15.0)
    waypoints = [home] + [p for line in lines for p in (line.start, line.end)] + [home]
    fix_mode = rng.choice(("fixed", "fixed", "fixed", "float", "mixed"))
    seq_known = rng.random() < 0.85
    line_bias = {line.number: (rng.uniform(-0.15, 0.15) if rng.random() < 0.12 else 0.0) for line in lines}
    time_method = rng.choice(("ap_camera_feedback", "px4_camera_trigger", "companion_cmd"))

    def add_path(p: tuple[float, float], when: datetime) -> None:
        lon_, lat_ = frame.lonlat(p[0], p[1])
        path.append(material_mod.PathSample(when, lat_, lon_, speed))

    def gnss() -> Any:
        if rng.random() < 0.08:
            return None
        fix = {"fixed": "rtk_fixed", "float": rng.choice(("rtk_fixed", "rtk_float")), "mixed": rng.choice(("rtk_fixed", "rtk_float", "3d", None))}[fix_mode]
        h_acc = None if rng.random() < 0.05 else (0.015 if fix == "rtk_fixed" else rng.uniform(0.05, 1.5))
        if rng.random() < 0.04:
            h_acc = rng.uniform(0.06, 0.2)
        v_acc = None if rng.random() < 0.1 else (0.03 if fix == "rtk_fixed" else rng.uniform(0.1, 2.5))
        return material_mod.GnssFix(fix, h_acc, v_acc, None, None)

    def shoot(p: tuple[float, float], heading: float, alt: float, when: datetime, planned_off_nadir: float) -> None:
        nonlocal number, seq
        number += 1
        seq += 2 if rng.random() < 0.04 else 1
        jitter = (rng.gauss(0, 0.6), rng.gauss(0, 0.6))
        pos = (p[0] + jitter[0], p[1] + jitter[1])
        lon_, lat_ = frame.lonlat(*pos)
        yaw = math.atan2(math.cos(heading), math.sin(heading))
        roll, pitch = math.radians(rng.uniform(-4, 4)), math.radians(rng.uniform(-4, 4))
        if rng.random() < 0.03:
            roll += math.radians(rng.choice((-1, 1)) * rng.uniform(10, 20))
        gimbal = None
        if pointing == "measured_gimbal" and rng.random() > 0.04:
            g_pitch = math.radians(-90 + planned_off_nadir + rng.uniform(-1.5, 1.5))
            if rng.random() < 0.03:
                g_pitch += math.radians(rng.uniform(8, 15))
            frame_kind = rng.choice(("earth", "earth", "mixed"))
            g_yaw = yaw + math.radians(rng.uniform(-3, 3)) if frame_kind == "earth" else math.radians(rng.uniform(-3, 3))
            q = _quaternion(math.radians(rng.uniform(-1, 1)), g_pitch, g_yaw)
            gimbal = material_mod.GimbalAttitude(tuple(round(c, 12) for c in q), frame_kind, None if rng.random() < 0.3 else (0.01, 0.0, 0.02))
        pose = None
        if rng.random() > 0.03:
            pose = material_mod.CameraPose(
                lat=lat_,
                lon=lon_,
                alt_rel_m=round(alt, 3),
                vehicle_q=tuple(round(c, 12) for c in _quaternion(roll, pitch, yaw)),
                body_rate_rad_s=None,
                speed_m_s=speed,
                gimbal=gimbal,
            )
        shot_at = when + timedelta(milliseconds=rng.randint(-60, 60))
        shutters.append(
            material_mod.Shutter(number, shot_at, pose, time_method=time_method, seq=seq if seq_known else None, gnss=gnss())
        )

    def travel(a: tuple[float, float], b: tuple[float, float]) -> None:
        nonlocal at
        distance = math.dist(a, b)
        steps = max(1, math.ceil(distance / speed))
        for k in range(1, steps + 1):
            t = k / steps
            add_path((a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t), at + timedelta(seconds=distance / speed * t))
        at += timedelta(seconds=distance / speed)

    add_path(home, at)
    if rng.random() < 0.15:
        shoot(home, 0.0, 0.4, at, 0.0)
    position = home
    off_nadir = values.off_nadir_deg
    for i, line in enumerate(lines):
        travel(position, line.start)
        if i > 0 and rng.random() < 0.3:
            shoot(line.start, math.atan2(line.start[1] - position[1], line.start[0] - position[0]) + math.pi / 2, line.start_alt_m, at, off_nadir)
        heading = math.atan2(line.end[1] - line.start[1], line.end[0] - line.start[0])
        length = line.length_m
        count = math.floor(length / line.trigger_m + 1e-6) + 1 if line.trigger_m > 0 else 0
        if rng.random() < 0.08:
            count = max(1, count // 2)
        for k in range(count):
            t = k * line.trigger_m
            p = line.point_at(t)
            planned = line.altitude_at(t)
            alt = planned * (1 + bias + line_bias[line.number]) + rng.gauss(0, 0.4)
            if rng.random() < 0.04:
                alt = planned * (1 + rng.choice((-1, 1)) * rng.uniform(0.12, 0.3))
            shoot(p, heading, alt, at + timedelta(seconds=t / speed), off_nadir)
        travel(line.start, line.end)
        position = line.end
    travel(position, home)
    arm_ground = ground_at(path[0].lat, path[0].lon)
    arm_alt = None
    if arm_ground is not None and rng.random() < 0.85:
        arm_alt = arm_ground + (rng.uniform(-1.0, 1.0) if rng.random() < 0.85 else rng.uniform(-40, 40))
    shutter_field: Any = tuple(shutters) if rng.random() > 0.03 else "no_shutter_events"
    return _bare_material(material_mod, path, shutter_field, arm_alt), at


def _scene_case(rng: random.Random, index: int, np: Any, m: dict[str, Any]) -> dict[str, Any]:
    from shapely import union_all

    projection, extent_mod, surface_mod, material_mod = m["projection"], m["extent"], m["surface"], m["material"]
    placing, usability, overlap = m["placing"], m["usability"], m["overlap"]
    origin = (rng.uniform(34.0, 37.8), rng.uniform(126.2, 129.2))
    frame = m["frame"].LocalMetricFrame(*origin)
    unit_total = 2 if rng.random() < 0.25 else 1
    heading = rng.uniform(0, 2 * math.pi)
    lines: list[Any] = []
    units: list[Any] = []
    start = (rng.uniform(-60, 60), rng.uniform(-60, 60))
    for u in range(unit_total):
        unit_lines, values, shape = _unit_plan(rng, projection, extent_mod, u, len(lines), start, heading)
        lines += unit_lines
        units.append(values)
        nx, ny = -math.sin(heading), math.cos(heading)
        start = (start[0] + nx * shape["spacing"] * len(unit_lines), start[1] + ny * shape["spacing"] * len(unit_lines))
        if rng.random() < 0.5:
            heading = heading + math.pi
            start = (start[0] - math.cos(heading) * shape["length"], start[1] - math.sin(heading) * shape["length"])
            heading = heading - math.pi
    plan = extent_mod.PlanLines(tuple(lines), tuple(units))

    surface_choice = rng.choice(("none", "dem", "dem", "dsm", "both"))
    # The terrain is laid before the flight so the arm altitude can read it; its box covers the plan with a margin.
    xs = [c for line in lines for c in (line.start[0], line.end[0])]
    ys = [c for line in lines for c in (line.start[1], line.end[1])]
    pad = max(u.altitude_m for u in units) * 1.6 + 40
    if rng.random() < 0.12:
        pad = -min(max(xs) - min(xs), max(ys) - min(ys)) * 0.2
    west, south = frame.lonlat(min(xs) - pad - 15, min(ys) - pad - 15)
    east, north = frame.lonlat(max(xs) + pad, max(ys) + pad)
    bbox = (west, south, east, north)
    holes = rng.random() < 0.35
    dem = _raster(np, rng, surface_mod, "dem", bbox, holes) if surface_choice in ("dem", "both") else None
    dsm = None
    if surface_choice in ("dsm", "both"):
        dsm = _raster(np, rng, surface_mod, "dsm", bbox, holes and rng.random() < 0.5)
        if dem is not None and dem.heights.shape == dsm.heights.shape:
            roofs = np.where(np.array([[rng.random() < 0.15 for _ in range(dsm.heights.shape[1])] for _ in range(dsm.heights.shape[0])]), rng.uniform(4, 20), 0.0)
            dsm = surface_mod.GroundRaster(**{**dsm.__dict__, "heights": (dem.heights + roofs).astype(np.float32)})
    ground = None if dem is None and dsm is None else surface_mod.GroundSurface(dem=dem, dsm=dsm)

    def ground_at(lat: float, lon: float) -> float | None:
        raster = None if ground is None else (ground.dem or ground.dsm)
        if raster is None:
            return rng.uniform(20, 200) if rng.random() < 0.5 else None
        found = surface_mod._bilinear_at(raster, lat, lon)
        if found is None:
            values = raster.heights[~np.isnan(raster.heights)]
            return float(values.mean()) if values.size else None
        return found

    # Sorties: one per unit, the first unit sometimes resumed over two sorties.
    sorties: list[tuple[int, list[Any]]] = []
    for u in range(unit_total):
        mine = [line for line in lines if line.unit == u]
        if u == 0 and len(mine) >= 2 and rng.random() < 0.3:
            cut = rng.randint(1, len(mine) - 1)
            sorties += [(u, mine[:cut]), (u, mine[cut:])]
        else:
            sorties.append((u, mine))
    gimbal_measured = [rng.random() < 0.6 for _ in range(unit_total)]
    pointings = [projection.camera_pointing(units[u].camera, gimbal_measured=gimbal_measured[u]) for u, _ in sorties]
    cameras = [units[u].camera for u, _ in sorties]
    unit_of_sortie = [u for u, _ in sorties]
    sigmas = [rng.choice((1.0, 4.5)) if pointings[i] != "body_fixed" else 1.0 for i in range(len(sorties))]
    pose_measured = [s == 1.0 for s in sigmas]
    materials = []
    at = BASE_TIME + timedelta(minutes=index)
    for i, (u, flown) in enumerate(sorties):
        bias = rng.uniform(-0.2, 0.2) if rng.random() < 0.12 else 0.0
        material, at = _fly(rng, np, frame, material_mod, flown, units[u], pointings[i], at + timedelta(seconds=30), ground_at, bias)
        materials.append(material)

    attempted = []
    for _, flown in sorties:
        for k, line in enumerate(flown):
            if rng.random() < 0.06 and len(flown) > 1:
                continue
            until = line.length_m if k < len(flown) - 1 or rng.random() > 0.2 else line.length_m * rng.uniform(0.3, 0.9)
            attempted.append(extent_mod.AttemptedSpan(line, until))
    if not attempted:
        attempted.append(extent_mod.AttemptedSpan(lines[0], lines[0].length_m))
    area = union_all([extent_mod.span_strip(plan, span) for span in attempted])

    yaw_unknown = rng.random() < 0.12
    exclude_held = rng.random() < 0.15
    georeferencing = rng.choice(("gcp", "rtk_no_gcp"))
    event_seqs = {}
    for i, material in enumerate(materials):
        if rng.random() < 0.15 and not isinstance(material.shutters, str):
            event_seqs.update({(i, s.number): s.seq for s in material.shutters if s.seq is not None})

    group_photos = tuple(
        usability.judge_photos(() if isinstance(mat.shutters, str) else mat.shutters, cameras[i], pointings[i], frame, mat.path) for i, mat in enumerate(materials)
    )
    placed = None if ground is None else placing.place_on_ground(materials, cameras, pointings, frame, ground, sigmas)
    grounds = None if placed is None else placing.footprint_grounds(placed, cameras, frame)
    oblique = plan.oblique
    readings: tuple[Any, ...] = ()
    rulings = usability.PhotoRulings()
    limits = []
    if not oblique:
        readings = usability.read_photos(
            materials, group_photos, plan, pointings, unit_of_sortie, frame, grounds, sigmas, pose_measured=pose_measured, yaw_unknown=yaw_unknown
        )
        limits = [usability.photo_limits(units[u].camera, units[u].altitude_m) for u in unit_of_sortie]
        rulings = usability.rule_photos(readings, limits, exclude_held=exclude_held)
        group_photos = usability.flag_photos(group_photos, rulings)
    blocked = usability.rtk_block(georeferencing, group_photos, area)
    if georeferencing == "rtk_no_gcp" and blocked is None:
        group_photos = usability.exclude_rtk_unfixed(group_photos)
    chains = usability.shutter_chains(materials, group_photos)
    on_ground = None
    if placed is not None:
        numbers = [{p.number for p in photos if p.usable} for photos in group_photos]
        on_ground = placing.judge_on_ground(placed, numbers, cameras, frame, area, ground, yaw_unknown=yaw_unknown)
    measured_overlap = None
    measures: dict[int, Any] = {}
    if on_ground is not None and not oblique:
        if not yaw_unknown:
            measured_overlap = overlap.measure_overlap(on_ground.cells, readings, chains, plan, attempted, event_seqs)
        excluded = frozenset((sortie, p.number) for sortie, photos in enumerate(group_photos) for p in photos if p.excluded)
        measures = overlap.line_measures(readings, () if measured_overlap is None else measured_overlap.pairs, excluded, plan)
    relief = None if on_ground is None else placing.site_relief_ratio(on_ground.cells, statistics.median(u.altitude_m for u in units))
    widened = [
        [_xy(c) for c in usability.widened_nadir_footprint(p.nadir, units[unit_of_sortie[s]].camera, units[unit_of_sortie[s]].altitude_m, 4.5).exterior.coords[:-1]]
        for s, photos in enumerate(group_photos)
        for p in photos
        if p.issue == "pose_unknown" and p.nadir is not None
    ]
    expected: dict[str, Any] = {
        "arms": None if placed is None else [_arm_json(a) for a in placed.arms],
        "placed": None
        if placed is None
        else [
            {"sortie": p.sortie, "number": p.number, "x": p.x, "y": p.y, "camera_amsl_m": p.camera_amsl_m, "arm_elevation_m": p.arm_elevation_m, "h_acc_m": p.h_acc_m, "sigma_arm_m": p.sigma_arm_m}
            for p in placed.photos
        ],
        "grounds": None
        if grounds is None
        else [{"sortie": k[0], "number": k[1], "mean_m": g.mean_m, "sigma_h_m": g.sigma_h_m, "arm_m": g.arm_m, "known": g.known} for k, g in sorted(grounds.items())],
        "oblique": oblique,
        "readings": [_reading_json(r) for r in readings],
        "limits": [dict(limit) for limit in limits],
        "rulings": _rulings_json(rulings),
        "rtk_block": blocked,
        "photos": [[_photo_json(p) for p in photos] for photos in group_photos],
        "chains": [[p.number for p in chain] for chain in chains],
        "cells": None if on_ground is None else _cells_json(np, rng, on_ground.cells),
        "terrain": None if on_ground is None else _terrain_json(on_ground.terrain),
        "overlap": None
        if measured_overlap is None
        else {
            "forward": _band_json(np, rng, measured_overlap.forward),
            "side": _band_json(np, rng, measured_overlap.side),
            "pairs": [
                {"sortie": p.sortie, "line": p.line, "first": p.first, "second": p.second, "kind": p.kind, "overlap_pct": _measured_json(p.overlap_pct)}
                for p in measured_overlap.pairs
            ],
        },
        "line_measures": [
            {"line": k, "forward_pct": _measured_json(v.forward_pct), "gsd_cm": _measured_json(v.gsd_cm)} for k, v in sorted(measures.items())
        ],
        "relief": relief,
        "widened": widened,
    }
    return {
        "name": f"scene-{index}",
        "kind": "scene",
        "origin": {"lat": origin[0], "lon": origin[1]},
        "plan": _lines_json(plan),
        "dem": _raster_json(dem),
        "dsm": _raster_json(dsm),
        "materials": [_material_json(mat) for mat in materials],
        "pointings": pointings,
        "unit_of_sortie": unit_of_sortie,
        "sigmas_deg": sigmas,
        "pose_measured": pose_measured,
        "attempted": [[lines.index(span.line), span.until_m] for span in attempted],
        "area": _region(area),
        "yaw_unknown": yaw_unknown,
        "exclude_held": exclude_held,
        "georeferencing": georeferencing,
        "event_seqs": [[k[0], k[1], v] for k, v in sorted(event_seqs.items())],
        "expected": expected,
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "records")
    parser.add_argument("--seed", type=int, default=SEED, help="another seed for a wider local sweep; the fixture uses the default")
    args = parser.parse_args()
    commit = use_old_backend()

    import numpy as np

    from backend.flight_records import camera_ground_projection as projection
    from backend.flight_records import capture_overlap as overlap
    from backend.flight_records import ground_photo_projection as placing
    from backend.flight_records import ground_surface as surface_mod
    from backend.flight_records import judgment_extent as extent_mod
    from backend.flight_records import local_metric_frame as frame_mod
    from backend.flight_records import photo_usability as usability
    from backend.flight_records import sortie_capture_material as material_mod

    modules = {
        "projection": projection,
        "overlap": overlap,
        "placing": placing,
        "surface": surface_mod,
        "extent": extent_mod,
        "frame": frame_mod,
        "usability": usability,
        "material": material_mod,
    }
    rng = random.Random(args.seed)
    cases = [_surface_case(rng, i, np, surface_mod, material_mod) for i in range(SURFACE_CASES)]
    cases += [_scene_case(rng, i, np, modules) for i in range(SCENE_CASES)]
    write_fixture(
        args.out / "judgment_ground_photos.json",
        {
            "source": [
                source_of(surface_mod.ground_heights),
                source_of(surface_mod.GroundHeights.sample),
                source_of(surface_mod.arm_reference),
                source_of(surface_mod.read_terrain),
                source_of(surface_mod.terrain_bbox),
                source_of(placing.place_on_ground),
                source_of(placing.footprint_grounds),
                source_of(placing.judge_on_ground),
                source_of(placing.site_relief_ratio),
                source_of(usability.judge_photos),
                source_of(usability.read_photos),
                source_of(usability.photo_limits),
                source_of(usability.rule_photos),
                source_of(usability.flag_photos),
                source_of(usability.rtk_block),
                source_of(usability.exclude_rtk_unfixed),
                source_of(usability.shutter_chains),
                source_of(usability.widened_nadir_footprint),
                source_of(overlap.measure_overlap),
                source_of(overlap.line_measures),
            ],
            "commit": commit,
            "tolerance": {"value_relative": 1e-6, "length_m": 1e-6, "cells": "exact", "words": "exact"},
            "generated_by": {
                "script": "parity/fixtures/dump/judgment_ground_photos.py",
                "seed": args.seed,
                **package_versions("numpy", "opencv-python-headless", "shapely"),
            },
        },
        cases,
    )


if __name__ == "__main__":
    main()
