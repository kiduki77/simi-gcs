"""Dump the old backend's vehicle AI status rules, the fleet summary counts, and the drop rate it derives.

Three kinds of case, each answered by the old functions themselves:
- `verdict`: one vehicle's facts through `derive_fleet_ai_status`, giving its status, group and detail. The old rule
  table (`tests/fleet/test_fleet_ai_status_rules.py` `CASES` and its boundary cases) comes first, then seeded random
  facts.
- `summary`: a fleet of random vehicles. Each is judged as above and counted per group with the old `GROUP_OF` and
  `GROUP_ORDER`, as `FleetAiStatusService.summary` counts its `fleet` block.
- `drop`: runtime points through `drop_pct_10m`, which falls back to `drop_pct_from_points`.

Runtimes are written as the agent's wire object and read back through the old parser, so both sides read the same
JSON. Times are Unix milliseconds. Detail times the old code writes as ISO text are written as Unix milliseconds;
`changed_at`, which the old code copies from the vehicle's report, stays text.

Usage: python parity/fixtures/dump/fleet_ai_status.py [--out DIR]
"""

from __future__ import annotations

import argparse
import random
import sys
from dataclasses import replace
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from common import FIXTURES_DIR, source_of, use_old_backend, write_fixture

SEED = 2828
NOW = datetime(2026, 10, 1, 12, 0, tzinfo=UTC)
A = "a" * 64
B = "b" * 64
C = "c" * 64
RANDOM_VERDICTS = 300
SUMMARIES = 30
DROPS = 120
ISO_DETAIL_KEYS = ("last_report_at", "scheduled_at", "since", "finished_at")
JOB_STATES = (
    "queued", "dispatching", "accepted", "preflight", "downloading", "verifying", "testing", "starting",
    "probation", "staged", "switching", "pending_commit", "waiting_ground", "reverting", "revert_pending",
    "committed", "failed", "reverted", "revert_failed", "lost", "canceled", "applied", "applying", "new_word",
)
FINISHED_STATES = ("committed", "failed", "reverted", "revert_failed", "lost", "canceled", "applied")
RUNTIME_STATES = ("disabled", "stopped", "starting", "running", "degraded", "failed")


def ms(at: datetime | None) -> int | None:
    return None if at is None else round((at - datetime(1970, 1, 1, tzinfo=UTC)).total_seconds() * 1000)


def at_ms(value: int) -> datetime:
    return datetime(1970, 1, 1, tzinfo=UTC) + timedelta(milliseconds=value)


def runtime_wire(runtime: Any) -> dict[str, Any] | None:
    if runtime is None:
        return None
    wire: dict[str, Any] = {}
    for key in ("state", "fps", "latency_ms_p95", "dropped_frames", "restarts", "last_error", "profile_revision",
                "published_total", "enabled", "loading_phase", "dropped_ratio_10m", "process_starts_24h",
                "profile_id"):
        value = getattr(runtime, key)
        if value is not None:
            wire[key] = value
    by = runtime.disabled_by
    if by is not None:
        disabled: dict[str, Any] = {}
        if by.source is not None:
            disabled["source"] = by.source
        actor = {key: value for key, value in (("id", by.actor_id), ("name", by.actor_name)) if value is not None}
        if actor:
            disabled["actor"] = actor
        if by.at is not None:
            disabled["at"] = by.at
        if by.reason is not None:
            disabled["reason"] = by.reason
        wire["disabled_by"] = disabled
    return wire


def job_json(job: Any) -> dict[str, Any]:
    return {
        "job_id": job.job_id,
        "rollout_id": job.rollout_id,
        "kind": job.kind,
        "state": job.state,
        "created_at": ms(job.created_at),
        "finished_at": ms(job.finished_at),
        "stage": job.stage,
        "reason": job.reason,
        "activation": job.activation,
        "hold_reason": job.hold_reason,
        "scheduled_at": ms(job.scheduled_at),
        "test": None if job.test is None else dict(job.test),
        "download": None if job.download is None else dict(job.download),
        "queue_position": job.queue_position,
        "queue_size": job.queue_size,
    }


def inputs_json(inputs: Any) -> dict[str, Any]:
    target = inputs.target
    return {
        "paired": inputs.paired,
        "observed_at": ms(inputs.observed_at),
        "runtime": runtime_wire(inputs.runtime),
        "active_digest": inputs.active_digest,
        "target": None if target is None else {
            "release_digest": target.release_digest,
            "profile_id": target.profile_id,
            "profile_revision": target.profile_revision,
        },
        "jobs": [job_json(job) for job in inputs.jobs],
        "blockers": list(inputs.blockers),
        "control_enabled": inputs.control_enabled,
        "armed": inputs.armed,
        "runtime_state_since": ms(inputs.runtime_state_since),
        "recent": [{"at": ms(p.at), "fps": p.fps, "latency_p95_ms": p.latency_p95_ms} for p in inputs.recent],
        "drop_pct_10m": inputs.drop_pct_10m,
        "effective_max_hz": inputs.effective_max_hz,
    }


def iso_to_ms(value: Any) -> Any:
    if value is None:
        return None
    return ms(datetime.fromisoformat(value.replace("Z", "+00:00")))


def detail_json(detail: dict[str, Any]) -> dict[str, Any]:
    return {key: iso_to_ms(value) if key in ISO_DETAIL_KEYS else value for key, value in detail.items()}


def thresholds_json(thresholds: Any) -> dict[str, float]:
    return {"latency_ms": thresholds.latency_ms, "fps_ratio": thresholds.fps_ratio, "drop_pct": thresholds.drop_pct}


def judged(inputs: Any, thresholds: Any) -> tuple[Any, Any]:
    """The inputs with the runtime read back from its wire form, and the old verdict on them."""
    from backend.contracts.companion_provisioning import _workload_runtime
    from backend.fleet.ai_fleet_status import derive_fleet_ai_status

    inputs = replace(inputs, runtime=_workload_runtime(runtime_wire(inputs.runtime)))
    return inputs, derive_fleet_ai_status(inputs, thresholds, NOW)


def verdict_case(label: str, inputs: Any, thresholds: Any) -> dict[str, Any]:
    inputs, verdict = judged(inputs, thresholds)
    return {
        "kind": "verdict",
        "label": label,
        "now": ms(NOW),
        "thresholds": thresholds_json(thresholds),
        "inputs": inputs_json(inputs),
        "status": verdict.status,
        "group": verdict.group,
        "detail": detail_json(verdict.detail),
    }


def table_cases(rules: Any) -> list[tuple[str, Any, Any]]:
    """The old rule table and boundary cases, rebuilt from the old test module's own helpers."""
    from backend.contracts.companion_provisioning import CompanionAiDisabledBy
    from backend.fleet.ai_fleet_status import FleetAiThresholds, MetricPoint, TargetFact

    base, running, job, points, default = rules.BASE, rules.RUNNING, rules._job, rules._points, rules.T
    rows = [(label, inputs, default) for label, inputs, _expected in rules.CASES]
    for age_ms in (30_000, 30_001, 0):
        rows.append((f"stale boundary {age_ms} ms", replace(base, observed_at=NOW - timedelta(milliseconds=age_ms)), default))
    for age_s in (600, 601):
        rows.append((f"loading boundary {age_s} s", replace(
            base, runtime=replace(running, state="starting"), runtime_state_since=NOW - timedelta(seconds=age_s)), default))
    for seconds in ([59, 30, 0], [60, 30, 0], [90, 60, 30, 0]):
        rows.append((f"fps sustained {seconds}", replace(base, recent=points(seconds, fps=15.9)), default))
    rows.append(("fps at the floor", replace(base, recent=points([60, 0], fps=16.0)), default))
    rows.append(("fps without max_hz", replace(base, effective_max_hz=None, recent=points([60, 0], fps=1.0)), default))
    rows.append(("fps breach interrupted", replace(base, recent=(
        MetricPoint(NOW - timedelta(seconds=70), fps=10.0),
        MetricPoint(NOW - timedelta(seconds=40), fps=19.0),
        MetricPoint(NOW - timedelta(seconds=20), fps=10.0),
        MetricPoint(NOW, fps=10.0),
    )), default))
    for latency in (80.0, 80.5):
        rows.append((f"latency {latency}", replace(base, recent=points([60, 0], latency=latency)), default))
    for drop in (5.0, 5.01, None):
        rows.append((f"drop {drop}", replace(base, drop_pct_10m=drop), default))
    rows.append(("strict thresholds", replace(base, drop_pct_10m=3.0, recent=points([60, 0], latency=50.0)),
                 FleetAiThresholds(latency_ms=40.0, fps_ratio=0.8, drop_pct=2.0)))
    rows.append(("operator off detail", replace(base, runtime=replace(
        running, state="disabled", enabled=False, disabled_by=CompanionAiDisabledBy(
            source="control", actor_id="u1", actor_name="홍길동", at="2026-10-01T02:03:04Z", reason="점검"))), default))
    rows.append(("env off detail", replace(base, runtime=replace(
        running, state="disabled", enabled=False, disabled_by=CompanionAiDisabledBy("env"))), default))
    rows.append(("stale detail", replace(base, observed_at=NOW - timedelta(minutes=2)), default))
    rows.append(("failed job detail", replace(
        base, target=TargetFact(B), jobs=(job("failed", stage="test", reason="x"),)), default))
    rows.append(("blockers detail", replace(base, target=TargetFact(B), blockers=("storage", "revoked")), default))
    rows.append(("staged disarmed", replace(base, armed=False, jobs=(job("staged"),)), default))
    rows.append(("staged armed unknown", replace(base, armed=None, jobs=(job("staged"),)), default))
    rows.append(("newer job than the failure", replace(
        base, target=TargetFact(B), jobs=(job("committed", job_id="j2", created_at=NOW), job("failed"))), default))
    rows.append(("download progress", replace(base, jobs=(job(
        "downloading", download={"bytes_total": 2000, "bytes_done": 500, "rate_kbps": 640, "skipped": False}),)), default))
    rows.append(("download size unknown", replace(
        base, jobs=(job("downloading", download={"bytes_total": 0, "bytes_done": 0}),)), default))
    rows.append(("download skipped", replace(base, jobs=(job("verifying", download={"skipped": True}),)), default))
    rows.append(("queue place", replace(base, jobs=(job("queued", queue_position=2, queue_size=5),)), default))
    return rows


def random_runtime(rng: random.Random) -> dict[str, Any] | None:
    if rng.random() < 0.15:
        return None
    wire: dict[str, Any] = {}
    if rng.random() < 0.95:
        wire["state"] = rng.choice(RUNTIME_STATES)
    if rng.random() < 0.8:
        wire["fps"] = round(rng.uniform(0, 30), 2)
    if rng.random() < 0.8:
        wire["latency_ms_p95"] = round(rng.uniform(5, 150), 2)
    if rng.random() < 0.5:
        wire["enabled"] = rng.random() < 0.8
    if rng.random() < 0.6:
        wire["profile_revision"] = rng.randint(1, 4)
    if rng.random() < 0.4:
        wire["profile_id"] = rng.choice(("p", "q"))
    if rng.random() < 0.3:
        wire["last_error"] = rng.choice(("cuda oom", "engine build failed"))
    if rng.random() < 0.3:
        wire["loading_phase"] = rng.choice(("reading_model", "creating_session", "building_engine"))
    if rng.random() < 0.3:
        disabled: dict[str, Any] = {"source": rng.choice(("control", "env"))}
        if rng.random() < 0.6:
            disabled["actor"] = {"id": "u7", "name": "운용자"}
        if rng.random() < 0.6:
            disabled["at"] = "2026-10-01T11:00:00Z"
        if rng.random() < 0.5:
            disabled["reason"] = "점검"
        wire["disabled_by"] = disabled
    return wire


def random_job(rng: random.Random, index: int) -> Any:
    from backend.fleet.ai_fleet_status import DeployJobFact

    state = rng.choice(JOB_STATES)
    created = NOW - timedelta(seconds=60 * (index + 1) + rng.randint(0, 59))
    finished = created + timedelta(seconds=rng.randint(1, 30)) if state in FINISHED_STATES or rng.random() < 0.1 else None
    download = None
    if rng.random() < 0.4:
        download = {
            "bytes_total": rng.choice((None, 0, 1000, 4096)),
            "bytes_done": rng.choice((None, 0, 512, 4096, 5000)),
            "rate_kbps": rng.choice((None, 128, 640.5)),
            "skipped": rng.random() < 0.2,
        }
    queued = rng.random() < 0.3
    return DeployJobFact(
        job_id=f"j{index}",
        kind=rng.choice(("model_deploy", "model_rollback", "profile_apply")),
        state=state,
        created_at=created,
        rollout_id=rng.choice((None, "r1", "r2")),
        finished_at=finished,
        stage=rng.choice((None, "download", "test", "switch")),
        reason=rng.choice((None, "checksum_mismatch", "self_test_failed")),
        activation=rng.choice((None, "when_ready", "install_only")),
        hold_reason=rng.choice((None, None, "waiting_landing")),
        scheduled_at=rng.choice((None, NOW + timedelta(hours=1))),
        test=rng.choice((None, {"passed": True, "fps": 21.5})),
        download=download,
        queue_position=rng.randint(1, 5) if queued else None,
        queue_size=6 if queued else None,
    )


def random_inputs(rng: random.Random) -> Any:
    from backend.contracts.companion_provisioning import _workload_runtime
    from backend.fleet.ai_fleet_status import (
        FleetAiStatusInputs,
        MetricPoint,
        TargetFact,
    )

    observed = None if rng.random() < 0.04 else NOW - timedelta(milliseconds=rng.choice(
        (0, 5_000, 5_000, 5_000, 29_999, 30_000, 30_001, 120_000)))
    target = None
    if rng.random() < 0.7:
        target = TargetFact(
            release_digest=rng.choice((A, B, None)),
            profile_id=rng.choice((None, "p", "q")),
            profile_revision=rng.choice((None, 1, 3)),
        )
    recent = ()
    if rng.random() < 0.5:
        spaced = sorted(rng.sample(range(0, 120, 10), rng.randint(1, 8)), reverse=True)
        recent = tuple(
            MetricPoint(
                at=NOW - timedelta(seconds=s),
                fps=rng.choice((None, 10.0, 15.9, 16.0, 20.0)),
                latency_p95_ms=rng.choice((None, 40.0, 80.0, 80.5, 120.0)),
            )
            for s in spaced
        )
    return FleetAiStatusInputs(
        paired=rng.random() < 0.96,
        observed_at=observed,
        runtime=_workload_runtime(random_runtime(rng)),
        active_digest=rng.choice((A, A, B, None)),
        target=target,
        jobs=tuple(random_job(rng, index) for index in range(rng.choice((0, 0, 1, 1, 2, 3)))),
        blockers=tuple(rng.sample(("agent_too_old", "storage", "revoked"), rng.choice((0, 0, 0, 1, 2)))),
        control_enabled=rng.choice((None, None, True, False)),
        armed=rng.choice((None, True, False)),
        runtime_state_since=rng.choice((None, NOW - timedelta(seconds=599), NOW - timedelta(seconds=601))),
        recent=recent,
        drop_pct_10m=rng.choice((None, None, 0.0, 5.0, 5.01, 12.5)),
        effective_max_hz=rng.choice((None, 20.0, 10.0, 0.0)),
    )


def summary_case(rng: random.Random, index: int) -> dict[str, Any]:
    from backend.fleet.ai_fleet_status import GROUP_OF, FleetAiThresholds
    from backend.fleet.ai_fleet_status.fleet_ai_status_rules import GROUP_ORDER

    thresholds = FleetAiThresholds()
    vehicles = []
    groups = dict.fromkeys(GROUP_ORDER, 0)
    for _ in range(rng.randint(0, 10)):
        inputs, verdict = judged(random_inputs(rng), thresholds)
        groups[GROUP_OF[verdict.status]] += 1
        vehicles.append(inputs_json(inputs))
    return {
        "kind": "summary",
        "label": f"fleet {index}",
        "now": ms(NOW),
        "thresholds": thresholds_json(thresholds),
        "vehicles": vehicles,
        "fleet": {**groups, "total": len(vehicles)},
    }


def drop_case(rng: random.Random, index: int) -> dict[str, Any]:
    from backend.contracts.companion_provisioning import _workload_runtime
    from backend.fleet.ai_fleet_status.ai_metric_samples import (
        RuntimeHistory,
        drop_pct_10m,
    )

    history = RuntimeHistory()
    dropped, published = rng.randint(0, 50), rng.randint(0, 500)
    points = []
    for s in sorted(rng.sample(range(0, 700, 10), rng.randint(0, 12)), reverse=True):
        if rng.random() < 0.15:
            dropped, published = rng.randint(0, 5), rng.randint(0, 20)
        else:
            dropped += rng.randint(0, 6)
            published += rng.randint(0, 60)
        wire = {"state": "running"}
        if rng.random() < 0.9:
            wire["dropped_frames"] = dropped
        if rng.random() < 0.9:
            wire["published_total"] = published
        points.append({"at": ms(NOW - timedelta(seconds=s)), "runtime": wire})
        history.add(NOW - timedelta(seconds=s), _workload_runtime(wire))
    latest = {"state": "running"}
    if rng.random() < 0.3:
        latest["dropped_ratio_10m"] = rng.choice((0.0, 0.051, 0.5, 1.0))
    runtime = _workload_runtime(latest) if rng.random() < 0.9 else None
    return {
        "kind": "drop",
        "label": f"drop {index}",
        "now": ms(NOW),
        "points": points,
        "runtime": runtime_wire(runtime),
        "drop_pct_10m": drop_pct_10m(runtime, history.points(), NOW),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=FIXTURES_DIR / "fleet")
    args = parser.parse_args()
    commit = use_old_backend()
    root = Path(sys.path[0])
    sys.path.insert(0, str(root / "tests" / "fleet"))
    import test_fleet_ai_status_rules as rules
    from backend.fleet.ai_fleet_status import FleetAiThresholds, derive_fleet_ai_status
    from backend.fleet.ai_fleet_status.ai_metric_samples import (
        drop_pct_10m,
        drop_pct_from_points,
    )

    rng = random.Random(SEED)
    cases = [verdict_case(label, inputs, thresholds) for label, inputs, thresholds in table_cases(rules)]
    cases += [verdict_case(f"random {i}", random_inputs(rng), FleetAiThresholds()) for i in range(RANDOM_VERDICTS)]
    cases += [summary_case(rng, i) for i in range(SUMMARIES)]
    cases += [drop_case(rng, i) for i in range(DROPS)]
    header = {
        "source": [source_of(derive_fleet_ai_status), source_of(drop_pct_10m), source_of(drop_pct_from_points)],
        "commit": commit,
        "tolerance": {"status": "exact", "detail": "exact", "fleet": "exact", "drop_pct_10m": 1e-9},
        "generated_by": {"script": "parity/fixtures/dump/fleet_ai_status.py", "seed": SEED},
    }
    write_fixture(args.out / "ai_status.json", header, cases)


if __name__ == "__main__":
    main()
