"""Dump the capture judgment's verdict ledger of the old GCS: the closed words, the threshold table, the cell layers the
checks raise, and the ledger that grades each cell, closes the required checks, keeps the worse of two ledgers and reads
the areas.

Cases are synthetic. Grids, masks and layers are random blobs. Arrays are written row-major and run-length encoded as
`[value, count]` pairs; a NaN float is `null`, a layer rank that did not run and a ledger cell outside the extent are
255. Reasons are written as the old engine's reason codes; the `vocabulary` case carries the code table (`REASONS`).

Usage: python parity/fixtures/dump/judgment_ledger.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import random
from pathlib import Path
from types import SimpleNamespace
from typing import Any, get_args

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

SEED = 6092
LAYER_CASES = 240
LEDGER_CASES = 140
LARGE_LEDGER_CASES = 6
RESOLUTIONS_M = (0.5, 1.0, 1.5, 2.0, 3.0, 5.0)

# The closed words of backend/contracts/sortie_capture_vocabulary.py, by alias name.
WORD_ALIASES = (
    "Verdict",
    "JudgedGrade",
    "HeadVerdict",
    "Basis",
    "ReshootBasis",
    "Metric",
    "Unit",
    "Comparison",
    "MeasuredReason",
    "WarnReason",
    "UnjudgedReason",
    "ReshootCause",
    "Capability",
    "CapabilityState",
    "CapabilityReason",
    "CapabilityUnit",
    "Requirement",
    "Action",
    "SourceId",
    "CheckName",
    "CheckState",
    "CheckReason",
    "ExposureConfirmation",
    "ExposureSource",
    "GnssFixType",
    "LaterItem",
    "Relevance",
    "LaterWhy",
    "Profile",
    "TargetGsdSource",
    "Site",
    "Georeferencing",
    "SurfaceKind",
    "TimeBasis",
    "FlightTimeReason",
    "BatteryReason",
    "ReinspectionPlanReason",
    "CameraSource",
    "CameraPointing",
    "PhotoIssueReason",
    "VideoIssueKind",
    "VideoTimeBasis",
)
CONSTANTS = (
    "UNKNOWN_RELIEF_RATIO",
    "RUGGED_RELIEF_RATIO",
    "SMALL_PATCH_M2",
    "JOIN_M",
    "LARGE_PHOTO_SCALE",
    "LARGE_SCALE_ALTITUDE_LIMIT_PCT",
    "SYSTEMATIC_EXCLUDED_SHARE",
    "SYSTEMATIC_SAME_SIGN_SHARE",
    "LINE_SYSTEMATIC_MIN_PHOTOS",
    "RTK_UNFIXED_MAX_SHARE",
    "SHARPNESS_NEIGHBOURS",
    "SHARPNESS_MIN_NEIGHBOURS",
    "RECONSTRUCTION_MIN_REGISTERED_SHARE",
    "RECONSTRUCTION_MAX_RMS_ALL_M",
    "RECONSTRUCTION_MIN_ANCHORED",
    "RECONSTRUCTION_MIN_ANCHORED_SHARE",
    "RECONSTRUCTION_MIN_SUBMITTED_SHARE",
    "POINT_DENSITY_WINDOW_M",
    "POINT_DENSITY_MIN_INSIDE_SHARE",
)


def _plain(value: Any) -> Any:
    """A JSON value of a numpy scalar; a NaN float is None."""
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
        if out and (out[-1][0] == value):
            out[-1][1] += 1
        else:
            out.append([value, 1])
    return out


def _grid_json(grid: Any) -> dict[str, Any]:
    return {"angle_rad": grid.angle_rad, "u0": grid.u0, "v0": grid.v0, "resolution_m": grid.resolution_m, "nx": grid.nx, "ny": grid.ny}


def _line_json(line: Any) -> dict[str, Any] | None:
    return None if line is None else {"value": float(line.value), "basis": line.basis, "source": line.source}


def _rule_json(rule: Any) -> dict[str, Any] | None:
    if rule is None:
        return None
    return {
        "metric": rule.metric,
        "unit": rule.unit,
        "comparison": rule.comparison,
        "pass_line": _line_json(rule.pass_line),
        "reshoot_line": _line_json(rule.reshoot_line),
        "exclude_line": _line_json(rule.exclude_line),
        "rugged_pass_value": None if rule.rugged_pass_value is None else float(rule.rugged_pass_value),
    }


def _layer_json(layer: Any) -> dict[str, Any] | None:
    if layer is None:
        return None
    return {
        "metric": layer.metric,
        "rank": _rle(layer.rank),
        "reason": _rle(layer.reason),
        "value": _rle(layer.value),
        "rule": _rule_json(layer.rule),
        "marks_ran": layer.marks_ran,
    }


def _window_json(window: Any) -> list[int]:
    rows, cols = window
    return [rows.start, rows.stop, cols.start, cols.stop]


def _blobs(rng: random.Random, np: Any, ny: int, nx: int, count: int) -> Any:
    """A bool mask of `count` random discs and boxes."""
    mask = np.zeros((ny, nx), dtype=bool)
    rows, cols = np.mgrid[0:ny, 0:nx]
    for _ in range(count):
        r, c = rng.uniform(-2, ny + 1), rng.uniform(-2, nx + 1)
        size = rng.uniform(0.5, max(ny, nx) / 2.5 + 1)
        if rng.random() < 0.5:
            mask |= (rows - r) ** 2 + (cols - c) ** 2 <= size * size
        else:
            mask |= (abs(rows - r) <= size) & (abs(cols - c) <= size * rng.uniform(0.3, 2.0))
    return mask


def _inside(rng: random.Random, np: Any, ny: int, nx: int) -> Any:
    pick = rng.random()
    if pick < 0.1:
        return np.ones((ny, nx), dtype=bool)
    if pick < 0.13:
        return np.zeros((ny, nx), dtype=bool)
    return _blobs(rng, np, ny, nx, rng.randint(1, 4))


def _grid(rng: random.Random, grid_module: Any, ny: int, nx: int) -> Any:
    return grid_module.PrincipalAxisGrid(
        round(rng.uniform(-math.pi, math.pi), 6), round(rng.uniform(-80, 80), 3), round(rng.uniform(-80, 80), 3), rng.choice(RESOLUTIONS_M), nx, ny
    )


def _window(rng: random.Random, ny: int, nx: int) -> tuple[slice, slice]:
    r0, c0 = rng.randrange(ny), rng.randrange(nx)
    r1, c1 = rng.randint(r0 + 1, ny), rng.randint(c0 + 1, nx)
    return slice(r0, r1), slice(c0, c1)


def _local(rng: random.Random, np: Any, window: tuple[slice, slice]) -> Any:
    rows, cols = window
    shape = (rows.stop - rows.start, cols.stop - cols.start)
    return np.array([[rng.random() < 0.6 for _ in range(shape[1])] for _ in range(shape[0])], dtype=bool).reshape(shape)


def _value(rng: random.Random, near: float, spread: float) -> float:
    """A value about `near`, at least 1e-3 of the spread away from it so float rounding cannot flip a comparison."""
    offset = rng.uniform(-spread, spread)
    if abs(offset) < spread * 1e-3:
        offset = spread * 1e-3 if offset >= 0 else -spread * 1e-3
    return round(near + offset, 4)


def _layer_case(rng: random.Random, index: int, np: Any, vocabulary: Any, judges: Any, ground_judges: Any, overlap: Any) -> dict[str, Any]:
    ny, nx = rng.randint(1, 14), rng.randint(1, 14)
    inside = _inside(rng, np, ny, nx)
    kind = ("observation", "overlap", "line", "photo", "flagged", "gsd", "painted")[index % 7]
    case: dict[str, Any] = {"name": f"layer-{index}", "kind": "layer", "judge": kind, "ny": ny, "nx": nx, "inside": _rle(inside)}

    def pieces(make: Any) -> list[Any]:
        return [make(_window(rng, ny, nx)) for _ in range(rng.randint(0, 5))]

    if kind == "observation":
        counts = [np.array([[rng.choice((0, 0, 1, 2, 3, 4, 5, 6, 9)) for _ in range(nx)] for _ in range(ny)], dtype=np.uint16) for _ in range(4)]
        upper = np.maximum.reduce(counts)
        lower = np.minimum.reduce(counts)
        nominal = np.clip(counts[0], lower, upper)
        any_upper = upper + np.array([[rng.choice((0, 0, 1)) for _ in range(nx)] for _ in range(ny)], dtype=np.uint16)
        pose_unknown = _blobs(rng, np, ny, nx, rng.randint(0, 2))
        layer = judges.observation_layer(upper, nominal, lower, any_upper, inside, pose_unknown)
        case["input"] = {
            "upper": _rle(upper),
            "nominal": _rle(nominal),
            "lower": _rle(lower),
            "any_upper": _rle(any_upper),
            "pose_unknown": _rle(pose_unknown),
        }
    elif kind == "overlap":
        metric = rng.choice(("forward_overlap", "side_overlap"))
        rugged = rng.random() < 0.4
        state = np.array([[rng.randrange(6) for _ in range(nx)] for _ in range(ny)], dtype=np.uint8)
        a = np.array([[rng.randint(40, 100) for _ in range(nx)] for _ in range(ny)], dtype=np.uint8)
        b = np.array([[rng.randint(40, 100) for _ in range(nx)] for _ in range(ny)], dtype=np.uint8)
        lower, upper = np.minimum(a, b), np.maximum(a, b)
        nominal = ((lower.astype(np.int32) + upper) // 2).astype(np.uint8)
        band = overlap.CellBand(state, nominal, lower, upper)
        layer = judges.overlap_layer(metric, band, rugged, inside)
        case["input"] = {"metric": metric, "rugged": rugged, "state": _rle(state), "nominal": _rle(nominal), "lower": _rle(lower), "upper": _rle(upper)}
    elif kind == "line":
        metric = rng.choice(("forward_overlap_vs_plan", "course_gsd_vs_plan"))
        strips = pieces(lambda w: (w, _local(rng, np, w), overlap.Measured(_value(rng, 10.0, 8.0), round(rng.uniform(0, 4), 4))))
        layer = judges.line_layer(metric, strips, inside)
        case["input"] = {
            "metric": metric,
            "strips": [{"window": _window_json(w), "cells": _rle(c), "value": m.value, "margin": m.margin} for w, c, m in strips],
        }
    elif kind == "photo":
        metric = rng.choice(("altitude_deviation", "adjacent_scale_diff", "camera_tilt", "drift_angle"))
        limit = rng.choice((4.5, 5.0, 9.0, 10.0))
        photos = pieces(lambda w: (w, _local(rng, np, w), _value(rng, limit, limit)))
        lines = pieces(lambda w: (w, _local(rng, np, w), _value(rng, limit, limit)))
        layer = judges.photo_layer(metric, limit, photos, lines, inside)
        case["input"] = {
            "metric": metric,
            "limit": limit,
            "photos": [{"window": _window_json(w), "cells": _rle(c), "size": s} for w, c, s in photos],
            "lines": [{"window": _window_json(w), "cells": _rle(c), "size": s} for w, c, s in lines],
        }
    elif kind == "flagged":
        metric = rng.choice(("gnss_satellites", "gnss_hdop", "shutter_time_source", "rtk_fixed_share"))
        add = metric == "shutter_time_source" or rng.random() < 0.2
        flagged = pieces(lambda w: (w, _local(rng, np, w), _value(rng, 5.0, 4.9)))
        layer = judges.flagged_layer(metric, flagged, inside, add=add)
        case["input"] = {
            "metric": metric,
            "add": add,
            "pieces": [{"window": _window_json(w), "cells": _rle(c), "size": s} for w, c, s in flagged],
        }
    elif kind == "gsd":
        limit = rng.choice((8.0, 12.3, 25.0, 3.7))
        known = rng.random() < 0.85
        values = [np.array([[_value(rng, limit, limit / 2) for _ in range(nx)] for _ in range(ny)], dtype=np.float32) for _ in range(3)]
        best, worst = np.minimum.reduce(values), np.maximum.reduce(values)
        nominal = np.clip(values[0], best, worst)
        # Cells exactly at the float32 limit pin how a Python float meets a float32 array.
        for _ in range(rng.randint(0, 3)):
            at = (rng.randrange(ny), rng.randrange(nx))
            best[at] = nominal[at] = worst[at] = np.float32(limit)
        unseen = _blobs(rng, np, ny, nx, rng.randint(0, 2))
        best[unseen] = np.nan
        nominal[unseen | _blobs(rng, np, ny, nx, rng.randint(0, 1))] = np.nan
        worst[unseen | _blobs(rng, np, ny, nx, rng.randint(0, 1))] = np.nan
        where = _blobs(rng, np, ny, nx, 2) if rng.random() < 0.4 else None
        cells = SimpleNamespace(inside=inside, gsd_cm=(best, nominal, worst) if known else None)
        layer = ground_judges.gsd_layer(cells, limit, where)
        case["input"] = {
            "limit_cm": limit,
            "gsd_cm": {"best": _rle(best), "nominal": _rle(nominal), "worst": _rle(worst)} if known else None,
            "where": None if where is None else _rle(where),
        }
    else:
        metric = rng.choice(get_args(vocabulary.Metric))
        reason = rng.choice((*get_args(vocabulary.WarnReason), *get_args(vocabulary.UnjudgedReason), *get_args(vocabulary.ReshootCause)))
        cells = _blobs(rng, np, ny, nx, rng.randint(0, 3))
        layer = judges.painted_layer(cells, metric, reason)
        case["input"] = {"metric": metric, "reason": reason, "cells": _rle(cells)}
    case["layer"] = _layer_json(layer)
    return case


def _random_layer(rng: random.Random, np: Any, ny: int, nx: int, ledger: Any, thresholds: Any, vocabulary: Any) -> Any:
    metric = rng.choice(get_args(vocabulary.Metric))
    rank = np.full((ny, nx), ledger.NOT_RUN, dtype=np.uint8)
    reason = np.zeros((ny, nx), dtype=np.uint8)
    value = np.full((ny, nx), np.nan, dtype=np.float32)
    for _ in range(rng.randint(1, 5)):
        blob = _blobs(rng, np, ny, nx, 1)
        rank[blob] = rng.choice((0, 0, 1, 1, 2, 3, 3))
        reason[blob] = rng.randrange(len(ledger.REASONS))
        value[blob] = np.nan if rng.random() < 0.2 else np.float32(round(rng.uniform(-50, 150), 3))
    if rng.random() < 0.2:
        noise = np.array([[rng.random() < 0.15 for _ in range(nx)] for _ in range(ny)], dtype=bool)
        rank[noise] = 3
    marks_ran = rng.random() < 0.85
    return ledger.Layer(metric, rank, reason, value, thresholds.RULES.get(metric) if rng.random() < 0.8 else None, marks_ran=marks_ran)


def _ops_json(ops: list[tuple[str, Any]]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for op, arg in ops:
        if op == "raise":
            out.append({"op": "raise", "layer": _layer_json(arg)})
        else:
            metric, cells = arg
            out.append({"op": "mark_ran", "metric": metric, "cells": _rle(cells)})
    return out


def _build(rng: random.Random, np: Any, grid: Any, ledger: Any, thresholds: Any, vocabulary: Any) -> tuple[Any, dict[str, Any]]:
    """A closed ledger on the grid and the JSON of how it was built."""
    ny, nx = grid.ny, grid.nx
    inside = _inside(rng, np, ny, nx)
    built = ledger.VerdictLedger(grid, inside)
    ops: list[tuple[str, Any]] = []
    for _ in range(rng.randint(0, 6)):
        if rng.random() < 0.75:
            layer = _random_layer(rng, np, ny, nx, ledger, thresholds, vocabulary)
            built.raise_layer(layer)
            ops.append(("raise", layer))
        else:
            metric = rng.choice(get_args(vocabulary.Metric))
            cells = _blobs(rng, np, ny, nx, rng.randint(1, 3))
            built.mark_ran(metric, cells)
            ops.append(("mark_ran", (metric, cells)))
    metrics = list(get_args(vocabulary.Metric))
    required = list(thresholds.PROFILE_REQUIRED["public_survey"]) if rng.random() < 0.4 else rng.sample(metrics, rng.randint(0, 6))
    why: dict[str, Any] = {}
    for metric in rng.sample(required, rng.randint(0, len(required))):
        needs = rng.choice((None, *get_args(vocabulary.Capability)))
        why[metric] = ledger.NotRun(rng.choice(get_args(vocabulary.UnjudgedReason)), needs)
    built.close(required, why)
    return built, {
        "grid": _grid_json(grid),
        "inside": _rle(inside),
        "ops": _ops_json(ops),
        "required": required,
        "why_not_run": {metric: {"reason": w.reason, "needs": w.needs} for metric, w in why.items()},
    }


def _state_json(built: Any, np: Any, vocabulary: Any) -> dict[str, Any]:
    return {
        "rank": _rle(built.rank),
        "judged_rank": _rle(built.judged_rank),
        "ran": _rle(built.ran),
        "layers": [_layer_json(layer) for layer in built.layers],
        "not_run": [{"metric": m, "cells": _rle(cells), "reason": w.reason, "needs": w.needs} for m, cells, w in built.not_run],
        "ran_anywhere": list(built.ran_anywhere(get_args(vocabulary.Metric))),
        "layer_judged": _rle(built.layer_judged()),
    }


def _other_grid(rng: random.Random, grid: Any, grid_module: Any) -> Any:
    if rng.random() < 0.5:
        return grid
    return grid_module.PrincipalAxisGrid(
        grid.angle_rad + rng.choice((0.0, rng.uniform(-0.6, 0.6))),
        grid.u0 + rng.uniform(-6, 6),
        grid.v0 + rng.uniform(-6, 6),
        rng.choice(RESOLUTIONS_M),
        max(1, grid.nx + rng.randint(-6, 6)),
        max(1, grid.ny + rng.randint(-6, 6)),
    )


def _ledger_case(
    rng: random.Random, index: int, np: Any, grid_module: Any, ledger: Any, thresholds: Any, vocabulary: Any, *, large: bool = False
) -> dict[str, Any]:
    ny, nx = (rng.randint(120, 260), rng.randint(120, 260)) if large else (rng.randint(1, 36), rng.randint(1, 36))
    grid = _grid(rng, grid_module, ny, nx)
    built, build = _build(rng, np, grid, ledger, thresholds, vocabulary)
    case: dict[str, Any] = {"name": f"ledger-{index}", "kind": "ledger", "build": build}
    if not large and rng.random() < 0.45:
        earlier, earlier_build = _build(rng, np, _other_grid(rng, grid, grid_module), ledger, thresholds, vocabulary)
        cause = rng.choice(get_args(vocabulary.UnjudgedReason))
        built.keep_worse(earlier, cause)
        case["earlier"] = {"build": earlier_build, "cause": cause}
    case["closed"] = _state_json(built, np, vocabulary)
    areas = built.areas()
    case["areas"] = [
        {"verdict": a.verdict, "window": _window_json(a.window), "cells": _rle(a.cells), "small_patch": a.small_patch} for a in areas
    ]
    case["zoned"] = {
        "rank": _rle(built.rank),
        "judged_rank": _rle(built.judged_rank),
        "small_patches": _rle(built.small_patches),
        "passed_or_warned": _rle(built.passed_or_warned()),
        "area_m2": {verdict: built.area_m2(verdict) for verdict in get_args(vocabulary.Verdict)},
    }
    return case


def _vocabulary_case(vocabulary: Any, ledger: Any) -> dict[str, Any]:
    return {
        "name": "vocabulary",
        "kind": "vocabulary",
        "words": {alias: list(get_args(getattr(vocabulary, alias))) for alias in WORD_ALIASES},
        "tables": {
            "VERDICT_ORDER": list(vocabulary.VERDICT_ORDER),
            "BASIS_STRENGTH": list(vocabulary.BASIS_STRENGTH),
            "CAPABILITY_ORDER": list(vocabulary.CAPABILITY_ORDER),
            "CHECK_ORDER": list(vocabulary.CHECK_ORDER),
            "LATER_ORDER": list(vocabulary.LATER_ORDER),
            "SOURCE_BASIS": dict(vocabulary.SOURCE_BASIS),
            "METRIC_UNIT": dict(vocabulary.METRIC_UNIT),
            "ACTION_OF_MEASURED": dict(vocabulary.ACTION_OF_MEASURED),
            "ACTION_OF_UNJUDGED": dict(vocabulary.ACTION_OF_UNJUDGED),
        },
        "REASONS": list(ledger.REASONS),
    }


def _thresholds_case(rng: random.Random, thresholds: Any, judges: Any, vocabulary: Any) -> dict[str, Any]:
    targets = [0.5, 8.0, 8.0000001, 12.0, 25.0, 42.0, 65.0, 80.0, 80.0001, 120.0] + [round(rng.uniform(0.1, 90), 4) for _ in range(30)]
    return {
        "name": "thresholds",
        "kind": "thresholds",
        "rules": [_rule_json(rule) for rule in thresholds.RULES.values()],
        "scale_grades": [[grade, limit] for grade, limit in thresholds.SCALE_GRADES],
        "profile_required": {profile: list(metrics) for profile, metrics in thresholds.PROFILE_REQUIRED.items()},
        "constants": {name: float(getattr(thresholds, name)) for name in CONSTANTS},
        "digest": thresholds.THRESHOLD_SET_DIGEST,
        "scale_grade": [{"target_gsd_cm": t, "grade": None if (g := thresholds.scale_grade(t)) is None else list(g)} for t in targets],
        "site_rule": [
            {"metric": metric, "rugged": rugged, "rule": _rule_json(judges.site_rule(metric, rugged))}
            for metric in thresholds.RULES
            for rugged in (False, True)
        ],
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "records")
    parser.add_argument("--seed", type=int, default=SEED, help="another seed for a wider local sweep; the fixture uses the default")
    args = parser.parse_args()
    commit = use_old_backend()

    import numpy as np

    from backend.contracts import sortie_capture_vocabulary as vocabulary
    from backend.flight_records import capture_metric_judges as judges
    from backend.flight_records import capture_overlap as overlap
    from backend.flight_records import capture_thresholds as thresholds
    from backend.flight_records import capture_verdict_ledger as ledger
    from backend.flight_records import ground_cell_judges as ground_judges
    from backend.flight_records import principal_axis_grid as grid_module

    rng = random.Random(args.seed)
    cases: list[dict[str, Any]] = [_vocabulary_case(vocabulary, ledger), _thresholds_case(rng, thresholds, judges, vocabulary)]
    cases += [_layer_case(rng, i, np, vocabulary, judges, ground_judges, overlap) for i in range(LAYER_CASES)]
    cases += [_ledger_case(rng, i, np, grid_module, ledger, thresholds, vocabulary) for i in range(LEDGER_CASES)]
    cases += [
        _ledger_case(rng, LEDGER_CASES + i, np, grid_module, ledger, thresholds, vocabulary, large=True) for i in range(LARGE_LEDGER_CASES)
    ]

    write_fixture(
        args.out / "judgment_ledger.json",
        {
            "source": [
                "backend.contracts.sortie_capture_vocabulary",
                "backend.flight_records.capture_thresholds.RULES",
                source_of(thresholds.scale_grade),
                source_of(judges.site_rule),
                source_of(judges.observation_layer),
                source_of(judges.overlap_layer),
                source_of(judges.line_layer),
                source_of(judges.photo_layer),
                source_of(judges.flagged_layer),
                source_of(judges.painted_layer),
                source_of(ground_judges.gsd_layer),
                source_of(ledger.VerdictLedger.raise_layer),
                source_of(ledger.VerdictLedger.mark_ran),
                source_of(ledger.VerdictLedger.close),
                source_of(ledger.VerdictLedger.keep_worse),
                source_of(ledger.VerdictLedger.areas),
                source_of(ledger.VerdictLedger.passed_or_warned),
                source_of(ledger.VerdictLedger.area_m2),
            ],
            "commit": commit,
            "tolerance": {"value_relative": 1e-6, "cells": "exact", "words": "exact"},
            "generated_by": {"script": "parity/fixtures/dump/judgment_ledger.py", "seed": args.seed, **package_versions("numpy", "opencv-python-headless")},
        },
        cases,
    )


if __name__ == "__main__":
    main()
