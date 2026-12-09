"""Dump mission plan expansion and validation fixtures from the old GCS: its plan screen code, which built
and checked the upload, and its backend, which checked and serialized what the screen sent.

The old plan screen did the expansion and most checks in TypeScript, so this dump runs those modules in
place with Node (old_frontend.mjs) and hands the steps they build to the old Python serializer and fence
check. Each case carries the same plan twice: `old_plan` as the old screen stored it and `plan` as a Simi
`MissionPlan` v1. Both come from one generated description; `to_new_plan` is the whole mapping.

Usage: python parity/fixtures/dump/mission_plan.py [--out DIR]
"""

from __future__ import annotations

import argparse
import json
import math
import os
import random
import re
import shutil
import subprocess
from pathlib import Path
from typing import Any

from common import DEFAULT_OLD_GCS, FIXTURES_DIR, source_of, use_old_backend, write_fixture

SEED = 6491
DUMP_DIR = Path(__file__).resolve().parent
BASE = (36.3504, 127.3845)
LANE_IDS = ("lane_a", "lane_b", "lane_c")
FIRMWARES = ("ardupilot", "px4")

POSITIONED = ("waypoint", "loiter_time", "loiter_turns", "loiter_unlimited", "loiter_to_alt")
SETTINGS = ("change_speed", "gimbal", "condition_yaw", "delay", "set_roi", "clear_roi")
ENDS = ("rtl", "land", "loiter_unlimited")
LABELS = {
    "takeoff": "TAKEOFF", "waypoint": "WAYPOINT", "loiter_time": "LOITER", "loiter_turns": "LOITER TURNS",
    "loiter_unlimited": "LOITER UNLIM", "loiter_to_alt": "LOITER TO ALT", "land": "LAND", "rtl": "RTL",
    "delay": "DELAY", "change_speed": "SPEED", "condition_yaw": "YAW", "set_roi": "ROI",
    "clear_roi": "ROI CLEAR", "do_jump": "JUMP", "gimbal": "GIMBAL", "survey_preview": "SURVEY",
}


def _round_deg(value: float) -> float:
    return round(value, 9)


class Gen:
    """Old-shape plan commands. Values stay away from range edges unless a case asks for a bad one."""

    def __init__(self, rng: random.Random) -> None:
        self.rng = rng
        self.counter = 0
        # Only commands both firmware tables allow, so the case reaches the serializer for both.
        self.common_only = False

    def next_id(self) -> str:
        self.counter += 1
        return f"c{self.counter}"

    def position(self, spread: float = 0.006) -> list[float]:
        rng = self.rng
        return [_round_deg(BASE[1] + rng.uniform(-spread, spread)), _round_deg(BASE[0] + rng.uniform(-spread, spread))]

    def altitude(self) -> int:
        return self.rng.choice((10, 20, 30, 45, 60, 120, 250))

    def command(self, kind: str, **fields: Any) -> dict[str, Any]:
        rng = self.rng
        command: dict[str, Any] = {"id": self.next_id(), "kind": kind, "label": LABELS[kind]}
        if kind == "takeoff":
            command["altitude"] = self.altitude()
        elif kind in POSITIONED:
            command["position"] = self.position()
            command["altitude"] = self.altitude()
            if kind == "waypoint":
                if rng.random() < 0.4:
                    command["holdSec"] = rng.choice((0, 2, 5.5, 30))
                if rng.random() < 0.3:
                    command["acceptRadiusM"] = rng.choice((0, 1, 2.5, 10))
            elif kind == "loiter_time":
                command["loiterTime"] = rng.choice((1, 5, 12.5, 60))
            elif kind == "loiter_turns":
                command["turns"] = rng.choice((0.5, 1, 2, 3.25))
                if rng.random() < 0.7:
                    command["loiterRadius"] = rng.choice((5, 20, 50, 120))
            elif kind == "loiter_to_alt" and rng.random() < 0.7:
                command["headingRequired"] = rng.random() < 0.5
        elif kind == "delay":
            command["delaySec"] = rng.choice((1, 3, 10.5, 60))
        elif kind == "change_speed":
            command["speed"] = rng.choice((0.5, 3, 5, 12.5))
            if rng.random() < 0.6:
                command["speedType"] = rng.choice(("groundspeed", "airspeed"))
        elif kind == "condition_yaw":
            command["yawAngleDeg"] = rng.choice((0, 45, 90.5, 180, 270, 359))
            if rng.random() < 0.6:
                command["yawRateDegS"] = rng.choice((0, 10, 30))
            if rng.random() < 0.6:
                command["yawDirection"] = rng.choice((-1, 0, 1))
            if rng.random() < 0.6:
                command["yawRelative"] = rng.random() < 0.5
        elif kind == "set_roi":
            command["position"] = self.position()
            if rng.random() < 0.6:
                command["altitude"] = rng.choice((0, 5, 30))
        elif kind == "gimbal":
            command["gimbalPitchDeg"] = rng.choice((-90, -45, -30.5, 0, 20))
            if rng.random() < 0.6:
                command["gimbalYawDeg"] = rng.choice((-90, 0, 15, 180))
        elif kind == "do_jump":
            command["jumpTargetNumber"] = 1
            if rng.random() < 0.7:
                command["jumpRepeat"] = rng.choice((1, 2, 5))
        elif kind == "survey_preview":
            command.update(self.survey())
        command.update(fields)
        return command

    def survey(self) -> dict[str, Any]:
        rng = self.rng
        cx, cy = self.position(0.003)
        half = rng.uniform(0.0006, 0.0015)
        area = [[_round_deg(cx - half), _round_deg(cy - half)], [_round_deg(cx + half), _round_deg(cy - half)],
                [_round_deg(cx + half), _round_deg(cy + half)], [_round_deg(cx - half), _round_deg(cy + half)]]
        lines = rng.randint(2, 6)
        waypoints = []
        for line in range(lines):
            y = _round_deg(cy - half + (2 * half) * line / max(lines - 1, 1))
            ends = [_round_deg(cx - half * 0.9), _round_deg(cx + half * 0.9)]
            if line % 2:
                ends.reverse()
            waypoints += [[ends[0], y], [ends[1], y]]
        photo = rng.random() < 0.6
        capture = {"photo": "distance" if photo else "off", "video": rng.random() < 0.3}
        if photo:
            capture["photoDistanceM"] = rng.choice((5, 12.5, 20))
        return {
            "altitude": rng.choice((40, 60, 80)),
            "params": {"area": area, "lineSpacingM": rng.choice((10, 25, 30.5)),
                       "angleDeg": rng.choice((0, 15, 90)), "capture": capture},
            "planStatus": "planned",
            "plannedWaypoints": waypoints,
            "planFingerprint": "@match",
        }

    def basis(self, survey: dict[str, Any], pitch: float) -> dict[str, Any]:
        rng = self.rng
        distance = survey["params"]["capture"].get("photoDistanceM", 10)
        return {
            "surveyId": f"survey-{self.next_id()}",
            "targetGsdMPerPx": rng.choice((0.01, 0.025)),
            "frontOverlap": 0.8,
            "sideOverlap": 0.7,
            "gimbalPitchDeg": pitch,
            "triggerDistanceM": distance,
            "lineFirst": 1,
            "lineLast": 4,
            "lineTotal": 4,
            "georeferencing": rng.choice(("gcp", "rtk_no_gcp")),
            "camera": None if rng.random() < 0.3 else {
                "label": "Fixture Cam", "sensorWidthMm": 13.2, "sensorHeightMm": 8.8, "focalLengthMm": 8.8,
                "imageWidthPx": 5472, "imageHeightPx": 3648,
            },
        }

    def middle(self, count: int) -> list[dict[str, Any]]:
        rng = self.rng
        kinds = ("waypoint",) * 6 + ("loiter_time", "loiter_turns", "loiter_to_alt") + SETTINGS
        if self.common_only:
            kinds = ("waypoint",) * 6 + ("loiter_time", "change_speed")
        return [self.command(rng.choice(kinds)) for _ in range(count)]

    def valid_plan(self, lanes: int) -> dict[str, Any]:
        rng = self.rng
        settings = ("change_speed",) if self.common_only else ("change_speed", "gimbal")
        head = [self.command(k) for k in rng.sample(settings, rng.randint(0, 1))]
        head.append(self.command("takeoff"))
        head += self.middle(rng.randint(0, 2))
        lane_list = [{"id": LANE_IDS[i], "name": f"{chr(65 + i)} lane", "color": "#38BDF8",
                      "commands": self.middle(rng.randint(1, 4))} for i in range(lanes)]
        tail = self.middle(rng.randint(0, 1)) + [self.command(rng.choice(ENDS))]
        if lanes == 0:
            head += self.middle(rng.randint(1, 4))
        return {"commonStart": head, "lanes": lane_list, "commonEnd": tail}


def slots(plan: dict[str, Any]) -> list[list[dict[str, Any]]]:
    return [plan["commonStart"], *[lane["commands"] for lane in plan["lanes"]], plan["commonEnd"]]


def add_survey(gen: Gen, plan: dict[str, Any], *, with_basis: bool) -> dict[str, Any]:
    rng = gen.rng
    target = rng.choice([plan["commonStart"], *[lane["commands"] for lane in plan["lanes"]]])
    at = len(target)
    survey = gen.command("survey_preview")
    pitch = rng.choice((-90, -80))
    if with_basis:
        survey["surveyIntent"] = gen.basis(survey, pitch)
        target.insert(at, gen.command("gimbal", gimbalPitchDeg=pitch))
        at += 1
    target.insert(at, survey)
    return survey


def add_jumps(gen: Gen, plan: dict[str, Any]) -> None:
    """Jumps whose number names the same command in every lane's flight order: a head jump or a tail
    jump points into the head, a lane jump into the head or its own lane. Some point past the end."""
    rng = gen.rng
    head_span = len(plan["commonStart"])
    for commands in [plan["commonStart"], *[lane["commands"] for lane in plan["lanes"]], plan["commonEnd"]]:
        if rng.random() < 0.5:
            continue
        own = commands is not plan["commonStart"] and commands is not plan["commonEnd"]
        top = head_span + (len(commands) if own else 0)
        at = rng.randint(0, len(commands))
        if commands is plan["commonEnd"]:
            at = 0
        number = rng.choice((rng.randint(1, max(top, 1)), rng.randint(1, max(top, 1)), 999))
        commands.insert(at, gen.command("do_jump", jumpTargetNumber=number))


def mutate(gen: Gen, plan: dict[str, Any]) -> str:
    """Break one rule the old screen checked. Returns the mutation's name."""
    rng = gen.rng
    kind = rng.choice((
        "drop_takeoff", "takeoff_late", "drop_end", "after_end", "range", "no_position", "land_first",
        "survey_pending", "photo_distance", "jump_self", "negative_altitude", "takeoff_zero",
    ))
    head, tail = plan["commonStart"], plan["commonEnd"]
    takeoff = next((c for c in head if c["kind"] == "takeoff"), None)
    if kind == "drop_takeoff" and takeoff is not None:
        head.remove(takeoff)
    elif kind == "takeoff_late" and takeoff is not None:
        head.remove(takeoff)
        tail.insert(0, takeoff)
    elif kind == "drop_end":
        tail.pop()
    elif kind == "after_end":
        tail.append(gen.command(rng.choice(("waypoint", "delay", "rtl"))))
    elif kind == "range":
        field, value = rng.choice((("altitude", 600), ("altitude", 0.5), ("speed", 80), ("delaySec", 0.5),
                                   ("gimbalPitchDeg", 60), ("yawAngleDeg", 359.95), ("holdSec", 5000),
                                   ("turns", 0.05), ("loiterRadius", 2000), ("jumpRepeat", 1000)))
        # Not a survey: the old screen never range-checked a survey's altitude.
        candidates = [c for s in slots(plan) for c in s if c["kind"] != "survey_preview" and (field in c or (
            field, c["kind"]) in {("holdSec", "waypoint"), ("loiterRadius", "loiter_turns"), ("jumpRepeat", "do_jump")})]
        if candidates:
            rng.choice(candidates)[field] = value
        else:
            tail.insert(0, gen.command("delay", delaySec=0.5))
    elif kind == "no_position":
        candidates = [c for s in slots(plan) for c in s if "position" in c and c["kind"] != "survey_preview"]
        if candidates:
            del rng.choice(candidates)["position"]
    elif kind == "land_first":
        head.insert(0, gen.command("land"))
    elif kind == "survey_pending":
        survey = add_survey(gen, plan, with_basis=False)
        survey["planStatus"] = rng.choice(("pending", "failed"))
        if survey["planStatus"] == "failed":
            del survey["plannedWaypoints"]
    elif kind == "photo_distance":
        survey = add_survey(gen, plan, with_basis=False)
        survey["params"]["capture"] = {"photo": "distance", "photoDistanceM": 0, "video": False}
    elif kind == "jump_self":
        jump = gen.command("do_jump")
        head.append(jump)
        jump["jumpTargetNumber"] = len(head)
    elif kind == "negative_altitude":
        candidates = [c for s in slots(plan) for c in s if c["kind"] in POSITIONED]
        if candidates:
            rng.choice(candidates)["altitude"] = -5
    elif kind == "takeoff_zero" and takeoff is not None:
        takeoff["altitude"] = 0
    return kind


# The new plan. Defaults are the old screen's and expansion's fallbacks (plan_upload.ts expandCommand,
# mission_command_catalog.ts), written out because a Simi plan carries every value.

def point(position: list[float]) -> dict[str, float]:
    return {"lat_deg": position[1], "lon_deg": position[0]}


def alt(m: float) -> dict[str, Any]:
    return {"m": m, "frame": "relative"}


def to_new_item(command: dict[str, Any], jump_targets: dict[str, str | None]) -> dict[str, Any]:
    kind = command["kind"]
    at = point(command["position"]) if "position" in command else None
    if kind == "takeoff":
        return {"kind": "takeoff", "alt": alt(command["altitude"])}
    if kind == "waypoint":
        return {"kind": "waypoint", "at": at, "alt": alt(command["altitude"]),
                "hold_s": command.get("holdSec", 0), "accept_radius_m": command.get("acceptRadiusM", 0)}
    if kind == "loiter_time":
        return {"kind": "loiter_time", "at": at, "alt": alt(command["altitude"]), "time_s": command["loiterTime"]}
    if kind == "loiter_turns":
        return {"kind": "loiter_turns", "at": at, "alt": alt(command["altitude"]), "turns": command["turns"],
                "radius_m": command.get("loiterRadius", 50)}
    if kind == "loiter_unlimited":
        return {"kind": "loiter_unlimited", "at": at, "alt": alt(command["altitude"])}
    if kind == "loiter_to_alt":
        return {"kind": "loiter_to_alt", "at": at, "alt": alt(command["altitude"]),
                "heading_required": command.get("headingRequired") is not False}
    if kind in ("land", "rtl", "clear_roi"):
        return {"kind": kind}
    if kind == "delay":
        return {"kind": "delay", "delay_s": command["delaySec"]}
    if kind == "change_speed":
        return {"kind": "change_speed", "speed_type": command.get("speedType", "groundspeed"),
                "speed_mps": command["speed"]}
    if kind == "condition_yaw":
        direction = {-1: "counter_clockwise", 0: "shortest", 1: "clockwise"}[command.get("yawDirection", 0)]
        return {"kind": "condition_yaw", "angle_deg": command["yawAngleDeg"],
                "rate_deg_s": command.get("yawRateDegS", 0), "direction": direction,
                "relative": command.get("yawRelative") is True}
    if kind == "set_roi":
        return {"kind": "set_roi", "at": at, "alt": alt(command.get("altitude", 0))}
    if kind == "do_jump":
        target = jump_targets[command["id"]]
        return {"kind": "jump", "target": target if target is not None else f"missing-{command['jumpTargetNumber']}",
                "repeat": command.get("jumpRepeat", 1)}
    if kind == "gimbal":
        return {"kind": "gimbal", "pitch_deg": command["gimbalPitchDeg"], "yaw_deg": command.get("gimbalYawDeg", 0)}
    if kind == "survey_preview":
        return {"kind": "intent", "intent": to_new_survey(command)}
    raise ValueError(kind)


def to_new_survey(command: dict[str, Any]) -> dict[str, Any]:
    params = command["params"]
    geometry = {"area": [point(p) for p in params["area"]], "alt": alt(command["altitude"]),
                "line_spacing_m": params["lineSpacingM"], "angle_deg": params["angleDeg"]}
    capture = params.get("capture", {"photo": "off", "video": False})
    photo = ({"kind": "distance", "m": capture.get("photoDistanceM", 0)} if capture["photo"] == "distance"
             else {"kind": "off"})
    path = None
    if command["planStatus"] == "planned":
        path = {"planned_for": geometry, "waypoints": [point(p) for p in command["plannedWaypoints"]]}
    intent = command.get("surveyIntent")
    basis = None
    if intent is not None:
        camera = intent["camera"]
        basis = {
            "survey_id": intent["surveyId"], "target_gsd_m_per_px": intent["targetGsdMPerPx"],
            "front_overlap": intent["frontOverlap"], "side_overlap": intent["sideOverlap"],
            "gimbal_pitch_deg": intent["gimbalPitchDeg"], "trigger_distance_m": intent["triggerDistanceM"],
            "line_first": intent["lineFirst"], "line_last": intent["lineLast"], "line_total": intent["lineTotal"],
            "georeferencing": intent["georeferencing"],
            "camera": None if camera is None else {
                "label": camera["label"], "sensor_width_mm": camera["sensorWidthMm"],
                "sensor_height_mm": camera["sensorHeightMm"], "focal_length_mm": camera["focalLengthMm"],
                "image_width_px": camera["imageWidthPx"], "image_height_px": camera["imageHeightPx"],
            },
        }
    return {"kind": "survey", "geometry": geometry, "capture": {"photo": photo, "video": capture.get("video", False)},
            "path": path, "basis": basis}


def to_new_plan(plan: dict[str, Any], jump_targets: dict[str, str | None], fences: list[str]) -> dict[str, Any]:
    def steps(commands: list[dict[str, Any]]) -> list[dict[str, Any]]:
        return [{"id": c["id"], "item": to_new_item(c, jump_targets)} for c in commands]

    return {
        "version": 1, "name": "fixture",
        "head": steps(plan["commonStart"]),
        "lanes": [{"id": lane["id"], "name": lane["name"], "steps": steps(lane["commands"])} for lane in plan["lanes"]],
        "tail": steps(plan["commonEnd"]),
        "fences": fences, "safety": {},
    }


def merged_jump_targets(per_lane: dict[str, dict[str, str | None]]) -> dict[str, str | None]:
    merged: dict[str, str | None] = {}
    for targets in per_lane.values():
        for command_id, target in targets.items():
            if command_id in merged and merged[command_id] != target:
                raise SystemExit(f"jump {command_id} points at different commands in different lanes")
            merged[command_id] = target
    return merged


# Old backend.

ERROR_PATTERNS = (
    (re.compile(r"^(\d+)번 단계\(\w+\): 명령 (\d+)을\(를\) 이 기체가 지원하지 않습니다"), "firmware_unsupported"),
    (re.compile(r"^(\d+)번 단계\(\w+\)가 마지막 단계"), "after_end"),
    (re.compile(r"^(\d+)번 단계\(do_jump\): 이동할 단계 \d+번이 범위"), "jump_out_of_range"),
    (re.compile(r"^(\d+)번 단계\(do_jump\): 자기 자신으로"), "jump_self"),
    (re.compile(r"^(\d+)번 단계\(do_jump\): 이동할 단계 \d+번이 마지막 단계"), "jump_after_end"),
    (re.compile(r"^(\d+)번 단계\(do_jump\): 되돌아가기 때문에"), "jump_after_end"),
    (re.compile(r"^(\d+)번 단계\(land\): 위치가 없는데"), "land_needs_nav"),
    (re.compile(r"^임무 단계 (\d+)개가 최대"), "too_many_items"),
)
FENCE_PATTERNS = (
    (re.compile(r"^step\[(\d+)\]: keep-out '(.+)' 내부 waypoint$"), "inside_keep_out"),
    (re.compile(r"^step\[(\d+)\]: keep-in '(.+)' 밖 waypoint$"), "outside_keep_in"),
    (re.compile(r"^step\[(\d+)\]: 두 waypoint 사이 직선이 keep-out '(.+)'을 가로지름$"), "path_crosses_keep_out"),
    (re.compile(r"^step\[(\d+)\]: 두 waypoint 사이 직선이 keep-in '(.+)'을 벗어남$"), "path_leaves_keep_in"),
)


def parse_errors(errors: list[str]) -> list[dict[str, Any]]:
    parsed = []
    for error in errors:
        for pattern, code in ERROR_PATTERNS:
            match = pattern.match(error)
            if match:
                entry: dict[str, Any] = {"code": code}
                if code != "too_many_items":
                    entry["step"] = int(match.group(1))
                if code == "firmware_unsupported":
                    entry["command"] = int(match.group(2))
                parsed.append(entry)
                break
        else:
            raise SystemExit(f"unrecognized old validation error: {error}")
    return parsed


def parse_fence_errors(errors: list[str]) -> list[dict[str, Any]]:
    parsed = []
    for error in errors:
        for pattern, code in FENCE_PATTERNS:
            match = pattern.match(error)
            if match:
                parsed.append({"code": code, "step": int(match.group(1)), "fence": match.group(2)})
                break
        else:
            raise SystemExit(f"unrecognized old fence error: {error}")
    return parsed


def wire_json(item: Any) -> dict[str, Any]:
    import struct

    def f32(value: float) -> float | None:
        if math.isnan(value):
            return None
        return struct.unpack("<f", struct.pack("<f", value))[0]

    return {
        "frame": item.frame, "command": item.command, "current": item.current, "autocontinue": item.autocontinue,
        "params": [f32(p) for p in item.params],
        "x": round(item.lat * 1e7), "y": round(item.lon * 1e7), "z": f32(item.alt_m),
    }


def serialize(old: dict[str, Any], mission: dict[str, Any], firmware: str) -> dict[str, Any]:
    from pydantic import ValidationError

    try:
        ordered = old["OrderedMission"].model_validate(mission)
    except ValidationError:
        return {"error": "request_invalid"}
    profile = next(p for p in old["known_profiles"]() if p.firmware == firmware)
    capability = profile.to_capability().model_copy(update={"max_waypoints": None})
    errors = old["validate_ordered_mission"](ordered, capability)
    if errors:
        return {"issues": parse_errors(errors)}
    try:
        return {"items": [wire_json(it) for it in old["steps_to_mission_items"](list(ordered.steps), capability)]}
    except old["SerializationError"]:
        return {"error": "unsupported_command"}


def fence_issues(old: dict[str, Any], mission: dict[str, Any], fences: list[dict[str, Any]]) -> list[dict[str, Any]] | None:
    from pydantic import ValidationError

    try:
        ordered = old["OrderedMission"].model_validate(mission)
    except ValidationError:
        return None
    models = [old["Fence"](name=f["name"], kind=old["FenceKind"](f["kind"]),
                           vertices=[(v["lat"], v["lon"]) for v in f["vertices"]]) for f in fences]
    return parse_fence_errors(old["check_fence_safety"](ordered, models))


def fences_for(gen: Gen, plan: dict[str, Any]) -> list[dict[str, Any]]:
    """A keep-in around the work area, and keep-out squares, some of them on the path."""
    rng = gen.rng
    fences: list[dict[str, Any]] = []

    def square(name: str, kind: str, lon: float, lat: float, half: float) -> dict[str, Any]:
        corners = ((-1, -1), (1, -1), (1, 1), (-1, 1))
        return {"name": name, "kind": kind, "vertices": [
            {"lat": _round_deg(lat + dy * half), "lon": _round_deg(lon + dx * half)} for dx, dy in corners]}

    if rng.random() < 0.7:
        fences.append(square("work-area", "keep_in", BASE[1], BASE[0], rng.choice((0.004, 0.0065, 0.01))))
    positions = [c["position"] for s in slots(plan) for c in s if "position" in c]
    for n in range(rng.randint(0, 2)):
        lon, lat = rng.choice(positions) if positions and rng.random() < 0.5 else gen.position()
        fences.append(square(f"no-fly-{n}", "keep_out", lon + rng.uniform(-0.0004, 0.0004),
                             lat + rng.uniform(-0.0004, 0.0004), rng.choice((0.0003, 0.0008))))
    return fences


def build_cases(gen: Gen) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    rng = gen.rng
    expand_plans: list[tuple[dict[str, Any], str | None, dict[str, Any], str]] = []
    for index in range(160):
        gen.common_only = index % 2 == 0
        plan = gen.valid_plan(rng.choice((0, 0, 1, 2, 3)))
        category = "valid"
        if rng.random() < 0.35:
            add_survey(gen, plan, with_basis=rng.random() < 0.7)
            category = "survey"
        if index % 4 == 3:
            category = f"broken:{mutate(gen, plan)}"
        if rng.random() < 0.25:
            add_jumps(gen, plan)
            category = "jump" if category == "valid" or category == "survey" else category
        vehicle = {"lat": _round_deg(BASE[0] + rng.uniform(-0.002, 0.002)),
                   "lon": _round_deg(BASE[1] + rng.uniform(-0.002, 0.002))}
        for lane in [lane["id"] for lane in plan["lanes"]] or [None]:
            expand_plans.append((plan, lane, vehicle, category))
    validate_plans: list[tuple[dict[str, Any], dict[str, Any], list[dict[str, Any]], str]] = []
    gen.common_only = False
    for index in range(200):
        plan = gen.valid_plan(rng.choice((0, 1, 2)))
        if rng.random() < 0.3:
            add_survey(gen, plan, with_basis=False)
        category = "valid"
        for _ in range(rng.choice((0, 1, 1, 2))):
            category = f"broken:{mutate(gen, plan)}"
        if rng.random() < 0.3:
            add_jumps(gen, plan)
        vehicle = {"lat": _round_deg(BASE[0] + rng.uniform(-0.002, 0.002)),
                   "lon": _round_deg(BASE[1] + rng.uniform(-0.002, 0.002))}
        validate_plans.append((plan, vehicle, fences_for(gen, plan), category))
    many = {"commonStart": [gen.command("takeoff")] + [gen.command("waypoint") for _ in range(752)],
            "lanes": [], "commonEnd": [gen.command("rtl")]}
    validate_plans.append((many, {"lat": BASE[0], "lon": BASE[1]}, [], "broken:too_many_items"))
    return expand_plans, validate_plans


def run_old_frontend(old_root: Path, payload: dict[str, Any]) -> dict[str, Any]:
    node = shutil.which("node")
    if node is None:
        raise SystemExit("node is not on PATH; the old plan screen code needs Node 22.13 or later")
    result = subprocess.run([node, str(DUMP_DIR / "old_frontend.mjs"), str(old_root)], input=json.dumps(payload),
                            capture_output=True, text=True, encoding="utf-8", check=False)
    if result.returncode != 0:
        raise SystemExit(f"old_frontend.mjs failed:\n{result.stderr}")
    return json.loads(result.stdout)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "mission")
    args = parser.parse_args(argv)
    commit = use_old_backend()
    old_root = Path(os.environ.get("OLD_GCS", DEFAULT_OLD_GCS))

    from backend.comms.mission_protocol.vehicle_mission_profile import known_profiles
    from backend.missions.mission_application.mission_service import check_fence_safety
    from backend.missions.mission_definition.ordered_mission_schema import OrderedMission
    from backend.missions.mission_definition.ordered_mission_validation import validate_ordered_mission
    from backend.missions.mission_serialization.mavlink_mission_item_serializer import steps_to_mission_items
    from backend.missions.mission_serialization.serialization_errors import SerializationError
    from backend.spatial.geofence import Fence, FenceKind

    old = {"OrderedMission": OrderedMission, "known_profiles": known_profiles,
           "validate_ordered_mission": validate_ordered_mission, "steps_to_mission_items": steps_to_mission_items,
           "SerializationError": SerializationError, "check_fence_safety": check_fence_safety,
           "Fence": Fence, "FenceKind": FenceKind}

    gen = Gen(random.Random(SEED))
    expand_plans, validate_plans = build_cases(gen)
    answers = run_old_frontend(old_root, {
        "expand": [{"plan": plan, "laneId": lane, "vehicle": vehicle} for plan, lane, vehicle, _ in expand_plans],
        "validate": [{"plan": plan, "vehicle": vehicle} for plan, vehicle, _, _ in validate_plans],
    })
    jumps = run_old_frontend(old_root, {"expand": [], "validate": [{"plan": plan, "vehicle": vehicle}
                                                                   for plan, _, vehicle, _ in expand_plans]})

    expand_cases = []
    for (plan, lane, vehicle, category), answer, jump in zip(expand_plans, answers["expand"], jumps["validate"], strict=True):
        case: dict[str, Any] = {
            "category": category, "lane": lane, "launch": {"lat_deg": vehicle["lat"], "lon_deg": vehicle["lon"]},
            "plan": to_new_plan(plan, merged_jump_targets(jump["jumpTargets"]), []),
            "old_plan": plan, "block": answer["block"],
        }
        if "rejected" in answer:
            case["rejected"] = answer["rejected"]
        else:
            mission = answer["mission"]
            case["steps"] = mission["steps"]
            case["origins"] = answer["origins"]
            case["survey"] = mission["survey"]
            case["wire"] = {firmware: serialize(old, mission, firmware) for firmware in FIRMWARES}
        expand_cases.append(case)

    validate_cases = []
    for (plan, vehicle, fences, category), answer in zip(validate_plans, answers["validate"], strict=True):
        lanes = {}
        for lane_id, expanded in answer["lanes"].items():
            if "rejected" in expanded:
                lanes[lane_id] = {"rejected": expanded["rejected"]}
            else:
                lanes[lane_id] = {"origins": expanded["origins"],
                                  "step_kinds": [step["kind"] for step in expanded["mission"]["steps"]],
                                  "fence_issues": fence_issues(old, expanded["mission"], fences)}
        validate_cases.append({
            "category": category, "launch": {"lat_deg": vehicle["lat"], "lon_deg": vehicle["lon"]},
            "plan": to_new_plan(plan, merged_jump_targets(answer["jumpTargets"]), [f["name"] for f in fences]),
            "old_plan": plan, "fences": fences, "issues": answer["issues"], "lanes": lanes,
        })

    node_version = subprocess.run([shutil.which("node") or "node", "--version"], capture_output=True, text=True,
                                  check=True).stdout.strip()
    generated_by = {"script": "parity/fixtures/dump/mission_plan.py", "seed": SEED, "node": node_version}
    write_fixture(args.out / "plan_expand.json", {
        "source": ["frontend/src/plan/plan_upload.ts buildOrderedMission", "frontend/src/plan/plan_upload.ts uploadBlockReason",
                   source_of(validate_ordered_mission), source_of(steps_to_mission_items)],
        "commit": commit, "tolerance": "exact", "generated_by": generated_by,
    }, expand_cases)
    write_fixture(args.out / "plan_validate.json", {
        "source": ["frontend/src/plan/mission_command_validation.ts planCommandIssues",
                   "frontend/src/plan/plan_segments.ts commandIndexOfNumber", source_of(check_fence_safety)],
        "commit": commit, "tolerance": "exact", "generated_by": generated_by,
    }, validate_cases)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
