"""A world capture with one trigger band cut lands, the field GCS analyses it, and the reshoot it asks
for flies in the same visit once an operator approves it (G6-20, REC-29, G4-34).

The bench is enrolled as in capture_records. The admin imports a world package whose only layer is an
empty building layer over the field, so the reshoot judgment knows there is nothing to clear, and
mounts the catalog's Sony a6000 on the vehicle's primary station. A nadir world capture of a site
north-east of home is planned with that camera, following the GLO-30 ground, and uploaded. A virtual
RC streams for the whole scenario, so PX4 flies its missions with RC present.

First sortie. The vehicle arms in LOITER and the operator's mission_start flies the capture from its
takeoff; the observer's position track must pass over every planned photo point. SIH has no camera,
so after the disarm the scenario writes the sortie onto the agent's shelf as the drone logs one:
channels resampled from the observed track (heights above the GCS's home ground), a shutter at each
photo point's closest approach, and one photo per shutter, except along the middle line of the grid,
where the trigger never fired. The landing job holds the judgment files, and the field analysis then
retrieves the photos, joins them and plans. The runner has no COLMAP, so the analysis plans from
Geometry alone, says so, and stays within its time budget. Its quality map counts each cell's views
as the logged footprints hold it, and the cut band, where no neighbour's footprint reaches, is a
gap. The request waits in G4-34 intake: no mission, no upload.

Second sortie. The operator plans the request and approves every kept target for this vehicle. The
approved mission is a quality guided revisit of that request with a pass over the cut band; it
uploads, the vehicle flies it, and its track passes every view pass the mission holds.
"""

from __future__ import annotations

import bisect
import dataclasses
import hashlib
import io
import json
import math
import tarfile
import threading
import time
import urllib.error
import urllib.request
import uuid

import pytest
from mission_roundtrip import _call
from mission_safety_push import UPLOADER_SYSID, _f32, _set_px4_int, mavlink, mavutil

from parity.e2e.scenarios._honesty import accepted
from parity.e2e.scenarios.auto_retrieval_after_landing import (
    MODE_S,
    READY_S,
    SHELF,
    arm,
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
from parity.observer.virtual_rc import VirtualRc
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
SORTIE = "1-20261223T090000Z"
M_PER_DEG = 111_320.0
# The site, metres north and east of home. Grid lines run north, so they lie side by side eastward.
SITE_NORTH_M = (30.0, 70.0)
SITE_EAST_M = (20.0, 80.0)
GSD_M = 0.006
# Side overlap 0.3 leaves the middle of each line seen by that line alone, so a line without photos
# leaves a gap.
TARGETS = {"gsd_m_per_px": GSD_M, "front_overlap": 0.8, "side_overlap": 0.3, "min_views": 3,
           "stereo_angle_deg": [5.0, 45.0]}
TRIGGER_M = 2.0
CAMERA_MODEL = "a6000"
# PX4 takes RC from a receiver or MANUAL_CONTROL (2), and the virtual RC is the latter. A distance
# trigger uploads only with the camera trigger set to distance over MAVLink (spec C-3, C-4).
PARAMS_INT = {"COM_RC_IN_MODE": 2, "TRIG_MODE": 4, "TRIG_INTERFACE": 3}
# The stock 0.5 s RC loss time raised as px4.toml raises it, so CI load never reads a late frame as loss.
RC_LOSS_T_S = 2.0
# Refusals while the vehicle, its companion or the terrain are still being read.
NOT_YET = {"params_not_loaded", "param_list_busy", "firmware_version_unknown", "safety_busy",
           "safety_read_failed", "safety_rally_unreadable", "mission_busy", "link_signing_pending",
           "maintenance_blocked", "home_unknown", "terrain_unknown", "profile_unresolved",
           "capture_capability_unknown", "capture_trigger_unreadable"}
# The vehicle passes a planned point within this, corners and the track's sampling included.
PASSED_M = 6.0
# Takeoff, the capture or the revisit at the default cruise speed, the return and the landing.
FLIGHT_S = 600.0
LANDING_S = 180.0
# The photo job, the join and Geometry, after the landing job verified.
ANALYSIS_S = 600.0
TERMINAL = {"planned", "not_analysable", "interrupted", "abandoned"}
# The track, not the plan, places the photos, and the ground under a cell is not the ground at home: a
# cell this close to a footprint edge, or a tenth of the footprint, is not judged.
EDGE_M = 2.0
EDGE_SHARE = 0.1
SAMPLE_S = 0.1
LOG_STEP_NS = 100 * MS


def north_east(home, north_m: float, east_m: float) -> dict:
    return {"lat_deg": home.lat + north_m / M_PER_DEG,
            "lon_deg": home.lon + east_m / (M_PER_DEG * math.cos(math.radians(home.lat)))}


def middle(points: list[dict]) -> dict:
    return {"lat_deg": sum(p["lat_deg"] for p in points) / len(points),
            "lon_deg": sum(p["lon_deg"] for p in points) / len(points)}


class Local:
    """Metres east and north of a point, flat over the few hundred metres a sortie covers."""

    def __init__(self, lat: float, lon: float) -> None:
        self.lat, self.lon = lat, lon
        self.east_per_deg = M_PER_DEG * math.cos(math.radians(lat))

    def xy(self, lat: float, lon: float) -> tuple[float, float]:
        return (lon - self.lon) * self.east_per_deg, (lat - self.lat) * M_PER_DEG

    def point(self, p: dict) -> tuple[float, float]:
        return self.xy(p["lat_deg"], p["lon_deg"])


def line_offset(local: Local, line: dict, point: tuple[float, float]) -> float:
    """How far `point` lies beside the line through `line`, metres."""
    (ax, ay), (bx, by) = local.point(line["from"]), local.point(line["to"])
    dx, dy = bx - ax, by - ay
    return abs((point[0] - ax) * dy - (point[1] - ay) * dx) / math.hypot(dx, dy)


@dataclasses.dataclass(frozen=True)
class Fix:
    t_ns: int
    lat: float
    lon: float
    rel_m: float


class Track:
    """The observer's position of one vehicle, each new GLOBAL_POSITION_INT stamped with the wall clock
    when it was first read, and the wall times of the last arm and the disarm after it."""

    def __init__(self, obs, sysid: int) -> None:
        self.obs, self.sysid = obs, sysid
        self.fixes: list[Fix] = []
        self.armed_ns: int | None = None
        self.disarmed_ns: int | None = None
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="track", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        last = None
        while not self._stop.is_set():
            now = time.time_ns()
            armed = self.obs.armed(self.sysid)
            if armed and (self.armed_ns is None or self.disarmed_ns is not None):
                self.armed_ns, self.disarmed_ns = now, None
            if not armed and self.armed_ns is not None and self.disarmed_ns is None:
                self.disarmed_ns = now
            p = self.obs.position(self.sysid)
            if p != last:
                self.fixes.append(Fix(now, p.lat, p.lon, p.relative_alt_m))
                last = p
            time.sleep(SAMPLE_S)

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=5)

    def flown(self) -> list[Fix]:
        assert self.armed_ns is not None and self.disarmed_ns is not None, "the track saw no arm and disarm"
        return [f for f in self.fixes if self.armed_ns <= f.t_ns <= self.disarmed_ns]


def _segment(xy: list[tuple[float, float]], i: int, point: tuple[float, float]) -> tuple[float, float]:
    """The distance from `point` to the track's segment `i`, and where along it the closest point lies."""
    (ax, ay), (bx, by) = xy[i], xy[i + 1]
    dx, dy = bx - ax, by - ay
    length2 = dx * dx + dy * dy
    u = 0.0 if length2 == 0 else max(0.0, min(1.0, ((point[0] - ax) * dx + (point[1] - ay) * dy) / length2))
    return math.hypot(ax + u * dx - point[0], ay + u * dy - point[1]), u


def passed_in_order(local: Local, fixes: list[Fix], points: list[dict], what: str) -> list[int]:
    """The wall time the track first passed each point, the points in flight order, each within PASSED_M.
    A pass ends once the track moves away again, so a later leg near an earlier point never counts."""
    xy = [local.xy(f.lat, f.lon) for f in fixes]
    times, start = [], 0
    for n, p in enumerate(points):
        point = local.point(p)
        best = None
        for i in range(start, len(fixes) - 1):
            d, u = _segment(xy, i, point)
            if best is None or d < best[1]:
                best = (i, d, fixes[i].t_ns + round(u * (fixes[i + 1].t_ns - fixes[i].t_ns)))
            elif best[1] <= PASSED_M and d > best[1] + 1.0:
                break
        assert best is not None and best[1] <= PASSED_M, \
            f"{what} {n} at {p} not flown over: closest {best and round(best[1], 1)} m"
        start, times = best[0], [*times, best[2]]
    return times


def passed_each(local: Local, fixes: list[Fix], points: list[dict], what: str) -> None:
    xy = [local.xy(f.lat, f.lon) for f in fixes]
    for n, p in enumerate(points):
        closest = min(_segment(xy, i, local.point(p))[0] for i in range(len(fixes) - 1))
        assert closest <= PASSED_M, f"{what} {n} at {p} not flown over: closest {closest:.1f} m"


def at_time(fixes: list[Fix], times: list[int], t_ns: int) -> tuple[float, float, float]:
    """Latitude, longitude and height above home at `t_ns`, linear between fixes."""
    i = min(max(bisect.bisect_right(times, t_ns), 1), len(fixes) - 1)
    a, b = fixes[i - 1], fixes[i]
    u = 0.0 if b.t_ns == a.t_ns else max(0.0, min(1.0, (t_ns - a.t_ns) / (b.t_ns - a.t_ns)))
    return a.lat + u * (b.lat - a.lat), a.lon + u * (b.lon - a.lon), a.rel_m + u * (b.rel_m - a.rel_m)


@dataclasses.dataclass
class Logged:
    """The sortie written onto the shelf: its photos, and the grid line whose trigger never fired."""

    photos: int
    cut: dict
    across_m: float
    line_spacing_m: float
    # Each logged photo's latitude, longitude and height above home.
    shots: list[tuple[float, float, float]]
    # The nadir footprint's east and north extent per metre of height: the image's width lies east.
    footprint_per_m: tuple[float, float]

    def offset(self, lat: float, lon: float) -> float:
        local = Local(self.cut["from"]["lat_deg"], self.cut["from"]["lon_deg"])
        return line_offset(local, self.cut, local.xy(lat, lon))

    def seen_by(self, lat: float, lon: float) -> tuple[int, int]:
        """How many logged photos surely hold the point in their footprint, and how many may."""
        local = Local(lat, lon)
        sure = may = 0
        for shot_lat, shot_lon, height in self.shots:
            east, north = (abs(d) for d in local.xy(shot_lat, shot_lon))
            half_e, half_n = (k * height / 2.0 for k in self.footprint_per_m)
            edge_e, edge_n = (EDGE_M + EDGE_SHARE * half for half in (half_e, half_n))
            sure += east < half_e - edge_e and north < half_n - edge_n
            may += east < half_e + edge_e and north < half_n + edge_n
        return sure, may

    @property
    def gap_m(self) -> float:
        """Beside the cut line no neighbour's footprint reaches: line spacing less half a footprint."""
        return self.line_spacing_m - self.across_m / 2.0


def gps(epoch_ns: int, fc: int) -> dict:
    return {"t_ns": epoch_ns + fc, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": MS}


def sortie_files(track: Track, planned: dict, camera: dict, home_ground_m: float) -> tuple[dict, dict, Logged]:
    """The sortie's files by path with their roles, its manifest, and what was logged. The FC clock
    started a minute before the arm. The join's time sigma is 21 ms plus 100 ppm of the FC clock, and a
    time error past 0.5 m scores a photo below `min_overall`: at 5 m/s that is from about 790 s on."""
    fixes = track.flown()
    times = [f.t_ns for f in fixes]
    local = Local(fixes[0].lat, fixes[0].lon)
    path = planned["step"]["path"]
    [grid] = path["passes"]
    lines = grid["lines"]
    assert len(lines) >= 3, f"a grid of at least three lines has a middle one: {len(lines)}"
    site_middle = local.point(middle(path["planned_for"]["site"]))
    cut = min(lines[1:-1], key=lambda line: line_offset(local, line, site_middle))
    across_m = grid["line_spacing_m"] / (1.0 - TARGETS["side_overlap"])

    shutters = passed_in_order(local, fixes, planned["photos"], "photo point")
    kept = [(t, p) for t, p in zip(shutters, planned["photos"], strict=True)
            if min(lines, key=lambda line: line_offset(local, line, local.point(p))) is not cut]
    assert 0 < len(kept) < len(shutters), "the cut line had photos, and the others keep theirs"

    start_fc = 60 * S
    epoch_ns = track.armed_ns - start_fc
    end_fc = track.disarmed_ns - epoch_ns
    q_level = [1.0, 0.0, 0.0, 0.0]
    # Straight down, the image's width across the north-going lines.
    q_nadir = [math.sqrt(0.5), 0.0, -math.sqrt(0.5), 0.0]
    channels: dict[str, list[dict]] = {name: [] for name in (
        "vehicle.position", "vehicle.attitude", "vehicle.velocity", "gimbal.0.attitude", "gnss.0.quality")}
    first, last = kept[0][0] - 2 * S, kept[-1][0] + 2 * S
    for t_ns in range(max(first, track.armed_ns), min(last, track.disarmed_ns), LOG_STEP_NS):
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

    events = []
    files: dict[str, tuple[str, bytes]] = {}
    for seq, (shutter, _) in enumerate(kept, start=1):
        photo = f"photos/{seq:04d}.jpg"
        events.append({"schema_version": 1, "name": "capture.recorded",
                       "at": {"t_ns": shutter - epoch_ns, "domain": "fc_boot", "method": "px4_camera_trigger",
                              "sigma_ns": MS},
                       "detail": {"seq": seq, "pose_final": False}})
        events.append({"schema_version": 1, "name": "capture.photo_adopted",
                       "at": {"t_ns": 0, "domain": "companion_monotonic", "method": "unknown", "sigma_ns": None},
                       "detail": {"file": photo, "image_index": seq, "photo_time_utc_us": None, "seq": seq,
                                  "lag_ms": 120}})
        # The ISO differs per photo so no two photos share a hash, far below the high-ISO cap.
        files[photo] = ("capture", jpeg((1, 2000), (28, 10), 100 + seq))
    index = {"schema_version": 1, "channels": [],
             "window": {"fc_boot_epoch_ns": epoch_ns, "start_fc_boot_ns": start_fc, "end_fc_boot_ns": end_fc,
                        "start_utc_ns": epoch_ns + start_fc, "end_utc_ns": epoch_ns + end_fc}}
    files["channels/index.json"] = ("channel_index", json.dumps(index).encode())
    for name, samples in channels.items():
        files[f"channels/{name}.jsonl"] = ("channel", jsonl(samples))
    files["events.jsonl"] = ("events", jsonl(events))
    manifest = {
        "schema_version": 2, "sortie_id": SORTIE, "sysid": track.sysid, "generation": 1, "state": "complete",
        "close_reason": "disarm", "armed_at": gps(epoch_ns, start_fc), "disarmed_at": gps(epoch_ns, end_fc),
        "files": [{"role": role, "path": p, "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for p, (role, data) in files.items()],
    }
    shots = [at_time(fixes, times, shutter) for shutter, _ in kept]
    footprint = (camera["sensor_width_m"] / camera["focal_length_m"],
                 camera["sensor_height_m"] / camera["focal_length_m"])
    return files, manifest, Logged(len(kept), cut, across_m, grid["line_spacing_m"], shots, footprint)


def write_sortie(stack, files: dict[str, tuple[str, bytes]], manifest: dict) -> None:
    """Every file in one archive, then the manifest, by which the agent lists the sortie."""
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode="w") as tar:
        for path, (_, data) in files.items():
            info = tarfile.TarInfo(path)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    extract = ("import sys, tarfile; tarfile.open(fileobj=sys.stdin.buffer, mode='r|')"
               f".extractall('{SHELF}/{SORTIE}', filter='data')")
    in_agent(stack, f"mkdir -p {SHELF}/{SORTIE} && python -c \"{extract}\"", archive.getvalue()).check_returncode()
    in_agent(stack, f"cat > {SHELF}/{SORTIE}/sortie.json && chmod -R a+rwX {SHELF}/{SORTIE}",
             json.dumps(manifest).encode()).check_returncode()


def world_package(lat: float, lon: float) -> bytes:
    """A `gcs` package over the field whose one layer names no building."""
    buildings = b'{"type":"FeatureCollection","features":[]}'
    sha256 = hashlib.sha256(buildings).hexdigest()
    d = 0.01
    manifest = {
        "format": "simi-world", "version": 1,
        "world": {"world_id": "sitl-field", "version": 1},
        "profile": {"type": "gcs"},
        "frame": {"origin": {"lat": lat, "lon": lon, "h_ellipsoid_m": 30.0}, "axes": "enu", "unit": "metre"},
        "extent": [{"lat": lat - d, "lon": lon - d}, {"lat": lat - d, "lon": lon + d},
                   {"lat": lat + d, "lon": lon + d}, {"lat": lat + d, "lon": lon - d}],
        "artifacts": [{
            "id": "buildings", "kind": {"type": "buildings"}, "schema": 1, "sha256": sha256, "size": len(buildings),
            "storage": {"type": "embedded", "path": f"blobs/sha256/{sha256}"},
            "crs": {"horizontal": {"epsg": 4326}, "vertical": "egm2008"}, "depends_on": [],
        }],
        "licenses": [{"code": "LicenseRef-simi-internal", "source_url": "https://example.invalid/simi/sitl",
                      "checked_at": "2026-12-23"}],
    }
    archive = io.BytesIO()
    with tarfile.open(fileobj=archive, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name, data in (("manifest.json", json.dumps(manifest).encode()), (f"blobs/sha256/{sha256}", buildings)):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return archive.getvalue()


def import_package(gcs: Gcs, archive: bytes) -> dict:
    boundary = uuid.uuid4().hex
    body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"field.simiworld\"\r\n"
            "Content-Type: application/octet-stream\r\n\r\n").encode() + archive + f"\r\n--{boundary}--\r\n".encode()
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}/api/ops/v1/world-packages", data=body,
                                     method="POST")
    request.add_header("Content-Type", f"multipart/form-data; boundary={boundary}")
    request.add_header("Cookie", gcs.cookie or "")
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read()
    answer = json.loads(raw)
    assert status == 201, (status, answer)
    return answer


def mount_camera(gcs: Gcs, sysid: int) -> dict:
    """Mounts the catalog's a6000 on the primary station. Its camera spec."""
    status, parts = gcs.call("GET", "/api/catalog/v1/parts?kind=camera")
    assert status == 200, parts
    [part] = [p for p in parts if p["vendor"] == "Sony" and p["model_name"].startswith(CAMERA_MODEL)]
    status, unit = gcs.call("POST", "/api/fleet/v1/payload-units", {"part": part["part"], "serial": None, "notes": ""})
    assert status == 200, unit
    status, mounted = gcs.call("POST", f"/api/fleet/v1/vehicles/{sysid}/mounts",
                               {"station": "primary", "unit": unit["id"]})
    assert status == 200, mounted
    return part["spec"]["camera"]


def intent(home, camera: dict) -> dict:
    (south, north), (west, east) = SITE_NORTH_M, SITE_EAST_M
    return {
        "site": [north_east(home, n, e) for n, e in ((south, west), (south, east), (north, east), (north, west))],
        "profiles": [{"kind": "nadir", "angle_deg": 0.0}],
        "altitude": {"kind": "terrain_follow", "clearance_ratio": 0.2, "max_spacing_m": 30.0},
        "camera": {"label": f"Sony {CAMERA_MODEL}", "sensor_width_mm": round(camera["sensor_width_m"] * 1000, 6),
                   "sensor_height_mm": round(camera["sensor_height_m"] * 1000, 6),
                   "focal_length_mm": round(camera["focal_length_m"] * 1000, 6),
                   "image_width_px": camera["image_width_px"], "image_height_px": camera["image_height_px"]},
        "trigger": {"kind": "distance", "m": TRIGGER_M},
        "exposure": {"shutter_max_s": 0.002, "iso_max": 800},
        "targets": TARGETS,
        "ground_checks": [],
    }


def plan_capture(gcs: Gcs, home, camera: dict) -> dict:
    """The planned capture once the ground under the site is on this PC."""
    body = {"intent": intent(home, camera), "home": north_east(home, 0.0, 0.0)}
    deadline = time.monotonic() + READY_S
    while True:
        status, planned = _call(gcs, "POST", "/api/ops/v1/missions/world-capture", body)
        assert status == 200, planned
        if planned["outcome"] == "planned":
            return planned
        assert {issue["code"] for issue in planned["issues"]} <= {"terrain_unknown"}, planned
        assert time.monotonic() < deadline, f"the site's ground unknown for {READY_S:.0f} s: {planned}"
        time.sleep(2.0)


def save(gcs: Gcs, name: str, capture_step: dict) -> str:
    plan = {
        "version": 1, "name": name, "fences": [], "safety": {"rtl_alt_m": 40.0},
        "head": [{"id": "takeoff", "item": {"kind": "takeoff", "alt": {"m": 20.0, "frame": "relative"}}},
                 {"id": "capture", "item": {"kind": "intent", "intent": {"kind": "world_capture", **capture_step}}}],
        "lanes": [], "tail": [{"id": "end", "item": {"kind": "rtl"}}],
    }
    status, mission = gcs.call("POST", "/api/ops/v1/missions", {"folder": None, "plan": plan})
    assert status == 200, mission
    return mission["key"]


def upload(gcs: Gcs, sysid: int, key: str, revision: int) -> dict:
    """The upload's record once the vehicle, its companion and the ground are read. A safety warning
    the server asks to acknowledge is acknowledged."""
    acks: list[str] = []
    deadline = time.monotonic() + READY_S
    while True:
        body = {"library_key": key, "revision": revision, "link_loss": {"action": "off"},
                "confirm_link_loss": "off", "airspace_unverified_ack": True, "ack_warnings": acks}
        status, answer = _call(gcs, "POST", f"/api/ops/v1/vehicles/{sysid}/mission", body)
        if status == 200:
            assert answer["outcome"] == {"state": "uploaded"}, answer["outcome"]
            return answer
        if answer.get("code") == "warning_ack_required" and not acks:
            acks = list(answer["params"]["warnings"])
            continue
        assert answer.get("code") in NOT_YET, (status, answer)
        assert time.monotonic() < deadline, f"upload refused for {READY_S:.0f} s: {answer}"
        time.sleep(2.0)


def uploads(gcs: Gcs, sysid: int) -> list[dict]:
    status, records = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/mission/uploads?limit=20")
    assert status == 200, records
    return records


def fly(gcs: Gcs, obs, sysid: int) -> Track:
    """The operator's start (spec A-11): arms in LOITER, then a mission_start from the takeoff, and waits
    for the landing. PX4 armed in MISSION would go on from the item the last mission ended at."""
    accepted(gcs, sysid, {"verb": "set_mode", "mode": "LOITER"}, obs)
    obs.wait_until(lambda: "LOITER" in obs.mode(sysid), MODE_S, f"sysid {sysid} in LOITER")
    track = Track(obs, sysid)
    try:
        arm(gcs, obs, sysid)
        start(gcs, obs, sysid)
        obs.wait_until(lambda: "MISSION" in obs.mode(sysid), MODE_S, f"sysid {sysid} in MISSION")
        obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} flew its mission and disarmed")
        _until(lambda: track.disarmed_ns is not None, 5.0, "the track saw the disarm")
    finally:
        track.stop()
    if max(f.rel_m for f in track.flown()) <= 20.0:
        pytest.fail(f"sysid {sysid} started its mission and disarmed without taking off.\n"
                    f"vehicle said: {said(gcs, sysid)}\non board: {on_board(obs, sysid)}\n"
                    f"mission current: {obs.mission_current(sysid)[-5:]}", pytrace=False)
    return track


def start(gcs: Gcs, obs, sysid: int) -> None:
    """A mission_start from item 0, the takeoff, right after the arm. PX4 disarms a vehicle that does not
    take off soon after its arm; a start that finds it so arms it again, once."""
    body = {"verb": "mission_start", "first_item": 0}
    for again in (True, False):
        status, answer = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/commands", body)
        if status == 200:
            assert answer["confirmed_by"] in ("ack", "telemetry"), answer
            return
        assert again and (status, answer.get("code")) == (409, "disarmed"), (status, answer)
        arm(gcs, obs, sysid)


def said(gcs: Gcs, sysid: int) -> list[str]:
    """The vehicle's last STATUSTEXT lines the GCS logged, oldest first."""
    status, page = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/messages?limit=40")
    if status != 200:
        return [f"{status} {page}"]
    return [f"{m['severity']}: {m['text']}" for m in reversed(page["messages"])]


def on_board(obs, sysid: int) -> list[tuple]:
    """The mission the vehicle holds: seq, command, frame, z."""
    return [(i.seq, i.command, i.frame, round(i.z, 1)) for i in obs.mission_items(sysid)]


def jobs(gcs: Gcs, sysid: int) -> list[dict]:
    status, page = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
    assert status == 200, page
    return [j for j in page["jobs"] if j["sortie_id"] == SORTIE]


def landing_job(gcs: Gcs, sysid: int) -> dict:
    deadline = time.monotonic() + LANDING_S
    while True:
        landing = next((j for j in jobs(gcs, sysid) if j["trigger"] == "landing"), None)
        if landing is not None and landing["state"] == "verified":
            return landing
        assert landing is None or landing["state"] == "running", landing
        if time.monotonic() >= deadline:
            pytest.fail(f"no verified landing job of {SORTIE} within {LANDING_S:.0f} s: {landing}\n"
                        f"stderr: {gcs._stderr()}", pytrace=False)
        time.sleep(1.0)


def analysis_of(gcs: Gcs, sysid: int, device_id: str) -> dict:
    deadline = time.monotonic() + ANALYSIS_S
    while True:
        status, analysis = gcs.call("GET", f"/api/ops/v1/sorties/{device_id}/{SORTIE}/field-analysis", timeout_s=60)
        if status == 200 and analysis["state"] in TERMINAL:
            return analysis
        assert status == 200 or (status, analysis["code"]) == (404, "field_analysis_not_found"), (status, analysis)
        if time.monotonic() >= deadline:
            shown = {k: v for k, v in analysis.items() if k != "quality_map"}
            pytest.fail(f"the field analysis of {SORTIE} did not end within {ANALYSIS_S:.0f} s: {shown}\n"
                        f"jobs: {jobs(gcs, sysid)}\nstderr: {gcs._stderr()}", pytrace=False)
        time.sleep(2.0)


def check_quality_map(qm: dict, logged: Logged) -> None:
    """Every photo counted, and each cell's views as the logged footprints hold it: no more views than
    photos may see it, a gap where none can, and no lack where at least `min_views` surely do. The
    cut band, beside the cut line where no neighbour's footprint reaches, holds such gaps."""
    assert qm["counted"] == logged.photos and qm["skipped"] == [], (qm["counted"], qm["skipped"])
    assert qm["stages"] == ["geometry"], qm["stages"]
    band = lacking = 0
    for cell in qm["cells"]:
        lat, lon = cell["at"]["lat"], cell["at"]["lon"]
        sure, may = logged.seen_by(lat, lon)
        kinds = {reason["kind"] for reason in cell["reasons"]}
        where = f"{logged.offset(lat, lon):.1f} m beside the cut line, {sure} sure and {may} possible views"
        assert cell["views"] <= may, f"{where}: {cell}"
        if may == 0:
            assert cell["views"] == 0 and "gap" in kinds, f"{where}: {cell}"
            band += logged.offset(lat, lon) < logged.gap_m
        elif sure >= TARGETS["min_views"]:
            assert cell["views"] >= TARGETS["min_views"], f"{where}: {cell}"
            assert not kinds & {"gap", "few_views"}, f"{where}: {cell}"
        lacking += bool(kinds & {"gap", "few_views"})
    assert band > 0, "the cut band holds cells no logged photo sees"
    print(f"quality map: {len(qm['cells'])} cells, {band} unseen in the cut band, {lacking} lacking views")


@pytest.mark.parametrize("name", STACKS)
def test_field_reshoot_flies_in_the_same_visit(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.wait_heartbeat(sysid)
    home = obs.position(sysid)
    in_agent(stack, f"rm -rf {SHELF}/{SORTIE} {SHELF}/released/{SORTIE}.json").check_returncode()

    before_int = {param: int(obs.param(sysid, param)) for param in PARAMS_INT}
    before_loss = float(obs.param(sysid, "COM_RC_LOSS_T"))
    rc = VirtualRc(stack.observer, [sysid])
    gcs = None
    try:
        for param, value in PARAMS_INT.items():
            _set_px4_int(stack.observer, sysid, param, value)
        _set_px4_float(stack.observer, sysid, "COM_RC_LOSS_T", RC_LOSS_T_S)
        gcs = Gcs(gcs_exe, tmp_path)
        gcs.first_admin()
        assert enroll(gcs, stack) == sysid
        _until(lambda: ready(gcs, sysid), READY_S, f"sysid {sysid} trusted with home known")
        paired_at = time.monotonic()
        package = import_package(gcs, world_package(home.lat, home.lon))
        camera = mount_camera(gcs, sysid)
        planned = plan_capture(gcs, home, camera)
        key = save(gcs, "field reshoot", planned["step"])
        first = upload(gcs, sysid, key, 1)
        assert [m["profiles"] for m in first["capture"]] == [["nadir"]], first["capture"]
        print(f"{name}: package {package['id']}, {len(planned['photos'])} photos planned on "
              f"{len(planned['step']['path']['passes'][0]['lines'])} lines")
        # The auto watcher's ground baseline of the companion's sorties, read at its 30 s tick.
        time.sleep(max(0.0, BASELINE_S - (time.monotonic() - paired_at)))

        # First sortie: the capture flies, and the drone's log of it lacks the cut line's photos.
        track = fly(gcs, obs, sysid)
        files, manifest, logged = sortie_files(track, planned, camera, first["home"]["ground_amsl_m"])
        write_sortie(stack, files, manifest)
        device_id = landing_job(gcs, sysid)["device_id"]

        analysis = analysis_of(gcs, sysid, device_id)
        assert analysis["state"] == "planned", {k: v for k, v in analysis.items() if k != "quality_map"}
        assert (analysis["trigger"], analysis["mode"], analysis["machine"]) == ("auto", "full", "cpu"), analysis
        assert analysis["sorties"] == [{"device_id": device_id, "sortie_id": SORTIE, "generation": 1}], analysis
        # No COLMAP on this machine: Geometry alone, said so, within the budget.
        assert [stage["stage"] for stage in analysis["stages"]] == ["geometry"], analysis["stages"]
        assert "colmap_missing" in analysis["notes"], analysis["notes"]
        spent_ms = sum(stage["elapsed_ms"] for stage in analysis["stages"])
        assert spent_ms <= analysis["budget_s"] * 1000, f"{spent_ms} ms over the {analysis['budget_s']} s budget"
        check_quality_map(analysis["quality_map"], logged)
        request = analysis["request"]
        assert request is not None and request["targets"] > 0, request
        assert (request["round"], request["refusal"]) == (1, None), request
        assert request["intake"] in ("received", "planned"), request

        # The request waits for an operator: nothing new in the library, nothing new on the vehicle.
        status, library = gcs.call("GET", "/api/ops/v1/missions")
        assert status == 200, library
        assert [m["key"] for m in library["missions"]] == [key], library
        assert uploads(gcs, sysid)[0]["id"] == first["id"], "no upload before an approval"

        status, plan = gcs.call("GET", f"/api/ops/v1/reshoot-requests/{request['id']}/plan", timeout_s=120)
        assert status == 200, plan
        assert plan["request"] == request["id"] and plan["kept"], plan
        assert plan["needs_altitude_approval"] == [], plan["needs_altitude_approval"]
        status, approval = gcs.call("POST", f"/api/ops/v1/reshoot-requests/{request['id']}/approve",
                                    {"sysid": sysid, "accepted": plan["kept"]}, timeout_s=120)
        assert status == 200, approval
        assert (approval["sysid"], approval["accepted"]) == (sysid, plan["kept"]), approval

        # Second sortie: the approved revisit of this visit's request, with a pass over the cut band.
        mission = approval["mission"]
        status, revision = gcs.call("GET", f"/api/ops/v1/missions/{mission['key']}/revisions/{mission['revision']}")
        assert status == 200, revision
        [step] = [s["item"]["intent"] for s in revision["plan"]["head"] if s["item"]["kind"] == "intent"]
        assert step["kind"] == "world_capture", step
        assert step["intent"]["profiles"] == [{"kind": "quality_guided_revisit", "request": request["id"]}], step
        views = [middle([line["from"], line["to"]]) for p in step["path"]["passes"] for line in p["lines"]]
        south, north = (north_east(home, n, 0.0)["lat_deg"] for n in SITE_NORTH_M)
        assert any(logged.offset(v["lat_deg"], v["lon_deg"]) < logged.gap_m and south <= v["lat_deg"] <= north
                   for v in views), f"no view pass over the cut band: {views}"
        second = upload(gcs, sysid, mission["key"], mission["revision"])
        assert (second["library_key"], second["revision"]) == (mission["key"], mission["revision"]), second
        assert [m["profiles"] for m in second["capture"]] == [["quality_guided_revisit"]], second["capture"]

        revisit = fly(gcs, obs, sysid).flown()
        passed_each(Local(revisit[0].lat, revisit[0].lon), revisit, views, "view pass")
        print(f"{name}: {request['targets']} targets from {logged.photos} photos; the revisit flew "
              f"{len(views)} view passes")
    finally:
        try:
            if gcs is not None and obs.armed(sysid):
                command(gcs, sysid, "land")
            obs.wait_until(lambda: not obs.armed(sysid), FLIGHT_S, f"sysid {sysid} landed and disarmed")
        finally:
            if gcs is not None:
                gcs.stop()
            for param, value in before_int.items():
                _set_px4_int(stack.observer, sysid, param, value)
            _set_px4_float(stack.observer, sysid, "COM_RC_LOSS_T", before_loss)
            rc.close()


def _set_px4_float(url: str, sysid: int, name: str, value: float) -> None:
    """PARAM_SET of a REAL32 until PARAM_VALUE shows it, as `_set_px4_int` does for an INT32."""
    conn = mavutil.mavlink_connection(url, source_system=UPLOADER_SYSID,
                                      source_component=mavlink.MAV_COMP_ID_MISSIONPLANNER)
    try:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            conn.mav.param_set_send(sysid, mavlink.MAV_COMP_ID_AUTOPILOT1, name.encode(), value,
                                    mavlink.MAV_PARAM_TYPE_REAL32)
            answered = time.monotonic() + 2.0
            while time.monotonic() < answered:
                msg = conn.recv_match(type="PARAM_VALUE", blocking=True, timeout=0.5)
                if (msg is not None and msg.get_srcSystem() == sysid and msg.param_id == name
                        and _f32(msg.param_value) == _f32(value)):
                    return
        pytest.fail(f"sysid {sysid}: {name} not set to {value}", pytrace=False)
    finally:
        conn.close()
