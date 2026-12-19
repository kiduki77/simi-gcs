"""Two uploads that overlap on one vehicle: one goes up, the other is refused at once (G4-09, spec A-17).

Ported from the old GCS (dx-sky_gcs tests/e2e/test_mission_busy.py). The MAVLink mission protocol
allows one transaction per vehicle; without the guard a second upload orphans the first one's ACK
until its timeout. simi-gcs refuses the second with 409 `mission_busy` and does not queue it. Two
uploads one after the other both go up, and the vehicle holds the last one. The vehicle is never
armed.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor

import pytest
from command_basics import gcs_exe  # noqa: F401
from mission_roundtrip import (
    _check_held,
    _connect,
    _hop,
    _save,
    _upload,
    _upload_when_ready,
    _uploads,
)
from multi_vehicle_link import Gcs

from parity.sitl.cli import selected_stack_names

STACKS = [n for n in selected_stack_names() if n in ("ardupilot", "px4")]
# An upload holds its vehicle for seconds (home, safety reads, push, transfer); a few tries must
# overlap at least once.
OVERLAP_ATTEMPTS = 5


@pytest.mark.parametrize("name", STACKS)
def test_overlapping_uploads_are_refused_not_queued(name, sitl, observer, gcs_exe, tmp_path):  # noqa: F811
    stack = sitl(name)
    obs = observer(stack)
    home = obs.position(stack.sysids[0])
    gcs = Gcs(gcs_exe, tmp_path)
    try:
        sysid = _connect(gcs, stack)
        first = _save(gcs, _hop("busy-a", home.lat, home.lon, m=30.0))
        second = _save(gcs, _hop("busy-b", home.lat, home.lon, m=35.0))
        _upload_when_ready(gcs, sysid, first)

        raced = []
        for _ in range(OVERLAP_ATTEMPTS):
            with ThreadPoolExecutor(max_workers=2) as pool:
                a = pool.submit(_upload, gcs, sysid, first)
                b = pool.submit(_upload, gcs, sysid, second)
                answers = [a.result(), b.result()]
            statuses = sorted(status for status, _ in answers)
            raced.append(statuses)
            if statuses == [200, 409]:
                refused = next(answer for status, answer in answers if status == 409)
                assert refused["code"] == "mission_busy", refused
                break
            assert statuses == [200, 200], f"overlapping uploads: {answers}"
        else:
            pytest.fail(f"{OVERLAP_ATTEMPTS} overlapping pairs never met: {raced}", pytrace=False)

        status, one = _upload(gcs, sysid, first)
        assert status == 200, one
        status, two = _upload(gcs, sysid, second)
        assert status == 200, two
        _check_held(name, obs, sysid, two)
        records = _uploads(gcs, sysid)
        assert records[0] == two and records[1] == one, "uploads one after the other are both recorded"
        assert all(record["outcome"]["state"] == "uploaded" for record in records), records
    finally:
        gcs.stop()
