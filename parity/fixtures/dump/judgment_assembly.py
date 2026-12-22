"""Dump whole capture judgments of the old GCS: the old golden scenarios
(`tests/flight_records/test_sortie_judgment_golden.py`) and a few group judgments, each with its inputs, the answers the
reinspection planner ports gave, and the old answer written the way Simi answers.

Scenarios that read an input Simi does not build yet (photo metrics, detections, video samples, the quick 3D
reconstruction) are left out. Two golden SITL scenarios and the golden blur scenario are kept with their photo metrics
removed (`*_without_metrics`), and the group scenarios are the old group test's blocks without photo metrics. The
pending and failed rows of the golden file are service answers (G6-09c), not judgments, and are left out. The
`pairing_*` cases run the old `pair_photos` on random shutters and photo files.

The old answer is rewritten to Simi's shape in `_simi_body`; the README lists every rule. Times are microseconds since
the Unix epoch in the inputs and milliseconds in the answer. Raster heights are row-major `[value, count]` runs.

Usage: python parity/fixtures/dump/judgment_assembly.py [--out DIR]
"""

from __future__ import annotations

import argparse
import dataclasses
import math
import random
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

EPOCH = datetime(1970, 1, 1, tzinfo=UTC)
# Old rows whose input Simi does not build: the check or capability, and the input that decides it.
UNAVAILABLE_CHECKS = {"photo_quality": "photo_metrics", "reconstruction": "quick_reconstruction", "video": "video_samples", "detections": "detections"}
UNAVAILABLE_CAPABILITIES = {"exposure_time": "photo_metrics", "image_metrics": "photo_metrics", "thumbnails": "quick_reconstruction"}
# Answer fields that only the inputs above fill.
DROPPED = ("reinspection_key_prefix", "video_issue_total", "video_sample_interval_s", "detection_frame_total", "detection_event_total", "video_issues", "detections")


def _us(at: datetime) -> int:
    return (at - EPOCH) // timedelta(microseconds=1)


def _ms(text: str | None) -> int | None:
    if text is None:
        return None
    return _us(datetime.fromisoformat(text)) // 1000


def _plain(value: Any) -> Any:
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


# ---- inputs ----


def _ref(ref: Any) -> list[str]:
    return [ref.device_id, ref.sortie_id]


def _camera(camera: Any) -> dict[str, Any] | None:
    if camera is None:
        return None
    return {
        "hfov_deg": camera.hfov_deg,
        "vfov_deg": camera.vfov_deg,
        "image_width_px": camera.image_width_px,
        "focal_length_mm": camera.focal_length_mm,
        "mount": camera.mount,
        "source": camera.source,
        "vfov_assumed": camera.vfov_assumed,
    }


def _raster(raster: Any) -> dict[str, Any] | None:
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
        "heights": _rle(raster.heights),
    }


def _ground(ground: Any) -> dict[str, Any] | None:
    return None if ground is None else {"dem": _raster(ground.dem), "dsm": _raster(ground.dsm)}


def _pose(pose: Any) -> dict[str, Any] | None:
    if pose is None:
        return None
    gimbal = pose.gimbal
    return {
        "lat": pose.lat,
        "lon": pose.lon,
        "alt_rel_m": pose.alt_rel_m,
        "vehicle_q": list(pose.vehicle_q),
        "gimbal": None
        if gimbal is None
        else {"q": list(gimbal.q), "frame": gimbal.frame, "rate_rad_s": None if gimbal.rate_rad_s is None else list(gimbal.rate_rad_s)},
    }


def _gnss(gnss: Any) -> dict[str, Any] | None:
    if gnss is None:
        return None
    return {"fix_type": gnss.fix_type, "h_acc_m": gnss.h_acc_m, "v_acc_m": gnss.v_acc_m, "satellites": gnss.satellites, "hdop": gnss.hdop}


def _material(m: Any) -> dict[str, Any]:
    pairing = m.photo_pairing
    return {
        "bundle_digest": m.bundle_digest,
        "sysid": m.sysid,
        "armed_at_us": _us(m.armed_at),
        "utc_fit": m.utc_fit is not None,
        "shutters": m.shutters
        if isinstance(m.shutters, str)
        else [
            {"number": s.number, "at_us": _us(s.at), "seq": s.seq, "time_method": s.time_method, "pose": _pose(s.pose), "gnss": _gnss(s.gnss)}
            for s in m.shutters
        ],
        "path": [{"at_us": _us(s.at), "lat": s.lat, "lon": s.lon, "speed_m_s": s.speed_m_s} for s in m.path],
        "gimbal_measured": m.gimbal_measured,
        "gimbal_observed_rate_hz": m.gimbal_observed_rate_hz,
        "shutter_time_methods": sorted(m.shutter_time_methods),
        "shutter_seq_reported": m.shutter_seq_reported,
        "photo_pairing": None
        if pairing is None
        else {
            "paired": [list(p) for p in pairing.paired],
            "unpaired_photos": list(pairing.unpaired_photos),
            "shutters_without_photo": list(pairing.shutters_without_photo),
            "basis": pairing.basis,
        },
        "gnss_rtk_fixed_share": m.gnss_rtk_fixed_share,
        "battery": [{"at_us": _us(b.at), "remaining_pct": b.remaining_pct} for b in m.battery],
        "capture_file_total": m.capture_file_total,
        "reached": [{"at_us": _us(r.at), "seq": r.seq} for r in m.reached],
        "arm_alt_amsl_m": m.arm_alt_amsl_m,
    }


def _plan(plan: Any, root_of: Any) -> dict[str, Any] | None:
    if plan is None or plan.mission is None:
        return None
    mission = plan.mission
    payload = mission.payload or {}
    root = root_of(mission.mission_key)
    return {
        "firmware": mission.firmware,
        "payload_sha256": mission.payload_sha256,
        "steps": payload.get("steps", []),
        "survey": payload.get("survey"),
        "reinspects": None if root is None else _ref(root),
    }


def _layout(layout: Any) -> dict[str, Any] | None:
    return None if layout is None else {"spacing_m": layout.spacing_m}


def _inputs(inputs: Any, extras: Any, root_of: Any) -> dict[str, Any]:
    from backend.flight_records.reinspection_area_closure import UnreadableFlight

    units = inputs.grouped.units
    flights = extras.reinspections
    return {
        "sortie": _ref(inputs.ref),
        "grouped": bool(inputs.units),
        "units": [
            {
                "sorties": [{"sortie": _ref(g.ref), "material": _material(g.material)} for g in unit.sorties],
                "plan": _plan(unit.plan, root_of),
                "camera": _camera(unit.camera),
            }
            for unit in units
        ],
        "ground": _ground(inputs.ground),
        "reinspection_layout": _layout(inputs.reinspection_layout),
        "georeferencing": inputs.georeferencing,
        "rtk_registered": inputs.rtk_registered,
        "reflights": None
        if flights is None
        else {
            "total": flights.total,
            "flights": [
                {"sortie": _ref(f.ref), "unreadable_started_at_us": _us(f.started_at)}
                if isinstance(f, UnreadableFlight)
                else {
                    "sortie": _ref(f.ref),
                    "material": _material(f.material),
                    "plan": _plan(f.plan, root_of),
                    "camera": _camera(f.camera),
                    "ground": _ground(f.ground),
                }
                for f in flights.flights
            ],
        },
    }


# ---- planner ports ----


def _flight(flight: Any) -> dict[str, Any]:
    return {
        "altitude_m": flight.altitude_m,
        "line_spacing_m": flight.line_spacing_m,
        "angle_deg": flight.angle_deg,
        "photo_distance_m": flight.photo_distance_m,
        "speed_m_s": flight.speed_m_s,
        "home": list(flight.home),
    }


def _fleet_request(request: Any) -> dict[str, Any]:
    return {
        "zones": [
            {
                "number": z.number,
                "ring": [list(p) for p in z.ring],
                "altitude_m": z.altitude_m,
                "line_spacing_m": z.line_spacing_m,
                "angle_deg": z.angle_deg,
                "photo_distance_m": z.photo_distance_m,
                "home_elevation_m": z.home_elevation_m,
            }
            for z in request.zones
        ],
        "homes": [list(h) for h in request.homes],
        "speed_m_s": request.speed_m_s,
        "home_elevations_m": list(request.home_elevations_m),
        "terrain": request.terrain is not None,
    }


def _fleet_answer(found: Any) -> dict[str, Any]:
    from backend.flight_records.reshoot_proposals import FleetTooLarge

    if isinstance(found, FleetTooLarge):
        return {"too_large_minutes": found.minutes}
    if isinstance(found, str):
        return {"rejected": found}
    return {
        "flights": [
            {
                "vehicle": f.vehicle,
                "layer_m": f.layer_m,
                "pieces": [
                    {
                        "number": p.number,
                        "ring": [list(q) for q in p.ring],
                        "entry": list(p.entry),
                        "exit": list(p.exit),
                        "approach": p.approach,
                        "depart": p.depart,
                        "altitude_m": p.altitude_m,
                    }
                    for p in f.pieces
                ],
                "minutes": f.minutes,
                "return_to": None if f.return_to is None else list(f.return_to),
                "speed_m_s": f.speed_m_s,
                "launch_rank": f.launch_rank,
                "landing_rank": f.landing_rank,
            }
            for f in found
        ]
    }


# ---- the answer in Simi's shape ----


def _unavailable(row: dict[str, Any], input_word: str, *keep: str) -> dict[str, Any]:
    return {**{k: row[k] for k in keep}, "state": "unavailable", "input": input_word}


def _simi_body(body: dict[str, Any]) -> dict[str, Any]:
    """The rules the README lists, applied to one old answer."""
    from backend.contracts.sortie_capture_vocabulary import CAPABILITY_ORDER

    out = {k: v for k, v in body.items() if k not in DROPPED}
    out["flight_started_at_ms"] = _ms(out.pop("flight_started_at"))
    out["checks"] = [
        _unavailable(c, UNAVAILABLE_CHECKS[c["check"]], "device_id", "sortie_id", "check") if c["check"] in UNAVAILABLE_CHECKS else c
        for c in out["checks"]
    ]
    out["capabilities"] = [
        _unavailable(c, UNAVAILABLE_CAPABILITIES[c["capability"]], "device_id", "sortie_id", "evidence_id", "capability")
        if c["capability"] in UNAVAILABLE_CAPABILITIES
        else c
        for c in out["capabilities"]
    ]
    for member in out.get("members", []):
        member["capabilities"] = [
            _unavailable(c, UNAVAILABLE_CAPABILITIES[c["capability"]], "capability") if c["capability"] in UNAVAILABLE_CAPABILITIES else c
            for c in member["capabilities"]
        ]
    findings = []
    for f in out["findings"]:
        if f["verdict"] == "cannot_judge" and f["metric"] == "blur":
            f = {k: v for k, v in f.items() if k not in ("reason", "needs", "reference_value", "action")}
            f.update(state="unavailable", input="blur")
        findings.append(f)
    out["findings"] = findings
    needed = {f.get("needs") for f in findings if f["verdict"] == "cannot_judge"}
    out["blocked_capabilities"] = [c for c in CAPABILITY_ORDER if c in needed]
    for area in out["areas"]:
        area["at_ms"] = _ms(area.pop("at"))
    for row in out["photo_issues"]:
        row["at_ms"] = _ms(row.pop("at"))
    for row in out["reinspection_flights"]:
        row["started_at_ms"] = _ms(row.pop("started_at"))
    drawing = {k: v for k, v in out["map"].items() if k != "detections"}
    for photo in drawing["photos"]:
        photo["at_ms"] = _ms(photo.pop("at"))
    out["map"] = drawing
    return out


# ---- scenarios ----


def _group_scenarios() -> dict[str, Any]:
    from tests.flight_records import test_sortie_group_judgment as group_test
    from tests.flight_records.synthetic_judgment import Block, judge_blocks

    def bare(b: Any) -> Any:
        return Block(b.survey, b.plan, b.shutters, {}, b.camera)

    def survey_block(first: int, survey_id: str, gap_m: float = 0.0, **changes: Any) -> Any:
        return bare(group_test.block(group_test._survey(first, gap_m=gap_m), survey_id=survey_id, **changes))

    first, second = bare(group_test._first_block()), bare(group_test._second_block())
    other = survey_block(5, "T", line_first=1, line_last=5, line_total=5)
    a = survey_block(0, "A", line_first=1, line_last=5, line_total=5)
    apart = survey_block(5, "B", gap_m=group_test.SPACING, line_first=1, line_last=5, line_total=5)
    unflown = survey_block(5, "B", shutters=(), line_first=1, line_last=5, line_total=5)
    return {
        "group_two_blocks_one_survey": lambda: judge_blocks([first, second]),
        "group_two_surveys": lambda: judge_blocks([first, other]),
        "group_blocks_apart": lambda: judge_blocks([a, apart]),
        "group_unflown_block": lambda: judge_blocks([a, unflown]),
    }


def _cases() -> list[dict[str, Any]]:
    import backend.flight_records.sortie_capture_check_analysis as engine
    import tests.flight_records.synthetic_judgment as synthetic
    import tests.flight_records.test_sortie_judgment_golden as golden
    from backend.flight_records.reinspection_mission_key import reinspection_root

    original = engine.analyze_sortie_capture
    calls: list[dict[str, Any]] = []
    strip = {"metrics": False}

    def bare(g: Any) -> Any:
        return dataclasses.replace(g, material=dataclasses.replace(g.material, photo_metrics=None))

    def recorded(inputs: Any, extras: Any) -> Any:
        if strip["metrics"]:
            units = tuple(dataclasses.replace(u, sorties=tuple(bare(g) for g in u.sorties)) for u in inputs.units)
            inputs = dataclasses.replace(inputs, group=tuple(bare(g) for g in inputs.group), units=units)
        call: dict[str, Any] = {"inputs": inputs, "extras": extras, "route": [], "fleet": []}
        route_time, planner = extras.route_time, extras.fleet_planner

        def route(ring: Any, flight: Any) -> Any:
            found = route_time(ring, flight)
            minutes = None if isinstance(found, str) else found.minutes
            call["route"].append({"ring": [list(p) for p in ring], "flight": _flight(flight), "minutes": minutes})
            return found

        def fleet(request: Any) -> Any:
            found = planner(request)
            call["fleet"].append({"request": _fleet_request(request), "answer": _fleet_answer(found)})
            return found

        calls.append(call)
        return original(inputs, dataclasses.replace(extras, route_time=route, fleet_planner=None if planner is None else fleet))

    for module in (engine, synthetic, golden):
        module.analyze_sortie_capture = recorded

    skipped = {"synthetic_reconstruction_unregistered", "synthetic_pending_and_failed"}
    stripped = {"synthetic_onboard_metrics_blur", "sitl_fleet_seam", "sitl_fleet_seam_flat_ground"}
    cases = []
    with tempfile.TemporaryDirectory() as tmp:
        scenarios = {**golden._scenarios(Path(tmp)), **_group_scenarios()}
        for name, build in scenarios.items():
            if name in skipped:
                continue
            calls.clear()
            strip["metrics"] = name in stripped
            body = build()
            call = calls[-1]
            for unit in call["inputs"].grouped.units:
                for s in unit.sorties:
                    m = s.material
                    assert m.photo_metrics is None and isinstance(m.detections, str) and not m.videos, name
            assert call["inputs"].reconstruction is None, name
            cases.append(
                {
                    "name": f"{name}_without_metrics" if name in stripped else name,
                    "inputs": _inputs(call["inputs"], call["extras"], reinspection_root),
                    "ports": {"route": call["route"], "fleet": call["fleet"]},
                    "expected": _simi_body(body),
                }
            )
    return cases


def _pairings(count: int = 60) -> list[dict[str, Any]]:
    """Random shutters and photo files through the old `pair_photos`: onboard links (some to missing or repeated numbers),
    taken times near the shutters, and equal counts with nothing else to go by."""
    from backend.flight_records.capture_photo_pairing import PhotoRef, ShutterRef, pair_photos

    rng = random.Random(20261223)
    start = datetime(2026, 5, 1, 3, 0, tzinfo=UTC)
    cases = []
    for index in range(count):
        style = index % 4
        shutters = []
        for number in range(1, rng.randint(0, 9) + 1):
            at = None if rng.random() < 0.1 else start + timedelta(seconds=2.0 * number + rng.uniform(-0.2, 0.2))
            seq = None if style == 2 or rng.random() < 0.15 else rng.choice([number, number, number + 100, 3])
            shutters.append(ShutterRef(number, at, seq))
        photos = []
        for k in range(len(shutters) if style == 3 else rng.randint(0, 9)):
            near = shutters[k].at if k < len(shutters) and shutters[k].at is not None else start
            taken = None if style == 3 or rng.random() < 0.15 else near + timedelta(seconds=rng.uniform(-1.4, 1.4))
            linked = None if style >= 2 or rng.random() < 0.3 else rng.choice([k + 1, k + 1, 3, 100])
            photos.append(PhotoRef(f"DCIM/IMG_{rng.randint(1, 60):04d}_{k}.JPG", taken, linked))
        rng.shuffle(photos)
        found = pair_photos(shutters, photos)
        cases.append(
            {
                "name": f"pairing_{index}",
                "pairing": {
                    "shutters": [{"number": s.number, "at_us": None if s.at is None else _us(s.at), "seq": s.seq} for s in shutters],
                    "photos": [
                        {"path": p.path, "taken_at_us": None if p.taken_at is None else _us(p.taken_at), "linked_seq": p.linked_seq}
                        for p in photos
                    ],
                    "expected": {
                        "paired": [list(p) for p in found.paired],
                        "unpaired_photos": list(found.unpaired_photos),
                        "shutters_without_photo": list(found.shutters_without_photo),
                        "basis": found.basis,
                    },
                },
            }
        )
    return cases


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR)
    args = parser.parse_args()
    commit = use_old_backend()
    from backend.flight_records.sortie_capture_check_analysis import analyze_sortie_capture

    header = {
        "source": {
            "function": source_of(analyze_sortie_capture),
            "scenarios": "tests.flight_records.test_sortie_judgment_golden._scenarios",
            "packages": package_versions("numpy", "shapely", "rasterio", "opencv-python-headless", "pydantic"),
        },
        "commit": commit,
        "tolerance": {"relative": 1e-6, "lonlat_deg": 1.5e-7},
        "generated_by": "parity/fixtures/dump/judgment_assembly.py",
    }
    write_fixture(args.out / "records" / "judgment_assembly.json", header, _cases() + _pairings())


if __name__ == "__main__":
    main()
