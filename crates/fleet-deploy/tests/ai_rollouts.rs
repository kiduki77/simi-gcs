//! The deploy wizard's preview, start and drafts (G5-26), through the HTTP routes.

mod ai_support;

use std::net::IpAddr;

use ai_support::{
    ADMIN, Gcs, OTHER_ADMIN, Seen, dxmodel, policy, report, request, row, sim_pc, vehicle,
};
use axum::http::StatusCode;
use fleet_deploy::TransferTarget;
use fleet_deploy::kinds::ai_model::{AgentFacts, Compatibility, ModelGateError, ModelTarget};
use serde_json::{Value, json};
use simi_wire::ai::ApprovalState;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// A sim vehicle whose companion is on the GCS PC. The listener binds 127.0.0.1 only, so it
/// cannot serve it.
fn same_pc() -> TransferTarget {
    TransferTarget::Sim {
        host: "127.0.0.1".parse::<IpAddr>().unwrap(),
    }
}

fn reason(code: &str) -> Value {
    json!({ "code": code })
}

/// A registered `.dxmodel` the gate approves for real vehicles only when `approved`; sim
/// vehicles always get it as `imported`.
fn package(gcs: &Gcs, approved: bool) -> String {
    let sha256 = gcs.register("dxmodel", &dxmodel(b"onnx weights", None, None));
    let real = if approved {
        Ok(ApprovalState::Approved)
    } else {
        Err(ModelGateError::ApprovalRequired)
    };
    gcs.world.gate.set_for(&sha256, ModelTarget::Real, real);
    gcs.world
        .gate
        .set_for(&sha256, ModelTarget::Sim, Ok(ApprovalState::Imported));
    sha256
}

#[tokio::test]
async fn preview_keeps_armed_vehicles() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = package(&gcs, true);
    gcs.set_vehicles(
        (1..=4)
            .map(|id| vehicle(id, TransferTarget::Real))
            .collect(),
    );
    gcs.world.fleet.set(1, Seen::Armed);
    gcs.world.fleet.forget(2);
    gcs.world.fleet.set(3, Seen::Stale);
    gcs.world.fleet.set(4, Seen::LinkLost);

    let (status, preview) = gcs.preview(request(&model, &[1, 2, 3, 4])).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["applicable"], json!([1, 2, 3, 4]));
    for (id, wait) in [
        (1, "armed"),
        (2, "armed_unknown"),
        (3, "stale"),
        (4, "link_lost"),
    ] {
        let row = row(&preview, id);
        assert_eq!(row["group"], "deployable", "{row}");
        assert_eq!(row["reason"], Value::Null, "{row}");
        let note = json!({ "note": "activation_waits", "reason": wait });
        assert!(
            row["notes"].as_array().unwrap().contains(&note),
            "vehicle {id} downloads now and switches later: {row}"
        );
    }
}

#[tokio::test]
async fn preview_filter_order() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = package(&gcs, false);
    let busy = |active: &str| {
        let active = active.to_owned();
        move |body: &mut Value| body["ai"]["deploy"]["active_job_id"] = json!(active)
    };
    let full = |body: &mut Value| body["ai"]["storage"]["free_mb"] = json!(0);
    let seen = |edit: Box<dyn FnOnce(&mut Value)>, compatibility| AgentFacts::Seen {
        report: report(edit),
        compatibility,
    };
    let mut vehicles = Vec::new();

    // not_paired before agent_too_old.
    let mut v = vehicle(1, sim_pc());
    v.paired = false;
    v.agent = AgentFacts::TooOld;
    vehicles.push(v);
    // agent_too_old before capability_unknown.
    let mut v = vehicle(2, sim_pc());
    v.agent = seen(
        Box::new(|body| {
            body["capabilities"] = json!(["ai_control"]);
            body.as_object_mut().unwrap().remove("ai");
        }),
        Compatibility::Compatible,
    );
    vehicles.push(v);
    // capability_unknown before transfer_unavailable.
    let mut v = vehicle(3, same_pc());
    v.agent = seen(
        Box::new(|body| {
            body.as_object_mut().unwrap().remove("ai");
        }),
        Compatibility::Compatible,
    );
    vehicles.push(v);
    // transfer_unavailable before deploy_in_progress.
    let mut v = vehicle(4, same_pc());
    v.agent = seen(Box::new(busy("agent-4-1")), Compatibility::Compatible);
    vehicles.push(v);
    // deploy_in_progress before storage_insufficient.
    let mut v = vehicle(5, sim_pc());
    v.agent = seen(
        Box::new(move |body| {
            busy("agent-5-1")(body);
            full(body);
        }),
        Compatibility::Compatible,
    );
    vehicles.push(v);
    // storage_insufficient before approval_required.
    let mut v = vehicle(6, TransferTarget::Real);
    v.agent = seen(Box::new(full), Compatibility::Compatible);
    vehicles.push(v);
    // approval_required before incompatible.
    let mut v = vehicle(7, TransferTarget::Real);
    v.agent = seen(
        Box::new(|_| {}),
        Compatibility::Incompatible {
            verdict: "unavailable".into(),
        },
    );
    vehicles.push(v);
    // incompatible on its own.
    let mut v = vehicle(8, sim_pc());
    v.agent = seen(
        Box::new(|_| {}),
        Compatibility::Incompatible {
            verdict: "unavailable".into(),
        },
    );
    vehicles.push(v);
    vehicles.push(vehicle(9, sim_pc()));
    gcs.set_vehicles(vehicles);
    for id in 1..=9 {
        gcs.world.fleet.set(id, Seen::Disarmed);
    }

    let targets: Vec<u8> = (1..=9).collect();
    let (status, preview) = gcs.preview(request(&model, &targets)).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let expected = [
        (1, reason("not_paired")),
        (2, reason("agent_too_old")),
        (3, reason("capability_unknown")),
        (4, reason("transfer_unavailable")),
        (5, reason("deploy_in_progress")),
        (6, reason("storage_insufficient")),
        (7, reason("approval_required")),
        (
            8,
            json!({ "code": "incompatible", "verdict": "unavailable" }),
        ),
    ];
    for (id, why) in expected {
        let row = row(&preview, id);
        assert_eq!(row["group"], "excluded", "{row}");
        assert_eq!(row["reason"], why, "vehicle {id}: {row}");
    }
    assert_eq!(row(&preview, 9)["group"], "deployable");
    assert_eq!(preview["applicable"], json!([9]));
}

#[tokio::test]
async fn preview_target_from_registry_origin() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = package(&gcs, false);
    let mut real = vehicle(1, TransferTarget::Real);
    real.agent = AgentFacts::Seen {
        report: report(|body| body["ai"]["simulated"] = json!(true)),
        compatibility: Compatibility::Compatible,
    };
    gcs.set_vehicles(vec![real]);
    gcs.world.fleet.set(1, Seen::Disarmed);

    let (status, preview) = gcs.preview(request(&model, &[1])).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(row(&preview, 1)["reason"], reason("approval_required"));
    let asked: Vec<_> = gcs
        .world
        .gate
        .calls()
        .into_iter()
        .filter(|(sha, _)| *sha == model)
        .map(|(_, target)| target)
        .collect();
    assert!(asked.contains(&ModelTarget::Real), "{asked:?}");
    assert!(
        !asked.contains(&ModelTarget::Sim),
        "the vehicle's own `simulated` never picks the gate's target: {asked:?}"
    );
}

#[tokio::test]
async fn preview_refuses_non_package() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    gcs.set_vehicles(vec![vehicle(1, TransferTarget::Real)]);
    gcs.world.fleet.set(1, Seen::Disarmed);
    let onnx = gcs.register("onnx", b"\x08\x07raw onnx graph");
    let no_model = gcs.register(
        "dxmodel",
        &dxmodel(b"onnx weights", Some("model.onnx"), None),
    );
    let bad_manifest = gcs.register(
        "dxmodel",
        &dxmodel(b"other weights", None, Some(b"{ not json")),
    );
    for sha256 in [&onnx, &no_model, &bad_manifest] {
        gcs.world.gate.set(sha256, Ok(ApprovalState::Approved));
    }

    let (status, refused) = gcs.preview(request(&onnx, &[1])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "model_not_deployable");
    assert_eq!(refused["params"]["format"], "onnx");
    for sha256 in [&no_model, &bad_manifest] {
        let (status, refused) = gcs.preview(request(sha256, &[1])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["code"], "model_package_invalid");
        assert!(refused["params"]["problem"].is_string(), "{refused}");
    }
    for sha256 in [&onnx, &no_model, &bad_manifest] {
        assert!(
            !gcs.releases.join(sha256).exists(),
            "nothing derived for a package that is not deployable"
        );
    }
    assert_eq!(gcs.world.rollout_count().await, 0);
}

#[tokio::test]
async fn start_refuses_stale_plan() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = package(&gcs, true);
    let mut unpaired = vehicle(3, TransferTarget::Real);
    unpaired.paired = false;
    gcs.set_vehicles(vec![
        vehicle(1, TransferTarget::Real),
        vehicle(2, TransferTarget::Real),
        unpaired,
    ]);
    for id in 1..=3 {
        gcs.world.fleet.set(id, Seen::Disarmed);
    }

    let cases = [
        (json!([1, 2, 3]), json!([]), json!([3])),
        (json!([1]), json!([2]), json!([])),
    ];
    for (expected, added, removed) in cases {
        let body = json!({ "request": request(&model, &[1, 2, 3]), "expected": expected });
        let (status, refused) = gcs.call(ADMIN, "POST", "/rollouts", Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "plan_stale");
        assert_eq!(refused["params"]["added"], added, "{refused}");
        assert_eq!(refused["params"]["removed"], removed, "{refused}");
    }
    assert_eq!(
        gcs.world.rollout_count().await,
        0,
        "a plan the admin did not see starts nothing"
    );
}

#[tokio::test]
async fn drafts_per_user_and_kind() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let path = "/drafts?kind=ai_model";
    let first = json!({
        "model_sha256": "ab".repeat(32),
        "targets": [1, 2],
        "strategy": { "strategy": "canary", "size": 1, "hold_s": 600 },
        "canary_sysid": 1,
        "max_concurrent": 2,
        "max_failures": 1,
        "scheduled_at": 1_765_400_000_000_i64,
        "max_kbps": 500,
    });
    let mut second = first.clone();
    second["targets"] = json!([3]);
    second["max_kbps"] = json!(0);

    let (status, missing) = gcs.call(ADMIN, "GET", path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["code"], "draft_not_found");

    let (status, saved) = gcs.call(ADMIN, "PUT", path, Some(first.clone())).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, read) = gcs.call(ADMIN, "GET", path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read, first);

    let (status, saved) = gcs.call(ADMIN, "PUT", path, Some(second.clone())).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, read) = gcs.call(ADMIN, "GET", path, None).await;
    assert_eq!(read, second, "a second save replaces the first");

    let (status, refused) = gcs
        .call(ADMIN, "PUT", path, Some(json!({ "targets": "all" })))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (_, read) = gcs.call(ADMIN, "GET", path, None).await;
    assert_eq!(read, second, "a refused save keeps the stored draft");

    let (status, other) = gcs.call(OTHER_ADMIN, "GET", path, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another admin's draft: {other}"
    );
    assert_eq!(other["code"], "draft_not_found");

    for (method, body) in [("GET", None), ("PUT", Some(first.clone()))] {
        let (status, refused) = gcs.call(ADMIN, method, "/drafts?kind=ota", body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method}: {refused}"
        );
        assert_eq!(refused["code"], "unknown_draft_kind");
    }

    for _ in 0..2 {
        let (status, body) = gcs.call(ADMIN, "DELETE", path, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let (status, gone) = gcs.call(ADMIN, "GET", path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
}

#[tokio::test]
async fn preview_unreachable_agent_is_note() {
    let dir = tempdir();
    let gcs = Gcs::new(dir.path()).await;
    let model = package(&gcs, false);
    let busy = gcs.world.approved("busy");
    let mut later = policy(0);
    later.scheduled_at = Some(i64::MAX);
    gcs.world.start(later, &[(5, &busy)]).await;

    let unanswered = |id, transfer, agent, paired| {
        let mut v = vehicle(id, transfer);
        v.agent = agent;
        v.paired = paired;
        v
    };
    gcs.set_vehicles(vec![
        unanswered(1, sim_pc(), AgentFacts::Never, true),
        unanswered(2, sim_pc(), AgentFacts::Unreadable, true),
        unanswered(3, sim_pc(), AgentFacts::Never, false),
        unanswered(4, same_pc(), AgentFacts::Never, true),
        unanswered(5, sim_pc(), AgentFacts::Never, true),
        unanswered(6, TransferTarget::Real, AgentFacts::Never, true),
    ]);
    for id in 1..=6 {
        gcs.world.fleet.set(id, Seen::Disarmed);
    }

    let (status, preview) = gcs.preview(request(&model, &[1, 2, 3, 4, 5, 6])).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    for id in [1, 2] {
        let row = row(&preview, id);
        assert_eq!(row["group"], "deployable", "{row}");
        assert!(
            row["notes"]
                .as_array()
                .unwrap()
                .contains(&json!({ "note": "agent_unreachable" })),
            "{row}"
        );
    }
    let gcs_side = [
        (3, "not_paired"),
        (4, "transfer_unavailable"),
        (5, "deploy_in_progress"),
        (6, "approval_required"),
    ];
    for (id, code) in gcs_side {
        let row = row(&preview, id);
        assert_eq!(row["reason"], reason(code), "vehicle {id}: {row}");
    }
    assert_eq!(preview["applicable"], json!([1, 2]));
}
