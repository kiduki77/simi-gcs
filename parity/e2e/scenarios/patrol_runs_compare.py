"""Two runs of one patrol route compare point by point, each point with one photo per run (G6-16, MIS-42).

The bench is enrolled as in capture_records. An operator saves a plan whose one step is a patrol of
two points north and east of home, one lap, each point dwelling, and uploads it. The record's
`patrol_map` names the seqs of each point's waypoint and dwell. Twice, the vehicle is armed while a
sortie is written onto the agent's shelf as the drone logs a flight of that patrol: its manifest
names the arm and the disarm in GPS UTC, `channels/index.json` names the FC boot epoch, and
`events.jsonl` holds a MISSION_ITEM_REACHED on the FC boot clock for each mapped seq and, inside each
point's dwell, a `capture.recorded` shutter with its photo. The SITL vehicle does not fly: patrol
photo actions are refused on SITL, so the shelf carries what a flight would log. After each disarm a
landing job and an admin retrieval hold every file. Both sorties list as runs of the route, judged
with nothing missed, and their comparison gives each point two photos, one per run.
"""

from __future__ import annotations

import dataclasses
import hashlib
import json
import time
import urllib.parse

import pytest
from mission_roundtrip import _north_east, _plan, _save, _step, _upload_when_ready
from mission_safety_push import _set_px4_int

from parity.e2e.scenarios.auto_retrieval_after_landing import (
    MODE_S,
    READY_S,
    RETRIEVE_S,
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
from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n == "px4-companion"]
SORTIES = ["1-20261221T100000Z", "1-20261221T110000Z"]
# North and east of home, metres.
POINTS = {"gate": (30.0, 0.0), "roof": (30.0, 30.0)}
ALT_M = 20.0
DWELL_S = 5
# The logged flight on the FC boot clock: armed at START_FC, each point reached STEP_S after the one
# before, its shutter two seconds into its dwell, disarmed at END_FC.
START_FC = 1_000 * S
STEP_S = 10
END_FC = START_FC + (10 + STEP_S * len(POINTS)) * S
# The bench's PX4 takes RC from MANUAL_CONTROL only (1), where a lost transmitter is never noticed,
# so the safety judgment refuses a mission. 2 also takes a receiver, which the judgment accepts.
RC_IN_MODE = 2
# The derived cache fills after a retrieval, on its own schedule.
FILL_S = 120.0
LANDING_S = 60.0


def patrol(lat: float, lon: float) -> dict:
    points = []
    for point_id, (north_m, east_m) in POINTS.items():
        p_lat, p_lon = _north_east(lat, lon, north_m, east_m)
        points.append({"id": point_id, "position": {"lat_deg": p_lat, "lon_deg": p_lon},
                       "alt": {"m": ALT_M, "frame": "relative"}, "dwell_s": DWELL_S, "actions": []})
    return _step("patrol", {"kind": "intent", "intent": {
        "kind": "patrol", "points": points, "repeat": {"kind": "times", "laps": 1}, "speed_mps": None,
    }})


def fc_boot(fc: int) -> dict:
    return {"t_ns": fc, "domain": "fc_boot", "method": "fc_arrival_bracketed", "sigma_ns": MS}


def sortie_files(epoch_ns: int, seqs: dict[str, list[int]], run: int) -> dict[str, tuple[str, bytes]]:
    """Every file of run `run`'s sortie by path, with its role: each point's waypoint reached, a photo
    two seconds later, then its dwell reached."""
    events: list[tuple[int, dict]] = []
    files: dict[str, tuple[str, bytes]] = {}
    for i, (point_id, point_seqs) in enumerate(seqs.items()):
        arrival = START_FC + (10 + STEP_S * i) * S
        for n, seq in enumerate(point_seqs):
            events.append((arrival + n * DWELL_S * S, {"schema_version": 1, "name": "mission.item_reached",
                                                       "at": fc_boot(arrival + n * DWELL_S * S),
                                                       "detail": {"seq": seq}}))
        shutter = arrival + 2 * S
        path = photo(run, point_id)
        events.append((shutter, {"schema_version": 1, "name": "capture.recorded", "at": fc_boot(shutter),
                                 "detail": {"seq": i + 1, "pose_final": False}}))
        events.append((shutter + 1, {"schema_version": 1, "name": "capture.photo_adopted",
                                     "at": {"t_ns": 0, "domain": "companion_monotonic", "method": "unknown",
                                            "sigma_ns": None},
                                     "detail": {"file": path, "image_index": i + 1, "photo_time_utc_us": None,
                                                "seq": i + 1, "lag_ms": 120}}))
        files[path] = ("capture", jpeg((1, 1000), (56, 10), 100 + run))
    events.sort(key=lambda event: event[0])
    index = {"schema_version": 1, "channels": [],
             "window": {"fc_boot_epoch_ns": epoch_ns, "start_fc_boot_ns": START_FC, "end_fc_boot_ns": END_FC,
                        "start_utc_ns": epoch_ns + START_FC, "end_utc_ns": epoch_ns + END_FC}}
    files["channels/index.json"] = ("channel_index", json.dumps(index).encode())
    files["events.jsonl"] = ("events", jsonl([line for _, line in events]))
    return files


def photo(run: int, point_id: str) -> str:
    return f"photos/{run}-{point_id}.jpg"


def write_sortie(stack, sortie: str, files: dict[str, tuple[str, bytes]]) -> None:
    """The sortie's files without its manifest, which the agent does not list."""
    for path, (_, data) in files.items():
        target = f"{SHELF}/{sortie}/{path}"
        in_agent(stack, f"mkdir -p \"$(dirname {target})\" && cat > {target}", data).check_returncode()


def write_manifest(stack, sortie: str, epoch_ns: int, files: dict[str, tuple[str, bytes]]) -> None:
    def gps(fc: int) -> dict:
        return {"t_ns": epoch_ns + fc, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": MS}

    manifest = {
        "schema_version": 2,
        "sortie_id": sortie,
        "sysid": stack.sysids[0],
        "generation": 1,
        "state": "complete",
        "close_reason": "disarm",
        "armed_at": gps(START_FC),
        "disarmed_at": gps(END_FC),
        "files": [{"role": role, "path": path, "sha256": hashlib.sha256(data).hexdigest(), "bytes": len(data)}
                  for path, (role, data) in files.items()],
    }
    in_agent(stack, f"cat > {SHELF}/{sortie}/sortie.json && chmod -R a+rwX {SHELF}/{sortie}",
             json.dumps(manifest).encode()).check_returncode()


def jobs(gcs: Gcs, sysid: int, sortie: str) -> list[dict]:
    status, page = gcs.call("GET", f"/api/ops/v1/retrievals?sysid={sysid}")
    assert status == 200, page
    return [j for j in page["jobs"] if j["sortie_id"] == sortie]


def landing_verified(gcs: Gcs, sysid: int, sortie: str) -> bool:
    return any(j["trigger"] == "landing" and j["state"] == "verified" for j in jobs(gcs, sysid, sortie))


def retrieved(gcs: Gcs, sysid: int, sortie: str, job_id: int) -> bool:
    current = next(j for j in jobs(gcs, sysid, sortie) if j["id"] == job_id)
    assert current["state"] in ("running", "verified"), current
    return current["state"] == "verified"


def fly(gcs: Gcs, stack, obs, sysid: int, sortie: str, seqs: dict[str, list[int]], run: int) -> str:
    """Arms, logs the run's sortie on the shelf, disarms, and retrieves every file. Its device id."""
    in_agent(stack, f"rm -rf {SHELF}/{sortie} {SHELF}/released/{sortie}.json").check_returncode()
    # The logged flight ends now, after the upload finished.
    epoch_ns = time.time_ns() - END_FC
    files = sortie_files(epoch_ns, seqs, run)
    write_sortie(stack, sortie, files)
    arm(gcs, obs, sysid)
    write_manifest(stack, sortie, epoch_ns, files)
    status, answer = command(gcs, sysid, "disarm")
    assert status == 200 or answer.get("code") == "already_disarmed", answer
    obs.wait_until(lambda: not obs.armed(sysid), MODE_S, f"sysid {sysid} disarmed")
    _until(lambda: landing_verified(gcs, sysid, sortie), LANDING_S, f"the landing job of {sortie} verified")
    status, full = gcs.call("POST", f"/api/ops/v1/vehicles/{sysid}/retrievals", {"sortie_id": sortie})
    assert status == 202, full
    _until(lambda: retrieved(gcs, sysid, sortie, full["id"]), RETRIEVE_S, f"the admin retrieval of {sortie}")
    return full["device_id"]


def judged_runs(gcs: Gcs, key: str) -> list[dict] | None:
    """The runs of the shelf's sorties, once both list and are derived. The companion's recorder logs
    its own sortie of each arm, which flew the patrol's upload too and lists as a run once the landing
    retrieval holds it, sooner or later than these: it is left out."""
    status, page = gcs.call("GET", f"/api/ops/v1/patrols/{key}/runs")
    assert status == 200, page
    runs = [run for run in page["runs"] if run["sortie"]["sortie_id"] in SORTIES]
    if len(runs) < len(SORTIES) or any(run["verdict"]["state"] == "not_ready" for run in runs):
        return None
    return runs


@pytest.mark.parametrize("name", STACKS)
def test_two_runs_of_a_patrol_compare_with_one_photo_per_point_each(name, sitl, observer, gcs_exe, tmp_path):
    stack = dataclasses.replace(sitl(name), agent=AGENT)
    obs = observer(stack)
    sysid = stack.sysids[0]
    obs.wait_heartbeat(sysid)
    home = obs.position(sysid)
    rc_in_mode = int(obs.param(sysid, "COM_RC_IN_MODE"))
    _set_px4_int(stack.observer, sysid, "COM_RC_IN_MODE", RC_IN_MODE)

    gcs = Gcs(gcs_exe, tmp_path)
    try:
        gcs.first_admin()
        assert enroll(gcs, stack) == sysid
        _until(lambda: ready(gcs, sysid), READY_S, f"sysid {sysid} trusted with home known")
        key = _save(gcs, _plan("patrol runs", [patrol(home.lat, home.lon)]))
        record = _upload_when_ready(gcs, sysid, key)
        assert record["outcome"] == {"state": "uploaded"}, record["outcome"]
        seqs: dict[str, list[int]] = {point_id: [] for point_id in POINTS}
        for entry in record["patrol_map"]["entries"]:
            seqs[entry["point_id"]].append(entry["seq"])
        assert all(len(point_seqs) == 2 for point_seqs in seqs.values()), \
            f"each point is a waypoint and a dwell: {record['patrol_map']}"
        # The auto watcher's ground baseline of the companion's sorties, read at its 30 s tick. The
        # first logged flight starts after the upload finished.
        time.sleep(max(BASELINE_S, (END_FC - START_FC) / S))

        devices = [fly(gcs, stack, obs, sysid, sortie, seqs, run) for run, sortie in enumerate(SORTIES, 1)]
        device = devices[0]
        assert devices == [device, device], devices

        runs = None

        def filled() -> bool:
            nonlocal runs
            runs = judged_runs(gcs, key)
            return runs is not None

        _until(filled, FILL_S, "both sorties derived")
        assert [run["sortie"]["sortie_id"] for run in runs] == SORTIES[::-1], runs
        for run in runs:
            assert run["verdict"] == {"state": "judged"}, run
            assert (run["visited"], run["missed"]) == (len(POINTS), 0), run
            assert run["upload_id"] == record["id"], run

        a, b = (urllib.parse.quote(f"{device}/{sortie}", safe="") for sortie in SORTIES)
        status, compared = gcs.call("GET", f"/api/ops/v1/patrols/{key}/compare?a={a}&b={b}")
        assert status == 200, compared
        assert [point["point_id"] for point in compared["points"]] == list(POINTS), compared
        assert (compared["a_photos"], compared["b_photos"]) == ("complete", "complete"), compared
        for point in compared["points"]:
            point_id = point["point_id"]
            for side, run in (("a", 1), ("b", 2)):
                assert point[side]["state"] == "judged", point
                assert point[side]["missed_laps"] == [], point
                [visit] = point[side]["visits"]
                assert [p["path"] for p in visit["photos"]] == [photo(run, point_id)], point
                assert visit["photos"][0]["clock"] == "gnss_pps", point
        print(f"{name}: two runs of {len(POINTS)} points compare with one photo per point each")
    finally:
        gcs.stop()
        _set_px4_int(stack.observer, sysid, "COM_RC_IN_MODE", rc_in_mode)
