"""Dump mission and fence codec fixtures from the old backend: ArduPilot and PX4 wire codecs, fence polygon items.

Usage: python parity/fixtures/dump/mission.py [--out DIR]
"""

from __future__ import annotations

import argparse
import random
import struct
from dataclasses import replace
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture

SEED = 4417

WAYPOINT, LOITER_UNLIM, LOITER_TURNS, LOITER_TIME, RTL, LAND, TAKEOFF = 16, 17, 18, 19, 20, 21, 22
LOITER_TO_ALT, DELAY, CONDITION_YAW, DO_JUMP, DO_CHANGE_SPEED, DO_SET_ROI = 31, 93, 115, 177, 178, 201
DO_MOUNT_CONTROL, DO_SET_CAM_TRIGG_DIST, VIDEO_START, VIDEO_STOP = 205, 206, 2500, 2501
FENCE_INCLUSION, FENCE_EXCLUSION = 5001, 5002
COMMANDS = (WAYPOINT, LOITER_UNLIM, LOITER_TURNS, LOITER_TIME, RTL, LAND, TAKEOFF, LOITER_TO_ALT, DELAY,
            CONDITION_YAW, DO_JUMP, DO_CHANGE_SPEED, DO_SET_ROI, DO_MOUNT_CONTROL, DO_SET_CAM_TRIGG_DIST,
            VIDEO_START, VIDEO_STOP)
FRAMES = (0, 2, 3, 5, 6)
HOME = (345_611_195, 1_272_059_363)


def _f32(value: float) -> float:
    return struct.unpack("<f", struct.pack("<f", value))[0]


def _param(rng: random.Random) -> float:
    return _f32(rng.choice((0.0, 1.0, -1.0, 2.0, 5.0, 15.0, 30.0, 90.0, 0.5, 2.5, 359.5, rng.uniform(-500, 500))))


def _to_json(it: Any) -> dict[str, Any]:
    return {
        "seq": it.seq,
        "frame": it.frame,
        "command": it.command,
        "current": it.current,
        "autocontinue": it.autocontinue,
        "params": [_f32(p) for p in it.params],
        "x": round(it.lat * 1e7),
        "y": round(it.lon * 1e7),
        "z": _f32(it.alt_m),
        "mission_type": it.mission_type,
    }


def _result(result: Any, Ok: Any) -> dict[str, Any]:
    if isinstance(result, Ok):
        return {"items": [_to_json(it) for it in result.value]}
    return {"error": result.error.code}


class Builder:
    def __init__(self, MissionItem: Any, rng: random.Random) -> None:
        self.MissionItem = MissionItem
        self.rng = rng

    def item(self, seq: int, command: int, frame: int | None = None, *, jump_to: float | None = None) -> Any:
        rng = self.rng
        params = (_param(rng), _param(rng), _param(rng), _param(rng))
        if jump_to is not None:
            params = (_f32(jump_to), _f32(float(rng.randint(-1, 5))), 0.0, 0.0)
        x = HOME[0] + rng.randint(-200_000, 200_000)
        y = HOME[1] + rng.randint(-200_000, 200_000)
        return self.MissionItem(
            seq=seq,
            lat=x / 1e7,
            lon=y / 1e7,
            alt_m=_f32(rng.choice((0.0, 10.0, 30.0, rng.uniform(-50, 300)))),
            command=command,
            frame=frame if frame is not None else rng.choice(FRAMES),
            params=params,
            current=rng.choice((0, 0, 0, 1)),
            autocontinue=rng.choice((1, 1, 1, 0)),
            mission_type=0,
        )

    def mission(self, length: int, *, jump_range: int | None = None) -> list[Any]:
        rng = self.rng
        items = []
        bound = length if jump_range is None else jump_range
        for seq in range(length):
            command = rng.choice(COMMANDS)
            if command == DO_JUMP:
                target = rng.randrange(max(bound, 1)) if jump_range is None else rng.randint(-2, bound + 2)
                if rng.random() < 0.1:
                    target += 0.5
                items.append(self.item(seq, DO_JUMP, 2, jump_to=float(target)))
            else:
                items.append(self.item(seq, command))
        return items


def mission_cases(old: dict[str, Any], rng: random.Random) -> list[dict[str, Any]]:
    MissionItem, Ok = old["MissionItem"], old["Ok"]
    ardupilot = old["ArduPilotMissionCodec"]()
    px4 = old["PX4MissionCodec"](verified=True)
    px4_unverified = old["PX4MissionCodec"](verified=False)
    build = Builder(MissionItem, rng)
    cases: list[dict[str, Any]] = []

    def case(firmware: str, verified: bool, fn: str, items: list[Any], result: Any) -> None:
        cases.append({"firmware": firmware, "verified": verified, "fn": fn,
                      "input": [_to_json(it) for it in items], "result": _result(result, Ok)})

    # ArduPilot encode: in-range jumps, then jumps that may leave the mission.
    case("ardupilot", True, "encode", [], ardupilot.encode([]))
    for _ in range(34):
        items = build.mission(rng.randint(1, 12))
        case("ardupilot", True, "encode", items, ardupilot.encode(items))
    for _ in range(15):
        length = rng.randint(1, 8)
        items = build.mission(length, jump_range=length)
        items[rng.randrange(length)] = build.item(0, DO_JUMP, 2, jump_to=float(rng.choice((-1, length, length + 3))))
        items = [replace(it, seq=i) for i, it in enumerate(items)]
        case("ardupilot", True, "encode", items, ardupilot.encode(items))

    # ArduPilot decode: what the vehicle sends back, intact and broken.
    case("ardupilot", True, "decode", [], ardupilot.decode([]))
    for _ in range(20):
        encoded = ardupilot.encode(build.mission(rng.randint(0, 10)))
        assert isinstance(encoded, Ok)
        wire = [replace(it, current=rng.choice((0, 1))) for it in encoded.value]
        if rng.random() < 0.3:
            wire[0] = replace(wire[0], frame=5)
        case("ardupilot", True, "decode", wire, ardupilot.decode(wire))
    breakers = ("gap", "duplicate", "swap", "start_at_one", "home_command", "home_frame", "jump_out")
    for index in range(29):
        kind = breakers[index % len(breakers)]
        encoded = ardupilot.encode(build.mission(rng.randint(2, 9)))
        assert isinstance(encoded, Ok)
        wire = list(encoded.value)
        if kind == "gap":
            del wire[rng.randrange(1, len(wire))]
            wire = [replace(it, seq=i if i < 2 else i + 1) for i, it in enumerate(wire)]
        elif kind == "duplicate":
            at = rng.randrange(1, len(wire))
            wire[at] = replace(wire[at], seq=wire[at - 1].seq)
        elif kind == "swap":
            wire[1], wire[-1] = wire[-1], wire[1]
        elif kind == "start_at_one":
            wire = [replace(it, seq=i + 1) for i, it in enumerate(wire)]
        elif kind == "home_command":
            wire[0] = replace(wire[0], command=rng.choice((TAKEOFF, LAND, DO_JUMP)))
        elif kind == "home_frame":
            wire[0] = replace(wire[0], frame=rng.choice((2, 3, 6)))
        else:
            at = rng.randrange(1, len(wire))
            wire[at] = build.item(at, DO_JUMP, 2, jump_to=float(rng.choice((0, len(wire), len(wire) + 4))))
        case("ardupilot", True, "decode", wire, ardupilot.decode(wire))

    # PX4 verified: frame and takeoff normalisation, current and seq rewritten.
    for _ in range(30):
        items = build.mission(rng.randint(0, 10))
        items = [replace(it, seq=rng.randint(0, 40)) for it in items] if rng.random() < 0.3 else items
        case("px4", True, "encode", items, px4.encode(items))
    for _ in range(30):
        wire = build.mission(rng.randint(0, 10))
        if rng.random() < 0.3:
            wire = [replace(it, seq=rng.randint(0, 40)) for it in wire]
        case("px4", True, "decode", wire, px4.decode(wire))
    for fn in ("encode", "decode"):
        for _ in range(5):
            items = build.mission(rng.randint(0, 6))
            case("px4", False, fn, items, getattr(px4_unverified, fn)(items))
    return cases


def fence_cases(old: dict[str, Any], rng: random.Random) -> list[dict[str, Any]]:
    to_items = old["fence_polygons_to_items"]
    cases: list[dict[str, Any]] = []

    def polygon(vertices: int) -> tuple[bool, list[tuple[float, float]]]:
        points = [((HOME[0] + rng.randint(-100_000, 100_000)) / 1e7, (HOME[1] + rng.randint(-100_000, 100_000)) / 1e7)
                  for _ in range(vertices)]
        return rng.random() < 0.6, points

    shapes = [[rng.randint(3, 8) for _ in range(rng.randint(1, 4))] for _ in range(24)]
    shapes += [[60], [30, 30], [20, 20, 21], [61], [3, 2], [1], [3, 0]]
    shapes.append([])
    for counts in shapes:
        polygons = [polygon(n) for n in counts]
        case: dict[str, Any] = {
            "polygons": [{"inclusion": inclusion, "vertices": [{"x": round(lat * 1e7), "y": round(lon * 1e7)}
                                                               for lat, lon in vertices]}
                         for inclusion, vertices in polygons],
        }
        try:
            case["result"] = {"items": [_to_json(it) for it in to_items(polygons)]}
        except ValueError:
            case["result"] = {"error": "fence_invalid_polygon"}
        cases.append(case)
    return cases


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "mavlink")
    args = parser.parse_args(argv)
    commit = use_old_backend()

    from backend.comms.comms_port import MissionItem
    from backend.comms.mission_protocol.mavlink_mission_codec import ArduPilotMissionCodec, PX4MissionCodec
    from backend.missions.mission_serialization.fence_mission_item_serializer import fence_polygons_to_items
    from backend.platform.result import Ok

    old = {"MissionItem": MissionItem, "Ok": Ok, "ArduPilotMissionCodec": ArduPilotMissionCodec,
           "PX4MissionCodec": PX4MissionCodec, "fence_polygons_to_items": fence_polygons_to_items}
    rng = random.Random(SEED)
    cases = mission_cases(old, rng) + [{"fn": "fence", **case} for case in fence_cases(old, rng)]
    header = {
        "source": [source_of(ArduPilotMissionCodec.encode), source_of(ArduPilotMissionCodec.decode),
                   source_of(PX4MissionCodec.encode), source_of(PX4MissionCodec.decode),
                   source_of(fence_polygons_to_items)],
        "commit": commit,
        "tolerance": "exact",
        "generated_by": {"script": "parity/fixtures/dump/mission.py", "seed": SEED},
    }
    write_fixture(args.out / "mission_codec.json", header, cases)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
