"""Dump MAVLink vocabulary fixtures from the old backend: mode decoding, set_mode mapping, command encoding, param wire values.

Usage: python parity/fixtures/dump/mavlink.py [--out DIR]
"""

from __future__ import annotations

import argparse
import math
import struct
import sys
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture

ARDUPILOT = 3
PX4 = 12
QUADROTOR = 2
CUSTOM_MODE_ENABLED = 1

# Every MAV_TYPE that pymavlink 2.4.50 gives an ArduPilot mode map and that Simi sorts into a vehicle class.
ARDUPILOT_TYPES = (2, 3, 4, 13, 14, 15, 29, 35, 1, 19, 20, 21)
PX4_TYPES = (2, 1, 21)
ARDUPILOT_CUSTOM_MODES = range(0, 33)
PX4_MAIN_SUB = range(0, 10)
# Low 16 bits carry nothing in PX4's layout. These check that the decoder ignores them.
PX4_LOW_BITS = 0x1234

EXTRA_MODE_NAMES = ("WARP", "guided", "")

HOME_AMSL_M = 38.25
HERE = {"lat": 37.5665123, "lon": 126.9780456}


def _f32_bits(value: float) -> int:
    return struct.unpack("<I", struct.pack("<f", value))[0]


def _f32(value: float) -> float:
    return struct.unpack("<f", struct.pack("<f", value))[0]


def _float_or_none(value: float) -> float | None:
    """JSON has no NaN. A null param is a NaN on the wire."""
    return None if math.isnan(value) else float(value)


def mode_cases(decode: Any, mode_category: Any, encode: Any, VehicleCommand: Any, VehicleState: Any, mode_names: set[str]) -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []

    class Heartbeat:
        def __init__(self, autopilot: int, mav_type: int, base_mode: int, custom_mode: int) -> None:
            self.autopilot, self.type, self.base_mode, self.custom_mode = autopilot, mav_type, base_mode, custom_mode

        def get_type(self) -> str:
            return "HEARTBEAT"

    def heartbeat(autopilot: int, mav_type: int, base_mode: int, custom_mode: int) -> None:
        mode = decode(1, Heartbeat(autopilot, mav_type, base_mode, custom_mode), t_mono=0.0).mode
        cases.append(
            {
                "kind": "heartbeat",
                "autopilot": autopilot,
                "type": mav_type,
                "base_mode": base_mode,
                "custom_mode": custom_mode,
                "mode": mode,
                "category": str(mode_category(mode)),
            }
        )

    for mav_type in ARDUPILOT_TYPES:
        for base_mode in (CUSTOM_MODE_ENABLED, 0):
            for custom_mode in ARDUPILOT_CUSTOM_MODES:
                heartbeat(ARDUPILOT, mav_type, base_mode, custom_mode)
    for mav_type in PX4_TYPES:
        for base_mode in (CUSTOM_MODE_ENABLED, 0):
            for main in PX4_MAIN_SUB:
                for sub in PX4_MAIN_SUB:
                    heartbeat(PX4, mav_type, base_mode, (main << 16) | (sub << 24))
            heartbeat(PX4, mav_type, base_mode, (4 << 16) | (4 << 24) | PX4_LOW_BITS)

    for autopilot in (ARDUPILOT, PX4):
        state = VehicleState(vehicle_id=1, last_update_mono=0.0, autopilot=autopilot, vehicle_type=QUADROTOR)
        for name in sorted(mode_names | set(EXTRA_MODE_NAMES)):
            result = encode(VehicleCommand(vehicle_id=1, verb="set_mode", params={"mode": name}), state)
            cases.append({"kind": "set_mode", "autopilot": autopilot, "type": QUADROTOR, "requested": name, "result": _result(result)})
    return cases


def _result(result: Any) -> dict[str, Any]:
    if not result.is_ok():
        return {"error": result.error.code}
    value = result.value
    if isinstance(value, tuple):
        command, params = value
        return {"long": {"command": int(command), "params": [_float_or_none(p) for p in params]}}
    return {
        "int": {
            "command": int(value.command_id),
            "frame": int(value.frame),
            "params": [_float_or_none(p) for p in value.params],
            "x": int(value.x),
            "y": int(value.y),
            "z": _float_or_none(value.z),
        }
    }


def command_cases(encode: Any, encode_point: Any, PointingAltitude: Any, VehicleCommand: Any, VehicleState: Any) -> list[dict[str, Any]]:
    commands: list[tuple[str, dict[str, Any]]] = [
        ("arm", {}),
        ("disarm", {}),
        ("takeoff", {"alt_m": 10.0}),
        ("takeoff", {"alt_m": 2.5}),
        ("land", {}),
        ("rtl", {}),
        ("change_speed", {"speed_m_s": 5.5}),
        ("pause", {}),
        ("continue", {}),
        ("mission_start", {}),
        ("mission_start", {"first_item": 3}),
        ("set_current", {"seq": 4}),
        ("goto", {"lat": 37.4012345, "lon": 127.1098765, "alt_m": 30.0}),
        ("goto", {"lat": -33.8688197, "lon": 151.2092955, "alt_m": 12.5}),
        ("land_here", {"lat": 37.4012345, "lon": 127.1098765, "alt_m": 15.0}),
        ("change_altitude", {"alt_m": 42.0}),
        ("set_yaw", {"heading_deg": 90.0}),
        ("set_yaw", {"heading_deg": 0.0}),
        ("set_yaw", {"heading_deg": -45.0, "relative": True}),
        ("set_yaw", {"heading_deg": 30.0, "relative": True}),
        ("hold_yaw", {}),
        ("capture", {}),
        ("gimbal", {"pitch_deg": -30.0, "yaw_deg": 15.0}),
        ("gimbal", {"pitch_deg": 0.0, "yaw_deg": -180.0}),
        ("motor_test", {"motor": 2, "throttle_pct": 10.0, "timeout_s": 2.0}),
        ("motor_test", {"motor": 4, "throttle_pct": 30.0, "timeout_s": 3.0}),
        ("motor_stop", {"motor": 3}),
    ]
    cases: list[dict[str, Any]] = []
    for autopilot in (ARDUPILOT, PX4):
        for home in (HOME_AMSL_M, None):
            state = VehicleState(
                vehicle_id=1,
                last_update_mono=0.0,
                autopilot=autopilot,
                vehicle_type=QUADROTOR,
                lat=HERE["lat"],
                lon=HERE["lon"],
                heading_deg=123.4,
                home_alt_amsl_m=home,
            )
            for verb, params in commands:
                result = encode(VehicleCommand(vehicle_id=1, verb=verb, params=params), state)
                cases.append(
                    {
                        "kind": "command",
                        "autopilot": autopilot,
                        "home_alt_amsl_m": home,
                        "here": HERE,
                        "heading_deg": 123.4,
                        "verb": verb,
                        "params": params,
                        "result": _result(result),
                    }
                )
    for alt, sigma in ((None, None), (25.0, None), (25.0, 3.5)):
        wire = encode_point(37.4012345, 127.1098765, PointingAltitude(alt, sigma, "explicit"))
        cases.append(
            {
                "kind": "point_gimbal_at",
                "params": {"lat": 37.4012345, "lon": 127.1098765, "alt_m": alt, "alt_sigma_m": sigma},
                "result": {
                    "int": {
                        "command": int(wire.command_id),
                        "frame": int(wire.frame),
                        "params": [_float_or_none(p) for p in wire.params],
                        "x": int(wire.x),
                        "y": int(wire.y),
                        "z": _float_or_none(wire.z),
                    }
                },
            }
        )
    return cases


INT_TYPES = {1: (0, 2**8 - 1), 2: (-(2**7), 2**7 - 1), 3: (0, 2**16 - 1), 4: (-(2**15), 2**15 - 1), 5: (0, 2**32 - 1), 6: (-(2**31), 2**31 - 1)}
REAL32 = 9
REAL_VALUES = (0.0, 3.5, -1.25, 0.1, 1e-3, 123456.789, 3.4e38)
# Python's round() is round-half-to-even, so the .5 cases pin that down.
CAST_WIRE_VALUES = (0.0, 1.0, -1.0, 2.5, 3.5, -2.5, 0.49, 1000.0, 7.6, -7.6, 255.0, 65535.0)


def _encode_case(encode: Any, decode: Any, convention: Any, param_type: int, value: float) -> dict[str, Any]:
    wire = encode(value, param_type, convention)
    case: dict[str, Any] = {"kind": "encode", "convention": str(convention), "type": param_type, "value": value}
    case["wire_bits"] = None if wire is None else _f32_bits(wire)
    if wire is not None:
        # Decode what the wire carries. The old encoder returns a float64 that is only rounded to float32 when sent.
        case["decoded"] = decode(_f32(wire), param_type, convention)
    return case


def param_cases(encode: Any, decode: Any, Convention: Any) -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []
    for convention in (Convention.CAST, Convention.BYTEWISE):
        for param_type, (low, high) in INT_TYPES.items():
            integers = sorted({low, high, low - 1, high + 1, 0, 1, -1, 7, 100, 1000} | ({-100} if low < 0 else set()))
            for value in [*integers, 1.5, -0.25, 7.0]:
                cases.append(_encode_case(encode, decode, convention, param_type, value))
        for value in REAL_VALUES:
            cases.append(_encode_case(encode, decode, convention, REAL32, value))
    for param_type in INT_TYPES:
        for wire in CAST_WIRE_VALUES:
            cases.append({"kind": "decode", "convention": str(Convention.CAST), "type": param_type, "wire_bits": _f32_bits(wire), "decoded": decode(wire, param_type, Convention.CAST)})
        for bits in (0x00000000, 0x000003E8, 0x000000FF, 0xFFFFFFFF, 0x80000000, 0x7FFFFFFF, 0x0000FF9C, 0x00010002):
            if math.isnan(struct.unpack("<f", struct.pack("<I", bits))[0]):
                continue
            wire = struct.unpack("<f", struct.pack("<I", bits))[0]
            cases.append({"kind": "decode", "convention": str(Convention.BYTEWISE), "type": param_type, "wire_bits": bits, "decoded": decode(wire, param_type, Convention.BYTEWISE)})
    return cases


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "mavlink")
    args = parser.parse_args()

    commit = use_old_backend()
    from pymavlink import mavutil

    from backend.commands.dispatch import VehicleCommand, _encode, _encode_point_gimbal_at
    from backend.commands.gimbal_geo_pointing import PointingAltitude
    from backend.contracts.mavlink_flight_modes import PX4_MODES, _SET_MODE_ALIASES, mode_category
    from backend.contracts.mavlink_parameter_codec import ParameterConvention, decode_parameter_value, encode_parameter_value
    from backend.telemetry import VehicleState, decode

    mode_names = set(PX4_MODES) | set(mavutil.mode_mapping_acm.values()) | set(mavutil.mode_mapping_apm.values())
    mode_names |= {alias for aliases in _SET_MODE_ALIASES.values() for alias in aliases}
    generated_by = {"script": "parity/fixtures/dump/mavlink.py", "seed": None, "packages": package_versions("pymavlink")}

    write_fixture(
        args.out / "modes.json",
        {
            "source": [source_of(decode), source_of(mode_category), source_of(_encode)],
            "commit": commit,
            "tolerance": {"mode": "exact", "category": "exact", "params": "f32"},
            "generated_by": generated_by,
        },
        mode_cases(decode, mode_category, _encode, VehicleCommand, VehicleState, mode_names),
    )
    write_fixture(
        args.out / "commands.json",
        {
            "source": [source_of(_encode), source_of(_encode_point_gimbal_at)],
            "commit": commit,
            "tolerance": {"command": "exact", "frame": "exact", "x": "exact", "y": "exact", "params": "f32", "z": "f32"},
            "generated_by": generated_by,
        },
        command_cases(_encode, _encode_point_gimbal_at, PointingAltitude, VehicleCommand, VehicleState),
    )
    write_fixture(
        args.out / "params.json",
        {
            "source": [source_of(encode_parameter_value), source_of(decode_parameter_value)],
            "commit": commit,
            "tolerance": {"wire_bits": "exact", "decoded": "exact"},
            "generated_by": generated_by,
        },
        param_cases(encode_parameter_value, decode_parameter_value, ParameterConvention),
    )


if __name__ == "__main__":
    sys.exit(main())
