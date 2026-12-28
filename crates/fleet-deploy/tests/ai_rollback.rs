//! One vehicle rolled back to its previous model (G5-27, DEP-14): a one-job `ai_rollback`
//! rollout. The rollback switches the running model, so it goes out only right after
//! `ArmedGuard(AiActivate)` passed, and never with a `policy` that would let the agent switch on
//! its own later.

mod ai_support;

use ai_support::{ADMIN, Seen, SubmitAnswer, WORKLOAD, World, policy, sysid, yield_once};
use axum::http::StatusCode;
use fleet_deploy::kinds::ai_model::agent_http;
use fleet_deploy::kinds::ai_rollback::{AiRollbackPayload, KIND};
use fleet_deploy::{HoldReason, Job, JobId, JobState, RolloutId, RolloutPolicy, Strategy};
use serde_json::{Value, json};
use simi_wire::ai::{RollbackKind, RollbackRequest};

/// Reads of a vehicle's job after which a step that needs one read has surely been taken and
/// written: the engine writes what read `n` taught it before read `n + 1` starts.
const POLLS: usize = 3;
/// Year 2100: a rollout scheduled then is never sent during a test.
const FAR_FUTURE_MS: i64 = 4_102_444_800_000;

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

async fn only_job(world: &World, rollout: &RolloutId) -> Job {
    let jobs = world.view(rollout).await.jobs;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    jobs.into_iter().next().unwrap()
}

async fn until_rollbacks(world: &World, id: u8, count: usize) {
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .filter(|call| call.sysid() == id && call.is_rollback())
                .count()
                >= count
        })
        .await;
}

#[tokio::test]
async fn rollback_held_until_disarmed() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let cases = [
        (1, Some(Seen::Armed), HoldReason::Armed),
        (2, None, HoldReason::ArmedUnknown),
        (3, Some(Seen::Stale), HoldReason::Stale),
        (4, Some(Seen::LinkLost), HoldReason::LinkLost),
    ];
    let mut jobs = Vec::new();
    for (id, seen, hold) in cases {
        if let Some(seen) = seen {
            world.fleet.set(id, seen);
        }
        let rollout = world.start_rollback(id).await;
        let job = only_job(&world, &rollout).await;
        let job = until_job(&world, &job.id, |job| job.hold.is_some()).await;
        assert_eq!(job.state, JobState::Queued, "vehicle {id}: {job:?}");
        assert_eq!(job.hold, Some(hold), "vehicle {id}");
        jobs.push((id, job.id));
    }
    for (id, _) in &jobs {
        assert!(
            world.agent.rollbacks(*id).is_empty(),
            "vehicle {id}: no rollback goes out while the guard refuses"
        );
    }

    for (id, job) in &jobs {
        world.fleet.set(*id, Seen::Disarmed);
        until_rollbacks(&world, *id, 1).await;
        world.agent.set_state(*id, "committed");
        let job = until_job(&world, job, |job| job.state.is_terminal()).await;
        assert_eq!(job.state, JobState::Succeeded, "vehicle {id}: {job:?}");
        assert_eq!(
            world.agent.rollbacks(*id).len(),
            1,
            "vehicle {id}: exactly one rollback after the fresh disarm"
        );
        assert_eq!(world.agent.activates(*id), 0);
    }
}

#[tokio::test]
async fn rollback_request_matches_wire() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    // The first request never arrives, so the job is sent again.
    world.agent.once_rollback(1, SubmitAnswer::LoseRequest);
    let rollout = world.start_rollback(1).await;
    let job = only_job(&world, &rollout).await;
    until_rollbacks(&world, 1, 2).await;

    let sent = world.agent.rollbacks(1);
    for request in &sent {
        assert_eq!(request.request_id.as_str(), job.id.request_id());
        assert_eq!(request.kind, RollbackKind::ModelRollback);
        assert_eq!(request.vehicle_id, 1);
        assert_eq!(request.workload, WORKLOAD);
        assert_eq!(request.policy, None, "the GCS alone judges the switch");

        let body = agent_http::rollback_body(request);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            parsed.get("policy").is_none(),
            "no policy key on the wire: {parsed}"
        );
        assert_eq!(parsed["kind"], "model_rollback");
        assert_eq!(parsed["vehicle_id"], 1);
        assert_eq!(
            serde_json::from_slice::<RollbackRequest>(&body).unwrap(),
            *request,
            "the body parses as the agent's RollbackRequest"
        );
    }
    assert_eq!(sent[0], sent[1], "a resend is the same request");
    assert_eq!(
        agent_http::rollback_path(WORKLOAD),
        "/api/v1/ai/workloads/camera.detection/rollback"
    );
}

#[tokio::test]
async fn rollback_refusals_map() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let busy = r#"{"job_id":"agent-8-1"}"#;
    let waits = [
        (1, "vehicle_armed"),
        (2, "flight_state_unknown"),
        (3, "flight_state_stale"),
        (4, "flight_state_foreign_boot"),
        (5, "thermal_high"),
    ];
    let fails = [
        (6, "no_previous", ""),
        (7, "previous_not_committed", ""),
        (8, "workload_busy", busy),
        (9, "battery_low", "12 %"),
    ];
    for (id, code) in waits {
        world.fleet.set(id, Seen::Disarmed);
        world
            .agent
            .once_rollback(id, SubmitAnswer::Refuse(code, ""));
        let rollout = world.start_rollback(id).await;
        let job = only_job(&world, &rollout).await;
        let job = loop {
            let job = world.job(&job.id).await;
            let events = world.events(&job.id).await;
            assert!(!job.state.is_terminal(), "{code} ended the job: {job:?}");
            let requeued = events
                .iter()
                .any(|(from, to)| from.as_deref() == Some("dispatching") && to == "queued");
            if requeued {
                break job;
            }
            yield_once().await;
        };
        assert_ne!(job.state, JobState::Failed, "{code}: {job:?}");
        // Sent again once it may be, and taken then.
        until_rollbacks(&world, id, 2).await;
        let job = until_job(&world, &job.id, |job| job.state != JobState::Queued).await;
        assert!(
            matches!(job.state, JobState::Dispatching | JobState::Running),
            "{code}: {job:?}"
        );
    }
    for (id, code, detail) in fails {
        world.fleet.set(id, Seen::Disarmed);
        world
            .agent
            .once_rollback(id, SubmitAnswer::Refuse(code, detail));
        let rollout = world.start_rollback(id).await;
        let job = only_job(&world, &rollout).await;
        let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
        assert_eq!(job.state, JobState::Failed, "{code}: {job:?}");
        assert_eq!(job.reason.as_deref(), Some(code));
        assert_eq!(job.detail, detail, "{code}: the agent's detail verbatim");
        assert_eq!(world.agent.rollbacks(id).len(), 1, "{code}");
    }
}

#[tokio::test]
async fn rollback_states_map() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let ends = [
        (1, "committed", None, JobState::Succeeded),
        (2, "failed", Some("probation_failed"), JobState::Failed),
        (3, "reverted", None, JobState::Failed),
        (4, "revert_failed", None, JobState::Failed),
        // Armed between the GCS guard and the agent's own preflight.
        (7, "failed", Some("vehicle_armed"), JobState::Failed),
    ];
    for (id, state, reason, expected) in ends {
        world.fleet.set(id, Seen::Disarmed);
        let rollout = world.start_rollback(id).await;
        until_rollbacks(&world, id, 1).await;
        world.agent.end(id, state, reason, "");
        let job = only_job(&world, &rollout).await;
        let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
        assert_eq!(job.state, expected, "{state}: {job:?}");
        if let Some(reason) = reason {
            assert_eq!(job.reason.as_deref(), Some(reason), "{state}: {job:?}");
        }
        world.settle(&rollout, id, POLLS, |_| false).await;
        assert_eq!(
            world.agent.rollbacks(id).len(),
            1,
            "{state}: nothing is sent again by itself"
        );
    }

    // Words that never mean success, and never an activate.
    for (id, state) in [(5, "teleporting"), (6, "staged")] {
        world.fleet.set(id, Seen::Disarmed);
        let rollout = world.start_rollback(id).await;
        until_rollbacks(&world, id, 1).await;
        world.agent.set_state(id, state);
        let job = world.settle(&rollout, id, POLLS * 2, |_| false).await;
        assert_ne!(job.state, JobState::Succeeded, "{state}: {job:?}");
        assert_eq!(world.agent.activates(id), 0, "{state}");
    }
    for id in 1..=7 {
        assert_eq!(world.agent.activates(id), 0, "vehicle {id}");
    }
}

#[tokio::test]
async fn rollback_route_starts_one_job() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    world
        .vehicles
        .register(1, true, Some("release-b"), Some("release-a"));
    world
        .vehicles
        .register(2, false, Some("release-b"), Some("release-a"));
    world
        .vehicles
        .register(4, true, Some("release-b"), Some("release-a"));
    let detector = world.approved("detector");
    let waiting = RolloutPolicy {
        scheduled_at: Some(FAR_FUTURE_MS),
        ..policy(0)
    };
    world.start(waiting, &[(4, &detector)]).await;
    let body = || Some(json!({ "workload": WORKLOAD }));
    let path = |id: u8| format!("/vehicles/{id}/ai/rollback");

    let (status, answer) = world.control("operator", "POST", &path(1), body()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    let refusals = [
        (3, StatusCode::NOT_FOUND, "unknown_vehicle"),
        (2, StatusCode::CONFLICT, "not_paired"),
        (4, StatusCode::CONFLICT, "vehicle_busy"),
    ];
    for (id, expected, code) in refusals {
        let (status, answer) = world.control(ADMIN, "POST", &path(id), body()).await;
        assert_eq!(status, expected, "vehicle {id}: {answer}");
        assert_eq!(answer["code"], code, "vehicle {id}: {answer}");
        if code == "vehicle_busy" {
            assert_eq!(answer["params"]["sysids"], json!([4]), "{answer}");
        }
    }
    let rollouts_before = world.rollout_count().await;

    let (status, started) = world.control(ADMIN, "POST", &path(1), body()).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout: RolloutId = serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("{started}"));
    let view = world.view(&rollout).await;
    assert_eq!(view.rollout.kind, KIND);
    assert_eq!(view.rollout.policy.strategy, Strategy::AllAtOnce);
    assert_eq!(view.rollout.policy.max_failures, 0);
    assert_eq!(view.jobs.len(), 1);
    let job = &view.jobs[0];
    assert_eq!(job.sysid, sysid(1));
    assert_eq!(started["job_id"], job.id.as_str(), "{started}");
    let payload: AiRollbackPayload = serde_json::from_value(job.payload.clone()).unwrap();
    assert_eq!(
        payload,
        AiRollbackPayload {
            workload: WORKLOAD.to_owned(),
            from_release: Some("release-b".to_owned()),
            to_release: Some("release-a".to_owned()),
        }
    );
    assert_eq!(world.rollout_count().await, rollouts_before + 1);
    let audits = world.audits("fleet.rollback.start").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["sysid"], 1, "{audits:?}");
    assert_eq!(audits[0].0["rollout_id"], rollout.as_str());

    let (status, answer) = world.control(ADMIN, "POST", &path(1), body()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["code"], "vehicle_busy");
}

#[tokio::test]
async fn rollout_rollback_and_retry_check_their_inputs() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let rollout = world.start_rollback(1).await;
    for body in [
        json!({ "expected": [] }),
        json!({ "expected": [0] }),
        json!({ "expected": [1, 1] }),
    ] {
        let (status, refused) = world
            .control(
                ADMIN,
                "POST",
                &format!("/rollouts/{rollout}/rollback"),
                Some(body.clone()),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {refused}"
        );
        assert_eq!(refused["code"], "invalid_rollback_request", "{refused}");
    }
    let (status, refused) = world
        .control(
            ADMIN,
            "POST",
            &format!("/rollouts/{rollout}/vehicles/0/retry"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_vehicle", "{refused}");
}
