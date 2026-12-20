"""A sortie's export carries one capture record per photo, and the photos of its RTK float stretch score
a lower pose confidence than those of its RTK fixed stretch (G6-18 S1, REC-28).

The bench is enrolled and armed as in auto_retrieval_after_landing. A sortie is written onto the agent's
shelf, its manifest last while the vehicle is armed: channels for position, attitude, velocity, gimbal and GNSS quality,
a shutter log, and four photos whose EXIF holds the exposure. SITL's GNSS reports only a 3D fix, so the
GNSS quality lines the drone would log under RTK are written as they would be: rtk_fixed over the first
two photos and rtk_float over the last two. After the disarm the landing job and an admin retrieval
hold every file, and an export of the sortie is opened: `captures.jsonl` names each photo once, in
shutter order, every record places its photo in time and position and names the mission item current at
its shutter, and every float photo scores a pose
below every fixed photo's, with the reason rtk_float.
"""

from __future__ import annotations

import dataclasses
import hashlib
import io
import json
import struct
import time
import urllib.request
import zipfile

import pytest

from parity.e2e.scenarios.auto_retrieval_after_landing import (
    LANDING_S,
    MODE_S,
    READY_S,
    RETRIEVE_S,
    SHELF,
    arm,
    command,
    in_agent,
    ready,
)
from parity.e2e.scenarios.channels_and_captures import enroll
from parity.e2e.scenarios.enroll_px4_companion import (  # noqa: F401  (gcs_exe is a fixture)
    AGENT,
    Gcs,
    _until,
    gcs_exe,
)
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
SORTIE = "1-20261220T100000Z"
BASELINE_S = 40.0
S = 1_000_000_000
MS = 1_000_000
# FC boot time at the first sample, and the photos' shutters after it.
START_FC = 1_000 * S
SHUTTERS = [START_FC + (10 + 10 * i) * S for i in range(4)]
PHOTOS = [f"photos/{i + 1:04d}.jpg" for i in range(4)]
FIXES = [("rtk_fixed", 0.02, 0.03), ("rtk_fixed", 0.02, 0.03), ("rtk_float", 0.4, 0.6), ("rtk_float", 0.4, 0.6)]


def jpeg(exposure: tuple[int, int], f_number: tuple[int, int], iso: int) -> bytes:
    """A JPEG holding only an APP1 Exif segment with ExposureTime, FNumber and ISO, then EOI."""
    tags = [
        (0x829A, 5, 1, struct.pack("<II", *exposure)),
        (0x829D, 5, 1, struct.pack("<II", *f_number)),
        (0x8827, 3, 1, struct.pack("<H", iso) + b"\0\0"),
    ]
    exif_ifd = 8 + 2 + 12 + 4
    data_at = exif_ifd + 2 + 12 * len(tags) + 4
    tiff = b"II*\0" + struct.pack("<I", 8)
    tiff += struct.pack("<HHHII", 1, 0x8769, 4, 1, exif_ifd) + struct.pack("<I", 0)
    tiff += struct.pack("<H", len(tags))
    data = b""
    for tag, kind, count, value in tags:
        tiff += struct.pack("<HHI", tag, kind, count)
        if len(value) <= 4:
            tiff += value.ljust(4, b"\0")
        else:
            tiff += struct.pack("<I", data_at + len(data))
            data += value
    tiff += struct.pack("<I", 0) + data
    return b"\xff\xd8\xff\xe1" + struct.pack(">H", 2 + 6 + len(tiff)) + b"Exif\0\0" + tiff + b"\xff\xd9"


def jsonl(lines: list[dict]) -> bytes:
    return b"".join(json.dumps(line).encode() + b"\n" for line in lines)


def sortie_files(epoch_ns: int) -> dict[str, tuple[str, bytes]]:
    """Every file of the sortie by path, with its role. Channel samples every 100 ms around each shutter."""
    end_fc = SHUTTERS[-1] + 10 * S

    def stamp(fc: int) -> dict:
        return {"t_ns": epoch_ns + fc, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": MS}

    channels: dict[str, list[dict]] = {name: [] for name in (
        "vehicle.position", "vehicle.attitude", "vehicle.velocity", "gimbal.0.attitude", "gnss.0.quality",
        "mission.current")}
    for i, shutter in enumerate(SHUTTERS):
        fix, h_acc, v_acc = FIXES[i]
        for step in range(-10, 11):
            fc = shutter + step * 100 * MS
            north = (fc - START_FC) / S * 5.0
            values = {
                "vehicle.position": {"lat": 37.5 + north / 111_000, "lon": 127.0, "alt_amsl_m": 80.0, "alt_rel_m": 50.0},
                "vehicle.attitude": {"q": [1.0, 0.0, 0.0, 0.0]},
                "vehicle.velocity": {"vn": 5.0, "ve": 0.0, "vd": 0.0},
                "gimbal.0.attitude": {"q": [0.7071067811865476, 0.0, -0.7071067811865476, 0.0], "frame": "earth"},
                "gnss.0.quality": {"fix_type": fix, "h_acc_m": h_acc, "v_acc_m": v_acc, "satellites": 20, "hdop": 0.6},
                "mission.current": {"seq": i + 1},
            }
            for name, v in values.items():
                channels[name].append({"t": stamp(fc), "fc_boot_ns": fc, "v": v})

    events = []
    files: dict[str, tuple[str, bytes]] = {}
    for i, (shutter, path) in enumerate(zip(SHUTTERS, PHOTOS)):
        at = {"t_ns": shutter, "domain": "fc_boot", "method": "px4_camera_trigger", "sigma_ns": MS}
        events.append({"schema_version": 1, "name": "capture.recorded", "at": at,
                       "detail": {"seq": i + 1, "pose_final": False}})
        events.append({"schema_version": 1, "name": "capture.photo_adopted",
                       "at": {"t_ns": 0, "domain": "companion_monotonic", "method": "unknown", "sigma_ns": None},
                       "detail": {"file": path, "image_index": i + 1, "photo_time_utc_us": None, "seq": i + 1,
                                  "lag_ms": 120}})
        files[path] = ("capture", jpeg((1, 1000), (56, 10), 100))
    index = {"schema_version": 1, "channels": [],
             "window": {"fc_boot_epoch_ns": epoch_ns, "start_fc_boot_ns": START_FC, "end_fc_boot_ns": end_fc,
                        "start_utc_ns": epoch_ns + START_FC, "end_utc_ns": epoch_ns + end_fc}}
    files["channels/index.json"] = ("channel_index", json.dumps(index).encode())
    for name, lines in channels.items():
        files[f"channels/{name}.jsonl"] = ("channel", jsonl(lines))
    files["events.jsonl"] = ("events", jsonl(events))
    return files


def write_files(stack, files: dict[str, tuple[str, bytes]]) -> None:
    """The sortie's files without its manifest, which the agent does not list."""
    for path, (_, data) in files.items():
        target = f"{SHELF}/{SORTIE}/{path}"
        in_agent(stack, f"mkdir -p \"$(dirname {target})\" && cat > {target}", data).check_returncode()


def write_manifest(stack, files: dict[str, tuple[str, bytes]]) -> None:
    manifest = {
        "schema_version": 2,
        "sortie_id": SORTIE,
        "sysid": stack.sysids[0],
        "generation": 1,
        "state": "complete",
        "close_reason": "disarm",
        "files": [{"role": role, "path": path, "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for path, (role, data) in files.items()],
    }
    in_agent(stack, f"cat > {SHELF}/{SORTIE}/sortie.json && chmod -R a+rwX {SHELF}/{SORTIE}",
             json.dumps(manifest).encode()).check_returncode()


def jobs(gcs: Gcs, sysid: int) -> list[dict]:
    status, page = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
    assert status == 200, page
    return [j for j in page["jobs"] if j["sortie_id"] == SORTIE]


def landing_verified(gcs: Gcs, sysid: int) -> None:
    deadline = time.monotonic() + LANDING_S
    while not any(j["trigger"] == "landing" and j["state"] == "verified" for j in jobs(gcs, sysid)):
        if time.monotonic() >= deadline:
            _, every = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
            _, offered = gcs.call("GET", f"/api/ops/v1/vehicles/{sysid}/sorties", timeout_s=60)
            pytest.fail(f"no verified landing job within {LANDING_S:.0f} s\njobs: {every}\nsorties: {offered}\n"
                        f"stderr: {gcs._stderr()}", pytrace=False)
        time.sleep(0.5)


def verified(gcs: Gcs, sysid: int, job_id: int) -> bool:
    current = next(j for j in jobs(gcs, sysid) if j["id"] == job_id)
    assert current["state"] in ("running", "verified"), current
    return current["state"] == "verified"


def export(gcs: Gcs, device_id: str) -> bytes:
    body = json.dumps({"keys": [{"device_id": device_id, "sortie_id": SORTIE}],
                       "media": {"photos": True, "video": True}}).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{gcs.port}/api/ops/v1/sorties/export", data=body,
                                     method="POST")
    request.add_header("Content-Type", "application/json")
    request.add_header("Cookie", gcs.cookie or "")
    with urllib.request.urlopen(request, timeout=120) as response:
        assert response.status == 200
        return response.read()


@pytest.mark.parametrize("name", STACKS)
def test_an_export_carries_one_record_per_photo_and_float_scores_lower(name, sitl, observer, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    obs.wait_heartbeat(stack.sysids[0])

    in_agent(stack, f"rm -rf {SHELF}/{SORTIE} {SHELF}/released/{SORTIE}.json").check_returncode()
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        sysid = enroll(gcs, stack)
        _until(lambda: ready(gcs, sysid), READY_S, f"sysid {sysid} trusted with home known")
        time.sleep(BASELINE_S)

        epoch_ns = time.time_ns() - START_FC
        files = sortie_files(epoch_ns)
        write_files(stack, files)
        arm(gcs, obs, sysid)
        write_manifest(stack, files)
        status, answer = command(gcs, sysid, "disarm")
        assert status == 200 or answer.get("code") == "already_disarmed", answer
        obs.wait_until(lambda: not obs.armed(sysid), MODE_S, f"sysid {sysid} disarmed")

        landing_verified(gcs, sysid)
        status, full = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/retrievals", {"sortie_id": SORTIE})
        assert status == 202, full
        _until(lambda: verified(gcs, sysid, full["id"]), RETRIEVE_S, "the admin retrieval verified")

        exported = zipfile.ZipFile(io.BytesIO(export(gcs, full["device_id"])))
        manifest = json.loads(exported.read("manifest.json"))
        assert manifest["version"] == 2, manifest["version"]
        prefix = f"sorties/{full['device_id']}/{SORTIE}/g{full['generation']}/"
        sortie = json.loads(exported.read(f"{prefix}sortie.json"))
        assert sortie["context"]["captures"]["status"] == "included", sortie["context"]
        records = [json.loads(line) for line in exported.read(f"{prefix}captures.jsonl").splitlines() if line]

        assert [r["image"]["name"] for r in records] == PHOTOS, "one record per capture file, in shutter order"
        assert [r["seq"] for r in records] == list(range(len(PHOTOS)))
        for record, shutter, (fix, _, _) in zip(records, SHUTTERS, FIXES):
            assert record["trigger"] == {"kind": "camera_feedback", "fc_seq": record["seq"] + 1}, record
            assert record["time"]["source"] == "gnss_pps", record
            assert record["time"]["utc_ns"] == epoch_ns + shutter, record
            assert record["position"]["fix"] == fix, record
            assert record["position"]["h_ellipsoid_m"] > record["position"]["alt_amsl_m"], \
                "EGM2008 N over Korea is positive"
            assert record["exposure"]["shutter_s"] == 0.001, record
            assert record["plan_point"] == {"upload_id": None, "mission_seq": record["seq"] + 1}, \
                "the mission item current at the shutter; no plan was uploaded"
        fixed = [r["confidence"]["pose"] for r in records[:2]]
        floating = [r["confidence"]["pose"] for r in records[2:]]
        assert max(floating) < min(fixed), f"float {floating} below fixed {fixed}"
        assert all("rtk_float" in r["confidence"]["reasons"] for r in records[2:]), records[2:]
    finally:
        gcs.stop()
