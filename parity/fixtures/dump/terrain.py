"""Dump terrain fixtures: three small synthetic GeoTIFFs and what the old backend read from them.

The old backend sampled a raster with rasterio, which returns the post whose cell holds the point.
`elevations.json` records that value for random points (`nearest` cases) and for every post
position (`post` cases), and the 3D grid shape for random boxes (`grid` cases).

The rasters are synthetic, so no data licence applies to them:
- glo30_N37E127.tif: the Copernicus GLO-30 tile layout (COG, DEFLATE, floating point predictor,
  PixelIsPoint, posts on whole degrees, no nodata) at 40 posts a degree instead of 3600.
- area_lzw_nodata.tif: striped LZW float32, PixelIsArea, nodata -32768 with holes.
- int16_tiled.tif: tiled DEFLATE int16 with the horizontal predictor, PixelIsArea, nodata -9999.

Usage: python parity/fixtures/dump/terrain.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
import sys
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 3600
DEG_DIGITS = 9
NEAREST_PER_TILE = 200
GRID_CASES = 100
# Random points keep this fraction of a cell away from a cell edge, so a port within floating
# point noise cannot pick the neighbouring post.
EDGE_CLEARANCE = 1e-6
ELEVATION_TOLERANCE_M = 0.01

GLO30_PPD = 40


def _terrain(lon: float, lat: float) -> float:
    """Hills, a valley, and one sharp peak, in metres."""
    hills = 120.0 + 80.0 * math.sin(lon * 37.0) * math.cos(lat * 29.0)
    peak = 400.0 * math.exp(-(((lon - 127.42) / 0.03) ** 2 + ((lat - 37.61) / 0.03) ** 2))
    return hills + peak


def _write_tiles(out: Path) -> list[dict[str, Any]]:
    import numpy as np
    import rasterio
    from rasterio.transform import from_origin

    tiles = []

    step = 1.0 / GLO30_PPD
    lons = 127.0 + np.arange(GLO30_PPD) * step
    lats = 38.0 - np.arange(GLO30_PPD) * step
    values = np.array([[_terrain(lon, lat) for lon in lons] for lat in lats], dtype="float32")
    path = out / "glo30_N37E127.tif"
    # GDAL stores a PixelIsPoint raster's transform half a cell up and left of the first post.
    transform = from_origin(127.0 - step / 2, 38.0 + step / 2, step, step)
    with rasterio.open(
        path, "w", driver="COG", width=GLO30_PPD, height=GLO30_PPD, count=1, dtype="float32",
        crs="EPSG:4326", transform=transform, blocksize=16, compress="DEFLATE", predictor=3,
    ) as dst:
        dst.update_tags(AREA_OR_POINT="Point")
        dst.write(values, 1)
    tiles.append({"file": path.name, "nodata": None})

    rng = np.random.default_rng(SEED)
    width, height = 30, 25
    values = (rng.normal(60.0, 15.0, (height, width))).astype("float32")
    values[3, 4] = values[10, 0] = values[24, 29] = values[12, 12] = -32768.0
    path = out / "area_lzw_nodata.tif"
    with rasterio.open(
        path, "w", driver="GTiff", width=width, height=height, count=1, dtype="float32",
        crs="EPSG:4326", transform=from_origin(127.30, 36.52, 0.0004, 0.0003), nodata=-32768.0,
        compress="LZW", tiled=False, blockysize=4,
    ) as dst:
        dst.write(values, 1)
    tiles.append({"file": path.name, "nodata": -32768.0})

    width, height = 37, 21
    values = rng.integers(-50, 900, (height, width)).astype("int16")
    values[0, 0] = values[5, 20] = values[20, 36] = -9999
    path = out / "int16_tiled.tif"
    with rasterio.open(
        path, "w", driver="GTiff", width=width, height=height, count=1, dtype="int16",
        crs="EPSG:4326", transform=from_origin(128.10, 35.20, 0.0005, 0.0005), nodata=-9999,
        compress="DEFLATE", predictor=2, tiled=True, blockxsize=16, blockysize=16,
    ) as dst:
        dst.write(values, 1)
    tiles.append({"file": path.name, "nodata": -9999.0})
    return tiles


def _ll(lon: float, lat: float) -> dict[str, float]:
    return {"lat": round(lat, DEG_DIGITS), "lon": round(lon, DEG_DIGITS)}


def _away_from_edges(t: Any, lon: float, lat: float) -> bool:
    col, row = ~t * (lon, lat)
    return all(EDGE_CLEARANCE < f - math.floor(f) < 1 - EDGE_CLEARANCE for f in (col, row))


def _sample_cases(out: Path, tiles: list[dict[str, Any]], rng: random.Random, sample_each: Any, load: Any) -> list[dict[str, Any]]:
    import rasterio

    cases = []
    for tile in tiles:
        path = out / tile["file"]
        dataset = load(path)
        with rasterio.open(path) as src:
            t, width, height = src.transform, src.width, src.height
        b = dataset.bounds
        nearest = []
        while len(nearest) < NEAREST_PER_TILE:
            p = _ll(rng.uniform(b[0], b[2]), rng.uniform(b[1], b[3]))
            if _away_from_edges(t, p["lon"], p["lat"]):
                nearest.append(p)
        posts = []
        for row in range(height):
            for col in range(width):
                lon, lat = t * (col + 0.5, row + 0.5)
                posts.append({**_ll(lon, lat), "row": row, "col": col})
        for kind, points in (("nearest", nearest), ("post", posts)):
            read = sample_each(dataset, [(p["lat"], p["lon"]) for p in points])
            assert read.is_ok(), read.error.message
            for point, value in zip(points, read.value, strict=True):
                cases.append({"kind": kind, "tile": tile["file"], **point, "elevation_m": value})
    return cases


def _grid_cases(rng: random.Random, grid_shape: Any) -> list[dict[str, Any]]:
    cases = []
    for _ in range(GRID_CASES):
        south, west = round(rng.uniform(33.0, 38.5), DEG_DIGITS), round(rng.uniform(124.5, 131.5), DEG_DIGITS)
        north = round(south + rng.uniform(0.0005, 0.25), DEG_DIGITS)
        east = round(west + rng.uniform(0.0005, 0.25), DEG_DIGITS)
        resolution_m = round(rng.choice([1.0, 5.0, 24.6, 30.0, 90.0]) * rng.uniform(0.9, 1.1), 3)
        cells = rng.randint(2, 192)
        cols, rows = grid_shape((west, south, east, north), resolution_m, cells)
        cases.append({
            "kind": "grid", "south": south, "west": west, "north": north, "east": east,
            "resolution_m": resolution_m, "cells": cells, "cols": cols, "rows": rows,
        })
    return cases


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "terrain")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)

    commit = use_old_backend()
    import rasterio
    from backend.missions.terrain import flown_track_terrain
    from backend.missions.terrain.terrain_dataset import SurfaceKind, dataset_from_raster, sample_terrain_points_each_sync

    def load(path: Path) -> Any:
        loaded = dataset_from_raster(
            path, dataset_id=path.stem, source="synthetic", version="1", vertical_datum="EGM2008",
            surface_kind=SurfaceKind.DSM, acquired_at_iso="2026-01-01T00:00:00Z",
        )
        assert loaded.is_ok(), loaded.error.message
        return loaded.value

    rng = random.Random(SEED)
    tiles = _write_tiles(args.out)
    cases = _sample_cases(args.out, tiles, rng, sample_terrain_points_each_sync, load)
    cases += _grid_cases(rng, flown_track_terrain._grid_shape)
    write_fixture(
        args.out / "elevations.json",
        {
            "source": [source_of(sample_terrain_points_each_sync), source_of(flown_track_terrain._grid_shape)],
            "commit": commit,
            "tolerance": {"elevation_m": ELEVATION_TOLERANCE_M, "grid": "exact"},
            "generated_by": {
                "script": "parity/fixtures/dump/terrain.py",
                "seed": SEED,
                "packages": {**package_versions("rasterio", "numpy"), "gdal": rasterio.__gdal_version__},
                "tiles": tiles,
            },
        },
        cases,
    )
    kinds: dict[str, int] = {}
    for case in cases:
        kinds[case["kind"]] = kinds.get(case["kind"], 0) + 1
    print(f"elevations: {kinds}", file=sys.stderr)


if __name__ == "__main__":
    main()
