//! The control routes' own edges (G5-27, implementer-owned rows): repeated and late control
//! actions, list bounds, and refused input.

mod ai_support;

use ai_support::{ADMIN, Seen, World, policy, yield_once};
use fleet_deploy::{JobState, RolloutStatus};
use serde_json::{Value, json};

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

async fn admin(world: &World, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (status, body) = world.control(ADMIN, method, path, body).await;
    (status.as_u16(), body)
}

#[tokio::test]
async fn repeated_and_late_control_actions() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;

    let pause = format!("/rollouts/{rollout}/pause");
    let (status, first) = admin(&world, "POST", &pause, None).await;
    assert_eq!(status, 200, "{first}");
    let (status, again) = admin(&world, "POST", &pause, None).await;
    assert_eq!(status, 200, "a second pause answers as the first: {again}");
    assert_eq!(again["paused_at"], first["paused_at"], "{again}");
    assert_eq!(world.view(&rollout).await.status, RolloutStatus::Paused);

    admin(&world, "POST", &format!("/rollouts/{rollout}/resume"), None).await;
    world.agent.until_reads(1, 1).await;
    world.agent.set_state(1, "staged");
    loop {
        if world.view(&rollout).await.status == RolloutStatus::Finished {
            break;
        }
        yield_once().await;
    }
    for action in ["pause", "resume", "cancel"] {
        let (status, body) = admin(
            &world,
            "POST",
            &format!("/rollouts/{rollout}/{action}"),
            None,
        )
        .await;
        assert_eq!(status, 409, "{action}: {body}");
        assert_eq!(body["code"], "rollout_finished", "{action}: {body}");
    }
    let job = world.job_of(&rollout, 1).await;
    assert_eq!(job.state, JobState::Succeeded);
    let (status, body) = admin(&world, "POST", &format!("/jobs/{}/cancel", job.id), None).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "job_finished");

    let (status, body) = admin(
        &world,
        "POST",
        "/jobs/no-such-job/abandon",
        Some(json!({ "reason": "gone" })),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "unknown_job");
    let (status, body) = admin(
        &world,
        "POST",
        "/rollouts/00000000-0000-4000-8000-000000000000/cancel",
        None,
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "unknown_rollout");
}

#[tokio::test]
async fn list_bounds_and_refused_input() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    let detector = world.approved("detector");
    for id in 1..=3 {
        world.start(policy(0), &[(id, &detector)]).await;
    }

    let (status, page) = admin(&world, "GET", "/rollouts?limit=0", None).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(
        page["rollouts"].as_array().unwrap().len(),
        1,
        "at least one"
    );
    let (status, page) = admin(&world, "GET", "/rollouts?limit=1000", None).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["rollouts"].as_array().unwrap().len(), 3);
    assert_eq!(page["next"], Value::Null, "the last page has no next");
    let (status, page) = admin(&world, "GET", "/rollouts?open=false", None).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["rollouts"], json!([]), "every rollout is open");

    for cursor in ["nonsense", "12_not%20an%20id", "x_0000"] {
        let (status, body) =
            admin(&world, "GET", &format!("/rollouts?before={cursor}"), None).await;
        assert_eq!(status, 422, "{cursor}: {body}");
        assert_eq!(body["code"], "invalid_cursor", "{body}");
    }

    world.vehicles.register(1, true, None, None);
    for workload in ["", "Camera", "camera..detection", "a.b.c.d.e"] {
        let (status, body) = admin(
            &world,
            "POST",
            "/vehicles/1/ai/rollback",
            Some(json!({ "workload": workload })),
        )
        .await;
        assert_eq!(status, 422, "{workload:?}: {body}");
        assert_eq!(body["code"], "invalid_workload", "{body}");
    }
}
