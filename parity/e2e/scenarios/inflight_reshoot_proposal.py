"""A world capture whose trigger the mission cuts over one grid line is analysed while it flies: the
field GCS proposes a reshoot of that line before the landing, the operator approves it in flight, and
the approved mission uploads once the vehicle is on the ground, in the same visit (G4-35, MIS-37).

The bench is px4-companion-rtk: PX4 SIH without its own GNSS and with its camera trigger started at
boot. The scenario answers the SIH ground truth with RTK fixed HIL_GPS for the whole flight
(parity/observer/rtk_gps.py), so the GCS's live capture records score as an RTK vehicle's do. The
bench is enrolled, an empty building layer and the catalog's Sony a6000 come as in
field_reshoot_same_visit, and a nadir world capture of the same site is planned.

The cut. The planned grid pass is split into three passes: the lines before the middle one, the
middle line as a transit pass with the trigger off, and the lines after it. The upload then holds a
trigger off before the middle line and a trigger on after it, so PX4 shutters everywhere but there.
No frame is dropped: a lost shutter is unknown ground, never a gap (R3).

In flight. Once the vehicle leaves the capture, the in-flight analysis must have filed one proposal
with counted shutters and gap cells in the cut band. The operator holds the vehicle,
plans the request and approves it while the vehicle is still airborne; the approved revisit has a
view pass over the cut band, and its upload is refused as `vehicle_airborne`.

After the landing the same mission uploads, and the observer reads the revisit's lines off the
vehicle.
"""

from __future__ import annotations

import bisect
import copy
import dataclasses
import math
import queue
import threading
import time

import pytest
from mission_roundtrip import _call

from parity.e2e.scenarios._honesty import accepted
from parity.e2e.scenarios.auto_retrieval_after_landing import MODE_S, READY_S, arm, command, ready
from parity.e2e.scenarios.channels_and_captures import enroll
from parity.e2e.scenarios.enroll_px4_companion import (  # noqa: F401  (gcs_exe is a fixture)
    AGENT,
    Gcs,
    _until,
    gcs_exe,
)
from parity.e2e.scenarios.field_reshoot_same_visit import (
    FLIGHT_S,
    NOT_YET,
    SITE_NORTH_M,
    TARGETS,
    Local,
    import_package,
    line_offset,
    middle,
    mount_camera,
    north_east,
    on_board,
    plan_capture,
    said,
    save,
    start,
    uploads,
    world_package,
)
from parity.observer.observer import mavlink
from parity.observer.rtk_gps import FIX_RTK_FIXED, RtkGps
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion-rtk"]
# The parameters the stack sets at boot, without which the scenario proves nothing.
BOOT_PARAMS = {"SENS_EN_GPSSIM": 0, "MAV_USEHILGPS": 1, "TRIG_MODE": 4, "TRIG_INTERFACE": 3}
RTK_S = 120.0
# The capture lands its proposal before the return ends; the poll is the operator's screen.
PROPOSAL_POLL_S = 1.0
TERMINAL = {"proposed", "no_reshoot_needed", "not_analysable"}
# After the landing the bench's sortie job may hold the vehicle for a while.
LANDED_UPLOAD_S = 300.0
# A wire waypoint carries 1e-7 degrees; the vehicle's copy of a plan point is within a metre.
SAME_POINT_M = 1.0


class Feed:
    """What the bench sends the GCS around each shutter, as the observer reads the same stream: the
    position and attitude samples that bracket it, the speed, and the newest fix."""

    KINDS = ("CAMERA_TRIGGER", "GLOBAL_POSITION_INT", "ATTITUDE", "GPS_RAW_INT")

    def __init__(self, obs, sysid: int) -> None:
        self.sysid = sysid
        self.seen: dict[str, list] = {kind: [] for kind in self.KINDS}
        self._stop = threading.Event()
        self._ready = threading.Event()
        self._thread = threading.Thread(target=self._run, args=(obs,), name="feed", daemon=True)
        self._thread.start()
        self._ready.wait(5)

    def _run(self, obs) -> None:
        with obs._subscription() as inbox:
            self._ready.set()
            while not self._stop.is_set():
                try:
                    msg = inbox.get(timeout=0.5)
                except queue.Empty:
                    continue
                kind = msg.get_type()
                if kind in self.seen and msg.get_srcSystem() == self.sysid and msg.get_srcComponent() == 1:
                    self.seen[kind].append(msg)

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=5)

    def path(self, every_s: float = 15.0) -> str:
        """The vehicle's position every `every_s` of FC time: east, north and height above home."""
        rows, last = [], None
        for m in self.seen["GLOBAL_POSITION_INT"]:
            if last is None or m.time_boot_ms - last >= every_s * 1000:
                last = m.time_boot_ms
                rows.append(f"{m.time_boot_ms / 1000:.0f} s: {m.lat / 1e7:.7f} {m.lon / 1e7:.7f} "
                            f"{m.relative_alt / 1000:.1f} m, {math.hypot(m.vx, m.vy) / 100:.1f} m/s")
        return "observer path:\n  " + "\n  ".join(rows)

    def summary(self) -> str:
        positions = [(m.time_boot_ms * 1000, m) for m in self.seen["GLOBAL_POSITION_INT"]]
        attitudes = [m.time_boot_ms * 1000 for m in self.seen["ATTITUDE"]]
        fixes = [(m.time_usec, m.fix_type) for m in self.seen["GPS_RAW_INT"]]
        rows = []
        for shot in self.seen["CAMERA_TRIGGER"]:
            t = shot.time_usec
            k = bisect.bisect_right([p for p, _ in positions], t)
            span = (positions[k][0] - positions[k - 1][0]) / 1000 if 0 < k < len(positions) else None
            a = bisect.bisect_right(attitudes, t)
            attitude_span = (attitudes[a] - attitudes[a - 1]) / 1000 if 0 < a < len(attitudes) else None
            speed = math.hypot(positions[k - 1][1].vx, positions[k - 1][1].vy) / 100 if k > 0 else None
            f = bisect.bisect_right([at for at, _ in fixes], t)
            fix = fixes[f - 1][1] if f > 0 else None
            rows.append(f"seq {shot.seq}: position span {span} ms, attitude span {attitude_span} ms, "
                        f"speed {speed} m/s, fix {fix}")
        n = {kind: len(seen) for kind, seen in self.seen.items()}
        stamp = {"GLOBAL_POSITION_INT": lambda m: m.time_boot_ms * 1000, "ATTITUDE": lambda m: m.time_boot_ms * 1000,
                 "GPS_RAW_INT": lambda m: m.time_usec, "CAMERA_TRIGGER": lambda m: m.time_usec}
        back = {kind: sum(1 for a, b in zip(seen, seen[1:]) if stamp[kind](b) < stamp[kind](a))
                for kind, seen in self.seen.items()}
        same = {kind: sum(1 for a, b in zip(seen, seen[1:]) if stamp[kind](b) == stamp[kind](a))
                for kind, seen in self.seen.items()}
        return (f"observer feed: {n['GLOBAL_POSITION_INT']} positions, {n['ATTITUDE']} attitudes, "
                f"{n['GPS_RAW_INT']} fixes, {n['CAMERA_TRIGGER']} shutters; stamps going back {back}, "
                f"repeated {same}\n  " + "\n  ".join(rows))


def boot_params(obs, sysid: int) -> None:
    got = {name: int(obs.param(sysid, name)) for name in BOOT_PARAMS}
    assert got == BOOT_PARAMS, f"the stack did not boot PX4 as px4-companion-rtk.toml says: {got}"


def cut_middle_line(step: dict, home) -> tuple[dict, dict, float]:
    """The capture step with its grid's middle line flown as a transit pass with the trigger off, the
    cut line, and how far beside it no neighbouring line's footprint reaches."""
    step = copy.deepcopy(step)
    path = step["path"]
    [grid] = path["passes"]
    lines = grid["lines"]
    assert len(lines) >= 3, f"a grid of at least three lines has a middle one: {len(lines)}"
    local = Local(home.lat, home.lon)
    site_middle = local.point(middle(path["planned_for"]["site"]))
    k = min(range(1, len(lines) - 1), key=lambda n: line_offset(local, lines[n], site_middle))
    cut = lines[k]
    transit = {**grid, "view": {"kind": "transit"}, "photo": {"kind": "off"}, "lines": [cut]}
    path["passes"] = [{**grid, "lines": lines[:k]}, transit, {**grid, "lines": lines[k + 1:]}]
    [sortie] = path["sorties"]
    [segment] = path["segments"]
    assert (sortie["first_pass"], sortie["passes"]) == (0, 1), sortie
    assert (segment["first_pass"], segment["passes"]) == (0, 1), segment
    sortie["passes"] = segment["passes"] = 3
    across_m = grid["line_spacing_m"] / (1.0 - TARGETS["side_overlap"])
    return step, cut, grid["line_spacing_m"] - across_m / 2.0


def in_band(cut: dict, gap_m: float, home, lat: float, lon: float) -> bool:
    local = Local(cut["from"]["lat_deg"], cut["from"]["lon_deg"])
    south, north = (north_east(home, n, 0.0)["lat_deg"] for n in SITE_NORTH_M)
    return line_offset(local, cut, local.xy(lat, lon)) < gap_m and south <= lat <= north


def across_cut(analysis: dict, cut: dict) -> str:
    """The judged cells by their signed distance east of the cut line: views, score and reasons."""
    local = Local(cut["from"]["lat_deg"], cut["from"]["lon_deg"])
    (ax, ay), (bx, by) = local.point(cut["from"]), local.point(cut["to"])
    dx, dy = bx - ax, by - ay
    length = math.hypot(dx, dy)
    rows = []
    for cell in (analysis.get("quality_map") or {}).get("cells", []):
        x, y = local.xy(cell["at"]["lat"], cell["at"]["lon"])
        offset = ((x - ax) * dy - (y - ay) * dx) / length
        rows.append((round(offset, 1), round(y, 1), cell["views"], round(cell["score"], 2), cell["ground_h_m"],
                     [r["kind"] for r in cell["reasons"]]))
    rows.sort()
    return "\n".join(f"  east {o:+.1f} m north {n:+.1f} m: views {v}, score {s}, ground {g} m, {r}"
                     for o, n, v, s, g, r in rows)


def in_flight_log(gcs: Gcs) -> list[str]:
    """The GCS's own log lines about the in-flight analysis."""
    text = (gcs.root / "stderr.txt").read_text(encoding="utf-8", errors="replace")
    return [line for line in text.splitlines() if "in-flight" in line or "in_flight" in line][-20:]


def in_flight(gcs: Gcs, sysid: int) -> tuple[int, dict]:
    return gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/in-flight-analysis")


def proposal_while_airborne(gcs: Gcs, obs, sysid: int) -> dict:
    """The analysis once it ends, which must be before the vehicle disarms."""
    deadline = time.monotonic() + FLIGHT_S
    analysis: dict = {}
    while True:
        status, analysis = in_flight(gcs, sysid)
        assert status == 200 or (status, analysis.get("code")) == (404, "in_flight_analysis_not_found"), \
            (status, analysis)
        if status == 200 and analysis["state"] in TERMINAL:
            return analysis
        shown = {k: v for k, v in analysis.items() if k != "quality_map"}
        if not obs.armed(sysid):
            pytest.fail(f"sysid {sysid} disarmed before the in-flight analysis ended: {shown}\n"
                        f"vehicle said: {said(gcs, sysid)}\nmission current: {obs.mission_current(sysid)[-5:]}",
                        pytrace=False)
        if time.monotonic() >= deadline:
            pytest.fail(f"no in-flight proposal within {FLIGHT_S:.0f} s: {shown}\nstderr: {gcs._stderr()}",
                        pytrace=False)
        time.sleep(PROPOSAL_POLL_S)


def upload_body(key: str, revision: int, acks: list[str]) -> dict:
    return {"library_key": key, "revision": revision, "link_loss": {"action": "off"}, "confirm_link_loss": "off",
            "airspace_unverified_ack": True, "ack_warnings": acks}


def refused_airborne(gcs: Gcs, sysid: int, key: str, revision: int) -> dict:
    """The upload's refusal while the vehicle flies, once the vehicle and the ground are read."""
    acks: list[str] = []
    deadline = time.monotonic() + READY_S
    while True:
        status, answer = _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission", upload_body(key, revision, acks))
        assert status != 200, f"an approved mission uploaded to a flying vehicle: {answer}"
        if answer.get("code") == "warning_ack_required" and not acks:
            acks = list(answer["params"]["warnings"])
            continue
        if answer.get("code") == "vehicle_airborne":
            assert status == 409, (status, answer)
            return answer
        assert answer.get("code") in NOT_YET, (status, answer)
        assert time.monotonic() < deadline, f"upload neither refused airborne nor ready in {READY_S:.0f} s: {answer}"
        time.sleep(2.0)


def upload_landed(gcs: Gcs, sysid: int, key: str, revision: int) -> dict:
    acks: list[str] = []
    deadline = time.monotonic() + LANDED_UPLOAD_S
    while True:
        status, answer = _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission", upload_body(key, revision, acks))
        if status == 200:
            assert answer["outcome"] == {"state": "uploaded"}, answer["outcome"]
            return answer
        if answer.get("code") == "warning_ack_required" and not acks:
            acks = list(answer["params"]["warnings"])
            continue
        assert answer.get("code") in NOT_YET | {"vehicle_airborne"}, (status, answer)
        assert time.monotonic() < deadline, f"upload refused for {LANDED_UPLOAD_S:.0f} s after landing: {answer}"
        time.sleep(2.0)


@pytest.mark.parametrize("name", STACKS)
def test_inflight_proposal_is_approved_in_flight_and_uploads_after_landing(name, sitl, observer, gcs_exe,  # noqa: F811
                                                                          tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    sysid = stack.sysids[0]
    gcs = None
    with RtkGps(sysid) as rtk:
        obs = observer(stack)
        obs.wait_heartbeat(sysid)
        feed = Feed(obs, sysid)
        boot_params(obs, sysid)
        obs.wait_until(lambda: obs.position(sysid).fix_type == FIX_RTK_FIXED, RTK_S,
                       f"sysid {sysid} reports RTK fixed (HIL_GPS sent {rtk.sent})")
        home = obs.position(sysid)
        try:
            gcs = Gcs(gcs_exe, tmp_path)
            gcs.first_admin()
            assert enroll(gcs, stack) == sysid
            _until(lambda: ready(gcs, sysid), READY_S, f"sysid {sysid} trusted with home known")
            import_package(gcs, world_package(home.lat, home.lon))
            camera = mount_camera(gcs, sysid)
            planned = plan_capture(gcs, home, camera)
            step, cut, gap_m = cut_middle_line(planned["step"], home)
            key = save(gcs, "in-flight reshoot", step)
            first = upload_landed(gcs, sysid, key, 1)
            assert [m["profiles"] for m in first["capture"]] == [["nadir"]], first["capture"]
            triggers = [i.param1 > 0 for i in obs.mission_items(sysid)
                        if i.command == mavlink.MAV_CMD_DO_SET_CAM_TRIGG_DIST]
            assert triggers == [True, False, True, False], \
                f"trigger on, off before the cut line, on after it, off: {on_board(obs, sysid)}"

            accepted(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"}, obs)
            obs.wait_until(lambda: "LOITER" in obs.mode(sysid), MODE_S, f"sysid {sysid} in LOITER")
            arm(gcs, obs, sysid)
            start(gcs, obs, sysid)
            obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")

            analysis = proposal_while_airborne(gcs, obs, sysid)
            accepted(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"}, obs)
            shown = {k: v for k, v in analysis.items() if k != "quality_map"}
            why = (f"{shown}\nskipped: {(analysis.get('quality_map') or {}).get('skipped')}\n"
                   f"GCS said: {in_flight_log(gcs)}\n{feed.summary()}\nhome {first['home']}\n"
                   f"gap band {gap_m:.1f} m each side of the cut line; judged cells:\n{across_cut(analysis, cut)}")
            assert analysis["state"] == "proposed", why
            assert analysis["upload_id"] == first["id"], why
            shutters = analysis["shutters"]
            assert shutters["counted"] > 0, why
            request = analysis["request"]
            assert request is not None and request["targets"] > 0, why
            assert request["intake"] in ("received", "planned"), why
            band = [c for c in analysis["quality_map"]["cells"]
                    if "gap" in {r["kind"] for r in c["reasons"]}
                    and in_band(cut, gap_m, home, c["at"]["lat"], c["at"]["lon"])]
            assert band, f"no gap cell in the cut band: {why}"
            status, library = gcs.call("GET", "/api/ops/v1/missions")
            assert status == 200, library
            assert [m["key"] for m in library["missions"]] == [key], "nothing in the library before an approval"

            # The operator approves while the vehicle holds in the air.
            status, plan = gcs.call("GET", f"/api/ops/v1/reshoot-requests/{request['id']}/plan", timeout_s=120)
            assert status == 200, plan
            assert plan["kept"] and plan["needs_altitude_approval"] == [], plan
            assert obs.armed(sysid), "the vehicle landed before the approval"
            status, approval = gcs.call("POST", f"/api/ops/v1/reshoot-requests/{request['id']}/approve",
                                        {"sysid": sysid, "accepted": plan["kept"]}, timeout_s=120)
            assert status == 200, approval
            mission = approval["mission"]
            status, revision = gcs.call("GET", f"/api/ops/v1/missions/{mission['key']}/revisions/{mission['revision']}")
            assert status == 200, revision
            [revisit] = [s["item"]["intent"] for s in revision["plan"]["head"] if s["item"]["kind"] == "intent"]
            assert revisit["intent"]["profiles"] == [{"kind": "quality_guided_revisit", "request": request["id"]}]
            lines = [line for p in revisit["path"]["passes"] for line in p["lines"]]
            views = [middle([line["from"], line["to"]]) for line in lines]
            assert any(in_band(cut, gap_m, home, v["lat_deg"], v["lon_deg"]) for v in views), \
                f"no view pass over the cut band: {views}"

            refusal = refused_airborne(gcs, sysid, mission["key"], mission["revision"])
            assert refusal["params"]["state"] == "airborne", refusal
            assert obs.armed(sysid), "the refusal came after the landing"
            assert uploads(gcs, sysid)[0]["id"] == first["id"], "nothing uploaded while airborne"

            accepted(gcs, sysid, {"verb": "rtl"}, obs)
            obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} returned and disarmed")

            # The same visit: the approved revisit uploads on the ground.
            second = upload_landed(gcs, sysid, mission["key"], mission["revision"])
            assert (second["library_key"], second["revision"]) == (mission["key"], mission["revision"]), second
            assert [m["profiles"] for m in second["capture"]] == [["quality_guided_revisit"]], second["capture"]
            held = [Local(home.lat, home.lon).xy(i.x / 1e7, i.y / 1e7) for i in obs.mission_items(sysid)
                    if i.command == mavlink.MAV_CMD_NAV_WAYPOINT]
            local = Local(home.lat, home.lon)
            for line in lines:
                for end in (line["from"], line["to"]):
                    x, y = local.point(end)
                    closest = min(((x - hx) ** 2 + (y - hy) ** 2) ** 0.5 for hx, hy in held)
                    assert closest <= SAME_POINT_M, f"revisit point {end} not on board: closest {closest:.1f} m"
            print(f"skipped: {analysis['quality_map']['skipped']}")
            print(f"{name}: shutters {shutters}, notes {analysis['notes']}, {request['targets']} targets, "
                  f"{len(band)} gap cells in the cut band; the revisit's {len(lines)} lines on board "
                  f"(HIL_GPS sent {rtk.sent})")
        finally:
            try:
                if gcs is not None and obs.armed(sysid):
                    command(gcs, sysid, "land")
                obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} landed and disarmed")
            finally:
                feed.stop()
                print(f"{feed.summary()}\n{feed.path()}\nHIL_GPS sent {rtk.sent}, truths {rtk.truths}, "
                      f"longest gap {rtk.longest_gap_s:.2f} s")
                if gcs is not None:
                    gcs.stop()
