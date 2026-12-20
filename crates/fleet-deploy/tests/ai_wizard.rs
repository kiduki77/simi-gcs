//! The deploy wizard's routine rows (G5-26) the frozen suite leaves to the implementer: who may
//! call it, request bounds, and the preview's quieter groups and notes.

mod ai_support;

use ai_support::{
    ADMIN, Gcs, Seen, SubmitAnswer, World, dxmodel, policy, report, request, row, vehicle,
};
use axum::http::StatusCode;
use fleet_deploy::kinds::ai_model::{AgentFacts, Compatibility};
use fleet_deploy::{JobState, TransferTarget};
use serde_json::{Value, json};
use simi_wire::ai::ApprovalState;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn approved_package(gcs: &Gcs) -> String {
    let sha256 = gcs.register("dxmodel", &dxmodel(b"onnx weights", None, None));
    gcs.world.gate.set(&sha256, Ok(ApprovalState::Approved));
    sha256
}

async fn real_vehicles(gcs: &Gcs, ids: &[u8]) {
    gcs.set_vehicles(
        ids.iter()
            .map(|&id| vehicle(id, TransferTarget::Real))
            .collect(),
    );
    for &id in ids {
        gcs.world.fleet.set(id, Seen::Disarmed);
    }
}

fn start_body(model: &str, targets: &[u8]) -> Value {
    json!({ "request": request(model, targets), "expected": targets })
}

#[tokio::test]
async fn start_twice_one_rollout() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    real_vehicles(&gcs, &[1, 2]).await;

    let (first, second) = tokio::join!(
        gcs.call(
            ADMIN,
            "POST",
            "/rollouts",
            Some(start_body(&model, &[1, 2]))
        ),
        gcs.call(
            ADMIN,
            "POST",
            "/rollouts",
            Some(start_body(&model, &[1, 2]))
        ),
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{first:?} {second:?}"
    );
    let refused = if first.0 == StatusCode::CONFLICT {
        first.1
    } else {
        second.1
    };
    assert_eq!(refused["code"], "vehicle_busy", "{refused}");

    let (status, again) = gcs
        .call(
            ADMIN,
            "POST",
            "/rollouts",
            Some(start_body(&model, &[1, 2])),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["code"], "vehicle_busy");
    assert_eq!(again["params"]["sysids"], json!([1, 2]));
    assert_eq!(gcs.world.rollout_count().await, 1);
}

#[tokio::test]
async fn started_jobs_carry_the_derived_release() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    real_vehicles(&gcs, &[4]).await;

    let (status, preview) = gcs.preview(request(&model, &[4])).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["workload"], ai_support::WORKLOAD);
    let (status, started) = gcs
        .call(ADMIN, "POST", "/rollouts", Some(start_body(&model, &[4])))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["jobs"][0]["sysid"], 4);
    assert_eq!(started["jobs"][0]["wave"], 0);

    gcs.world
        .agent
        .until(|calls| calls.iter().any(|call| call.sysid() == 4))
        .await;
    let sent = gcs.world.agent.submits(4);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].release_digest, preview["release_digest"]);
    assert_eq!(sent[0].workload, ai_support::WORKLOAD);
    assert_eq!(sent[0].approval_state, ApprovalState::Approved);
    assert_eq!(
        sent[0].request_id.as_str(),
        format!("gcs-{}", started["jobs"][0]["job_id"].as_str().unwrap())
    );
    let open = fleet_deploy::open_jobs_with_artifact(&gcs.world.store, &model)
        .await
        .unwrap();
    assert_eq!(open.len(), 1, "the package names its deploy");
}

#[tokio::test]
async fn operators_cannot_use_the_wizard() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    real_vehicles(&gcs, &[1]).await;
    let calls = [
        ("POST", "/rollouts/preview", Some(request(&model, &[1]))),
        ("POST", "/rollouts", Some(start_body(&model, &[1]))),
        ("GET", "/drafts?kind=ai_model", None),
        ("PUT", "/drafts?kind=ai_model", Some(json!({}))),
        ("DELETE", "/drafts?kind=ai_model", None),
    ];
    for (method, path, body) in calls {
        let (status, refused) = gcs.call("operator", method, path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {refused}");
    }
    assert_eq!(gcs.world.rollout_count().await, 0);
}

#[tokio::test]
async fn request_bounds_are_refused() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    real_vehicles(&gcs, &[1, 2]).await;

    let (status, refused) = gcs.preview(request(&model, &[])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "no_targets");
    for targets in [json!([1, 1]), json!([0, 2])] {
        let mut body = request(&model, &[]);
        body["targets"] = targets;
        let (status, refused) = gcs.preview(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["code"], "invalid_targets");
    }
    let mut canary_elsewhere = request(&model, &[1]);
    canary_elsewhere["canary_sysid"] = json!(2);
    let (status, refused) = gcs.preview(canary_elsewhere).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "invalid_targets");
    for max_concurrent in [0, 17] {
        let mut body = request(&model, &[1]);
        body["max_concurrent"] = json!(max_concurrent);
        let (status, refused) = gcs.preview(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["code"], "invalid_rollout_policy");
        assert_eq!(refused["params"]["field"], "max_concurrent");
    }
    for max_concurrent in [1, 16] {
        let mut body = request(&model, &[1]);
        body["max_concurrent"] = json!(max_concurrent);
        let (status, preview) = gcs.preview(body).await;
        assert_eq!(status, StatusCode::OK, "{max_concurrent}: {preview}");
    }

    let (status, missing) = gcs.preview(request(&"cd".repeat(32), &[1])).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["code"], "unknown_model");
}

#[tokio::test]
async fn canary_goes_first_and_alone() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    real_vehicles(&gcs, &[1, 2, 3]).await;
    let mut body = request(&model, &[1, 2, 3]);
    body["strategy"] = json!({ "strategy": "canary", "size": 1, "hold_s": 600 });
    body["canary_sysid"] = json!(3);

    let (status, preview) = gcs.preview(body).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["applicable"], json!([1, 2, 3]));
    assert_eq!(
        preview["waves"],
        json!([{ "wave": 0, "sysids": [3] }, { "wave": 1, "sysids": [1, 2] }])
    );
    assert_eq!(row(&preview, 3)["wave"], 0);
    assert_eq!(row(&preview, 1)["wave"], 1);
}

#[tokio::test]
async fn preview_groups_and_quiet_notes() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = approved_package(&gcs);
    let mut active = vehicle(1, TransferTarget::Real);
    active.agent = AgentFacts::Seen {
        report: report(|_| {}),
        compatibility: Compatibility::Active,
    };
    let mut unknown_storage = vehicle(2, TransferTarget::Real);
    unknown_storage.agent = AgentFacts::Seen {
        report: report(|body| {
            body["ai"].as_object_mut().unwrap().remove("storage");
        }),
        compatibility: Compatibility::BuildRequired { est_s: Some(240) },
    };
    gcs.set_vehicles(vec![active, unknown_storage]);
    for id in [1, 2] {
        gcs.world.fleet.set(id, Seen::Disarmed);
    }

    let (status, preview) = gcs.preview(request(&model, &[1, 2, 7])).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(row(&preview, 1)["group"], "already_applied");
    let quiet = row(&preview, 2);
    assert_eq!(quiet["group"], "deployable", "{quiet}");
    let notes = quiet["notes"].as_array().unwrap();
    assert!(
        notes.contains(&json!({ "note": "storage_maybe_insufficient" })),
        "{quiet}"
    );
    assert!(
        notes.contains(&json!({ "note": "build_required", "est_s": 240 })),
        "{quiet}"
    );
    assert_eq!(row(&preview, 7)["reason"], json!({ "code": "not_paired" }));
    assert_eq!(preview["applicable"], json!([2]));
}

#[tokio::test]
async fn a_draft_over_64_kib_is_refused() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let huge = json!({ "model_sha256": "a".repeat(70 * 1024) });
    let (status, refused) = gcs
        .call(ADMIN, "PUT", "/drafts?kind=ai_model", Some(huge))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    let (status, _) = gcs.call(ADMIN, "GET", "/drafts?kind=ai_model", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn waiting_ground_holds_no_slot() {
    let dir = tempdir();
    let world = World::new(dir.path()).await;
    world.fleet.set(1, Seen::Disarmed);
    world
        .agent
        .on_submit(1, SubmitAnswer::Accept("waiting_ground"));
    let detector = world.approved("detector");
    let rollout = world.start(policy(0), &[(1, &detector)]).await;
    world.agent.until_reads(1, 2).await;
    let job = world.job_of(&rollout, 1).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(job.word.as_deref(), Some("waiting_ground"));
    assert!(
        !job.holds_slot,
        "a job waiting for the ground frees its slot"
    );
}
