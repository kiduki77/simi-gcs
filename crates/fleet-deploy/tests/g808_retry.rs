//! Retrying one vehicle inside its rollout (G8-08, DEP-12). Frozen acceptance tests: one per
//! safety and contract row T1, T2, T3, T5 and T6 of `designs/G8-08.md` §3, named as the row
//! names it. A retry is a new job row with a new request id; the old row never changes.

mod ai_support;

use std::num::NonZeroU32;

use ai_support::{ADMIN, Model, Seen, SubmitAnswer, World, policy, yield_once};
use axum::http::StatusCode;
use fleet_deploy::{
    HaltReason, Job, JobId, JobState, RolloutId, RolloutPolicy, RolloutStatus, Strategy,
};
use serde_json::{Value, json};

const RETRY: &str = "fleet.job.retry";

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

async fn until_status(world: &World, rollout: &RolloutId, done: impl Fn(&RolloutStatus) -> bool) {
    loop {
        if done(&world.view(rollout).await.status) {
            return;
        }
        yield_once().await;
    }
}

async fn until_submits(world: &World, id: u8, count: usize) {
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .filter(
                    |call| matches!(call, ai_support::Call::Submit { sysid, .. } if *sysid == id),
                )
                .count()
                >= count
        })
        .await;
}

async fn running(world: &World, rollout: &RolloutId, id: u8) -> Job {
    let job = world.job_of(rollout, id).await;
    until_job(world, &job.id, |job| {
        job.state == JobState::Running || job.state.is_terminal()
    })
    .await
}

/// The first attempt of `id` in `rollout`, once it ended.
async fn ended(world: &World, rollout: &RolloutId, id: u8) -> Job {
    let job = world.job_of(rollout, id).await;
    until_job(world, &job.id, |job| job.state.is_terminal()).await
}

async fn retry(world: &World, rollout: &RolloutId, id: u8) -> (StatusCode, Value) {
    world
        .control(
            ADMIN,
            "POST",
            &format!("/rollouts/{rollout}/vehicles/{id}/retry"),
            None,
        )
        .await
}

async fn retried(world: &World, rollout: &RolloutId, id: u8) -> JobId {
    let (status, view) = retry(world, rollout, id).await;
    assert_eq!(status, StatusCode::CREATED, "vehicle {id}: {view}");
    serde_json::from_value(view["job_id"].clone()).unwrap()
}

/// Every attempt of `id` in `rollout`, as the store has them.
async fn attempts(world: &World, rollout: &RolloutId, id: u8) -> Vec<Job> {
    world
        .all_jobs()
        .await
        .into_iter()
        .filter(|job| &job.rollout == rollout && job.sysid.get() == id)
        .collect()
}

async fn ok(world: &World, method: &str, path: &str) -> Value {
    let (status, answer) = world.control(ADMIN, method, path, None).await;
    assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
    answer
}

async fn abandon(world: &World, job: &JobId) {
    let (status, answer) = world
        .control(
            ADMIN,
            "POST",
            &format!("/jobs/{job}/abandon"),
            Some(json!({ "reason": "left in the field" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

fn register(world: &World, ids: impl IntoIterator<Item = u8>) {
    for id in ids {
        world.fleet.set(id, Seen::Disarmed);
        world.vehicles.register(id, true, None, None);
    }
}

fn refuse(world: &World, id: u8) {
    world
        .agent
        .once_submit(id, SubmitAnswer::Refuse("storage_insufficient", ""));
}

#[tokio::test]
async fn retry_sends_a_new_request_id() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    register(&world, [1, 2]);
    let detector = world.approved("detector");
    refuse(&world, 1);
    let rollout = world
        .start(policy(255), &[(1, &detector), (2, &detector)])
        .await;
    let failed = ended(&world, &rollout, 1).await;
    assert_eq!(failed.state, JobState::Failed, "{failed:?}");
    let taken = running(&world, &rollout, 2).await;
    abandon(&world, &taken.id).await;
    let abandoned = world.job(&taken.id).await;
    assert_eq!(abandoned.state, JobState::Abandoned, "{abandoned:?}");

    let (status, view) = retry(&world, &rollout, 1).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let new: JobId = serde_json::from_value(view["job_id"].clone()).unwrap();
    assert_ne!(new, failed.id, "a new job, never the old row requeued");
    assert_eq!(view["rollout_id"], rollout.as_str(), "{view}");
    assert_eq!(view["sysid"], 1, "{view}");
    assert_eq!(view["wave"], failed.wave, "{view}");
    assert_eq!(view["retry_of"], failed.id.as_str(), "{view}");
    let job = world.job(&new).await;
    assert_eq!(job.kind, failed.kind);
    assert_eq!(job.wave, failed.wave);
    assert_eq!(job.payload, failed.payload, "same payload");
    assert_eq!(job.artifacts, failed.artifacts, "same artifacts");
    assert_eq!(
        world.job(&failed.id).await,
        failed,
        "the old row is unchanged"
    );
    let audits = world.audits(RETRY).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    let params = &audits[0].0;
    assert_eq!(params["rollout_id"], rollout.as_str(), "{params}");
    assert_eq!(params["job_id"], new.as_str(), "{params}");
    assert_eq!(params["retry_of"], failed.id.as_str(), "{params}");
    assert_eq!(params["sysid"], 1, "{params}");

    until_submits(&world, 1, 2).await;
    let sent = world.agent.submits(1);
    assert_eq!(sent[1].request_id.as_str(), new.request_id());
    assert_ne!(
        sent[1].request_id.as_str(),
        sent[0].request_id.as_str(),
        "the vehicle sees a new request id"
    );

    let again = retried(&world, &rollout, 2).await;
    until_submits(&world, 2, 2).await;
    assert_eq!(
        world.agent.submits(2)[1].request_id.as_str(),
        again.request_id()
    );
    assert_eq!(
        world.job(&taken.id).await.state,
        JobState::Abandoned,
        "the abandoned row stays abandoned"
    );

    let detail = ok(&world, "GET", &format!("/rollouts/{rollout}")).await;
    let listed: Vec<&str> = detail["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|job| job["sysid"] == 1)
        .map(|job| job["job_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [failed.id.as_str(), new.as_str()],
        "every attempt, oldest first: {detail}"
    );
}

#[tokio::test]
async fn retry_refusals() {
    let dir = tempdir();
    let world = World::with_parked(dir.path()).await;
    register(&world, [1, 2, 3, 5, 6, 7]);
    world.fleet.set(4, Seen::Disarmed);
    world.vehicles.register(4, false, None, None);
    let detector = world.approved("detector");
    world.agent.on_submit(1, SubmitAnswer::Accept("committed"));
    for id in [3, 4, 5, 6] {
        refuse(&world, id);
    }
    let rollout = world
        .start(
            policy(255),
            &[
                (1, &detector),
                (2, &detector),
                (3, &detector),
                (4, &detector),
                (5, &detector),
            ],
        )
        .await;
    let canceled = world
        .start(policy(255), &[(6, &detector), (7, &detector)])
        .await;
    for id in [1, 3, 4, 5] {
        ended(&world, &rollout, id).await;
    }
    running(&world, &rollout, 2).await;
    ended(&world, &canceled, 6).await;
    running(&world, &canceled, 7).await;
    ok(&world, "POST", &format!("/rollouts/{canceled}/cancel")).await;
    world.start_parked(3).await;
    let unknown: RolloutId =
        serde_json::from_value(json!("00000000-0000-4000-8000-000000000000")).unwrap();
    let jobs_before = world.all_jobs().await.len();

    for (on, id, status, code) in [
        (&rollout, 1, StatusCode::CONFLICT, "nothing_to_retry"),
        (&rollout, 2, StatusCode::CONFLICT, "job_not_finished"),
        (&canceled, 6, StatusCode::CONFLICT, "rollout_canceled"),
        (&rollout, 3, StatusCode::CONFLICT, "vehicle_busy"),
        (&rollout, 9, StatusCode::NOT_FOUND, "not_in_rollout"),
        (&rollout, 4, StatusCode::CONFLICT, "not_paired"),
        (&unknown, 1, StatusCode::NOT_FOUND, "unknown_rollout"),
    ] {
        let (answered, refused) = retry(&world, on, id).await;
        assert_eq!(answered, status, "{code}: {refused}");
        assert_eq!(refused["code"], code, "{refused}");
    }
    assert_eq!(world.all_jobs().await.len(), jobs_before, "no job");
    assert!(world.audits(RETRY).await.is_empty());

    let ((first, a), (second, b)) =
        tokio::join!(retry(&world, &rollout, 5), retry(&world, &rollout, 5));
    let mut statuses = [first, second];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "one wins, the other is refused, never a 500: {a} {b}"
    );
    let loser = if first == StatusCode::CONFLICT { a } else { b };
    assert!(
        loser["code"] == "vehicle_busy" || loser["code"] == "nothing_to_retry",
        "{loser}"
    );
    assert_eq!(attempts(&world, &rollout, 5).await.len(), 2, "one retry");
    assert_eq!(world.audits(RETRY).await.len(), 1);
}

#[tokio::test]
async fn retried_vehicle_counts_once() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    register(&world, [1]);
    let detector = world.approved("detector");
    refuse(&world, 1);
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    ended(&world, &rollout, 1).await;
    until_status(&world, &rollout, |status| {
        *status == RolloutStatus::Finished
    })
    .await;

    let new = retried(&world, &rollout, 1).await;
    until_submits(&world, 1, 2).await;
    world.agent.set_state(1, "committed");
    let job = until_job(&world, &new, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let view = world.view(&rollout).await;
    assert_eq!(view.status, RolloutStatus::Finished, "{view:?}");
    assert_eq!(
        view.rollout.halted, None,
        "the retried failure does not count"
    );
    let detail = ok(&world, "GET", &format!("/rollouts/{rollout}")).await;
    assert_eq!(detail["counts"]["failed"], 0, "{detail}");
    assert_eq!(detail["counts"]["succeeded"], 1, "{detail}");
    assert_eq!(detail["jobs"].as_array().unwrap().len(), 2, "{detail}");
}

#[tokio::test]
async fn retry_of_rollback_never_rolls_back_twice() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    register(&world, [1, 2, 3, 4]);
    let detector = world.approved("detector");
    let newer = world.approved("newer");

    // Rollbacks from `release-b` to `release-a`, abandoned before the vehicle answered.
    let mut rollbacks = Vec::new();
    for id in 1..=3 {
        let rollout = world.start_rollback(id).await;
        let job = running(&world, &rollout, id).await;
        assert_eq!(job.state, JobState::Running, "{job:?}");
        abandon(&world, &job.id).await;
        rollbacks.push(rollout);
    }
    world
        .vehicles
        .register(1, true, Some("release-a"), Some("release-b"));
    world.vehicles.register(2, true, None, None);
    world
        .vehicles
        .register(3, true, Some("release-b"), Some("release-a"));
    world.agent.on_submit(3, SubmitAnswer::Accept("committed"));
    let later = world.start(policy(0), &[(3, &detector)]).await;
    ended(&world, &later, 3).await;

    // A model deploy that failed, then a newer one that succeeded.
    refuse(&world, 4);
    let first = world.start(policy(0), &[(4, &detector)]).await;
    ended(&world, &first, 4).await;
    world.agent.on_submit(4, SubmitAnswer::Accept("committed"));
    let second = world.start(policy(0), &[(4, &newer)]).await;
    let done = ended(&world, &second, 4).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");

    let jobs_before = world.all_jobs().await.len();
    let submits_before = world.agent.submits(4).len();
    for (rollout, id, code) in [
        (&rollbacks[0], 1, "active_changed"),
        (&rollbacks[1], 2, "active_unknown"),
        (&rollbacks[2], 3, "superseded"),
        (&first, 4, "superseded"),
    ] {
        let (status, refused) = retry(&world, rollout, id).await;
        assert_eq!(status, StatusCode::CONFLICT, "vehicle {id}: {refused}");
        assert_eq!(refused["code"], code, "vehicle {id}: {refused}");
    }
    assert_eq!(world.all_jobs().await.len(), jobs_before, "no job");
    for id in 1..=3 {
        assert_eq!(
            world.agent.rollbacks(id).len(),
            1,
            "vehicle {id}: one rollback"
        );
    }
    assert_eq!(world.agent.submits(4).len(), submits_before);
    assert!(world.audits(RETRY).await.is_empty());
}

fn one_at_a_time(max_failures: u32) -> RolloutPolicy {
    RolloutPolicy {
        strategy: Strategy::AllAtOnce,
        max_concurrent: NonZeroU32::new(1).unwrap(),
        max_failures,
        scheduled_at: None,
    }
}

/// Starts a one-vehicle rollout for `marker` and waits until it is sent: a scheduler tick that
/// read every rollout started before it has run.
async fn after_a_tick(world: &World, model: &Model, marker: u8) {
    world.start(policy(0), &[(marker, model)]).await;
    until_submits(world, marker, 1).await;
}

#[tokio::test]
async fn retry_in_halted_rollout_waits_for_resume() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    register(&world, [1, 2, 3, 4, 8, 9]);
    let detector = world.approved("detector");

    // Halted at the failure cap: vehicle 1 failed, 2 waits behind it.
    refuse(&world, 1);
    let halted = world
        .start(one_at_a_time(0), &[(1, &detector), (2, &detector)])
        .await;
    until_status(&world, &halted, |status| {
        *status
            == RolloutStatus::Halted {
                reason: HaltReason::FailureCap,
            }
    })
    .await;
    let new = retried(&world, &halted, 1).await;
    after_a_tick(&world, &detector, 9).await;
    assert_eq!(world.job(&new).await.state, JobState::Queued);
    assert_eq!(world.agent.submits(1).len(), 1, "nothing sent while halted");

    let resumed = ok(&world, "POST", &format!("/rollouts/{halted}/resume")).await;
    assert_eq!(
        resumed["failures_acknowledged"], 0,
        "the resume acknowledges current-attempt failures only: {resumed}"
    );
    until_submits(&world, 1, 2).await;
    assert_eq!(
        world.agent.submits(1)[1].request_id.as_str(),
        new.request_id()
    );

    // Paused: vehicle 3 failed, 4 still works.
    refuse(&world, 3);
    let paused = world
        .start(policy(255), &[(3, &detector), (4, &detector)])
        .await;
    ended(&world, &paused, 3).await;
    running(&world, &paused, 4).await;
    ok(&world, "POST", &format!("/rollouts/{paused}/pause")).await;
    let new = retried(&world, &paused, 3).await;
    after_a_tick(&world, &detector, 8).await;
    assert_eq!(world.job(&new).await.state, JobState::Queued);
    assert_eq!(world.agent.submits(3).len(), 1, "nothing sent while paused");
    ok(&world, "POST", &format!("/rollouts/{paused}/resume")).await;
    until_submits(&world, 3, 2).await;
    assert_eq!(
        world.agent.submits(3)[1].request_id.as_str(),
        new.request_id()
    );
}
