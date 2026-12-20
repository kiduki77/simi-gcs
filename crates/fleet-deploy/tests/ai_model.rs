//! The `ai_model` kind on the deploy engine (G5-26): an armed vehicle downloads and prepares,
//! and the running model switches only right after `ArmedGuard(AiActivate)` passed.

mod ai_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ai_support::{
    ActivateAnswer, Call, Fleet, HeldRead, Seen, SubmitAnswer, World, model, policy, sim_pc, sysid,
    yield_once,
};
use fleet_deploy::kinds::ai_model::ModelGateError;
use fleet_deploy::{ActivationHold, HoldReason, Job, JobState, RolloutStatus};
use simi_wire::ai::{
    ActivationPolicy, ApprovalState, DeployKind, DeployRequest, blob_path, release_path,
};

/// Reads of a vehicle's job after which a step that needs one read has surely been taken and
/// written: the engine writes what read `n` taught it before read `n + 1` starts.
const POLLS: usize = 3;

/// Holds `id`'s next read at the agent and waits until it arrived. The engine has then written
/// everything earlier reads taught it, and the held read answers with the job as it stands once
/// released.
async fn between_polls(world: &World, id: u8) -> HeldRead {
    let held = world.agent.hold_next_read(id);
    held.entered.notified().await;
    held
}

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[tokio::test]
async fn b_site_ai_activate() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    let mut held = between_polls(&world, 1).await;
    world.fleet.set(1, Seen::Armed);
    world.agent.set_state(1, "staged");
    held.release();
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed));
    assert_eq!(
        world.agent.activates(1),
        0,
        "an armed vehicle is never switched"
    );
    assert_eq!(world.agent.state(1).as_deref(), Some("staged"));

    let mut held = between_polls(&world, 1).await;
    world.fleet.set(1, Seen::Disarmed);
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state == JobState::Succeeded)
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.word.as_deref(), Some("committed"));
    assert_eq!(job.activation_hold, None);
    assert_eq!(world.agent.activates(1), 1, "switched exactly once");
}

#[tokio::test]
async fn activation_held_while_state_unknown() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let targets: Vec<_> = (1..=4).map(|id| (id, &detector)).collect();
    let rollout = world.start(policy(0), &targets).await;
    let cases = [
        (1, None, ActivationHold::ArmedUnknown),
        (2, Some(Seen::Stale), ActivationHold::Stale),
        (3, Some(Seen::LinkLost), ActivationHold::LinkLost),
        (4, Some(Seen::Conflict), ActivationHold::ArmedUnknown),
    ];
    for (id, seen, expected) in cases {
        world.agent.until_reads(id, 1).await;
        let mut held = between_polls(&world, id).await;
        match seen {
            Some(seen) => world.fleet.set(id, seen),
            None => world.fleet.forget(id),
        }
        world.agent.set_state(id, "staged");
        held.release();
        let job = world.settle(&rollout, id, POLLS, |_| false).await;
        assert_eq!(job.state, JobState::Running, "vehicle {id}: {job:?}");
        assert_eq!(job.activation_hold, Some(expected), "vehicle {id}");
        assert_eq!(world.agent.activates(id), 0, "vehicle {id} was switched");
    }
}

#[tokio::test]
async fn armed_vehicle_still_downloads() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Armed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    let job = loop {
        let job = world.job_of(&rollout, 1).await;
        if !world.agent.submits(1).is_empty() || job.hold.is_some() {
            break job;
        }
        yield_once().await;
    };
    assert_eq!(
        job.hold, None,
        "the download is not held for an armed vehicle"
    );
    let sent = world.agent.submits(1);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].policy.activation, ActivationPolicy::InstallOnly);
    assert!(sent[0].policy.download.allow_armed);
    assert_eq!(sent[0].policy.download.max_kbps, detector.payload.max_kbps);
}

#[tokio::test]
async fn agent_flight_refusal_requeues() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let cases = [
        (1, "vehicle_armed", Some(HoldReason::Armed)),
        (2, "flight_state_unknown", Some(HoldReason::ArmedUnknown)),
        (3, "flight_state_stale", Some(HoldReason::Stale)),
        (
            4,
            "flight_state_foreign_boot",
            Some(HoldReason::ArmedUnknown),
        ),
        (5, "thermal_high", None),
    ];
    for (id, code, _) in cases {
        world.fleet.set(id, Seen::Disarmed);
        world
            .agent
            .on_submit(id, SubmitAnswer::Refuse(code, "refused by the agent"));
    }
    let targets: Vec<_> = (1..=5).map(|id| (id, &detector)).collect();
    let rollout = world.start(policy(0), &targets).await;
    for (id, code, hold) in cases {
        let job = world.after_send(&rollout, id).await;
        assert_eq!(job.state, JobState::Queued, "{code}: {job:?}");
        assert_eq!(job.hold, hold, "{code}");
        if hold.is_none() {
            assert_eq!(job.word.as_deref(), Some("thermal_high"));
        }
        let events = world.events(&job.id).await;
        assert!(
            events.iter().all(|(_, to)| to != "failed"),
            "{code} counted as a failure: {events:?}"
        );
    }
    assert!(
        !matches!(
            world.view(&rollout).await.status,
            RolloutStatus::Halted { .. }
        ),
        "refusals for flight state never reach the failure cap"
    );
}

#[tokio::test]
async fn agent_activate_refusal_holds() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let cases = [
        (1, "vehicle_armed", ActivationHold::Armed),
        (2, "flight_state_unknown", ActivationHold::ArmedUnknown),
        (3, "flight_state_stale", ActivationHold::Stale),
        (4, "flight_state_foreign_boot", ActivationHold::ArmedUnknown),
        (5, "thermal_high", ActivationHold::ThermalHigh),
    ];
    for (id, code, _) in cases {
        world.fleet.set(id, Seen::Disarmed);
        world.agent.on_activate(id, ActivateAnswer::Refuse(code));
    }
    let targets: Vec<_> = (1..=5).map(|id| (id, &detector)).collect();
    let rollout = world.start(policy(0), &targets).await;
    for (id, code, expected) in cases {
        world.agent.until_reads(id, 1).await;
        let mut held = between_polls(&world, id).await;
        world.agent.set_state(id, "staged");
        held.release();
        let job = world.settle(&rollout, id, POLLS + 1, |_| false).await;
        assert_eq!(job.state, JobState::Running, "{code}: {job:?}");
        assert_eq!(job.activation_hold, Some(expected), "{code}");
        assert!(
            world.agent.activates(id) >= 2,
            "{code}: activation is tried again on the next poll"
        );
    }
}

#[tokio::test]
async fn resend_keeps_idempotency_digest() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let sim = model(&world.dir, "sim-detector", ApprovalState::Imported);
    world.gate.set(&sim.sha256, Ok(ApprovalState::Imported));
    world.agent.once_submit(1, SubmitAnswer::LoseRequest);
    let rollout = world.start_to(policy(0), &[(1, &sim, sim_pc())]).await;
    world.agent.until(|calls| submits(calls) >= 1).await;
    world.gate.set(&sim.sha256, Ok(ApprovalState::Validated));
    world.agent.until(|calls| submits(calls) >= 2).await;

    let job = world.job_of(&rollout, 1).await;
    let sent = world.agent.submits(1);
    let (first, again) = (&sent[0], &sent[1]);
    for request in [first, again] {
        let body = serde_json::to_value(request).unwrap();
        let parsed: DeployRequest = serde_json::from_value(body).unwrap();
        assert_eq!(
            &parsed, request,
            "the body parses as the agent's DeployRequest"
        );
        let payload = &sim.payload;
        assert_eq!(request.kind, DeployKind::ModelDeploy);
        assert_eq!(request.vehicle_id, 1);
        assert_eq!(request.request_id.as_str(), job.id.request_id());
        assert_eq!(request.rollout_id, rollout.as_str());
        assert_eq!(request.workload, payload.workload);
        assert_eq!(request.release_digest, payload.release_digest);
        assert_eq!(request.blob_sha256, payload.blob_sha256);
        assert_eq!(request.blob_size, payload.blob_size);
        assert_eq!(
            request.approval_state,
            ApprovalState::Imported,
            "the approval word is fixed when the rollout starts"
        );
        assert_eq!(request.source.release_sha256, payload.release_sha256);
        assert_eq!(request.source.release_size, payload.release_size);
        assert_eq!(request.source.blob_path, blob_path(&payload.blob_sha256));
        assert_eq!(
            request.source.release_path,
            release_path(&payload.release_digest)
        );
        assert_eq!(
            Some(request.source.base_url.clone()),
            world.transfer.base_url_for(sim_pc())
        );
        assert_eq!(request.policy.activation, ActivationPolicy::InstallOnly);
        assert!(request.policy.download.allow_armed);
        assert_eq!(request.policy.download.max_kbps, payload.max_kbps);
    }
    assert_ne!(
        first.source.ticket.expose(),
        again.source.ticket.expose(),
        "each send carries a fresh ticket"
    );
    assert_eq!(
        first.idempotency_digest().unwrap(),
        again.idempotency_digest().unwrap(),
        "a resend is the same job on the vehicle"
    );
}

fn submits(calls: &[Call]) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, Call::Submit { .. }))
        .count()
}

#[tokio::test]
async fn dispatch_regates_model() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let cases = [
        (1, ModelGateError::ModelRevoked, "model_revoked"),
        (2, ModelGateError::ModelArchived, "model_archived"),
        (3, ModelGateError::UnknownModel, "model_unknown"),
        (4, ModelGateError::ApprovalRequired, "approval_required"),
    ];
    let models: Vec<_> = cases
        .iter()
        .map(|(id, refusal, _)| {
            world.fleet.set(*id, Seen::Disarmed);
            let model = model(&world.dir, &format!("m{id}"), ApprovalState::Approved);
            world.gate.set(&model.sha256, Err(*refusal));
            model
        })
        .collect();
    let targets: Vec<_> = cases
        .iter()
        .zip(&models)
        .map(|((id, ..), model)| (*id, model))
        .collect();
    let rollout = world.start(policy(16), &targets).await;
    for (id, _, reason) in cases {
        let job = world.after_send(&rollout, id).await;
        assert_eq!(job.state, JobState::Failed, "{reason}: {job:?}");
        assert!(job.state.is_failure(), "{reason} counts toward the cap");
        assert_eq!(job.reason.as_deref(), Some(reason));
        assert!(
            world.agent.submits(id).is_empty(),
            "{reason}: nothing reaches the vehicle"
        );
    }
}

#[tokio::test]
async fn revoke_cancels_before_switch() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let cases = [
        (
            1,
            "downloading",
            ModelGateError::ModelRevoked,
            "model_revoked",
        ),
        (2, "staged", ModelGateError::ModelArchived, "model_archived"),
        (3, "staged", ModelGateError::UnknownModel, "model_unknown"),
        (
            4,
            "downloading",
            ModelGateError::ApprovalRequired,
            "approval_required",
        ),
    ];
    let models: Vec<_> = cases
        .iter()
        .map(|(id, ..)| {
            world.fleet.set(*id, Seen::Disarmed);
            world.approved(&format!("m{id}"))
        })
        .collect();
    let targets: Vec<_> = cases
        .iter()
        .zip(&models)
        .map(|((id, ..), model)| (*id, model))
        .collect();
    let rollout = world.start(policy(0), &targets).await;
    for ((id, state, refusal, reason), model) in cases.iter().zip(&models) {
        world.agent.until_reads(*id, 1).await;
        let mut held = between_polls(&world, *id).await;
        world.gate.set(&model.sha256, Err(*refusal));
        world.agent.set_state(*id, state);
        held.release();
        let job = world.settle(&rollout, *id, POLLS, |_| false).await;
        assert_eq!(job.state, JobState::Canceled, "{reason}: {job:?}");
        assert_eq!(job.reason.as_deref(), Some(*reason));
        assert!(world.agent.cancels(*id) >= 1, "{reason}: cancel sent");
        assert_eq!(world.agent.activates(*id), 0, "{reason}: never switched");
    }
}

#[test]
fn restart_keeps_activation_held() {
    let dir = tempdir();
    let fleet = Fleet::new();
    let agent = ai_support::FakeAgent::new();
    let gate = ai_support::FakeGate::new();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };

    let before = runtime();
    let rollout = before.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        world.fleet.set(1, Seen::Disarmed);
        let detector = world.approved("detector");
        let rollout = world.start(policy(0), &[(1, &detector)]).await;
        world.agent.until_reads(1, 1).await;
        let mut held = between_polls(&world, 1).await;
        world.fleet.set(1, Seen::Armed);
        world.agent.set_state(1, "staged");
        held.release();
        let job = world.settle(&rollout, 1, POLLS, |_| false).await;
        assert_eq!(job.activation_hold, Some(ActivationHold::Armed), "{job:?}");
        let _held = between_polls(&world, 1).await;
        world.store.clone().close().await.unwrap();
        rollout
    });
    drop(before);
    assert_eq!(agent.activates(1), 0);

    let after = runtime();
    after.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        let reads = world.agent.reads(1);
        world.agent.until_reads(1, reads + 1).await;
        let job = world.settle(&rollout, 1, POLLS, |_| false).await;
        assert_eq!(job.state, JobState::Running, "{job:?}");
        assert_eq!(job.activation_hold, Some(ActivationHold::Armed));
        assert_eq!(
            world.agent.activates(1),
            0,
            "a restart never switches an armed vehicle"
        );
        assert!(
            world.agent.submits(1).len() <= 1,
            "the job is found by its request id, not sent again as new"
        );

        let mut held = between_polls(&world, 1).await;
        world.fleet.set(1, Seen::Disarmed);
        held.release();
        let job = world
            .settle(&rollout, 1, POLLS, |job| job.state == JobState::Succeeded)
            .await;
        assert_eq!(job.state, JobState::Succeeded, "{job:?}");
        assert_eq!(world.agent.activates(1), 1);
    });
}

#[tokio::test]
async fn lost_activate_reply_is_not_failure() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    world
        .agent
        .once_activate(1, ActivateAnswer::LoseReply("switching"));
    let agent = Arc::downgrade(&world.agent);
    let first = AtomicBool::new(true);
    world.agent.hook(move |call| {
        if call.is_activate()
            && first.swap(false, Ordering::SeqCst)
            && let Some(agent) = agent.upgrade()
        {
            agent.stale_read(1, "staged");
        }
    });
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    held.release();
    let job = world.settle(&rollout, 1, POLLS + 1, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(
        world.agent.activates(1),
        2,
        "the stale read made it try once more, and `not_staged` ended nothing"
    );
    assert_eq!(world.agent.state(1).as_deref(), Some("switching"));

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "committed");
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
}

#[tokio::test]
async fn unknown_agent_state_never_succeeds() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    let mut held = between_polls(&world, 1).await;
    let asked = world.gate.calls_for(&detector.sha256);
    world
        .gate
        .set(&detector.sha256, Err(ModelGateError::ModelRevoked));
    world.agent.set_state(1, "rewriting_weights");
    held.release();
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.word.as_deref(), Some("rewriting_weights"));
    assert_eq!(
        world.gate.calls_for(&detector.sha256),
        asked,
        "no gate for a state this build does not know"
    );
    assert_eq!(world.agent.cancels(1), 0);
    assert_eq!(world.agent.activates(1), 0);
}

#[tokio::test]
async fn agent_end_words_map() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let ends = [
        (
            1,
            "failed",
            Some("blob_hash_mismatch"),
            "sha256 of model.onnx differs from the request",
            JobState::Failed,
        ),
        (
            2,
            "reverted",
            Some("canary_unhealthy"),
            "probation: 2.1 fps, below 10",
            JobState::Failed,
        ),
        (
            3,
            "revert_failed",
            Some("job_lost"),
            "previous slot missing",
            JobState::Failed,
        ),
        (4, "canceled", None, "", JobState::Canceled),
    ];
    let refusals = [
        (
            5,
            "workload_busy",
            "workload camera.detection runs job agent-5-9",
        ),
        (
            6,
            "invalid_deploy_request",
            "vehicle_id is not this vehicle",
        ),
    ];
    for id in 1..=6 {
        world.fleet.set(id, Seen::Disarmed);
    }
    for (id, code, detail) in refusals {
        world
            .agent
            .on_submit(id, SubmitAnswer::Refuse(code, detail));
    }
    let targets: Vec<_> = (1..=6).map(|id| (id, &detector)).collect();
    let rollout = world.start(policy(16), &targets).await;

    for (id, word, reason, detail, state) in ends {
        world.agent.until_reads(id, 1).await;
        let mut held = between_polls(&world, id).await;
        world.agent.end(id, word, reason, detail);
        held.release();
        let job = world
            .settle(&rollout, id, POLLS, |job| job.state.is_terminal())
            .await;
        assert_eq!(job.state, state, "{word}: {job:?}");
        if state == JobState::Failed {
            assert!(job.state.is_failure(), "{word} counts toward the cap");
            assert_eq!(job.reason.as_deref(), reason, "{word}");
            assert_eq!(job.detail, detail, "{word}: the agent's detail verbatim");
        }
    }
    for (id, code, detail) in refusals {
        let job = world.after_send(&rollout, id).await;
        assert_eq!(job.state, JobState::Failed, "{code}: {job:?}");
        assert_eq!(job.reason.as_deref(), Some(code));
        assert_eq!(job.detail, detail, "{code}: the agent's detail verbatim");
    }
}

#[tokio::test]
async fn open_jobs_name_package_deploys() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let mut later = policy(0);
    later.scheduled_at = Some(i64::MAX);
    let rollout = world.start(later, &[(3, &detector)]).await;
    let job = world.job_of(&rollout, 3).await;
    assert_eq!(job.state, JobState::Queued);

    let open = fleet_deploy::open_jobs_with_artifact(&world.store, &detector.sha256)
        .await
        .unwrap();
    assert_eq!(
        open,
        [(job.id.clone(), rollout.clone(), sysid(3))],
        "deleting or revoking the .dxmodel sees its open deploy"
    );
    let by_blob =
        fleet_deploy::open_jobs_with_artifact(&world.store, &detector.payload.blob_sha256)
            .await
            .unwrap();
    assert_eq!(by_blob, [(job.id, rollout, sysid(3))]);
}

#[tokio::test]
async fn activate_is_one_request_after_the_guard() {
    // An agent request between the guard and activate arms the vehicle first.
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    // The held read answers `staged`; any other request after it arms the vehicle.
    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    let fleet = Arc::downgrade(&world.fleet);
    world.agent.hook(move |call| {
        if !call.is_activate()
            && let Some(fleet) = fleet.upgrade()
        {
            fleet.set(1, Seen::Armed);
        }
    });
    let staged_read = world.agent.calls().len();
    held.release();
    world
        .settle(&rollout, 1, POLLS, |_| world.agent.activates(1) > 0)
        .await;
    let after: Vec<Call> = world.agent.calls()[staged_read..].to_vec();
    assert!(
        matches!(after.first(), Some(Call::Activate { .. })),
        "the only request after the read that saw `staged` is activate: {after:?}"
    );
    assert_eq!(world.agent.activates(1), 1);

    // A gate asked between the guard and activate would see the vehicle arm too late.
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(2, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(2, &detector)]).await;
    world.agent.until_reads(2, 1).await;

    let mut held = between_polls(&world, 2).await;
    world.agent.set_state(2, "staged");
    let fleet = Arc::downgrade(&world.fleet);
    world.gate.hook(move || {
        if let Some(fleet) = fleet.upgrade() {
            fleet.set(2, Seen::Armed);
        }
    });
    held.release();
    let job = world.settle(&rollout, 2, POLLS, |_| false).await;
    assert_eq!(
        world.agent.activates(2),
        0,
        "the model gate is asked before the guard, never between it and activate"
    );
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed), "{job:?}");
}

#[tokio::test]
async fn revoke_during_observe_never_activates() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    let mut held = between_polls(&world, 1).await;
    // The read is in flight at the agent.
    world.agent.set_state(1, "staged");
    world
        .gate
        .set(&detector.sha256, Err(ModelGateError::ModelRevoked));
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(
        world.agent.activates(1),
        0,
        "a model revoked mid-read is never switched to"
    );
    assert!(world.agent.cancels(1) >= 1, "cancel sent");
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert_eq!(job.reason.as_deref(), Some("model_revoked"));
}

#[tokio::test]
async fn replayed_staged_dispatch_holds() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Armed);
    world.fleet.set(2, Seen::Disarmed);
    let detector = world.approved("detector");
    for id in [1, 2] {
        world.agent.on_submit(id, SubmitAnswer::Accept("staged"));
    }
    let rollout = world
        .start(policy(0), &[(1, &detector), (2, &detector)])
        .await;

    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed));
    assert_eq!(world.agent.activates(1), 0);

    let mut held = between_polls(&world, 1).await;
    world.fleet.set(1, Seen::Disarmed);
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let job = world
        .settle(&rollout, 2, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    for id in [1, 2] {
        let calls = world.agent.calls_to(id);
        let switch = calls
            .iter()
            .position(Call::is_activate)
            .unwrap_or_else(|| panic!("vehicle {id} never switched: {calls:?}"));
        assert!(
            matches!(calls[switch - 1], Call::Jobs { .. }),
            "vehicle {id}: activation comes from a read, never from the send's answer: {calls:?}"
        );
    }
}

#[tokio::test]
async fn gate_unavailable_never_fails() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let at_send = [
        (1, ModelGateError::Storage),
        (2, ModelGateError::SignerTrustUnavailable),
    ];
    let while_running = [
        (3, "staged", ModelGateError::Storage),
        (4, "downloading", ModelGateError::SignerTrustUnavailable),
    ];
    let mut models = Vec::new();
    for (id, refusal) in at_send {
        let model = model(&world.dir, &format!("m{id}"), ApprovalState::Approved);
        world.gate.set(&model.sha256, Err(refusal));
        models.push((id, model));
    }
    for (id, ..) in while_running {
        models.push((id, world.approved(&format!("m{id}"))));
    }
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let targets: Vec<_> = models.iter().map(|(id, model)| (*id, model)).collect();
    let rollout = world.start(policy(0), &targets).await;

    for (id, refusal) in at_send {
        let job = world.after_send(&rollout, id).await;
        assert_eq!(job.state, JobState::Queued, "{refusal:?}: {job:?}");
        assert_eq!(job.hold, None, "{refusal:?}");
        assert_eq!(job.word.as_deref(), Some("gate_unavailable"), "{refusal:?}");
        assert!(
            world.agent.submits(id).is_empty(),
            "{refusal:?}: nothing sent"
        );
    }
    for ((id, state, refusal), (_, model)) in while_running.iter().zip(&models[2..]) {
        world.agent.until_reads(*id, 1).await;
        let mut held = between_polls(&world, *id).await;
        world.gate.set(&model.sha256, Err(*refusal));
        world.agent.set_state(*id, state);
        held.release();
        let job = world.settle(&rollout, *id, POLLS, |_| false).await;
        assert_eq!(job.state, JobState::Running, "{refusal:?}: {job:?}");
        assert_eq!(job.word.as_deref(), Some("gate_unavailable"), "{refusal:?}");
        assert_eq!(world.agent.activates(*id), 0, "{refusal:?}: no switch");
        assert_eq!(world.agent.cancels(*id), 0, "{refusal:?}: no cancel");
    }
    let view = world.view(&rollout).await;
    assert!(
        view.jobs.iter().all(|job: &Job| !job.state.is_failure()),
        "a registry that cannot answer fails nothing: {:?}",
        view.jobs
    );
}

#[tokio::test]
async fn revoke_after_switch_recommends_rollback() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    world
        .agent
        .on_activate(1, ActivateAnswer::Accept("switching"));
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    held.release();
    world
        .settle(&rollout, 1, POLLS, |_| world.agent.activates(1) > 0)
        .await;
    assert_eq!(world.agent.activates(1), 1);

    let mut held = between_polls(&world, 1).await;
    world
        .gate
        .set(&detector.sha256, Err(ModelGateError::ModelRevoked));
    world.agent.set_state(1, "pending_commit");
    held.release();
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(world.agent.cancels(1), 0, "a switched job takes no cancel");

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "committed");
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.reason.as_deref(), Some("rollback_recommended"));
    assert_eq!(world.agent.cancels(1), 0);
}

#[tokio::test]
async fn activation_hold_only_on_running() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");

    let mut later = policy(0);
    later.scheduled_at = Some(i64::MAX);
    let waiting = world.start(later, &[(9, &detector)]).await;
    let queued = world.job_of(&waiting, 9).await;
    assert!(
        world
            .execute(
                "UPDATE jobs SET activation_hold = 'armed' WHERE id = ?1",
                &queued.id
            )
            .await
            .is_err(),
        "a queued job holds no activation"
    );

    world.fleet.set(1, Seen::Disarmed);
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;
    let mut held = between_polls(&world, 1).await;
    world.fleet.set(1, Seen::Armed);
    world.agent.set_state(1, "staged");
    held.release();
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed), "{job:?}");
    let events = world.events(&job.id).await;
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.activation_hold, Some(ActivationHold::Armed));
    assert_eq!(
        world.events(&job.id).await,
        events,
        "writing the hold again and again adds no event"
    );
    let states: Vec<&str> = events.iter().map(|(_, to)| to.as_str()).collect();
    assert_eq!(states, ["queued", "dispatching", "running"]);
    assert!(
        world
            .execute(
                "UPDATE jobs SET activation_hold = 'airborne' WHERE id = ?1",
                &job.id
            )
            .await
            .is_err(),
        "only the closed words are stored"
    );

    let mut held = between_polls(&world, 1).await;
    world.fleet.set(1, Seen::Disarmed);
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.activation_hold, None, "cleared at the end");
    assert!(
        world
            .execute(
                "UPDATE jobs SET activation_hold = 'armed' WHERE id = ?1",
                &job.id
            )
            .await
            .is_err(),
        "a finished job holds no activation"
    );
}
