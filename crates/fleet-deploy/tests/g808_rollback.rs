//! Rolling a whole AI rollout back after a preview (G8-08, DEP-14), and turning an ended AI
//! rollout's leftover vehicles into a new draft (DEP-11). Frozen acceptance tests: one per
//! safety, data-loss and contract row R1 to R8, D1 and D2 of `designs/G8-08.md` §3, named as the
//! row names it.

mod ai_support;

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ai_support::{
    ADMIN, Gcs, Model, Seen, SubmitAnswer, WORKLOAD, World, policy, sysid, yield_once,
};
use axum::http::StatusCode;
use fleet_deploy::kinds::ai_rollback::KIND as ROLLBACK;
use fleet_deploy::{HoldReason, Job, JobId, JobState, RolloutId, RolloutPolicy, Strategy};
use serde_json::{Value, json};
use simi_store::rusqlite::{Connection, OpenFlags};

const PREVIOUS: &str = "release-previous";
const OTHER: &str = "release-other";
const START: &str = "fleet.rollback.start";
/// Year 2100: a rollout scheduled then is never sent during a test.
const FAR_FUTURE_MS: i64 = 4_102_444_800_000;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Succeeded,
    Failed,
    Running,
}

fn reached(job: &Job, outcome: Outcome) -> bool {
    match outcome {
        Outcome::Succeeded => job.state == JobState::Succeeded,
        Outcome::Failed => job.state == JobState::Failed,
        Outcome::Running => job.state == JobState::Running,
    }
}

fn spread(max_concurrent: u32, max_failures: u32) -> RolloutPolicy {
    RolloutPolicy {
        strategy: Strategy::AllAtOnce,
        max_concurrent: NonZeroU32::new(max_concurrent).unwrap(),
        max_failures,
        scheduled_at: None,
    }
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

/// An `ai_model` rollout of `model` in which each vehicle reaches its outcome.
async fn origin(
    world: &World,
    model: &Model,
    policy: RolloutPolicy,
    plan: &[(u8, Outcome)],
) -> RolloutId {
    for (id, outcome) in plan {
        let answer = match outcome {
            Outcome::Succeeded => SubmitAnswer::Accept("committed"),
            Outcome::Failed => SubmitAnswer::Refuse("storage_insufficient", ""),
            Outcome::Running => SubmitAnswer::Accept("downloading"),
        };
        world.agent.on_submit(*id, answer);
    }
    let targets: Vec<_> = plan.iter().map(|(id, _)| (*id, model)).collect();
    let rollout = world.start(policy, &targets).await;
    for (id, outcome) in plan {
        let job = world.job_of(&rollout, *id).await;
        let job = until_job(world, &job.id, |job| {
            reached(job, *outcome) || job.state.is_terminal()
        })
        .await;
        assert!(reached(&job, *outcome), "vehicle {id}: {job:?}");
    }
    rollout
}

/// A registered, paired vehicle whose cached report runs `model` with `PREVIOUS` before it.
fn running_model(world: &World, id: u8, model: &Model) {
    world.vehicles.register(
        id,
        true,
        Some(&model.payload.release_digest),
        Some(PREVIOUS),
    );
}

async fn preview(world: &World, rollout: &RolloutId) -> Value {
    let (status, body) = world
        .control(
            ADMIN,
            "GET",
            &format!("/rollouts/{rollout}/rollback-preview"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn roll_back(world: &World, rollout: &RolloutId, expected: &[u8]) -> (StatusCode, Value) {
    world
        .control(
            ADMIN,
            "POST",
            &format!("/rollouts/{rollout}/rollback"),
            Some(json!({ "expected": expected })),
        )
        .await
}

fn candidate(preview: &Value, id: u8) -> Value {
    preview["vehicles"]
        .as_array()
        .unwrap_or_else(|| panic!("no vehicles in {preview}"))
        .iter()
        .find(|row| row["sysid"] == id)
        .unwrap_or_else(|| panic!("no row for {id} in {preview}"))
        .clone()
}

/// A reason as a plain code or as `{ "code": .. }`.
fn code(reason: &Value) -> Value {
    match reason {
        Value::Object(object) => object.get("code").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    }
}

fn rollout_of(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

fn sysids_of(jobs: &Value) -> Vec<u64> {
    jobs.as_array()
        .unwrap_or_else(|| panic!("not a list: {jobs}"))
        .iter()
        .map(|job| job["sysid"].as_u64().unwrap())
        .collect()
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

async fn rollback_jobs(world: &World) -> usize {
    let mut found = 0;
    for job in world.all_jobs().await {
        if job.kind == ROLLBACK {
            found += 1;
        }
    }
    found
}

#[tokio::test]
async fn rollback_preview_groups_vehicles() {
    let dir = tempdir();
    let world = World::with_parked(dir.path()).await;
    for id in 1..=10 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let newer = world.approved("newer");
    let plan: Vec<(u8, Outcome)> = (1..=8)
        .map(|id| (id, Outcome::Succeeded))
        .chain([(9, Outcome::Running), (10, Outcome::Failed)])
        .collect();
    let rollout = origin(&world, &detector, policy(255), &plan).await;
    for id in 1..=10 {
        running_model(&world, id, &detector);
    }
    world.fleet.set(2, Seen::Armed);
    world.vehicles.register(
        3,
        false,
        Some(&detector.payload.release_digest),
        Some(PREVIOUS),
    );
    world.vehicles.register(4, true, None, None);
    world
        .vehicles
        .register(5, true, Some(OTHER), Some(PREVIOUS));
    world
        .vehicles
        .register(6, true, Some(&detector.payload.release_digest), None);
    // A later deploy to 7; its cached report still names the rollout's release.
    origin(&world, &newer, policy(0), &[(7, Outcome::Succeeded)]).await;
    world.start_parked(8).await;

    let shown = preview(&world, &rollout).await;
    assert_eq!(shown["rollout_id"], rollout.as_str(), "{shown}");
    assert_eq!(shown["workload"], WORKLOAD, "{shown}");
    assert_eq!(
        shown["release_digest"], detector.payload.release_digest,
        "{shown}"
    );
    assert_eq!(
        sysids_of(&shown["vehicles"]),
        (1..=10).collect::<Vec<u64>>(),
        "every vehicle, in target order: {shown}"
    );
    let one = candidate(&shown, 1);
    assert_eq!(one["group"], "rollbackable", "{one}");
    assert_eq!(one["wait"], Value::Null, "{one}");
    assert_eq!(one["from_release"], detector.payload.release_digest);
    assert_eq!(one["to_release"], PREVIOUS);
    let two = candidate(&shown, 2);
    assert_eq!(two["group"], "rollbackable", "{two}");
    assert_eq!(code(&two["wait"]), "armed", "{two}");
    for (id, reason) in [
        (3, "not_paired"),
        (4, "active_unknown"),
        (5, "active_changed"),
        (6, "no_previous"),
        (7, "superseded"),
        (8, "deploy_in_progress"),
    ] {
        let row = candidate(&shown, id);
        assert_eq!(row["group"], "excluded", "vehicle {id}: {row}");
        assert_eq!(code(&row["reason"]), reason, "vehicle {id}: {row}");
    }
    assert_eq!(candidate(&shown, 9)["group"], "in_progress", "{shown}");
    assert_eq!(candidate(&shown, 10)["group"], "not_succeeded", "{shown}");
}

#[tokio::test]
async fn rollout_rollback_starts_one_job_per_committed_vehicle() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let rollout = origin(
        &world,
        &detector,
        spread(4, 255),
        &[
            (1, Outcome::Succeeded),
            (2, Outcome::Succeeded),
            (3, Outcome::Running),
            (4, Outcome::Succeeded),
        ],
    )
    .await;
    for id in 1..=3 {
        running_model(&world, id, &detector);
    }
    world.vehicles.register(
        4,
        false,
        Some(&detector.payload.release_digest),
        Some(PREVIOUS),
    );
    let before = world.rollout_count().await;

    let (status, started) = roll_back(&world, &rollout, &[1, 2]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(sysids_of(&started["jobs"]), [1, 2], "{started}");
    assert_eq!(started["withdrawn"], json!([3]), "{started}");
    let back = rollout_of(&started);
    assert_ne!(back, rollout);
    assert_eq!(world.rollout_count().await, before + 1);

    let view = world.view(&back).await;
    assert_eq!(view.rollout.kind, ROLLBACK);
    assert_eq!(view.rollout.policy.strategy, Strategy::AllAtOnce);
    assert_eq!(
        view.rollout.policy.max_concurrent.get(),
        4,
        "the origin's max_concurrent"
    );
    assert_eq!(view.rollout.policy.max_failures, 2, "one per target");
    assert_eq!(view.rollout.policy.scheduled_at, None);
    assert_eq!(view.jobs.len(), 2, "{:?}", view.jobs);
    for (job, id) in view.jobs.iter().zip([1, 2]) {
        assert_eq!(job.sysid, sysid(id));
        assert_eq!(job.payload["workload"], WORKLOAD, "{:?}", job.payload);
        assert_eq!(
            job.payload["from_release"], detector.payload.release_digest,
            "{:?}",
            job.payload
        );
        assert_eq!(job.payload["to_release"], PREVIOUS, "{:?}", job.payload);
        assert_eq!(
            job.payload["origin_rollout_id"],
            rollout.as_str(),
            "{:?}",
            job.payload
        );
        let listed = started["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["sysid"] == id)
            .unwrap()
            .clone();
        assert_eq!(listed["job_id"], job.id.as_str(), "{started}");
    }

    let origin_view = world.view(&rollout).await;
    assert!(
        origin_view.rollout.canceled_at.is_some(),
        "the origin is canceled in the same transaction: {origin_view:?}"
    );
    let withdrawn = world.job_of(&rollout, 3).await;
    assert!(withdrawn.cancel.is_some(), "{withdrawn:?}");

    let audits = world.audits(START).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    let params = &audits[0].0;
    assert_eq!(params["rollout_id"], back.as_str(), "{params}");
    assert_eq!(params["origin_rollout_id"], rollout.as_str(), "{params}");
    assert_eq!(params["sysids"], json!([1, 2]), "{params}");
    assert_eq!(params["withdrawn_sysids"], json!([3]), "{params}");

    for (id, job) in [1, 2].into_iter().zip(&view.jobs) {
        until_rollbacks(&world, id, 1).await;
        let sent = world.agent.rollbacks(id);
        assert_eq!(sent[0].request_id.as_str(), job.id.request_id());
    }
    assert!(world.agent.rollbacks(4).is_empty());
}

#[tokio::test]
async fn rollout_rollback_refused_while_blocked() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=5 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let plan: Vec<_> = (1..=5).map(|id| (id, Outcome::Succeeded)).collect();
    let rollout = origin(&world, &detector, policy(0), &plan).await;
    for id in 1..=5 {
        running_model(&world, id, &detector);
    }
    world.fleet.set(2, Seen::Armed);
    world.fleet.forget(3);
    world.fleet.set(4, Seen::Stale);
    world.fleet.set(5, Seen::LinkLost);
    let before = world.rollout_count().await;

    let shown = preview(&world, &rollout).await;
    for id in 1..=5 {
        assert_eq!(candidate(&shown, id)["group"], "rollbackable", "{shown}");
    }
    let (status, refused) = roll_back(&world, &rollout, &[1, 2, 3, 4, 5]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "maintenance_blocked", "{refused}");
    assert_eq!(
        refused["params"]["blockers"],
        json!([
            { "sysid": 2, "reason": "armed" },
            { "sysid": 3, "reason": "armed_unknown" },
            { "sysid": 4, "reason": "stale" },
            { "sysid": 5, "reason": "link_lost" },
        ]),
        "every blocking target, by sysid: {refused}"
    );
    assert_eq!(world.rollout_count().await, before, "no rollout");
    assert_eq!(world.view(&rollout).await.rollout.canceled_at, None);
    assert!(world.audits(START).await.is_empty());
    for id in 1..=5 {
        assert!(world.agent.rollbacks(id).is_empty(), "vehicle {id}");
    }
}

#[tokio::test]
async fn rollout_rollback_plan_stale() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let plan: Vec<_> = (1..=3).map(|id| (id, Outcome::Succeeded)).collect();
    let rollout = origin(&world, &detector, policy(0), &plan).await;
    for id in 1..=3 {
        running_model(&world, id, &detector);
    }
    let before = world.rollout_count().await;

    for (expected, added, removed) in [
        (vec![1, 2], json!([3]), json!([])),
        (vec![1, 2, 3, 4], json!([]), json!([4])),
    ] {
        let (status, refused) = roll_back(&world, &rollout, &expected).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "plan_stale", "{refused}");
        assert_eq!(refused["params"]["added"], added, "{refused}");
        assert_eq!(refused["params"]["removed"], removed, "{refused}");
    }
    assert_eq!(world.rollout_count().await, before, "nothing written");
    assert_eq!(world.view(&rollout).await.rollout.canceled_at, None);
    assert!(world.audits(START).await.is_empty());

    let ((first, a), (second, b)) = tokio::join!(
        roll_back(&world, &rollout, &[1, 2, 3]),
        roll_back(&world, &rollout, &[1, 2, 3])
    );
    let mut statuses = [first, second];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{a} {b}"
    );
    let loser = if first == StatusCode::CONFLICT { a } else { b };
    assert_eq!(loser["code"], "plan_stale", "{loser}");
    assert_eq!(
        world.rollout_count().await,
        before + 1,
        "one rollback rollout"
    );
    assert_eq!(rollback_jobs(&world).await, 3, "one job per vehicle");
}

#[tokio::test]
async fn rollback_never_rolls_back_twice() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=4 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let newer = world.approved("newer");
    let plan: Vec<_> = (1..=4).map(|id| (id, Outcome::Succeeded)).collect();
    let rollout = origin(&world, &detector, policy(0), &plan).await;
    for id in 1..=4 {
        running_model(&world, id, &detector);
    }
    world
        .vehicles
        .register(2, true, Some(OTHER), Some(PREVIOUS));

    // Vehicle 1 was rolled back on its own; its cached report has not caught up.
    let (status, single) = world
        .control(
            ADMIN,
            "POST",
            "/vehicles/1/ai/rollback",
            Some(json!({ "workload": WORKLOAD })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{single}");
    until_rollbacks(&world, 1, 1).await;
    world.agent.set_state(1, "committed");
    let single: JobId = serde_json::from_value(single["job_id"].clone()).unwrap();
    until_job(&world, &single, |job| job.state.is_terminal()).await;
    // Vehicle 4 got a newer model since; its cached report has not caught up.
    origin(&world, &newer, policy(0), &[(4, Outcome::Succeeded)]).await;

    let shown = preview(&world, &rollout).await;
    for (id, reason) in [(1, "superseded"), (2, "active_changed"), (4, "superseded")] {
        let row = candidate(&shown, id);
        assert_eq!(row["group"], "excluded", "vehicle {id}: {row}");
        assert_eq!(code(&row["reason"]), reason, "vehicle {id}: {row}");
    }
    assert_eq!(candidate(&shown, 3)["group"], "rollbackable", "{shown}");

    let before = world.rollout_count().await;
    let (status, refused) = roll_back(&world, &rollout, &[1, 2, 3, 4]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "plan_stale", "{refused}");
    assert_eq!(refused["params"]["removed"], json!([1, 2, 4]), "{refused}");
    assert_eq!(world.rollout_count().await, before);

    let (status, started) = roll_back(&world, &rollout, &[3]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(sysids_of(&started["jobs"]), [3], "{started}");
    until_rollbacks(&world, 3, 1).await;

    let (status, again) = roll_back(&world, &rollout, &[1]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(world.rollout_count().await, before + 1);
    assert_eq!(
        world.agent.rollbacks(1).len(),
        1,
        "vehicle 1 rolled back once"
    );
    assert!(world.agent.rollbacks(2).is_empty());
    assert!(world.agent.rollbacks(4).is_empty());
}

/// Whether the store at `db` has committed an `ai_rollback` job, read on its own connection.
fn rollback_job_committed(db: &Path) -> bool {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM jobs WHERE kind = 'ai_rollback'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    count > 0
}

#[tokio::test]
async fn rollout_rollback_holds_at_send() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = origin(&world, &detector, policy(0), &[(1, Outcome::Succeeded)]).await;
    running_model(&world, 1, &detector);

    // The vehicle arms at the first guard check after the rollback's jobs are committed: after
    // every check the route makes, before any the engine makes.
    let db = dir.path().join("gcs.db");
    let armed = Arc::new(AtomicBool::new(false));
    let arming = armed.clone();
    world.fleet.before_check(move || {
        if !arming.load(Ordering::SeqCst) && rollback_job_committed(&db) {
            arming.store(true, Ordering::SeqCst);
            vec![(1, Seen::Armed)]
        } else {
            Vec::new()
        }
    });

    let (status, started) = roll_back(&world, &rollout, &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let back = rollout_of(&started);
    let job = world.job_of(&back, 1).await;
    let held = until_job(&world, &job.id, |job| job.hold.is_some()).await;
    assert!(armed.load(Ordering::SeqCst));
    assert_eq!(held.state, JobState::Queued, "{held:?}");
    assert_eq!(held.hold, Some(HoldReason::Armed), "{held:?}");
    assert!(
        world.agent.rollbacks(1).is_empty(),
        "no rollback goes out while the guard refuses"
    );

    world.fleet.set(1, Seen::Disarmed);
    until_rollbacks(&world, 1, 1).await;
    world.agent.set_state(1, "committed");
    let done = until_job(&world, &job.id, |job| job.state.is_terminal()).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(
        world.agent.rollbacks(1).len(),
        1,
        "one rollback after the disarm"
    );
}

#[tokio::test]
async fn rollback_refusals() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let single = world.start_rollback(1).await;

    let path = format!("/rollouts/{single}/rollback-preview");
    let (status, refused) = world.control(ADMIN, "GET", &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "rollback_unsupported", "{refused}");
    assert_eq!(refused["params"]["kind"], ROLLBACK, "{refused}");
    let (status, refused) = roll_back(&world, &single, &[1]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "rollback_unsupported", "{refused}");
    assert_eq!(refused["params"]["kind"], ROLLBACK, "{refused}");

    let unknown: RolloutId =
        serde_json::from_value(json!("00000000-0000-4000-8000-000000000000")).unwrap();
    let path = format!("/rollouts/{unknown}/rollback-preview");
    let (status, refused) = world.control(ADMIN, "GET", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_rollout", "{refused}");
    let (status, refused) = roll_back(&world, &unknown, &[1]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_rollout", "{refused}");
    assert!(world.audits(START).await.is_empty());
}

#[tokio::test]
async fn origin_after_rollback_refuses_retry() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    for id in 1..=2 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let rollout = origin(
        &world,
        &detector,
        policy(255),
        &[(1, Outcome::Succeeded), (2, Outcome::Failed)],
    )
    .await;
    for id in 1..=2 {
        running_model(&world, id, &detector);
    }
    let (status, started) = roll_back(&world, &rollout, &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let jobs_before = world.all_jobs().await.len();

    let (status, refused) = world
        .control(
            ADMIN,
            "POST",
            &format!("/rollouts/{rollout}/vehicles/2/retry"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "rollout_canceled", "{refused}");
    assert_eq!(world.all_jobs().await.len(), jobs_before, "no job");
    assert_eq!(world.agent.submits(2).len(), 1, "sent once, never again");
}

// --- The remaining-vehicles draft ----------------------------------------------------------------

async fn draft(gcs: &Gcs) -> (StatusCode, Value) {
    gcs.call(ADMIN, "GET", "/drafts?kind=ai_model", None).await
}

async fn remaining(gcs: &Gcs, rollout: &RolloutId) -> (StatusCode, Value) {
    gcs.call(
        ADMIN,
        "POST",
        &format!("/rollouts/{rollout}/remaining-draft"),
        None,
    )
    .await
}

async fn put_old_draft(gcs: &Gcs) -> Value {
    let old = json!({
        "model_sha256": null, "targets": [9], "strategy": null, "canary_sysid": null,
        "max_concurrent": 1, "max_failures": 0, "scheduled_at": null, "max_kbps": 0,
    });
    let (status, body) = gcs
        .call(ADMIN, "PUT", "/drafts?kind=ai_model", Some(old))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn remaining_draft_names_unfinished_vehicles() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let world = &gcs.world;
    for id in 1..=7 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let rollout = origin(
        world,
        &detector,
        spread(8, 4),
        &[
            (1, Outcome::Succeeded),
            (2, Outcome::Failed),
            (3, Outcome::Running),
            (4, Outcome::Running),
            (5, Outcome::Running),
        ],
    )
    .await;
    world.agent.forget(3);
    let job = world.job_of(&rollout, 4).await;
    let (status, body) = world
        .control(ADMIN, "POST", &format!("/jobs/{}/cancel", job.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = world.job_of(&rollout, 5).await;
    let (status, body) = world
        .control(
            ADMIN,
            "POST",
            &format!("/jobs/{}/abandon", job.id),
            Some(json!({ "reason": "left in the field" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (id, end) in [
        (3, JobState::Lost),
        (4, JobState::Canceled),
        (5, JobState::Abandoned),
    ] {
        let job = world.job_of(&rollout, id).await;
        let job = until_job(world, &job.id, |job| job.state.is_terminal()).await;
        assert_eq!(job.state, end, "vehicle {id}: {job:?}");
    }
    put_old_draft(&gcs).await;

    let (status, drafted) = remaining(&gcs, &rollout).await;
    assert_eq!(status, StatusCode::OK, "{drafted}");
    assert_eq!(
        drafted,
        json!({
            "model_sha256": detector.sha256,
            "targets": [2, 3, 4, 5],
            "strategy": serde_json::to_value(Strategy::AllAtOnce).unwrap(),
            "canary_sysid": null,
            "max_concurrent": 8,
            "max_failures": 4,
            "scheduled_at": null,
            "max_kbps": detector.payload.max_kbps,
        })
    );
    let (status, stored) = draft(&gcs).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored, drafted, "the admin's draft is replaced");
    let audits = world.audits("fleet.draft.save").await;
    let last = &audits.last().unwrap().0;
    assert_eq!(last["rollout_id"], rollout.as_str(), "{audits:?}");
    assert_eq!(last["sysids"], json!([2, 3, 4, 5]), "{audits:?}");

    // A canceled rollout is ended too; its schedule is not carried over.
    let canceled = world
        .start(
            RolloutPolicy {
                scheduled_at: Some(FAR_FUTURE_MS),
                ..policy(0)
            },
            &[(6, &detector), (7, &detector)],
        )
        .await;
    let (status, body) = world
        .control(ADMIN, "POST", &format!("/rollouts/{canceled}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, drafted) = remaining(&gcs, &canceled).await;
    assert_eq!(status, StatusCode::OK, "{drafted}");
    assert_eq!(drafted["targets"], json!([6, 7]), "{drafted}");
    assert_eq!(drafted["scheduled_at"], Value::Null, "{drafted}");
    assert_eq!(drafted["model_sha256"], detector.sha256, "{drafted}");
}

#[tokio::test]
async fn remaining_draft_refusals() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let world = &gcs.world;
    for id in 1..=3 {
        world.fleet.set(id, Seen::Disarmed);
    }
    let detector = world.approved("detector");
    let open = origin(world, &detector, policy(0), &[(1, Outcome::Running)]).await;
    let done = origin(world, &detector, policy(0), &[(2, Outcome::Succeeded)]).await;
    let single = world.start_rollback(3).await;
    until_rollbacks(world, 3, 1).await;
    world.agent.set_state(3, "committed");
    let job = world.job_of(&single, 3).await;
    until_job(world, &job.id, |job| job.state.is_terminal()).await;
    let old = put_old_draft(&gcs).await;

    for (rollout, code) in [
        (&open, "rollout_not_finished"),
        (&done, "nothing_remaining"),
        (&single, "remaining_draft_unsupported"),
    ] {
        let (status, refused) = remaining(&gcs, rollout).await;
        assert_eq!(status, StatusCode::CONFLICT, "{code}: {refused}");
        assert_eq!(refused["code"], code, "{refused}");
    }
    let (_, refused) = remaining(&gcs, &single).await;
    assert_eq!(refused["params"]["kind"], ROLLBACK, "{refused}");
    let unknown: RolloutId =
        serde_json::from_value(json!("00000000-0000-4000-8000-000000000000")).unwrap();
    let (status, refused) = remaining(&gcs, &unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_rollout", "{refused}");

    let (status, stored) = draft(&gcs).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored, old, "a refused draft leaves the admin's draft");
}
