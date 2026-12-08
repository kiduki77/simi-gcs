"""Dump vehicle telemetry merge fixtures from the old backend: decode, partial merge, companion stream precedence, status.

Each case is a short sequence of steps fed through the old pipeline exactly as the old app wired it. A MAVLink step is
real MAVLink 2 bytes, parsed by pymavlink, decoded by `decode`, and merged by `TelemetryStore`. For a vehicle the
companion stream serves, MAVLink output passes `mavlink_only_part` first, as `ServedVehicleDecoderGate` did, and a
companion step goes through `collect_samples_to_events`. The expected state is what the old store holds after the last
step, with `derive_status` on it.

Usage: python parity/fixtures/dump/telemetry.py [--out DIR]
"""

from __future__ import annotations

import argparse
import asyncio
import math
import os
import sys
from pathlib import Path
from typing import Any

os.environ.setdefault("MAVLINK20", "1")

from common import FIXTURES_DIR, package_versions, source_of, use_old_backend, write_fixture  # noqa: E402

ARDUPILOT = 3
PX4 = 12
QUADROTOR = 2
CUSTOM = 1
ARMED = 128
STEP_S = 0.05

# ArduCopter custom modes.
STABILIZE, AUTO, GUIDED, RTL, LAND, SMART_RTL = 0, 3, 4, 6, 9, 21
# PX4 main modes packed as `main << 16`, sub modes as `sub << 24`.
PX4_POSCTL = 3 << 16
PX4_RTL = (4 << 16) | (5 << 24)
PX4_LAND = (4 << 16) | (6 << 24)
PX4_TAKEOFF = (4 << 16) | (2 << 24)


def heartbeat(mav: Any, custom_mode: int, *, armed: bool = False, autopilot: int = ARDUPILOT, base: int = CUSTOM) -> Any:
    return mav.heartbeat_encode(QUADROTOR, autopilot, base | (ARMED if armed else 0), custom_mode, 3)


def position(mav: Any, *, lat: int = 375665123, lon: int = 1269780456, rel_mm: int = 50_000, hdg: int = 9_000,
             vx: int = 0, vy: int = 0, vz: int = 0) -> Any:
    return mav.global_position_int_encode(1000, lat, lon, rel_mm + 38_000, rel_mm, vx, vy, vz, hdg)


def sys_status(mav: Any, *, mv: int = 15_800, ca: int = 1_250, pct: int = 76) -> Any:
    return mav.sys_status_encode(0, 0, 0, 500, mv, ca, pct, 0, 0, 0, 0, 0, 0)


def gps_raw(mav: Any, *, fix: int = 3, sats: int = 14) -> Any:
    return mav.gps_raw_int_encode(0, fix, 375665123, 1269780456, 38_000, 80, 120, 0, 0, sats)


def home(mav: Any, *, lat: int = 375000000, lon: int = 1269000000, alt_mm: int = 38_250) -> Any:
    return mav.home_position_encode(lat, lon, alt_mm, 0.0, 0.0, 0.0, [1.0, 0.0, 0.0, 0.0], 0.0, 0.0, 0.0)


def cases_spec(mavlink: Any) -> list[dict[str, Any]]:
    mav = mavlink.MAVLink(None)

    def m(msg: Any, *, sysid: int = 1, comp: int = 1) -> dict[str, Any]:
        return {"kind": "mavlink", "sysid": sysid, "comp": comp, "msg": msg}

    def c(channel: str, v: dict[str, Any], *, sysid: int = 1) -> dict[str, Any]:
        return {"kind": "companion", "sysid": sysid, "channel": channel, "v": v}

    hb = lambda *a, **k: heartbeat(mav, *a, **k)  # noqa: E731
    pos = lambda **k: position(mav, **k)  # noqa: E731
    specs: list[tuple[str, list[dict[str, Any]], list[int]]] = [
        ("heartbeat_mode_and_armed", [m(hb(GUIDED, armed=True))], []),
        ("heartbeat_disarmed", [m(hb(STABILIZE))], []),
        ("px4_custom_mode", [m(hb(PX4_POSCTL, autopilot=PX4))], []),
        ("px4_custom_mode_disabled_is_unknown", [m(hb(PX4_POSCTL, autopilot=PX4, base=0))], []),
        ("nonautopilot_heartbeat_ignored", [m(hb(GUIDED, armed=True), comp=191)], []),
        ("nonautopilot_position_ignored", [m(hb(GUIDED)), m(pos(lat=10), comp=154)], []),
        ("global_position_scaling", [m(pos(lat=375665123, lon=1269780456, rel_mm=12_345, hdg=27_050))], []),
        ("global_position_unknown_heading", [m(pos(hdg=65535))], []),
        ("global_position_speed_and_climb", [m(pos(vx=300, vy=400, vz=-150))], []),
        ("global_position_descent", [m(pos(vz=250))], []),
        ("home_position_scaling", [m(home(mav))], []),
        ("sys_status_battery", [m(sys_status(mav))], []),
        ("sys_status_unknown_battery", [m(sys_status(mav, mv=65535, ca=-1, pct=-1))], []),
        ("battery_report_replaces_the_last", [m(sys_status(mav)), m(sys_status(mav, mv=65535, ca=-1, pct=-1))], []),
        ("gps_raw", [m(gps_raw(mav))], []),
        ("gps_raw_unknown_satellites", [m(gps_raw(mav, fix=6, sats=255))], []),
        ("position_survives_heartbeat", [m(pos()), m(hb(GUIDED, armed=True))], []),
        ("mode_survives_position", [m(hb(AUTO, armed=True)), m(pos(rel_mm=20_000))], []),
        ("speed_and_home_survive_later_samples",
         [m(home(mav)), m(pos(vx=500)), m(hb(GUIDED, armed=True)), m(sys_status(mav)), m(gps_raw(mav))], []),
        ("heading_survives_unknown_heading", [m(pos(hdg=4_500)), m(pos(hdg=65535, lat=375665200))], []),
        ("latest_mode_wins", [m(hb(STABILIZE)), m(hb(GUIDED, armed=True))], []),
        ("latest_position_wins", [m(pos(lat=375000000)), m(pos(lat=376000000))], []),
        ("vehicles_kept_separate",
         [m(hb(GUIDED, armed=True), sysid=1), m(hb(RTL, armed=True), sysid=2), m(pos(lat=371000000), sysid=1),
          m(pos(lat=372000000), sysid=2)], []),
        ("status_unknown_without_armed", [m(pos())], []),
        ("status_landed_disarmed_on_the_ground", [m(hb(STABILIZE)), m(pos(rel_mm=300))], []),
        ("status_unknown_disarmed_above_threshold", [m(hb(STABILIZE)), m(pos(rel_mm=5_000))], []),
        ("status_landed_disarmed_without_altitude", [m(hb(STABILIZE))], []),
        ("status_returning_rtl", [m(hb(RTL, armed=True)), m(pos())], []),
        ("status_returning_smart_rtl", [m(hb(SMART_RTL, armed=True))], []),
        ("status_returning_px4_rtl", [m(hb(PX4_RTL, armed=True, autopilot=PX4))], []),
        ("status_flying_landing_without_altitude", [m(hb(LAND, armed=True))], []),
        ("status_flying_px4_landing", [m(hb(PX4_LAND, armed=True, autopilot=PX4))], []),
        ("status_flying_px4_takeoff", [m(hb(PX4_TAKEOFF, armed=True, autopilot=PX4))], []),
        ("status_unknown_armed_without_altitude", [m(hb(GUIDED, armed=True))], []),
        ("status_ready_armed_below_threshold", [m(hb(GUIDED, armed=True)), m(pos(rel_mm=800))], []),
        ("status_flying_armed_above_threshold", [m(hb(GUIDED, armed=True)), m(pos(rel_mm=1_200))], []),
        ("status_same_across_firmware",
         [m(hb(PX4_POSCTL, armed=True, autopilot=PX4), sysid=1), m(pos(rel_mm=10_000), sysid=1),
          m(hb(GUIDED, armed=True), sysid=2), m(pos(rel_mm=10_000), sysid=2)], []),
        ("companion_position_leads",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 12.5}), m(hb(GUIDED, armed=True)),
          m(pos(lat=375000000, lon=1270000000, rel_mm=40_000))], [1]),
        ("companion_mavlink_only_fields_still_merge",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 12.5}), m(home(mav)), m(hb(GUIDED, armed=True))],
         [1]),
        ("companion_status_ardupilot_names",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 3.0}), m(hb(STABILIZE)),
          c("vehicle.status", {"armed": True, "mode": "guided"})], [1]),
        ("companion_status_ardupilot_mapped_name",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 3.0}), m(hb(STABILIZE)),
          c("vehicle.status", {"armed": True, "mode": "auto_mission"})], [1]),
        ("companion_status_px4_names",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 3.0}), m(hb(PX4_POSCTL, autopilot=PX4)),
          c("vehicle.status", {"armed": True, "mode": "rtl"})], [1]),
        ("companion_status_px4_unknown_name",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 3.0}), m(hb(PX4_POSCTL, autopilot=PX4)),
          c("vehicle.status", {"armed": False, "mode": "guided"})], [1]),
        ("companion_mode_overrides_heartbeat",
         [c("vehicle.status", {"armed": True, "mode": "rtl"}), m(hb(GUIDED)), m(hb(STABILIZE))], [1]),
        ("companion_battery_and_gnss",
         [c("battery.0", {"voltage_v": 22.4, "remaining_pct": 64.0, "current_a": 7.5}),
          c("gnss.0.quality", {"fix_type": "rtk_fixed", "satellites": 21}), m(sys_status(mav)), m(gps_raw(mav))], [1]),
        ("companion_velocity_and_attitude",
         [c("vehicle.velocity", {"vn": 3.0, "ve": 4.0, "vd": 1.5}),
          c("vehicle.attitude", {"q": [math.cos(math.pi / 8), 0.0, 0.0, math.sin(math.pi / 8)]}),
          m(pos(vx=900, vz=-300, hdg=18_000))], [1]),
        ("served_and_unserved_vehicles",
         [c("vehicle.position", {"lat": 37.1, "lon": 127.1, "alt_rel_m": 12.5}, sysid=1),
          m(pos(lat=375000000), sysid=1), m(pos(lat=375000000), sysid=2)], [1]),
    ]
    return [{"name": name, "steps": steps, "served": served} for name, steps, served in specs]


def state_of(state: Any, derive_status: Any) -> dict[str, Any] | None:
    if state is None:
        return None
    return {
        "mode": state.mode,
        "armed": state.armed,
        "lat": state.lat,
        "lon": state.lon,
        "alt_m": state.alt_m,
        "heading_deg": state.heading_deg,
        "ground_speed_m_s": state.ground_speed_m_s,
        "climb_rate_m_s": state.climb_rate_m_s,
        "battery_voltage": state.battery_voltage,
        "battery_remaining": state.battery_remaining,
        "battery_current_a": state.battery_current_a,
        "gps_fix_type": state.gps_fix_type,
        "satellites": state.satellites,
        "home_lat": state.home_lat,
        "home_lon": state.home_lon,
        "home_alt_amsl_m": state.home_alt_amsl_m,
        "status": derive_status(state, critical_alert=False),
    }


COMPANION_FIELDS = ("mode", "armed", "lat", "lon", "alt_m", "heading_deg", "ground_speed_m_s", "climb_rate_m_s",
                    "gps_fix_type", "satellites")
BATTERY_FIELDS = ("battery_voltage", "battery_remaining", "battery_current_a")


def companion_fields(telemetry: Any) -> dict[str, Any]:
    fields = {name: getattr(telemetry, name) for name in COMPANION_FIELDS if getattr(telemetry, name) is not None}
    if telemetry.battery_observed:
        fields["battery"] = {name: getattr(telemetry, name) for name in BATTERY_FIELDS}
    return fields


def run_case(spec: dict[str, Any], old: dict[str, Any]) -> dict[str, Any]:
    mavlink = old["mavlink"]
    store = old["TelemetryStore"]()
    served = set(spec["served"])
    steps_out = []

    async def feed() -> None:
        for index, step in enumerate(spec["steps"]):
            t = round(index * STEP_S, 6)
            sysid = step["sysid"]
            if step["kind"] == "mavlink":
                sender = mavlink.MAVLink(None, srcSystem=sysid, srcComponent=step["comp"])
                wire = bytes(step["msg"].pack(sender))
                msg = mavlink.MAVLink(None).decode(bytearray(wire))
                steps_out.append({"t": t, "kind": "mavlink", "sysid": sysid, "comp": step["comp"], "bytes": wire.hex()})
                decoded = old["decode"](sysid, msg, t, comp=step["comp"])
                if decoded is None:
                    continue
                if sysid in served:
                    facts = old["mavlink_only_part"](decoded)
                    if facts is not None:
                        await store._on_mavlink_only(old["MavlinkOnlyTelemetryReceived"](facts))
                else:
                    await store._on_telemetry(old["TelemetryReceived"](decoded))
            else:
                current = store.get(sysid)
                autopilot = None if current is None else current.autopilot
                sample = old["ChannelSample"](seq=index, fc_boot_ns=None, v=step["v"], raw={})
                decoded: dict[str, Any] = {}
                for event in old["collect_samples_to_events"](sysid, step["channel"], (sample,), t_mono=t, autopilot=autopilot):
                    if isinstance(event, old["TelemetryReceived"]):
                        decoded |= companion_fields(event.telemetry)
                        await store._on_telemetry(event)
                # The adapter's output is the companion input to the new merge. The mode stays the normalized
                # name the drone sent, because resolving it is part of what the new merge does.
                if "mode" in decoded:
                    decoded["mode"] = step["v"]["mode"]
                steps_out.append({"t": t, "kind": "companion", "sysid": sysid, "channel": step["channel"], "v": step["v"],
                                  "decoded": decoded})

    asyncio.run(feed())
    sysids = sorted({step["sysid"] for step in spec["steps"]})
    return {
        "name": spec["name"],
        "served": spec["served"],
        "steps": steps_out,
        "expected": {str(s): state_of(store.get(s), old["derive_status"]) for s in sysids},
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "telemetry")
    args = parser.parse_args()
    commit = use_old_backend()

    from backend.api.adapters.collect_channel_telemetry import collect_samples_to_events
    from backend.api.adapters.served_vehicle_decoder_gate import mavlink_only_part
    from backend.contracts.collect_live_message import ChannelSample
    from backend.platform.mavlink_dialect import mavutil
    from backend.telemetry import TelemetryReceived, TelemetryStore, decode, derive_status
    from backend.telemetry.vehicle_state_store import MavlinkOnlyTelemetryReceived

    old = {
        "mavlink": mavutil.mavlink,
        "TelemetryStore": TelemetryStore,
        "TelemetryReceived": TelemetryReceived,
        "MavlinkOnlyTelemetryReceived": MavlinkOnlyTelemetryReceived,
        "decode": decode,
        "derive_status": derive_status,
        "mavlink_only_part": mavlink_only_part,
        "collect_samples_to_events": collect_samples_to_events,
        "ChannelSample": ChannelSample,
    }
    cases = [run_case(spec, old) for spec in cases_spec(mavutil.mavlink)]
    header = {
        "source": [source_of(f) for f in (decode, TelemetryStore._on_telemetry, TelemetryStore._on_mavlink_only,
                                          mavlink_only_part, collect_samples_to_events, derive_status)],
        "commit": commit,
        "tolerance": {"deg": 1e-9, "m": 1e-6, "discrete": "exact"},
        "generated_by": {"script": "parity/fixtures/dump/telemetry.py", "step_s": STEP_S,
                         "packages": package_versions("pymavlink")},
    }
    write_fixture(args.out / "merge.json", header, cases)
    print(f"wrote {len(cases)} cases to {args.out / 'merge.json'}", file=sys.stderr)


if __name__ == "__main__":
    main()
