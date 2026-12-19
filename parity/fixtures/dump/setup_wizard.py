"""Dump the old backend's guided vehicle setup wizard preview and its baseline diffs.

Each case is one vehicle: firmware and version, its parameter list, the telemetry the wizard reads (battery
voltage, RC and GPS sensor state, GPS fix), whether the GCS runs it as a simulator, and the operator's answers.
Two old methods answer it over a stub parameter service and a stub vehicle state:
- `VehicleSetupWizardService.preview`: questions, sections, unanswered and invalid answers, `complete`, the
  matching baselines, the chosen baseline and the change rows.
- `VehicleSetupWizardService.baselines`: for each matching baseline, its rows and why it is blocked.

The Rust port knows no MAV_TYPE for a supported vehicle. The old code reads MAV_TYPE in two places: the
`frame_layout` prefill and the baseline match. So every case feeds `vehicle_type=2`, the type both shipped baselines
match, and replaces `_frame_layout` with a function that finds nothing, which is the old path for an unknown type.
The heartbeat evidence the old baseline prefill copies from the baseline file is dropped for the same reason.

Real parameters reach the old code as the float32 the vehicle holds, so a value the fixture lists is exactly the
value the vehicle reports.

Usage: python parity/fixtures/dump/setup_wizard.py [--out DIR]
"""

from __future__ import annotations

import argparse
import struct
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture

NOW = 1000.0
VEHICLE_ID = 1
AUTOPILOT = {"ardupilot": 3, "px4": 12}

AP_COPTER: list[tuple[str, float, str]] = [
    ("BATT_CAPACITY", 3300, "int32"),
    ("BATT_FS_CRT_ACT", 0, "int8"),
    ("BATT_FS_LOW_ACT", 0, "int8"),
    ("EK3_SRC1_POSXY", 3, "int8"),
    ("ESC_CALIBRATION", 0, "int8"),
    ("FENCE_ACTION", 1, "int8"),
    ("FLOW_TYPE", 0, "int8"),
    ("FRAME_CLASS", 1, "int8"),
    ("FRAME_TYPE", 1, "int8"),
    ("FS_EKF_ACTION", 1, "int8"),
    ("FS_GCS_ENABLE", 0, "int8"),
    ("FS_THR_ENABLE", 1, "int8"),
    ("GPS_TYPE", 1, "int8"),
    ("GPS_TYPE2", 0, "int8"),
    ("LAND_SPEED", 50, "int16"),
    ("MOT_PWM_TYPE", 0, "int8"),
    ("PILOT_SPEED_UP", 250, "int16"),
    ("RTL_ALT", 1500, "int32"),
    ("WPNAV_SPEED", 1000.0, "real32"),
    ("WPNAV_SPEED_UP", 250.0, "real32"),
]

PX4_X500: list[tuple[str, float, str]] = [
    ("BAT1_CAPACITY", 5000.0, "real32"),
    ("BAT1_N_CELLS", 4, "int32"),
    ("BAT1_SOURCE", 0, "int32"),
    ("BAT1_V_CHARGED", 4.0, "real32"),
    ("BAT1_V_EMPTY", 3.5, "real32"),
    ("BAT_CRIT_THR", 0.07, "real32"),
    ("BAT_LOW_THR", 0.15, "real32"),
    ("CA_ROTOR0_PY", 0.25, "real32"),
    ("CA_ROTOR1_PY", -0.25, "real32"),
    ("CA_ROTOR2_PY", 0.25, "real32"),
    ("CA_ROTOR3_PY", -0.25, "real32"),
    ("CA_ROTOR_COUNT", 4, "int32"),
    ("COM_LOW_BAT_ACT", 0, "int32"),
    ("COM_POS_LOW_ACT", 0, "int32"),
    ("DSHOT_CONFIG", 0, "int32"),
    ("EKF2_EV_CTRL", 0, "int32"),
    ("GF_ACTION", 2, "int32"),
    ("GPS_1_CONFIG", 201, "int32"),
    ("GPS_2_CONFIG", 0, "int32"),
    ("MIS_TAKEOFF_ALT", 2.5, "real32"),
    ("MPC_LAND_SPEED", 0.7, "real32"),
    ("MPC_XY_CRUISE", 5.0, "real32"),
    ("MPC_XY_VEL_MAX", 12.0, "real32"),
    ("NAV_DLL_ACT", 0, "int32"),
    ("NAV_RCL_ACT", 2, "int32"),
    ("RTL_RETURN_ALT", 60.0, "real32"),
    ("SYS_AUTOSTART", 4001, "int32"),
    ("SYS_HAS_NUM_OF", 0, "int32"),
]

AP_45 = [4, 5, 7]
AP_46 = [4, 6, 0]
PX4_117 = [1, 17, 0]
FULL_TELEMETRY = {"battery_voltage": 16.4, "battery_remaining": 80.0, "battery_current_a": 1.2, "rc": "ok", "gps": "ok", "gps_fix_type": 3}


def edited(params: list[tuple[str, float, str]], changes: dict[str, float | None]) -> list[tuple[str, float, str]]:
    """`params` with each named value replaced, or removed when the change is None."""
    kept = []
    for name, value, ty in params:
        if name in changes:
            if changes[name] is None:
                continue
            value = changes[name]
        kept.append((name, value, ty))
    return kept


AP_PLUS = edited(AP_COPTER, {"FRAME_TYPE": 0})

CASES: list[dict[str, Any]] = [
    {"name": "ap45_no_answers", "firmware": "ardupilot", "version": AP_45, "params": AP_COPTER, "answers": {}},
    {
        "name": "ap45_new_answers",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": AP_COPTER,
        "answers": {
            "setup_mode": "new",
            "frame_layout": "quad_x",
            "fc_orientation": "forward",
            "propeller_size": "medium",
            "payload_class": "light",
            "battery_count": "one",
            "battery_capacity": "5200",
            "battery_cells": "unknown",
            "mission_type": "mapping",
            "indoor_operation": "never",
            "magnetic_environment": "normal",
            "rc_protocol": "sbus",
            "gcs_link": "telemetry_radio",
            "autonomous_without_rc": "no",
            "max_range": "under_2km",
            "obstacle_height": "open",
            "speed_priority": "balanced",
            "landing_zone": "wide",
            "rc_loss_action": "land",
            "gcs_loss_action": "return",
            "low_battery_action": "return",
            "critical_battery_action": "land",
            "position_loss_action": "altitude_manual",
            "fence_action": "brake_land",
        },
    },
    {
        "name": "ap45_invalid_answers",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": AP_COPTER,
        "answers": {
            "setup_mode": "review",
            "fence_action": "explode",
            "nonsense": "x",
            "battery_capacity": "0",
            "battery_count": "two_parallel",
            "gps_count": "two",
        },
    },
    {"name": "ap45_battery_only", "firmware": "ardupilot", "version": AP_45, "params": AP_COPTER, "answers": {"setup_mode": "battery", "battery_capacity": "6000"}},
    {
        "name": "ap45_review_matching_vehicle",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": AP_COPTER,
        "answers": {
            "setup_mode": "review",
            "battery_capacity": "3300",
            "rc_loss_action": "return",
            "gcs_loss_action": "disabled",
            "low_battery_action": "no_action",
            "position_loss_action": "land",
            "fence_action": "return",
        },
    },
    {"name": "ap45_quad_x_without_mav_type", "firmware": "ardupilot", "version": AP_45, "params": AP_COPTER, "answers": {"setup_mode": "new"}},
    {"name": "ap45_unknown_version", "firmware": "ardupilot", "version": None, "params": AP_COPTER, "answers": {"setup_mode": "review", "fence_action": "land"}},
    {
        "name": "px4_117_new_answers",
        "firmware": "px4",
        "version": PX4_117,
        "params": PX4_X500,
        "answers": {
            "setup_mode": "new",
            "battery_empty": "3.6",
            "battery_full": "4.2",
            "battery_capacity": "5200",
            "battery_count": "one",
            "battery_source": "external",
            "position_loss_action": "hold",
            "fence_action": "return",
            "gcs_loss_action": "land",
            "rc_loss_action": "return",
            "low_battery_action": "return",
        },
    },
    {
        "name": "px4_117_battery_only",
        "firmware": "px4",
        "version": PX4_117,
        "params": PX4_X500,
        "answers": {"setup_mode": "battery", "battery_empty": "4.3", "battery_full": "4.1", "battery_cells": "6"},
    },
    {"name": "px4_117_quad_x_without_mav_type", "firmware": "px4", "version": PX4_117, "params": PX4_X500, "answers": {"setup_mode": "new"}},
    {"name": "px4_117_no_battery_telemetry", "firmware": "px4", "version": PX4_117, "params": PX4_X500, "answers": {}, "telemetry": {"rc": "ok"}},
    {"name": "ap45_clone_sim", "firmware": "ardupilot", "version": AP_45, "params": AP_PLUS, "sim": True, "answers": {"setup_mode": "clone"}},
    {
        "name": "ap45_clone_sim_operator_overrides",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": AP_PLUS,
        "sim": True,
        "answers": {"setup_mode": "clone", "baseline": "ardupilot-quad-plus-survey-sitl", "gcs_loss_action": "land", "mission_type": "inspection"},
    },
    {"name": "ap45_clone_real", "firmware": "ardupilot", "version": AP_45, "params": AP_PLUS, "answers": {"setup_mode": "clone"}},
    {"name": "ap46_clone_sim", "firmware": "ardupilot", "version": AP_46, "params": AP_PLUS, "sim": True, "answers": {"setup_mode": "clone"}},
    {
        "name": "ap45_clone_sim_missing_parameter",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": edited(AP_PLUS, {"LAND_SPEED": None}),
        "sim": True,
        "answers": {"setup_mode": "clone"},
    },
    {
        "name": "ap45_sim_baseline_without_safety_rows",
        "firmware": "ardupilot",
        "version": AP_45,
        "params": edited(AP_PLUS, {"RTL_ALT": 3000, "FS_GCS_ENABLE": 1}),
        "sim": True,
        "answers": {},
    },
    {"name": "px4_117_clone_sim", "firmware": "px4", "version": PX4_117, "params": PX4_X500, "sim": True, "answers": {"setup_mode": "clone"}},
    {
        "name": "px4_117_clone_sim_without_rc",
        "firmware": "px4",
        "version": PX4_117,
        "params": PX4_X500,
        "sim": True,
        "answers": {"setup_mode": "clone"},
        "telemetry": {"battery_voltage": 16.4, "battery_remaining": 80.0, "battery_current_a": 1.2, "gps": "ok", "gps_fix_type": 3},
    },
]


def float32(value: float) -> float:
    return struct.unpack("<f", struct.pack("<f", value))[0]


def reported(value: float, ty: str) -> float | int:
    return float32(float(value)) if ty == "real32" else int(value)


def state_of(case: dict[str, Any], telemetry: dict[str, Any]) -> SimpleNamespace:
    version = case["version"]
    sensors = [SimpleNamespace(name=name, state=telemetry[name]) for name in ("rc", "gps") if name in telemetry]
    voltage = telemetry.get("battery_voltage")
    return SimpleNamespace(
        armed=False,
        autopilot=AUTOPILOT[case["firmware"]],
        flight_sw_version=None if version is None else (version[0] << 24) | (version[1] << 16) | (version[2] << 8) | 0xFF,
        vehicle_type=2,
        link_connected=True,
        battery_voltage=voltage,
        battery_remaining=telemetry.get("battery_remaining"),
        battery_current_a=telemetry.get("battery_current_a"),
        battery_observed_mono=None if voltage is None else NOW,
        gps_fix_type=telemetry.get("gps_fix_type"),
        arm_readiness=SimpleNamespace(sensors=sensors),
    )


def without_heartbeat(prefill: dict[str, Any] | None) -> dict[str, Any] | None:
    if prefill is None:
        return None
    return {**prefill, "evidence": [e for e in prefill["evidence"] if e["source"] != "heartbeat"]}


def run(case: dict[str, Any], service_type: type) -> dict[str, Any]:
    telemetry = case.get("telemetry", FULL_TELEMETRY)
    params = [(name, reported(value, ty), ty) for name, value, ty in case["params"]]
    parameter_set = SimpleNamespace(parameters=tuple(SimpleNamespace(name=name, value=value) for name, value, _ in params))
    parameters = SimpleNamespace(snapshot=lambda vehicle_id: parameter_set if vehicle_id == VEHICLE_ID else None)
    state = state_of(case, telemetry)
    service = service_type(
        parameters,
        lambda vehicle_id: state if vehicle_id == VEHICLE_ID else None,
        clock=lambda: NOW,
        owned_by_sim=lambda vehicle_id: bool(case.get("sim")),
    )
    preview = service.preview(VEHICLE_ID, dict(case["answers"])).value
    diffs = service.baselines(VEHICLE_ID).value
    questions = [
        {**question, "prefill": without_heartbeat(question["prefill"]) if question["key"] == "baseline" else question["prefill"]}
        for question in preview["questions"]
    ]
    return {
        "name": case["name"],
        "input": {
            "firmware": case["firmware"],
            "version": case["version"],
            "sim": bool(case.get("sim")),
            "params": [{"name": name, "value": value, "type": ty} for name, value, ty in params],
            "telemetry": telemetry,
            "answers": case["answers"],
        },
        "expected": {
            "editable": preview["editable"],
            "questions": questions,
            "sections": preview["sections"],
            "unanswered": preview["unanswered"],
            "invalid_answers": preview["invalid_answers"],
            "complete": preview["complete"],
            "baselines": [baseline["baseline_id"] for baseline in preview["baselines"]],
            "baseline": None if preview["baseline"] is None else preview["baseline"]["baseline_id"],
            "rows": preview["changes"],
            "baseline_plans": [
                {
                    "id": header["baseline_id"],
                    "blocked": header["blocked"],
                    "rows": [
                        {"parameter": row["parameter"], "before": row["before"], "after": row["after"], "safety": row["safety"]}
                        for row in diffs["rows"]
                        if row["baseline_id"] == header["baseline_id"]
                    ],
                }
                for header in diffs["baselines"]
            ],
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "fleet" / "setup_wizard")
    out: Path = parser.parse_args().out
    commit = use_old_backend()
    from backend.fleet.vehicle_setup_wizard import vehicle_setup_detection
    from backend.fleet.vehicle_setup_wizard.vehicle_setup_wizard_service import VehicleSetupWizardService

    vehicle_setup_detection._frame_layout = lambda firmware, state, values: None  # type: ignore[assignment]  # noqa: SLF001

    header = {
        "source": [source_of(VehicleSetupWizardService.preview), source_of(VehicleSetupWizardService.baselines)],
        "commit": commit,
        "tolerance": {"row_values": "float32", "numbers": "compared as f64", "rest": "exact"},
        "generated_by": {"script": "parity/fixtures/dump/setup_wizard.py", "seed": None},
    }
    write_fixture(out / "preview.json", header, [run(case, VehicleSetupWizardService) for case in CASES])


if __name__ == "__main__":
    main()
