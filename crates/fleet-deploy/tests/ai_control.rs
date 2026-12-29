//! Rollout and job control on the deploy engine (G5-27): pause, resume, cancel, abandon, and
//! the one list and detail shape every kind shares. Control is stored intent; only a job's own
//! task talks to its vehicle, and it reads that intent before every request.

mod ai_support;

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ai_support::{
    ADMIN, Call, CancelAnswer, FakeAgent, FakeGate, Fleet, HeldRead, POLL, Seen, SubmitAnswer,
    World, policy, yield_once,
};
use axum::http::StatusCode;
use fleet_deploy::{
    BoxFuture, CancelResult, Dispatch, DispatchError, Finish, Gate, HaltReason, Job, JobId,
    JobKindSpec, JobState, ObserveError, Progress, RolloutId, RolloutPolicy, RolloutStatus,
    Strategy,
};
use ops_api::GuardSite;
use serde_json::{Value, json};

/// Reads of a vehicle's job after which a step that needs one read has surely been taken and
/// written: the engine writes what read `n` taught it before read `n + 1` starts.
const POLLS: usize = 3;
/// Year 2100: a rollout scheduled then is never sent during a test.
const FAR_FUTURE_MS: i64 = 4_102_444_800_000;
const OPERATOR: &str = "operator";

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Holds `id`'s next read at the agent and waits until it arrived.
async fn between_polls(world: &World, id: u8) -> HeldRead {
    let held = world.agent.hold_next_read(id);
    held.arrived().await;
    held
}

fn with_policy(strategy: Strategy, max_concurrent: u32, max_failures: u32) -> RolloutPolicy {
    RolloutPolicy {
        strategy,
        max_concurrent: NonZeroU32::new(max_concurrent).unwrap(),
        max_failures,
        scheduled_at: None,
    }
}

fn scheduled() -> RolloutPolicy {
    RolloutPolicy {
        scheduled_at: Some(FAR_FUTURE_MS),
        ..policy(0)
    }
}

/// `text` percent-encoded for a query string.
fn query_text(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// The status word of a rollout summary or detail.
fn status_word(view: &Value) -> String {
    match &view["status"] {
        Value::String(word) => word.clone(),
        Value::Object(status) => status["status"].as_str().unwrap_or_default().to_owned(),
        other => panic!("no status in {view}: {other}"),
    }
}

async fn ok(world: &World, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, answer) = world.control(ADMIN, method, path, body).await;
    assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
    answer
}

async fn refused(world: &World, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (status, answer) = world.control(ADMIN, method, path, body).await;
    (status.as_u16(), answer)
}

async fn job_of(world: &World, rollout: &RolloutId, id: u8) -> Job {
    world.job_of(rollout, id).await
}

/// Waits until `done` holds for the job, however long that takes.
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

/// Waits until `id`'s agent has been asked to cancel `count` times in all.
async fn until_cancels(world: &World, id: u8, count: usize) {
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .filter(|call| call.sysid() == id && call.is_cancel())
                .count()
                >= count
        })
        .await;
}

async fn running(world: &World, rollout: &RolloutId, id: u8) -> Job {
    loop {
        let job = job_of(world, rollout, id).await;
        if job.state == JobState::Running {
            return job;
        }
        assert!(!job.state.is_terminal(), "{job:?}");
        yield_once().await;
    }
}

fn ever_dispatched(events: &[(Option<String>, String)]) -> bool {
    events.iter().any(|(_, to)| to == "dispatching")
}

/// An `ai_profile` job: a config push with no cancel, done once `done` is set.
#[derive(Default)]
struct ProfileKind {
    done: AtomicBool,
}

impl JobKindSpec for ProfileKind {
    fn name(&self) -> &'static str {
        "ai_profile"
    }

    fn gate(&self, _: &Job) -> Gate {
        Gate::Site(GuardSite::AiActivate)
    }

    fn dispatch<'a>(&'a self, _: Dispatch<'a>) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async {
            Ok(Progress::Working {
                word: "pushing".into(),
                holds_slot: false,
            })
        })
    }

    fn observe<'a>(&'a self, _: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        let done = self.done.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(if done {
                Progress::Done {
                    finish: Finish::Succeeded,
                    word: "applied".into(),
                    reason: None,
                    detail: String::new(),
                }
            } else {
                Progress::Working {
                    word: "pushing".into(),
                    holds_slot: false,
                }
            })
        })
    }

    fn poll_interval(&self) -> std::time::Duration {
        POLL
    }
}

async fn with_profiles(dir: &std::path::Path) -> (World, Arc<ProfileKind>) {
    let profiles = Arc::new(ProfileKind::default());
    let world = World::open_with(
        dir,
        Fleet::new(),
        FakeAgent::new(),
        FakeGate::new(),
        vec![profiles.clone()],
    )
    .await;
    (world, profiles)
}

#[tokio::test]
async fn pause_stops_new_sends() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let rollout = world
        .start(
            with_policy(Strategy::AllAtOnce, 1, 0),
            &[(1, &detector), (2, &detector)],
        )
        .await;
    running(&world, &rollout, 1).await;

    let paused = ok(&world, "POST", &format!("/rollouts/{rollout}/pause"), None).await;
    assert_eq!(status_word(&paused), "paused", "{paused}");
    assert_eq!(world.view(&rollout).await.status, RolloutStatus::Paused);
    let audits = world.audits("fleet.rollout.pause").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["rollout_id"], rollout.as_str());
    assert_eq!(audits[0].0["sysids"], json!([1, 2]), "{audits:?}");

    // A running job is still watched while paused.
    world.agent.set_state(1, "committed");
    let first = world
        .settle(&rollout, 1, POLLS, |job| job.state == JobState::Succeeded)
        .await;
    assert_eq!(first.state, JobState::Succeeded, "{first:?}");

    // A tick of the scheduler reaches the paused rollout before a newer one.
    let marker = world.start(policy(0), &[(3, &detector)]).await;
    world
        .agent
        .until(|calls| calls.iter().any(|call| call.sysid() == 3))
        .await;
    assert!(
        world.agent.submits(2).is_empty(),
        "a paused rollout sends nothing new"
    );
    assert_eq!(job_of(&world, &rollout, 2).await.state, JobState::Queued);
    assert_ne!(world.view(&marker).await.status, RolloutStatus::Paused);

    let resumed = ok(&world, "POST", &format!("/rollouts/{rollout}/resume"), None).await;
    assert_ne!(status_word(&resumed), "paused", "{resumed}");
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 2, .. }))
        })
        .await;
    assert_eq!(world.agent.submits(2).len(), 1);
}

#[tokio::test]
async fn paused_rollout_never_activates() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 1).await;
    ok(&world, "POST", &format!("/rollouts/{rollout}/pause"), None).await;

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    held.release();
    let job = world.settle(&rollout, 1, POLLS * 2, |_| false).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(
        world.agent.activates(1),
        0,
        "a paused rollout never switches a vehicle, though the guard passes"
    );
    assert_eq!(world.agent.state(1).as_deref(), Some("staged"));

    ok(&world, "POST", &format!("/rollouts/{rollout}/resume"), None).await;
    let job = world
        .settle(&rollout, 1, POLLS * 2, |job| {
            job.state == JobState::Succeeded
        })
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(world.agent.activates(1), 1, "switched once after resume");
}

#[tokio::test]
async fn resume_lifts_pause_first() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");

    // Paused while halted.
    world
        .agent
        .once_submit(1, SubmitAnswer::Refuse("storage_insufficient", ""));
    let halted = world
        .start(
            with_policy(Strategy::OneByOne, 4, 0),
            &[(1, &detector), (2, &detector)],
        )
        .await;
    until_status(&world, &halted, |status| {
        matches!(status, RolloutStatus::Halted { .. })
    })
    .await;
    let paused = ok(&world, "POST", &format!("/rollouts/{halted}/pause"), None).await;
    assert_eq!(status_word(&paused), "paused", "{paused}");

    let first = ok(&world, "POST", &format!("/rollouts/{halted}/resume"), None).await;
    assert_eq!(
        status_word(&first),
        "halted",
        "the first resume clears the pause only: {first}"
    );
    let view = world.view(&halted).await;
    assert_eq!(
        view.status,
        RolloutStatus::Halted {
            reason: HaltReason::FailureCap
        }
    );
    assert_eq!(view.rollout.paused_at, None);
    assert!(world.agent.submits(2).is_empty(), "still halted");

    ok(&world, "POST", &format!("/rollouts/{halted}/resume"), None).await;
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 2, .. }))
        })
        .await;

    // Paused while a manual wave waits for an admin.
    let batch_size = NonZeroU32::new(1).unwrap();
    let manual = world
        .start(
            with_policy(Strategy::ManualBatches { batch_size }, 4, 0),
            &[(3, &detector), (4, &detector)],
        )
        .await;
    world.agent.until_reads(3, 1).await;
    world.agent.set_state(3, "committed");
    until_status(&world, &manual, |status| {
        *status == RolloutStatus::AwaitingResume
    })
    .await;
    ok(&world, "POST", &format!("/rollouts/{manual}/pause"), None).await;
    let first = ok(&world, "POST", &format!("/rollouts/{manual}/resume"), None).await;
    assert_eq!(status_word(&first), "awaiting_resume", "{first}");
    assert_eq!(world.view(&manual).await.rollout.released_wave, 0);
    assert!(world.agent.submits(4).is_empty());

    ok(&world, "POST", &format!("/rollouts/{manual}/resume"), None).await;
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 4, .. }))
        })
        .await;
}

#[tokio::test]
async fn cancel_rollout_withdraws_and_cancels() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in [1, 2, 4, 5, 6] {
        world.fleet.set(id, Seen::Disarmed);
    }
    // Vehicle 3 prepares its model, and the GCS holds the switch.
    world.fleet.set(3, Seen::Armed);
    world.agent.on_submit(1, SubmitAnswer::Accept("verifying"));
    world.agent.on_submit(3, SubmitAnswer::Accept("staged"));
    let detector = world.approved("detector");
    let mut held = world.agent.hold_next_send(2);
    let rollout = world
        .start(
            with_policy(Strategy::AllAtOnce, 1, 0),
            &[
                (1, &detector),
                (3, &detector),
                (2, &detector),
                (4, &detector),
            ],
        )
        .await;
    held.arrived().await;
    let staged = world
        .settle(&rollout, 3, POLLS, |job| job.activation_hold.is_some())
        .await;
    assert_eq!(staged.state, JobState::Running, "{staged:?}");
    assert_eq!(job_of(&world, &rollout, 1).await.state, JobState::Running);
    assert_eq!(
        job_of(&world, &rollout, 2).await.state,
        JobState::Dispatching
    );
    assert_eq!(job_of(&world, &rollout, 4).await.state, JobState::Queued);

    // The agent answers no cancel until the test read the cancel's own write (#239).
    let cancels = world.agent.hold_cancels();
    let canceling = ok(&world, "POST", &format!("/rollouts/{rollout}/cancel"), None).await;
    assert_eq!(status_word(&canceling), "canceling", "{canceling}");
    let queued = job_of(&world, &rollout, 4).await;
    assert_eq!(queued.state, JobState::Canceled, "{queued:?}");
    assert_eq!(queued.cancel, Some(CancelResult::Unsent));
    for id in [1, 2, 3] {
        let job = job_of(&world, &rollout, id).await;
        assert_eq!(
            job.cancel,
            Some(CancelResult::Pending),
            "vehicle {id}, in the cancel's own write: {job:?}"
        );
    }
    let audits = world.audits("fleet.rollout.cancel").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["rollout_id"], rollout.as_str());

    cancels.release();
    held.release();
    until_status(&world, &rollout, |status| {
        *status == RolloutStatus::Canceled
    })
    .await;
    for id in [1, 2, 3] {
        let job = job_of(&world, &rollout, id).await;
        assert_eq!(job.state, JobState::Canceled, "vehicle {id}: {job:?}");
        assert_eq!(job.cancel, Some(CancelResult::Confirmed), "vehicle {id}");
        assert_eq!(world.agent.state(id).as_deref(), Some("canceled"));
    }
    assert!(
        world.agent.submits(4).is_empty(),
        "a job never sent is never sent"
    );
    assert_eq!(world.agent.activates(3), 0);

    for action in ["pause", "resume"] {
        let (status, body) = refused(
            &world,
            "POST",
            &format!("/rollouts/{rollout}/{action}"),
            None,
        )
        .await;
        assert_eq!(status, 409, "{action}: {body}");
        assert_eq!(body["code"], "rollout_canceled", "{action}: {body}");
    }

    // A rollout still waiting for its start time ends at once.
    let later = world
        .start(scheduled(), &[(5, &detector), (6, &detector)])
        .await;
    let canceled = ok(&world, "POST", &format!("/rollouts/{later}/cancel"), None).await;
    assert_eq!(status_word(&canceled), "canceled", "{canceled}");
    for id in [5, 6] {
        let job = job_of(&world, &later, id).await;
        assert_eq!(job.state, JobState::Canceled, "{job:?}");
        assert_eq!(job.cancel, Some(CancelResult::Unsent));
        assert!(!world.engine.busy(ai_support::sysid(id)).await.unwrap());
    }
    world.start(policy(0), &[(5, &detector)]).await;
}

#[tokio::test]
async fn cancel_results_map() {
    let dir = tempdir();
    let (world, profiles) = with_profiles(dir.path()).await;
    for id in 1..=7 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let cancel = |job: &Job| format!("/jobs/{}/cancel", job.id);

    // Never sent: withdrawn.
    let waiting = world.start(scheduled(), &[(1, &detector)]).await;
    let job = job_of(&world, &waiting, 1).await;
    let answer = ok(&world, "POST", &cancel(&job), None).await;
    assert_eq!(answer["state"], "canceled", "{answer}");
    assert_eq!(answer["cancel"], "unsent", "{answer}");
    assert!(world.agent.submits(1).is_empty());
    let audits = world.audits("fleet.job.cancel").await;
    assert_eq!(audits[0].0["sysid"], 1, "{audits:?}");
    assert_eq!(audits[0].0["job_id"], job.id.as_str());

    // Queued again after a send the agent refused for now: the send may have reached it.
    let mut held = world.agent.hold_next_send(2);
    world
        .agent
        .once_rollback(2, SubmitAnswer::Refuse("vehicle_armed", ""));
    let deferred = world.start_rollback(2).await;
    held.arrived().await;
    world.fleet.set(2, Seen::Armed);
    held.release();
    let job = loop {
        let job = job_of(&world, &deferred, 2).await;
        if job.state == JobState::Queued && ever_dispatched(&world.events(&job.id).await) {
            break job;
        }
        yield_once().await;
    };
    let answer = ok(&world, "POST", &cancel(&job), None).await;
    assert_eq!(answer["state"], "canceled", "{answer}");
    assert_eq!(answer["cancel"], "pending", "ever dispatched: {answer}");
    let job = until_job(&world, &job.id, |job| {
        job.cancel != Some(CancelResult::Pending)
    })
    .await;
    assert_eq!(
        job.cancel,
        Some(CancelResult::Unsent),
        "the agent never listed it: {job:?}"
    );
    assert_eq!(world.agent.rollbacks(2).len(), 1);

    // Running, and the agent cancels: not a failure, so the next wave goes.
    let pair = world
        .start(
            with_policy(Strategy::OneByOne, 4, 0),
            &[(3, &detector), (4, &detector)],
        )
        .await;
    let job = running(&world, &pair, 3).await;
    let answer = ok(&world, "POST", &cancel(&job), None).await;
    assert_eq!(answer["cancel"], "pending", "{answer}");
    let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Confirmed));
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 4, .. }))
        })
        .await;
    assert!(!matches!(
        world.view(&pair).await.status,
        RolloutStatus::Halted { .. }
    ));

    // Already switched: too late, and the job runs to its own end.
    let switched = world.start(policy(0), &[(5, &detector)]).await;
    running(&world, &switched, 5).await;
    world.agent.set_state(5, "probation");
    let job = world
        .settle(&switched, 5, POLLS, |job| {
            job.word.as_deref() == Some("probation")
        })
        .await;
    ok(&world, "POST", &cancel(&job), None).await;
    let job = until_job(&world, &job.id, |job| {
        job.cancel == Some(CancelResult::TooLate)
    })
    .await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    world.agent.set_state(5, "committed");
    let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::TooLate));

    // No answer: still pending, and asked again on every poll.
    world.agent.on_cancel(6, CancelAnswer::Unreachable);
    let silent = world.start(policy(0), &[(6, &detector)]).await;
    let job = running(&world, &silent, 6).await;
    ok(&world, "POST", &cancel(&job), None).await;
    until_cancels(&world, 6, 2).await;
    let job = world.job(&job.id).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Pending));

    // A profile push has no cancel.
    let profile = world
        .start_kind(
            "ai_profile",
            policy(0),
            &[(7, json!({ "profile": "survey" }))],
        )
        .await;
    let job = running(&world, &profile, 7).await;
    let answer = ok(&world, "POST", &cancel(&job), None).await;
    let job = until_job(&world, &job.id, |job| {
        job.cancel == Some(CancelResult::TooLate)
    })
    .await;
    assert_eq!(job.state, JobState::Running, "{answer} {job:?}");
    profiles.done.store(true, Ordering::SeqCst);
    let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::TooLate));
}

#[tokio::test]
async fn canceled_job_never_activates() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    world.agent.on_cancel(1, CancelAnswer::Unreachable);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    let job = running(&world, &rollout, 1).await;
    ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;

    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    held.release();
    let job = world.settle(&rollout, 1, POLLS * 2, |_| false).await;
    assert_eq!(
        world.agent.activates(1),
        0,
        "a job with a cancel is never switched, though the guard passes"
    );
    assert!(world.agent.cancels(1) >= 1, "cancel sent: {job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Pending), "{job:?}");

    world.agent.on_cancel(1, CancelAnswer::Agent);
    let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Confirmed));
    assert_eq!(world.agent.activates(1), 0);
}

#[tokio::test]
async fn too_late_reopens_on_staged() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    world.agent.on_cancel(1, CancelAnswer::AlreadySwitched);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    let job = running(&world, &rollout, 1).await;
    ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
    until_job(&world, &job.id, |job| {
        job.cancel == Some(CancelResult::TooLate)
    })
    .await;
    let cancels = world.agent.cancels(1);

    world.agent.on_cancel(1, CancelAnswer::Unreachable);
    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "staged");
    held.release();
    let job = world
        .settle(&rollout, 1, POLLS, |job| {
            job.cancel == Some(CancelResult::Pending)
        })
        .await;
    assert_eq!(
        job.cancel,
        Some(CancelResult::Pending),
        "staged again means not switched: {job:?}"
    );
    until_cancels(&world, 1, cancels + 1).await;
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(world.agent.activates(1), 0, "{job:?}");

    world.agent.on_cancel(1, CancelAnswer::Agent);
    let job = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Confirmed));
    assert_eq!(world.agent.activates(1), 0);
}

#[tokio::test]
async fn control_during_observe_never_activates() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let mut rollouts = Vec::new();
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
        let rollout = world.start(policy(0), &[(id, &detector)]).await;
        running(&world, &rollout, id).await;
        rollouts.push((id, rollout));
    }
    for (id, rollout) in &rollouts {
        let job = job_of(&world, rollout, *id).await;
        let (path, body) = match id {
            1 => (format!("/jobs/{}/cancel", job.id), None),
            2 => (
                format!("/jobs/{}/abandon", job.id),
                Some(json!({ "reason": "vehicle sent for repair" })),
            ),
            _ => (format!("/rollouts/{rollout}/pause"), None),
        };
        // The read that sees `staged` is in flight while the control lands.
        let mut held = between_polls(&world, *id).await;
        world.agent.set_state(*id, "staged");
        ok(&world, "POST", &path, body).await;
        held.release();
        // The task has answered the held read once it took its next step: a cancel goes out
        // for 1 and 2, and a paused job is read again.
        match id {
            1 | 2 => until_cancels(&world, *id, 1).await,
            _ => {
                world.settle(rollout, *id, POLLS, |_| false).await;
            }
        }
        let job = world.job_of(rollout, *id).await;
        assert_eq!(
            world.agent.activates(*id),
            0,
            "vehicle {id}: control written during the read stops the switch: {job:?}"
        );
    }
}

#[tokio::test]
async fn cancel_waits_for_dispatch_answer() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let released = Arc::new(Mutex::new(Vec::<u8>::new()));
    let early = Arc::new(Mutex::new(Vec::<u8>::new()));
    {
        let (released, early) = (released.clone(), early.clone());
        world.agent.hook(move |call| {
            if call.is_cancel() && !released.lock().unwrap().contains(&call.sysid()) {
                early.lock().unwrap().push(call.sysid());
            }
        });
    }
    let answers = [
        (1, None),
        (2, Some(SubmitAnswer::Refuse("storage_insufficient", ""))),
        (3, Some(SubmitAnswer::Refuse("thermal_high", ""))),
    ];
    for (id, answer) in answers {
        world.fleet.set(id, Seen::Disarmed);
        if let Some(answer) = answer.clone() {
            world.agent.once_submit(id, answer);
        }
        let mut held = world.agent.hold_next_send(id);
        let rollout = world.start(policy(0), &[(id, &detector)]).await;
        held.arrived().await;
        let job = job_of(&world, &rollout, id).await;
        assert_eq!(job.state, JobState::Dispatching);
        let answer_body = ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
        assert_eq!(answer_body["cancel"], "pending", "{answer_body}");
        assert_eq!(world.agent.cancels(id), 0, "vehicle {id}");

        released.lock().unwrap().push(id);
        held.release();
        let job = until_job(&world, &job.id, |job| {
            job.state.is_terminal() && job.cancel != Some(CancelResult::Pending)
        })
        .await;
        assert_eq!(job.state, JobState::Canceled, "vehicle {id}: {job:?}");
        match id {
            1 => {
                assert_eq!(job.cancel, Some(CancelResult::Confirmed), "{job:?}");
                assert_eq!(
                    world.agent.state(1).as_deref(),
                    Some("canceled"),
                    "no orphan agent job"
                );
            }
            _ => {
                assert_eq!(
                    job.cancel,
                    Some(CancelResult::Unsent),
                    "vehicle {id}: {job:?}"
                );
                assert_eq!(world.agent.state(id), None);
            }
        }
        assert_eq!(world.agent.submits(id).len(), 1, "vehicle {id}");
    }
    assert!(
        early.lock().unwrap().is_empty(),
        "a cancel went out while its dispatch was unanswered: {:?}",
        early.lock().unwrap()
    );
}

#[tokio::test]
async fn cancel_intent_survives_concurrent_step() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    for id in 1..=2 {
        world.fleet.set(id, Seen::Disarmed);
        world.agent.on_cancel(id, CancelAnswer::Unreachable);
    }

    // The task writes a new word from a read that began before the cancel.
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    let job = running(&world, &rollout, 1).await;
    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "verifying");
    ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
    held.release();
    let job = until_job(&world, &job.id, |job| {
        job.word.as_deref() == Some("verifying")
    })
    .await;
    assert_eq!(
        job.cancel,
        Some(CancelResult::Pending),
        "the step's write kept the cancel: {job:?}"
    );

    // The task writes an activation hold from a read that began before the cancel.
    let rollout = world.start(policy(0), &[(2, &detector)]).await;
    let job = running(&world, &rollout, 2).await;
    let mut held = between_polls(&world, 2).await;
    world.agent.set_state(2, "staged");
    world.fleet.set(2, Seen::Armed);
    ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
    held.release();
    let job = world.settle(&rollout, 2, POLLS * 2, |_| false).await;
    assert_eq!(job.cancel, Some(CancelResult::Pending), "{job:?}");
    assert_eq!(world.agent.activates(2), 0);
}

#[tokio::test]
async fn abandon_records_reason() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=2 {
        world.fleet.set(id, Seen::Disarmed);
    }
    world.agent.on_cancel(1, CancelAnswer::Unreachable);
    let detector = world.approved("detector");
    let rollout = world
        .start(
            with_policy(Strategy::OneByOne, 4, 0),
            &[(1, &detector), (2, &detector)],
        )
        .await;
    let job = running(&world, &rollout, 1).await;
    let abandon = format!("/jobs/{}/abandon", job.id);

    let too_long = "x".repeat(501);
    for reason in ["", "   ", too_long.as_str()] {
        let (status, body) =
            refused(&world, "POST", &abandon, Some(json!({ "reason": reason }))).await;
        assert_eq!(status, 422, "{reason:?}: {body}");
        assert_eq!(body["code"], "invalid_abandon_reason", "{body}");
    }
    assert_eq!(world.job(&job.id).await.state, JobState::Running);

    // The abandon lands while the task is between its read and its write.
    let mut held = between_polls(&world, 1).await;
    world.agent.set_state(1, "verifying");
    let answer = ok(
        &world,
        "POST",
        &abandon,
        Some(json!({ "reason": "  vehicle lost at sea  " })),
    )
    .await;
    held.release();
    assert_eq!(answer["state"], "abandoned", "{answer}");
    assert_eq!(answer["abandon_note"], "vehicle lost at sea", "{answer}");
    let job = world.settle(&rollout, 1, POLLS, |_| false).await;
    assert_eq!(job.state, JobState::Abandoned, "{job:?}");
    assert_eq!(job.reason.as_deref(), Some("abandoned"));
    assert_eq!(job.abandon_note.as_deref(), Some("vehicle lost at sea"));
    let abandoned_rows = world
        .events(&job.id)
        .await
        .iter()
        .filter(|(_, to)| to == "abandoned")
        .count();
    assert_eq!(abandoned_rows, 1);
    let audits = world.audits("fleet.job.abandon").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["sysid"], 1);
    assert_eq!(audits[0].0["job_id"], job.id.as_str());
    assert_eq!(audits[0].0["reason"], "vehicle lost at sea");

    let (status, body) =
        refused(&world, "POST", &abandon, Some(json!({ "reason": "again" }))).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "job_finished");

    // Not a failure: the next wave goes.
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 2, .. }))
        })
        .await;

    // The vehicle is free, and its agent may still run the old job.
    assert!(!world.engine.busy(ai_support::sysid(1)).await.unwrap());
    let busy_detail = r#"{"job_id":"agent-1-1"}"#;
    world
        .agent
        .once_submit(1, SubmitAnswer::Refuse("workload_busy", busy_detail));
    let again = world.start(policy(0), &[(1, &detector)]).await;
    let job = until_job(&world, &job_of(&world, &again, 1).await.id, |job| {
        job.state.is_terminal()
    })
    .await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    assert_eq!(job.reason.as_deref(), Some("workload_busy"));
    assert_eq!(job.detail, busy_detail);

    world
        .agent
        .once_rollback(1, SubmitAnswer::Refuse("workload_busy", busy_detail));
    let rollback = world.start_rollback(1).await;
    let job = until_job(&world, &job_of(&world, &rollback, 1).await.id, |job| {
        job.state.is_terminal()
    })
    .await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    assert_eq!(job.reason.as_deref(), Some("workload_busy"));
    assert_eq!(job.detail, busy_detail);
}

#[tokio::test]
async fn abandoned_job_is_canceled_later() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    let mut jobs = Vec::new();
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
        world.agent.on_cancel(id, CancelAnswer::Unreachable);
        let rollout = world.start(policy(0), &[(id, &detector)]).await;
        let job = running(&world, &rollout, id).await;
        let answer = ok(
            &world,
            "POST",
            &format!("/jobs/{}/abandon", job.id),
            Some(json!({ "reason": "no longer answers" })),
        )
        .await;
        assert_eq!(answer["cancel"], "pending", "{answer}");
        jobs.push(job.id);
    }

    // Unreachable: still pending, asked again.
    world.agent.set_state(1, "staged");
    until_cancels(&world, 1, 2).await;
    assert_eq!(
        world.job(&jobs[0]).await.cancel,
        Some(CancelResult::Pending)
    );
    world.agent.on_cancel(1, CancelAnswer::Agent);
    let job = until_job(&world, &jobs[0], |job| {
        job.cancel != Some(CancelResult::Pending)
    })
    .await;
    assert_eq!(job.cancel, Some(CancelResult::Confirmed), "{job:?}");
    assert_eq!(job.state, JobState::Abandoned);
    assert_eq!(world.agent.state(1).as_deref(), Some("canceled"));

    world.agent.on_cancel(2, CancelAnswer::AlreadySwitched);
    let job = until_job(&world, &jobs[1], |job| {
        job.cancel != Some(CancelResult::Pending)
    })
    .await;
    assert_eq!(job.cancel, Some(CancelResult::TooLate), "{job:?}");

    world.agent.forget(3);
    world.agent.on_cancel(3, CancelAnswer::Agent);
    let job = until_job(&world, &jobs[2], |job| {
        job.cancel != Some(CancelResult::Pending)
    })
    .await;
    assert_eq!(job.cancel, Some(CancelResult::Unsent), "{job:?}");

    for id in 1..=3 {
        assert_eq!(world.agent.activates(id), 0, "vehicle {id}");
    }
}

#[tokio::test]
async fn abandon_during_dispatch_stays_closed() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let mut held = world.agent.hold_next_send(1);
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    held.arrived().await;
    let job = job_of(&world, &rollout, 1).await;
    assert_eq!(job.state, JobState::Dispatching);
    let answer = ok(
        &world,
        "POST",
        &format!("/jobs/{}/abandon", job.id),
        Some(json!({ "reason": "taken off the line" })),
    )
    .await;
    assert_eq!(answer["state"], "abandoned", "{answer}");
    held.release();

    let job = until_job(&world, &job.id, |job| {
        job.cancel == Some(CancelResult::Confirmed)
    })
    .await;
    assert_eq!(
        job.state,
        JobState::Abandoned,
        "the dispatch answer does not reopen it"
    );
    assert_eq!(world.agent.state(1).as_deref(), Some("canceled"));
    assert_eq!(world.agent.activates(1), 0);
    assert_eq!(world.agent.submits(1).len(), 1);
}

#[test]
fn restart_keeps_control_state() {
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
    let (paused, canceled, canceled_job, abandoned) = before.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        let detector = world.approved("detector");
        for id in 1..=4 {
            world.fleet.set(id, Seen::Disarmed);
            world.agent.on_cancel(id, CancelAnswer::Unreachable);
        }
        let paused = world.start(policy(0), &[(1, &detector)]).await;
        running(&world, &paused, 1).await;
        ok(&world, "POST", &format!("/rollouts/{paused}/pause"), None).await;

        let canceled = world.start(policy(0), &[(2, &detector)]).await;
        running(&world, &canceled, 2).await;
        ok(
            &world,
            "POST",
            &format!("/rollouts/{canceled}/cancel"),
            None,
        )
        .await;

        let one = world.start(policy(0), &[(3, &detector)]).await;
        let canceled_job = running(&world, &one, 3).await.id;
        ok(
            &world,
            "POST",
            &format!("/jobs/{canceled_job}/cancel"),
            None,
        )
        .await;

        let other = world.start(policy(0), &[(4, &detector)]).await;
        let abandoned = running(&world, &other, 4).await.id;
        ok(
            &world,
            "POST",
            &format!("/jobs/{abandoned}/abandon"),
            Some(json!({ "reason": "parked" })),
        )
        .await;
        world.store.clone().close().await.unwrap();
        (paused, canceled, canceled_job, abandoned)
    });
    drop(before);

    let after = runtime();
    after.block_on(async {
        let world = World::open(dir.path(), fleet.clone(), agent.clone(), gate.clone()).await;
        let view = world.view(&paused).await;
        assert!(view.rollout.paused_at.is_some(), "{view:?}");
        assert_eq!(view.status, RolloutStatus::Paused);
        let view = world.view(&canceled).await;
        assert!(view.rollout.canceled_at.is_some(), "{view:?}");
        assert_eq!(view.status, RolloutStatus::Canceling);
        assert_eq!(view.jobs[0].cancel, Some(CancelResult::Pending));
        assert_eq!(
            world.job(&canceled_job).await.cancel,
            Some(CancelResult::Pending)
        );
        let job = world.job(&abandoned).await;
        assert_eq!(job.state, JobState::Abandoned);
        assert_eq!(job.cancel, Some(CancelResult::Pending));
        assert_eq!(job.abandon_note.as_deref(), Some("parked"));

        // Still paused: a prepared model is not switched after the restart.
        let mut held = between_polls(&world, 1).await;
        world.agent.set_state(1, "staged");
        held.release();
        world.settle(&paused, 1, POLLS, |_| false).await;
        assert_eq!(world.agent.activates(1), 0);

        for id in 2..=4 {
            world.agent.on_cancel(id, CancelAnswer::Agent);
        }
        until_status(&world, &canceled, |status| {
            *status == RolloutStatus::Canceled
        })
        .await;
        let job = until_job(&world, &canceled_job, |job| job.state.is_terminal()).await;
        assert_eq!(job.cancel, Some(CancelResult::Confirmed), "{job:?}");
        let job = until_job(&world, &abandoned, |job| {
            job.cancel != Some(CancelResult::Pending)
        })
        .await;
        assert_eq!(
            job.cancel,
            Some(CancelResult::Confirmed),
            "the follow-up cancel goes on after a restart: {job:?}"
        );
        assert_eq!(agent.state(4).as_deref(), Some("canceled"));
    });
}

#[tokio::test]
async fn cancel_during_dispatch_then_deferred_never_resends() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=2 {
        world.fleet.set(id, Seen::Disarmed);
    }
    // 1: the agent refuses for now. 2: the answer is lost and the agent never had the job.
    world
        .agent
        .once_rollback(1, SubmitAnswer::Refuse("vehicle_armed", ""));
    world.agent.once_rollback(2, SubmitAnswer::LoseRequest);
    for id in 1..=2 {
        let mut held = world.agent.hold_next_send(id);
        let rollout = world.start_rollback(id).await;
        held.arrived().await;
        let job = job_of(&world, &rollout, id).await;
        let answer = ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
        assert_eq!(answer["cancel"], "pending", "{answer}");
        held.release();

        let job = until_job(&world, &job.id, |job| {
            job.state.is_terminal() && job.cancel != Some(CancelResult::Pending)
        })
        .await;
        assert_eq!(job.state, JobState::Canceled, "vehicle {id}: {job:?}");
        assert_eq!(job.cancel, Some(CancelResult::Unsent), "vehicle {id}");
        let events = world.events(&job.id).await;
        assert!(
            !events
                .iter()
                .any(|(from, to)| from.as_deref() == Some("dispatching") && to == "queued"),
            "vehicle {id}: a job with a cancel never waits to be sent again: {events:?}"
        );
        world.fleet.set(id, Seen::Disarmed);
        world.settle(&rollout, id, POLLS, |_| false).await;
        assert_eq!(
            world.agent.rollbacks(id).len(),
            1,
            "vehicle {id}: the rollback is never sent again"
        );
    }

    let payload = [(3, json!({ "workload": ai_support::WORKLOAD }))];
    let waiting = world
        .start_kind(
            fleet_deploy::kinds::ai_rollback::KIND,
            scheduled(),
            &payload,
        )
        .await;
    let job = job_of(&world, &waiting, 3).await;
    let written = world
        .execute(
            "UPDATE jobs SET cancel_request = 'pending' WHERE id = ?1 AND state = 'queued'",
            &job.id,
        )
        .await;
    assert!(
        written.is_err(),
        "a queued job with a cancel is not representable: {written:?}"
    );
}

#[tokio::test]
async fn canceled_rollout_requeue_finishes() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    world
        .agent
        .once_submit(1, SubmitAnswer::Refuse("thermal_high", ""));
    let mut held = world.agent.hold_next_send(1);
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    held.arrived().await;
    let canceling = ok(&world, "POST", &format!("/rollouts/{rollout}/cancel"), None).await;
    assert_eq!(status_word(&canceling), "canceling", "{canceling}");
    held.release();

    until_status(&world, &rollout, |status| {
        *status == RolloutStatus::Canceled
    })
    .await;
    let job = job_of(&world, &rollout, 1).await;
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert!(
        !world.engine.busy(ai_support::sysid(1)).await.unwrap(),
        "the vehicle is free"
    );
    let request_id = job.id.request_id();
    let again = world.start(policy(0), &[(1, &detector)]).await;
    running(&world, &again, 1).await;
    let resent = world
        .agent
        .submits(1)
        .iter()
        .filter(|request| request.request_id.as_str() == request_id)
        .count();
    assert_eq!(resent, 1, "the canceled job was never sent again");
}

#[tokio::test]
async fn canceled_canary_halts_rollout() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=5 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let size = NonZeroU32::new(1).unwrap();
    let canary = with_policy(Strategy::Canary { size, hold_s: 0 }, 4, 5);

    let canceled = world
        .start(canary, &[(1, &detector), (2, &detector), (3, &detector)])
        .await;
    let job = running(&world, &canceled, 1).await;
    ok(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
    until_status(&world, &canceled, |status| {
        matches!(status, RolloutStatus::Halted { .. })
    })
    .await;
    assert_eq!(
        world.view(&canceled).await.status,
        RolloutStatus::Halted {
            reason: HaltReason::CanaryFailed
        }
    );
    assert!(world.agent.submits(2).is_empty() && world.agent.submits(3).is_empty());

    let abandoned = world.start(canary, &[(4, &detector), (5, &detector)]).await;
    let job = running(&world, &abandoned, 4).await;
    ok(
        &world,
        "POST",
        &format!("/jobs/{}/abandon", job.id),
        Some(json!({ "reason": "canary pulled" })),
    )
    .await;
    until_status(&world, &abandoned, |status| {
        matches!(status, RolloutStatus::Halted { .. })
    })
    .await;
    assert_eq!(
        world.view(&abandoned).await.status,
        RolloutStatus::Halted {
            reason: HaltReason::CanaryFailed
        }
    );
    assert!(world.agent.submits(5).is_empty());

    ok(
        &world,
        "POST",
        &format!("/rollouts/{canceled}/resume"),
        None,
    )
    .await;
    assert_eq!(
        world.view(&canceled).await.rollout.failures_acknowledged,
        0,
        "a canceled canary is not a failure"
    );
    world
        .agent
        .until(|calls| {
            calls
                .iter()
                .any(|call| matches!(call, Call::Submit { sysid: 2, .. }))
        })
        .await;
}

#[tokio::test]
async fn rollout_list_unifies_kinds() {
    let dir = tempdir();
    let (world, _profiles) = with_profiles(dir.path()).await;
    for id in 1..=6 {
        world.fleet.set(id, Seen::Disarmed);
    }
    world.fleet.set(3, Seen::Armed);
    world.agent.on_cancel(6, CancelAnswer::Unreachable);
    let detector = world.approved("detector");

    let model = world.start(policy(0), &[(1, &detector)]).await;
    let canceled = world.start(scheduled(), &[(2, &detector)]).await;
    ok(
        &world,
        "POST",
        &format!("/rollouts/{canceled}/cancel"),
        None,
    )
    .await;
    let rollback = world.start_rollback(3).await;
    let profile = world
        .start_kind(
            "ai_profile",
            policy(0),
            &[(4, json!({ "profile": "survey" }))],
        )
        .await;
    let paused = world.start(policy(0), &[(5, &detector)]).await;
    ok(&world, "POST", &format!("/rollouts/{paused}/pause"), None).await;
    let canceling = world.start(policy(0), &[(6, &detector)]).await;
    running(&world, &canceling, 6).await;
    ok(
        &world,
        "POST",
        &format!("/rollouts/{canceling}/cancel"),
        None,
    )
    .await;

    // Equal creation times page by id.
    world.sql("UPDATE rollouts SET created_at = 1000").await;
    world
        .sql("UPDATE rollouts SET created_at = 3000 WHERE kind = 'ai_profile'")
        .await;
    world
        .sql("UPDATE rollouts SET created_at = 2000 WHERE kind = 'ai_rollback'")
        .await;
    let mut same: Vec<String> = [&model, &canceled, &paused, &canceling]
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();
    same.sort();
    same.reverse();
    let mut expected = vec![profile.as_str().to_owned(), rollback.as_str().to_owned()];
    expected.extend(same);

    let mut listed = Vec::new();
    let mut summaries = Vec::new();
    let mut path = "/rollouts?limit=2".to_owned();
    loop {
        let page = ok(&world, "GET", &path, None).await;
        let rows = page["rollouts"]
            .as_array()
            .unwrap_or_else(|| panic!("{page}"));
        assert!(rows.len() <= 2, "{page}");
        for row in rows {
            listed.push(row["id"].as_str().unwrap().to_owned());
            summaries.push(row.clone());
        }
        match page["next"].as_str() {
            Some(next) => path = format!("/rollouts?limit=2&before={}", query_text(next)),
            None => break,
        }
    }
    assert_eq!(listed, expected, "newest first, none repeated or skipped");

    let summary = |id: &RolloutId| {
        summaries
            .iter()
            .find(|row| row["id"] == id.as_str())
            .unwrap()
            .clone()
    };
    assert_eq!(summary(&model)["kind"], "ai_model");
    assert_eq!(summary(&model)["model_sha256"], detector.sha256.as_str());
    assert_eq!(summary(&model)["workload"], ai_support::WORKLOAD);
    assert_eq!(summary(&rollback)["kind"], "ai_rollback");
    assert_eq!(summary(&rollback)["workload"], ai_support::WORKLOAD);
    assert_eq!(summary(&profile)["kind"], "ai_profile");
    assert_eq!(status_word(&summary(&paused)), "paused");
    assert_eq!(status_word(&summary(&canceled)), "canceled");
    assert_eq!(status_word(&summary(&canceling)), "canceling");
    assert_eq!(summary(&canceled)["counts"]["canceled"], 1);

    let only = ok(&world, "GET", "/rollouts?kind=ai_rollback", None).await;
    let ids: Vec<&str> = only["rollouts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [rollback.as_str()], "{only}");
}

#[tokio::test]
async fn job_view_and_roles() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    world
        .vehicles
        .register(1, true, Some("release-b"), Some("release-a"));
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    let job = running(&world, &rollout, 1).await;

    let (status, detail) = world
        .control(OPERATOR, "GET", &format!("/jobs/{}", job.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["job_id"], job.id.as_str());
    assert_eq!(detail["sysid"], 1);
    let events = detail["events"]
        .as_array()
        .unwrap_or_else(|| panic!("{detail}"));
    let path: Vec<(&Value, &Value)> = events
        .iter()
        .map(|event| (&event["from"], &event["to"]))
        .collect();
    assert_eq!(
        path,
        [
            (&Value::Null, &json!("queued")),
            (&json!("queued"), &json!("dispatching")),
            (&json!("dispatching"), &json!("running")),
        ],
        "{detail}"
    );
    let (status, view) = world
        .control(OPERATOR, "GET", &format!("/rollouts/{rollout}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["jobs"][0]["job_id"], job.id.as_str(), "{view}");

    let (status, missing) = world
        .control(OPERATOR, "GET", "/jobs/no-such-job", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "unknown_job");
    let (status, missing) = world
        .control(
            OPERATOR,
            "GET",
            "/rollouts/00000000-0000-4000-8000-000000000000",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "unknown_rollout");

    let controls = [
        (format!("/rollouts/{rollout}/pause"), None),
        (format!("/rollouts/{rollout}/resume"), None),
        (format!("/rollouts/{rollout}/cancel"), None),
        (format!("/jobs/{}/cancel", job.id), None),
        (
            format!("/jobs/{}/abandon", job.id),
            Some(json!({ "reason": "operator tries" })),
        ),
        (
            "/vehicles/1/ai/rollback".to_owned(),
            Some(json!({ "workload": ai_support::WORKLOAD })),
        ),
    ];
    for (path, body) in controls {
        let (status, answer) = world.control(OPERATOR, "POST", &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {answer}");
    }
    let job = world.job(&job.id).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.cancel, None);
    assert_eq!(world.view(&rollout).await.rollout.paused_at, None);
    assert_eq!(world.rollout_count().await, 1);
}
