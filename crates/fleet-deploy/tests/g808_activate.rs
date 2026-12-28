//! Switching one prepared job of a paused AI rollout (G8-08, DEP-13). Frozen acceptance tests:
//! one per safety, data-loss and contract row A1 to A7 of `designs/G8-08.md` §3, named as the
//! row names it. The route only stores the request; the job's own task switches, right after
//! `ArmedGuard(AiActivate)` passed.

mod ai_support;

use ai_support::{
    ADMIN, CancelAnswer, FakeAgent, FakeGate, Fleet, HeldRead, Seen, SubmitAnswer, World, policy,
    yield_once,
};
use axum::http::StatusCode;
use fleet_deploy::{ActivationHold, Job, JobId, JobState, RolloutId, RolloutStatus};
use serde_json::{Value, json};
use simi_store::StoreError;

/// Reads of a vehicle's job after which a step that needs one read has surely been taken and
/// written: the engine writes what read `n` taught it before read `n + 1` starts.
const POLLS: usize = 3;
const ACTIVATE: &str = "fleet.job.activate";

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

async fn until_job(world: &World, id: &JobId, done: impl Fn(&Job) -> bool) -> Job {
    loop {
        let job = world.job(id).await;
        if done(&job) {
            return job;
        }
        yield_once().await;
    }
}

async fn running(world: &World, rollout: &RolloutId, id: u8) -> Job {
    loop {
        let job = world.job_of(rollout, id).await;
        if job.state == JobState::Running {
            return job;
        }
        assert!(!job.state.is_terminal(), "{job:?}");
        yield_once().await;
    }
}

/// Holds `id`'s next read at the agent and waits until it arrived.
async fn between_polls(world: &World, id: u8) -> HeldRead {
    let held = world.agent.hold_next_read(id);
    held.arrived().await;
    held
}

async fn ok(world: &World, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, answer) = world.control(ADMIN, method, path, body).await;
    assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
    answer
}

async fn activate(world: &World, job: &JobId) -> (StatusCode, Value) {
    world
        .control(ADMIN, "POST", &format!("/jobs/{job}/activate"), None)
        .await
}

async fn accepted(world: &World, job: &JobId) -> Value {
    let (status, view) = activate(world, job).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{view}");
    view
}

/// The job as `GET /jobs/{id}` shows it.
async fn shown(world: &World, job: &JobId) -> Value {
    ok(world, "GET", &format!("/jobs/{job}"), None).await
}

/// A paused rollout of one model to `ids`, every job prepared on its vehicle and stored as
/// `staged`. Nothing switched.
async fn staged_and_paused(world: &World, ids: &[u8]) -> (RolloutId, Vec<JobId>) {
    let detector = world.approved("detector");
    let targets: Vec<_> = ids.iter().map(|id| (*id, &detector)).collect();
    let rollout = world.start(policy(0), &targets).await;
    let mut jobs = Vec::new();
    for id in ids {
        jobs.push(running(world, &rollout, *id).await.id);
    }
    ok(world, "POST", &format!("/rollouts/{rollout}/pause"), None).await;
    for id in ids {
        world.agent.set_state(*id, "staged");
    }
    for job in &jobs {
        until_job(world, job, |job| job.word.as_deref() == Some("staged")).await;
    }
    for id in ids {
        assert_eq!(world.agent.activates(*id), 0, "vehicle {id}");
    }
    (rollout, jobs)
}

/// The job's `staged` and `activate_requested_at` columns.
async fn stored_request(world: &World, job: &JobId) -> (i64, Option<i64>) {
    let id = job.as_str().to_owned();
    world
        .store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT staged, activate_requested_at FROM jobs WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn activate_switches_one_job_of_a_paused_rollout() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=2 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let (rollout, jobs) = staged_and_paused(&world, &[1, 2]).await;

    let view = accepted(&world, &jobs[0]).await;
    assert_eq!(view["job_id"], jobs[0].as_str(), "{view}");
    assert_eq!(view["sysid"], 1, "{view}");
    assert_eq!(view["state"], "running", "{view}");
    assert_eq!(view["staged"], true, "{view}");
    assert_eq!(view["activate_requested"], true, "{view}");
    let audits = world.audits(ACTIVATE).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["job_id"], jobs[0].as_str(), "{audits:?}");
    assert_eq!(audits[0].0["sysid"], 1, "{audits:?}");

    let job = until_job(&world, &jobs[0], |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(world.agent.activates(1), 1, "exactly one switch");

    let other = world.settle(&rollout, 2, POLLS, |_| false).await;
    assert_eq!(other.state, JobState::Running, "{other:?}");
    assert_eq!(
        world.agent.activates(2),
        0,
        "the other job of the paused rollout stays prepared"
    );
    assert_eq!(world.view(&rollout).await.status, RolloutStatus::Paused);
}

#[tokio::test]
async fn activate_refused_while_blocked_names_vehicle() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let cases = [
        (1, Some(Seen::Armed), "armed"),
        (2, None, "armed_unknown"),
        (3, Some(Seen::Stale), "stale"),
        (4, Some(Seen::LinkLost), "link_lost"),
    ];
    for (id, seen, _) in cases {
        if let Some(seen) = seen {
            world.fleet.set(id, seen);
        }
    }
    let (rollout, jobs) = staged_and_paused(&world, &[1, 2, 3, 4]).await;

    for ((id, _, reason), job) in cases.iter().zip(&jobs) {
        let (status, refused) = activate(&world, job).await;
        assert_eq!(status, StatusCode::CONFLICT, "vehicle {id}: {refused}");
        assert_eq!(refused["code"], "maintenance_blocked", "{refused}");
        assert_eq!(
            refused["params"]["blockers"],
            json!([{ "sysid": id, "reason": reason }]),
            "the refusal names the vehicle and why: {refused}"
        );
        let view = shown(&world, job).await;
        assert_eq!(view["activate_requested"], false, "nothing stored: {view}");
    }
    assert!(
        world.audits(ACTIVATE).await.is_empty(),
        "a refused activate writes no audit row"
    );

    // Nothing was stored, so a clear guard later switches nothing.
    for (id, _, _) in cases {
        world.fleet.set(id, Seen::Disarmed);
    }
    for (id, _, _) in cases {
        let job = world.settle(&rollout, id, POLLS, |_| false).await;
        assert_eq!(job.state, JobState::Running, "vehicle {id}: {job:?}");
        assert_eq!(world.agent.activates(id), 0, "vehicle {id}");
    }
}

#[tokio::test]
async fn activate_request_still_waits_for_the_guard() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let (rollout, jobs) = staged_and_paused(&world, &[1]).await;

    let mut held = between_polls(&world, 1).await;
    accepted(&world, &jobs[0]).await;
    // The vehicle arms after the request was taken and before the job's next observe.
    world.fleet.set(1, Seen::Armed);
    held.release();
    let job = until_job(&world, &jobs[0], |job| job.activation_hold.is_some()).await;
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed), "{job:?}");
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(
        world.agent.activates(1),
        0,
        "the stored request never passes the guard for the engine"
    );

    world.fleet.set(1, Seen::Disarmed);
    let job = until_job(&world, &jobs[0], |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        world.agent.activates(1),
        1,
        "one switch after the fresh disarm"
    );
}

#[tokio::test]
async fn pause_or_withdraw_after_request_wins() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    world.agent.on_cancel(2, CancelAnswer::Unreachable);
    world.agent.on_cancel(4, CancelAnswer::Unreachable);
    let (rollout, jobs) = staged_and_paused(&world, &[1, 2, 3, 4]).await;

    // A pause of the rollout that is already paused still clears the request.
    let mut held = between_polls(&world, 1).await;
    accepted(&world, &jobs[0]).await;
    ok(&world, "POST", &format!("/rollouts/{rollout}/pause"), None).await;
    held.release();
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(
        world.agent.activates(1),
        0,
        "the pause came after the request"
    );
    let view = shown(&world, &jobs[0]).await;
    assert_eq!(view["activate_requested"], false, "pause clears it: {view}");
    accepted(&world, &jobs[0]).await;
    let job = until_job(&world, &jobs[0], |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(world.agent.activates(1), 1, "a newer request switches once");

    // A cancel of the job after the request.
    let mut held = between_polls(&world, 2).await;
    accepted(&world, &jobs[1]).await;
    ok(&world, "POST", &format!("/jobs/{}/cancel", jobs[1]), None).await;
    held.release();
    let job = world.settle(&rollout, 2, POLLS, |_| false).await;
    assert!(!job.state.is_terminal(), "{job:?}");
    assert_eq!(
        world.agent.activates(2),
        0,
        "a withdrawn job never switches"
    );
    let (status, refused) = activate(&world, &jobs[1]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "job_withdrawn", "{refused}");

    // An abandon of the job after the request.
    let mut held = between_polls(&world, 3).await;
    accepted(&world, &jobs[2]).await;
    ok(
        &world,
        "POST",
        &format!("/jobs/{}/abandon", jobs[2]),
        Some(json!({ "reason": "left in the field" })),
    )
    .await;
    held.release();
    // The follow-up cancel starts only once the job's own task let the job go.
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| call.sysid() == 3 && call.is_cancel())
        })
        .await;
    assert_eq!(
        world.agent.activates(3),
        0,
        "an abandoned job never switches"
    );

    // A cancel of the whole rollout after the request.
    let mut held = between_polls(&world, 4).await;
    accepted(&world, &jobs[3]).await;
    ok(&world, "POST", &format!("/rollouts/{rollout}/cancel"), None).await;
    held.release();
    let job = world.settle(&rollout, 4, POLLS, |_| false).await;
    assert!(!job.state.is_terminal(), "{job:?}");
    assert_eq!(
        world.agent.activates(4),
        0,
        "a canceled rollout never switches"
    );
    let (status, refused) = activate(&world, &jobs[3]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "job_withdrawn", "{refused}");
    assert_eq!(world.agent.activates(2), 0);
}

#[test]
fn activate_request_survives_restart() {
    let dir = tempdir();
    let fleet = Fleet::new();
    let agent = FakeAgent::new();
    let gate = FakeGate::new();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };

    let before = runtime();
    let (job, held) = before.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        world.fleet.set(1, Seen::Disarmed);
        let (_, jobs) = staged_and_paused(&world, &[1]).await;
        // The job's task waits at the agent, so the request is only stored when the GCS stops.
        let held = between_polls(&world, 1).await;
        accepted(&world, &jobs[0]).await;
        world.store.clone().close().await.unwrap();
        (jobs[0].clone(), held)
    });
    drop(before);
    drop(held);
    assert_eq!(agent.activates(1), 0, "not switched before the restart");

    let after = runtime();
    after.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        let found = until_job(&world, &job, |job| job.state.is_terminal()).await;
        assert_eq!(found.state, JobState::Succeeded, "{found:?}");
        assert_eq!(agent.activates(1), 1, "one switch after the restart");
    });
}

#[tokio::test]
async fn activate_refusals() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");

    // Downloading, not prepared.
    let preparing = world.start(policy(0), &[(1, &detector)]).await;
    let downloading = running(&world, &preparing, 1).await;
    // A kind with no staged step.
    let rollback = world.start_rollback(2).await;
    let rolling = running(&world, &rollback, 2).await;
    // Finished.
    world.agent.on_submit(3, SubmitAnswer::Accept("committed"));
    let done = world.start(policy(0), &[(3, &detector)]).await;
    let finished = world.job_of(&done, 3).await;
    let finished = until_job(&world, &finished.id, |job| job.state.is_terminal()).await;
    assert_eq!(finished.state, JobState::Succeeded, "{finished:?}");

    for (job, code) in [
        (&downloading.id, "job_not_staged"),
        (&rolling.id, "activation_unsupported"),
        (&finished.id, "job_finished"),
    ] {
        let (status, refused) = activate(&world, job).await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}: {refused}");
        assert_eq!(refused["code"], code, "{refused}");
    }
    let unknown: JobId = serde_json::from_value(json!("0123456789abcdef0123456789abcdef")).unwrap();
    let (status, refused) = activate(&world, &unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_job", "{refused}");
    assert!(world.audits(ACTIVATE).await.is_empty());
    for id in 1..=3 {
        assert_eq!(world.agent.activates(id), 0, "vehicle {id}");
    }
}

#[tokio::test]
async fn leaving_running_clears_staged_and_request() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let (_, jobs) = staged_and_paused(&world, &[1, 2, 3, 4]).await;
    // Each job keeps a stored request it cannot act on: its vehicle armed before the observe.
    for (id, job) in (1..=4).zip(&jobs) {
        let mut held = between_polls(&world, id).await;
        accepted(&world, job).await;
        world.fleet.set(id, Seen::Armed);
        held.release();
        until_job(&world, job, |job| job.activation_hold.is_some()).await;
        assert_eq!(stored_request(&world, job).await.0, 1, "vehicle {id}");
        assert!(
            stored_request(&world, job).await.1.is_some(),
            "vehicle {id}"
        );
    }

    world.agent.set_state(1, "committed");
    world.agent.end(2, "canceled", None, "");
    ok(
        &world,
        "POST",
        &format!("/jobs/{}/abandon", jobs[2]),
        Some(json!({ "reason": "left in the field" })),
    )
    .await;
    world.agent.forget(4);

    let ends = [
        JobState::Succeeded,
        JobState::Canceled,
        JobState::Abandoned,
        JobState::Lost,
    ];
    for ((id, job), end) in (1..=4).zip(&jobs).zip(ends) {
        let found = until_job(&world, job, |job| job.state.is_terminal()).await;
        assert_eq!(found.state, end, "vehicle {id}: {found:?}");
        assert_eq!(
            stored_request(&world, job).await,
            (0, None),
            "vehicle {id}: cleared in the write that ended the job"
        );
        assert_eq!(world.agent.activates(id), 0, "vehicle {id}");
    }
}
