"""A flown photo survey is retrieved, judged, reinspected, exported and imported, and the GCS that
imports it answers the same detail and judgment as the GCS that flew it (G6-15, G6 end condition 1).

The bench is enrolled as in field_reshoot_same_visit and the catalog's Sony a6000 is mounted on the
primary station. GCS A saves a survey of three north-going lines, a photo every 2 m, between a
takeoff and an RTL, uploads it and flies it from LOITER with a mission_start. SIH has no camera, so
after the disarm the scenario writes the sortie onto the agent's shelf as the drone logs one:
channels resampled from the observed track, one shutter and one photo every 2 m along each line
except the middle line, where the trigger never fired, and the manifest last. The landing job holds
the judgment files only; an admin then retrieves the photos. A's judgment names the cut line a
reshoot zone, and the reinspection mission A saves from it traces back through the sortie to the
revision it flew.

A exports the sortie, bracketed by two judgment reads with one input key, and stops. GCS B starts on
a new root seeded with A's terrain cache and fetches no terrain. It refuses the archive of an unknown
signer, imports it once an admin accepts the fingerprint, and answers A's detail, flown plan and
judgment. A second import of the same file changes nothing.

Waits this file adds end only at a named state; the CI job limit ends a run that never arrives.
"""

from __future__ import annotations

import dataclasses
import hashlib
import io
import json
import math
import shutil
import subprocess
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request

import pytest
from mission_safety_push import _set_px4_int

from parity.e2e.scenarios.auto_retrieval_after_landing import (
    READY_S,
    SHELF,
    command,
    in_agent,
    ready,
)
from parity.e2e.scenarios.capture_records import BASELINE_S, MS, S, jpeg, jsonl
from parity.e2e.scenarios.channels_and_captures import enroll
from parity.e2e.scenarios.enroll_px4_companion import (  # noqa: F401  (gcs_exe is a fixture)
    AGENT,
    Gcs,
    _until,
    gcs_exe,
)
from parity.e2e.scenarios.field_reshoot_same_visit import (
    FLIGHT_S,
    M_PER_DEG,
    PARAMS_INT,
    RC_LOSS_T_S,
    Local,
    Track,
    _set_px4_float,
    at_time,
    fly,
    gps,
    middle,
    mount_camera,
    north_east,
    passed_in_order,
    upload,
)
from parity.observer.virtual_rc import VirtualRc
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
SORTIE = "1-20261229T090000Z"
API = "/api/ops/v1"
# The survey, metres north and east of home. Its lines run north, side by side eastward.
SITE_NORTH_M = (30.0, 90.0)
SITE_WEST_M = 20.0
ALT_M = 30.0
TRIGGER_M = 2.0
# Side overlap 0.3 leaves the middle of each line seen by that line alone, so a line without photos
# leaves a band no photo sees.
SIDE_OVERLAP = 0.3
LINES = 3
# A photo point this close to a line's segment lies along that line.
ON_LINE_M = 0.5
NAV_WAYPOINT = 16
DO_SET_CAM_TRIGG_DIST = 206
JUDGMENT_ROLES = {"events", "channel", "channel_index", "photo_metrics", "thumbnail", "detections"}
FLOAT_TOLERANCE = 1e-6
POLL_S = 2.0
CALL_S = 120.0
TRANSFER_S = 600.0
LOG_STEP_NS = 100 * MS


class Steps:
    """One printed line per step, for the PR body. A report, never a bound."""

    def __init__(self, name: str) -> None:
        self.name = name
        self.started = self.last = time.monotonic()

    def done(self, step: str, detail: str = "") -> None:
        now = time.monotonic()
        print(f"{self.name}: step {step}: {now - self.last:.0f} s (total {now - self.started:.0f} s) {detail}")
        self.last = now


def survey_request(home, camera: dict) -> dict:
    """Three lines `spacing` apart over a site a little narrower than three spacings."""
    across_m = ALT_M * camera["sensor_width_m"] / camera["focal_length_m"]
    spacing = across_m * (1.0 - SIDE_OVERLAP)
    south, north = SITE_NORTH_M
    west, east = SITE_WEST_M, SITE_WEST_M + LINES * spacing - 1.0
    return {
        "survey_id": "records-full",
        "area": [north_east(home, n, e) for n, e in ((south, west), (south, east), (north, east), (north, west))],
        "angle_deg": 0.0,
        "pattern": {"kind": "spacing", "alt_m": ALT_M, "line_spacing_m": spacing, "photo_distance_m": TRIGGER_M},
    }


def plan_survey(gcs: Gcs, home, camera: dict) -> dict:
    status, planned = gcs.call("POST", f"{API}/missions/survey/area", survey_request(home, camera), timeout_s=CALL_S)
    assert status == 200, planned
    assert planned["outcome"] == "planned", planned
    assert planned["intent"]["capture"]["photo"] == {"kind": "distance", "m": TRIGGER_M}, planned["intent"]["capture"]
    assert len({segment["line"] for segment in planned["lines"]["segments"]}) >= LINES, planned["lines"]["segments"]
    return planned


def save(gcs: Gcs, intent: dict) -> dict:
    plan = {
        "version": 1, "name": "records full", "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [{"id": "takeoff", "item": {"kind": "takeoff", "alt": {"m": 20.0, "frame": "relative"}}},
                 {"id": "survey", "item": {"kind": "intent", "intent": {"kind": "survey", **intent}}}],
        "lanes": [], "tail": [{"id": "end", "item": {"kind": "rtl"}}],
    }
    status, mission = gcs.call("POST", f"{API}/missions", {"folder": None, "plan": plan})
    assert status == 200, mission
    return mission


def lines_of(planned: dict) -> list[dict]:
    """Each line's segment in flight order, as `from` and `to`."""
    return [{"line": s["line"], "from": s["points"][0], "to": s["points"][-1]} for s in planned["lines"]["segments"]]


def segment_distance(local: Local, line: dict, point: dict) -> float:
    (ax, ay), (bx, by) = local.point(line["from"]), local.point(line["to"])
    px, py = local.point(point)
    dx, dy = bx - ax, by - ay
    u = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)))
    return math.hypot(ax + u * dx - px, ay + u * dy - py)


@dataclasses.dataclass
class Logged:
    """The sortie written onto the shelf."""

    files: dict[str, tuple[str, bytes]]
    manifest: dict
    photos: int
    cut: dict


def sortie_files(track: Track, planned: dict, wire: list[dict], home_ground_m: float) -> Logged:
    """The drone's log of the flight: channels over the armed window, and a shutter with its photo at
    each planned photo point along a line other than the middle one. The FC clock started a minute
    before the arm."""
    fixes = track.flown()
    times = [f.t_ns for f in fixes]
    local = Local(fixes[0].lat, fixes[0].lon)
    lines = lines_of(planned)
    ordered = sorted({line["line"] for line in lines})
    cut_number = ordered[len(ordered) // 2]
    [cut] = [line for line in lines if line["line"] == cut_number]
    kept_lines = [line for line in lines if line is not cut]
    points = [p for p in planned["lines"]["photos"]
              if min(segment_distance(local, line, p) for line in kept_lines) <= ON_LINE_M]
    on_cut = [p for p in planned["lines"]["photos"] if segment_distance(local, cut, p) <= ON_LINE_M]
    assert points and on_cut, f"{len(points)} photo points on the kept lines, {len(on_cut)} on the cut line"
    shutters = passed_in_order(local, fixes, points, "photo point")

    start_fc = 60 * S
    epoch_ns = track.armed_ns - start_fc
    end_fc = track.disarmed_ns - epoch_ns
    q_level = [1.0, 0.0, 0.0, 0.0]
    # Straight down, the image's width across the north-going lines.
    q_nadir = [math.sqrt(0.5), 0.0, -math.sqrt(0.5), 0.0]
    channels: dict[str, list[dict]] = {name: [] for name in (
        "vehicle.position", "vehicle.attitude", "vehicle.velocity", "gimbal.0.attitude", "gnss.0.quality")}
    for t_ns in range(track.armed_ns, track.disarmed_ns, LOG_STEP_NS):
        lat, lon, rel = at_time(fixes, times, t_ns)
        lat_a, lon_a, rel_a = at_time(fixes, times, t_ns - S // 2)
        lat_b, lon_b, rel_b = at_time(fixes, times, t_ns + S // 2)
        values = {
            "vehicle.position": {"lat": lat, "lon": lon, "alt_amsl_m": home_ground_m + rel, "alt_rel_m": rel},
            "vehicle.attitude": {"q": q_level},
            "vehicle.velocity": {"vn": (lat_b - lat_a) * M_PER_DEG, "ve": (lon_b - lon_a) * local.east_per_deg,
                                 "vd": rel_a - rel_b},
            "gimbal.0.attitude": {"q": q_nadir, "frame": "earth"},
            "gnss.0.quality": {"fix_type": "rtk_fixed", "h_acc_m": 0.02, "v_acc_m": 0.03, "satellites": 20,
                               "hdop": 0.6},
        }
        fc = t_ns - epoch_ns
        for name, v in values.items():
            channels[name].append({"t": gps(epoch_ns, fc), "fc_boot_ns": fc, "v": v})

    waypoints = [w for w in wire if w["command"] == NAV_WAYPOINT]
    reached_at = passed_in_order(local, fixes, [{"lat_deg": w["x"] / 1e7, "lon_deg": w["y"] / 1e7}
                                                for w in waypoints], "waypoint")
    timed = [(t_ns, {"schema_version": 1, "name": "mission.item_reached",
                     "at": {"t_ns": t_ns - epoch_ns, "domain": "fc_boot", "method": "fc_arrival_bracketed",
                            "sigma_ns": MS},
                     "detail": {"seq": w["seq"]}}) for w, t_ns in zip(waypoints, reached_at, strict=True)]
    files: dict[str, tuple[str, bytes]] = {}
    for seq, shutter in enumerate(shutters, start=1):
        photo = f"photos/{seq:04d}.jpg"
        timed.append((shutter, {"schema_version": 1, "name": "capture.recorded",
                                "at": {"t_ns": shutter - epoch_ns, "domain": "fc_boot",
                                       "method": "px4_camera_trigger", "sigma_ns": MS},
                                "detail": {"seq": seq, "pose_final": False}}))
        timed.append((shutter + 1, {"schema_version": 1, "name": "capture.photo_adopted",
                                    "at": {"t_ns": 0, "domain": "companion_monotonic", "method": "unknown",
                                           "sigma_ns": None},
                                    "detail": {"file": photo, "image_index": seq, "photo_time_utc_us": None,
                                               "seq": seq, "lag_ms": 120}}))
        # The ISO differs per photo so no two photos share a hash, far below the high-ISO cap.
        files[photo] = ("capture", jpeg((1, 2000), (28, 10), 100 + seq))
    index = {"schema_version": 1, "channels": [],
             "window": {"fc_boot_epoch_ns": epoch_ns, "start_fc_boot_ns": start_fc, "end_fc_boot_ns": end_fc,
                        "start_utc_ns": epoch_ns + start_fc, "end_utc_ns": epoch_ns + end_fc}}
    files["channels/index.json"] = ("channel_index", json.dumps(index).encode())
    for name, samples in channels.items():
        files[f"channels/{name}.jsonl"] = ("channel", jsonl(samples))
    events = [e for _, e in sorted(timed, key=lambda p: p[0])]
    files["events.jsonl"] = ("events", jsonl(events))
    manifest = {
        "schema_version": 2, "sortie_id": SORTIE, "sysid": track.sysid, "generation": 1, "state": "complete",
        "close_reason": "disarm", "armed_at": gps(epoch_ns, start_fc), "disarmed_at": gps(epoch_ns, end_fc),
        "files": [{"role": role, "path": p, "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for p, (role, data) in files.items()],
    }
    return Logged(files, manifest, len(shutters), cut)


def write_sortie(stack, logged: Logged) -> None:
    """Every file in one archive, then the manifest, by which the agent lists the sortie."""
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode="w") as tar:
        for path, (_, data) in logged.files.items():
            info = tarfile.TarInfo(path)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    extract = ("import sys, tarfile; tarfile.open(fileobj=sys.stdin.buffer, mode='r|')"
               f".extractall('{SHELF}/{SORTIE}', filter='data')")
    in_agent(stack, f"mkdir -p {SHELF}/{SORTIE} && python -c \"{extract}\"", archive.getvalue()).check_returncode()
    in_agent(stack, f"cat > {SHELF}/{SORTIE}/sortie.json && chmod -R a+rwX {SHELF}/{SORTIE}",
             json.dumps(logged.manifest).encode()).check_returncode()


def bench_recorder(stack, verb: str) -> None:
    """The bench's own flight recorder writes the real flight to the shelf as a second sortie."""
    subprocess.run(["docker", "compose", "-p", stack.project, verb, "record"],
                   capture_output=True, timeout=120, check=True)


def jobs(gcs: Gcs, sysid: int) -> list[dict]:
    status, page = gcs.call("GET", f"{API}/retrievals?sysid={sysid}")
    assert status == 200, page
    return [j for j in page["jobs"] if j["sortie_id"] == SORTIE]


def landing_job(gcs: Gcs, sysid: int) -> dict:
    while True:
        landing = next((j for j in jobs(gcs, sysid) if j["trigger"] == "landing"), None)
        if landing is not None and landing["state"] == "verified":
            return landing
        assert landing is None or landing["state"] == "running", landing
        time.sleep(POLL_S)


def job_verified(gcs: Gcs, sysid: int, job_id: int) -> dict:
    while True:
        job = next(j for j in jobs(gcs, sysid) if j["id"] == job_id)
        if job["state"] == "verified":
            return job
        assert job["state"] == "running", job
        time.sleep(POLL_S)


def vehicle_row(gcs: Gcs, sysid: int) -> dict:
    status, body = gcs.call("GET", f"{API}/vehicles/{sysid}/sorties", timeout_s=CALL_S)
    assert status == 200, body
    return next(s for s in body["sorties"] if s["sortie_id"] == SORTIE)


def sortie_path(device_id: str) -> str:
    return f"{API}/sorties/{device_id}/{SORTIE}"


def judged(gcs: Gcs, device_id: str) -> dict:
    """The judgment once it is judged. `pending` is waited; anything else fails with its body."""
    while True:
        status, answer = gcs.call("GET", f"{sortie_path(device_id)}/judgment", timeout_s=CALL_S)
        assert status == 200, (status, answer)
        if answer["state"] == "judged":
            return answer
        assert answer["state"] == "pending", answer
        time.sleep(POLL_S)


def detail(gcs: Gcs, device_id: str) -> dict:
    """The sortie's detail once its facts are derived."""
    while True:
        status, view = gcs.call("GET", sortie_path(device_id), timeout_s=CALL_S)
        assert status == 200, (status, view)
        if view["facts"]["state"] == "ready":
            return view
        assert view["facts"]["state"] == "not_ready", view["facts"]
        time.sleep(POLL_S)


def flown_plan(gcs: Gcs, device_id: str) -> dict:
    status, card = gcs.call("GET", f"{sortie_path(device_id)}/flown-plan", timeout_s=CALL_S)
    assert status == 200, (status, card)
    assert card["state"] == "flown", card
    return card


def inside(ring: list, lon: float, lat: float) -> bool:
    crossings = False
    for (x1, y1), (x2, y2) in zip(ring, ring[1:] + ring[:1], strict=True):
        if (y1 > lat) != (y2 > lat) and lon < x1 + (lat - y1) * (x2 - x1) / (y2 - y1):
            crossings = not crossings
    return crossings


def covers(polygon: list, point: dict) -> bool:
    """Whether a `[lon, lat]` polygon, outer ring first, holds the point."""
    lon, lat = point["lon_deg"], point["lat_deg"]
    return inside(polygon[0], lon, lat) and not any(inside(hole, lon, lat) for hole in polygon[1:])


def check_judgment(answer: dict, logged: Logged) -> None:
    body = answer["judgment"]
    shown = {k: body.get(k) for k in ("state", "judged_grade", "reshoot_area_total", "photo_total",
                                      "held_photo_total", "terrain_dataset_id", "camera_source", "verdict")}
    assert body["state"] == "judged", shown
    assert body["judged_grade"] == "reshoot", shown
    assert body["reshoot_area_total"] >= 1, shown
    assert body["photo_total"] == logged.photos, (shown, logged.photos)
    assert body["terrain_dataset_id"] is not None, shown
    assert body["camera_source"] == "registry", shown
    cut_middle = middle([logged.cut["from"], logged.cut["to"]])
    reshoot = [area for area in body["map"]["areas"] if area["verdict"] == "reshoot"]
    assert any(covers(area["polygon"], cut_middle) for area in reshoot), \
        f"no reshoot area covers the middle of the cut line {cut_middle}: {reshoot}"


def reinspect(gcs: Gcs, device_id: str) -> dict:
    """A reinspection mission from the judgment A answered. A 409 `judgment_changed` wrote nothing, so
    the judgment is read again and the request sent again."""
    while True:
        answer = judged(gcs, device_id)
        status, made = gcs.call("POST", f"{sortie_path(device_id)}/reinspection-mission",
                                {"input_key": answer["input_key"], "vehicles": 1}, timeout_s=CALL_S)
        if status == 409 and made.get("code") == "judgment_changed":
            continue
        assert status == 201, (status, made)
        return made


def export(gcs: Gcs, device_id: str) -> bytes:
    body = json.dumps({"keys": [{"device_id": device_id, "sortie_id": SORTIE}],
                       "media": {"photos": True, "video": False}}).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}{API}/sorties/export", data=body, method="POST")
    request.add_header("Content-Type", "application/json")
    request.add_header("Cookie", gcs.cookie or "")
    try:
        with urllib.request.urlopen(request, timeout=TRANSFER_S) as response:
            status, kind, raw = response.status, response.headers.get("Content-Type", ""), response.read()
    except urllib.error.HTTPError as error:
        pytest.fail(f"export answered {error.code}: {error.read()!r}", pytrace=False)
    assert status == 200, status
    assert kind.startswith("application/zip"), kind
    return raw


def bracketed_export(gcs: Gcs, device_id: str) -> tuple[bytes, dict]:
    """An export read between two judgments with one input key, so it carried the anchors that judgment
    read, and that judgment."""
    before = judged(gcs, device_id)
    while True:
        archive = export(gcs, device_id)
        after = judged(gcs, device_id)
        if after["input_key"] == before["input_key"]:
            return archive, before
        before = after


def import_archive(gcs: Gcs, archive: bytes, accept_signer: str | None) -> tuple[int, dict]:
    query = "" if accept_signer is None else "?" + urllib.parse.urlencode({"accept_signer": accept_signer})
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}{API}/sorties/import{query}", data=archive,
                                     method="POST")
    request.add_header("Content-Type", "application/octet-stream")
    request.add_header("Cookie", gcs.cookie or "")
    try:
        with urllib.request.urlopen(request, timeout=TRANSFER_S) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    return status, json.loads(raw) if raw else {}


def no_terrain_fetch(gcs: Gcs) -> None:
    status, view = gcs.call("GET", "/api/platform/v1/settings/map")
    assert status == 200, view
    settings = view["settings"]
    settings["doc"]["terrain"]["online_fallback"] = False
    status, saved = gcs.call("PUT", "/api/platform/v1/settings/map",
                             {"base_version": view["version"], "settings": settings})
    assert status == 200, saved
    assert saved["settings"]["doc"]["terrain"]["online_fallback"] is False, saved


def differences(expected: object, got: object, path: str) -> list[str]:
    """Where two judgment bodies differ: floats beyond the tolerance, anything else at all."""
    if isinstance(expected, dict) and isinstance(got, dict):
        if expected.keys() != got.keys():
            return [f"{path}: keys {sorted(expected.keys() ^ got.keys())} on one side only"]
        return [d for key in expected for d in differences(expected[key], got[key], f"{path}.{key}")]
    if isinstance(expected, list) and isinstance(got, list):
        if len(expected) != len(got):
            return [f"{path}: {len(expected)} items, {len(got)} imported"]
        return [d for i, (e, g) in enumerate(zip(expected, got, strict=True)) for d in differences(e, g, f"{path}[{i}]")]
    numbers = (int, float)
    if (isinstance(expected, numbers) and isinstance(got, numbers) and not isinstance(expected, bool)
            and not isinstance(got, bool) and (isinstance(expected, float) or isinstance(got, float))):
        return [] if abs(expected - got) <= FLOAT_TOLERANCE else [f"{path}: {expected!r} then {got!r}"]
    if type(expected) is not type(got) or expected != got:
        return [f"{path}: {expected!r} then {got!r}"]
    return []


def node_sortie(device_id: str) -> dict:
    return {"kind": "sortie", "device_id": device_id, "sortie_id": SORTIE}


def node_revision(key: str, revision: int) -> dict:
    return {"kind": "mission_revision", "mission_key": key, "revision": revision}


@pytest.mark.parametrize("name", STACKS)
def test_a_flown_survey_is_judged_exported_and_imported_alike(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.wait_heartbeat(sysid)
    home = obs.position(sysid)
    in_agent(stack, f"rm -rf {SHELF}/{SORTIE} {SHELF}/released/{SORTIE}.json").check_returncode()

    before_int = {param: int(obs.param(sysid, param)) for param in PARAMS_INT}
    before_loss = float(obs.param(sysid, "COM_RC_LOSS_T"))
    rc = VirtualRc(stack.observer, [sysid])
    steps = Steps(name)
    a = b = None
    try:
        for param, value in PARAMS_INT.items():
            _set_px4_int(stack.observer, sysid, param, value)
        _set_px4_float(stack.observer, sysid, "COM_RC_LOSS_T", RC_LOSS_T_S)

        # C1: A paired, the camera mounted, the survey saved and uploaded.
        a = Gcs(gcs_exe, tmp_path / "a")
        a.first_admin()
        assert enroll(a, stack) == sysid
        _until(lambda: ready(a, sysid), READY_S, f"sysid {sysid} trusted with home known")
        paired_at = time.monotonic()
        camera = mount_camera(a, sysid)
        planned = plan_survey(a, home, camera)
        mission = save(a, planned["intent"])
        first = upload(a, sysid, mission["key"], mission["revision"])
        wire = [item["command"] for item in first["wire"]]
        assert DO_SET_CAM_TRIGG_DIST in wire, wire
        assert wire.count(NAV_WAYPOINT) >= 2 * LINES, wire
        steps.done("C1 survey uploaded", f"{len(planned['lines']['photos'])} photo points, {len(wire)} wire items")
        # The auto watcher's ground baseline of the companion's sorties, read at its 30 s tick.
        time.sleep(max(0.0, BASELINE_S - (time.monotonic() - paired_at)))

        # C2: the survey flies over every line endpoint in order.
        bench_recorder(stack, "stop")
        track = fly(a, obs, sysid)
        bench_recorder(stack, "start")
        flown = track.flown()
        endpoints = [p for line in lines_of(planned) for p in (line["from"], line["to"])]
        passed_in_order(Local(flown[0].lat, flown[0].lon), flown, endpoints, "line endpoint")
        steps.done("C2 flown", f"{len(flown)} fixes")

        # C3: the drone's log of it lands on the shelf; the landing job takes the judgment files.
        logged = sortie_files(track, planned, first["wire"], first["home"]["ground_amsl_m"])
        write_sortie(stack, logged)
        landing = landing_job(a, sysid)
        device_id = landing["device_id"]
        judgment_files = sorted(p for p, (role, _) in logged.files.items() if role in JUDGMENT_ROLES)
        assert landing["trigger"] == "landing", landing
        assert landing["file_count"] == len(judgment_files), (landing, judgment_files)
        assert sorted(vehicle_row(a, sysid)["held_files"]) == judgment_files, "the landing job holds no capture"
        steps.done("C3 landing job verified", f"{logged.photos} photos logged")

        # C4: an admin retrieves the rest.
        status, full = a.call("POST", f"{API}/vehicles/{sysid}/retrievals", {"sortie_id": SORTIE})
        assert status == 202, full
        job_verified(a, sysid, full["id"])
        assert vehicle_row(a, sysid)["download_state"] == "downloaded"
        status, view = a.call("GET", sortie_path(device_id), timeout_s=CALL_S)
        assert status == 200, view
        assert view["sortie"]["holding"] == "all", view["sortie"]
        steps.done("C4 photos retrieved")

        # C5: A's judgment names the cut line a reshoot zone.
        check_judgment(judged(a, device_id), logged)
        steps.done("C5 judged")

        # C6: A's detail and flown plan, kept for C10.
        a_view = detail(a, device_id)
        assert a_view["gcs_events"]["state"] == "listed", a_view["gcs_events"]
        a_plan = flown_plan(a, device_id)
        steps.done("C6 detail read")

        # C7: a reinspection mission from the judgment A answered, and its lineage.
        made = reinspect(a, device_id)
        assert made["created"] is True, made
        assert made["mission"]["revision"] == 1, made
        new_key = made["mission"]["key"]
        lineage_id = urllib.parse.quote(f"{new_key}.1", safe=".")
        status, trace = a.call("GET", f"{API}/lineage/mission_revision/{lineage_id}", timeout_s=CALL_S)
        assert status == 200, trace
        reinspects = [e for e in trace["edges"] if e["relation"] == "reinspects"]
        flew = [e for e in trace["edges"] if e["relation"] == "flew"]
        assert [(e["child"], e["parent"], e["basis"]) for e in reinspects] == [
            (node_revision(new_key, 1), node_sortie(device_id), "recorded")], trace["edges"]
        assert [(e["child"], e["parent"], e["basis"], e["recorded_at_ms"]) for e in flew] == [
            (node_sortie(device_id), node_revision(mission["key"], first["revision"]), "upload_record", None)], \
            trace["edges"]
        assert trace["ancestors"] == [{"node": node_sortie(device_id), "depth": 1},
                                      {"node": node_revision(mission["key"], first["revision"]), "depth": 2}], \
            trace["ancestors"]
        assert trace["unresolved"] == [] and trace["truncated"] is False, trace
        steps.done("C7 reinspection saved", new_key)

        # C8: the export, between two judgments with one input key, then A stops.
        archive, j1 = bracketed_export(a, device_id)
        a.stop()
        a = None
        steps.done("C8 exported", f"{len(archive)} bytes")

        # C9: B, a GCS that never saw the vehicle, on A's terrain and fetching none.
        root_b = tmp_path / "b"
        shutil.copytree(tmp_path / "a" / "var" / "terrain", root_b / "var" / "terrain")
        b = Gcs(gcs_exe, root_b)
        b.first_admin()
        no_terrain_fetch(b)
        status, refused = import_archive(b, archive, None)
        assert (status, refused.get("code")) == (409, "archive_signer_unknown"), (status, refused)
        fingerprint = refused["params"]["signer_fingerprint"]
        status, missing = b.call("GET", sortie_path(device_id))
        assert (status, missing.get("code")) == (404, "sortie_not_held"), (status, missing)
        status, imported = import_archive(b, archive, fingerprint)
        assert status == 200, imported
        assert imported["signer"] == {"fingerprint": fingerprint, "trust": "accepted"}, imported["signer"]
        assert [(r["device_id"], r["sortie_id"], r["outcome"]) for r in imported["results"]] == [
            (device_id, SORTIE, "indexed")], imported["results"]
        steps.done("C9 imported")

        # C10: B answers A's detail and flown plan.
        assert detail(b, device_id) == a_view
        assert flown_plan(b, device_id)["items"] == a_plan["items"]
        steps.done("C10 detail equal")

        # C11: B answers the judgment A answered for the anchors the export carried.
        b_judgment = judged(b, device_id)
        assert b_judgment["judgment"]["terrain_dataset_id"] is not None, "B read no ground"
        unequal = differences(j1["judgment"], b_judgment["judgment"], "judgment")
        assert not unequal, "\n".join(unequal[:40])
        steps.done("C11 judgment equal")

        # C12: the same file again changes nothing.
        status, again = import_archive(b, archive, fingerprint)
        assert status == 200, again
        assert [(r["outcome"], r["files_not_added"]) for r in again["results"]] == [("unchanged", 0)], \
            again["results"]
        assert judged(b, device_id)["input_key"] == b_judgment["input_key"]
        steps.done("C12 reimport unchanged")
    finally:
        try:
            if a is not None and obs.armed(sysid):
                command(a, sysid, "land")
            obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} landed and disarmed")
        finally:
            bench_recorder(stack, "start")
            for gcs in (a, b):
                if gcs is not None:
                    gcs.stop()
            for param, value in before_int.items():
                _set_px4_int(stack.observer, sysid, param, value)
            _set_px4_float(stack.observer, sysid, "COM_RC_LOSS_T", before_loss)
            rc.close()
