//! What a model revoke would touch, read before revoking (G8-08, DEP-04). Frozen acceptance
//! tests for contract row V1 and safety row V2 of `designs/G8-08.md` §3.

mod support;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::{ADMIN, OPERATOR, Server, report_empty, report_with_slot, seen, server, vehicle};

use fleet_models::Observed;

const REASON: &str = "passed the simulation set";

async fn approved(server: &Server, n: u32) -> String {
    let (sha256, _) = server.onnx(n).await;
    let (status, body) = server
        .post_json(
            &format!("/models/{sha256}/bench-records"),
            ADMIN,
            &json!({ "kind": "bench", "passed": true, "summary": "bench run", "metrics": [] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = server.token(&sha256).await;
    let (status, body) = server.approve(&sha256, &token, REASON).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sha256
}

async fn preview(server: &Server, sha256: &str) -> (StatusCode, Value) {
    server
        .get(&format!("/models/{sha256}/revoke-preview"), OPERATOR)
        .await
}

async fn approval_state(server: &Server, sha256: &str) -> Value {
    let (status, model) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{model}");
    model["lifecycle"]["approval"]["state"].clone()
}

#[tokio::test]
async fn revoke_preview_names_what_revoke_touches() {
    let server = server().await;
    let sha256 = approved(&server, 1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
        vehicle(2, seen(report_with_slot(&sha256, "previous"), 5)),
        vehicle(3, Observed::Never),
        vehicle(4, Observed::NoCompanion),
        vehicle(5, seen(report_empty(), 120)),
        vehicle(6, seen(report_empty(), 5)),
    ]);
    server.deployments.add(&sha256, "job-1", "rollout-1", 6);
    server.deployments.add(&sha256, "job-2", "rollout-2", 7);
    server.deployments.add("other", "job-3", "rollout-3", 8);

    let (status, shown) = preview(&server, &sha256).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown,
        json!({
            "sha256": sha256,
            "stage": "approved",
            "refusal": null,
            "vehicles": {
                "running": [1],
                "installed": [2],
                "unknown": [3],
                "stale": [5],
                "unpaired": [4],
            },
            "open_jobs": [
                { "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 6 },
                { "job_id": "job-2", "rollout_id": "rollout-2", "sysid": 7 },
            ],
            "rollout_ids": ["rollout-1", "rollout-2"],
        })
    );
    assert_eq!(
        approval_state(&server, &sha256).await,
        "approved",
        "a preview changes nothing"
    );
    assert!(server.audit("fleet.models.revoke").await.is_empty());
}

#[tokio::test]
async fn revoke_preview_unknown_model() {
    let server = server().await;
    let unknown = "0".repeat(64);
    let (status, refused) = preview(&server, &unknown).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_model", "{refused}");
}

#[tokio::test]
async fn revoke_preview_unknown_is_null() {
    let server = server().await;
    let sha256 = approved(&server, 1).await;
    server.facts.set(vec![vehicle(
        1,
        seen(report_with_slot(&sha256, "active"), 5),
    )]);
    server.deployments.add(&sha256, "job-1", "rollout-1", 2);

    server.facts.fail.store(true, Ordering::SeqCst);
    let (status, shown) = preview(&server, &sha256).await;
    server.facts.fail.store(false, Ordering::SeqCst);
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["vehicles"],
        Value::Null,
        "unknown vehicles, never none: {shown}"
    );
    assert_eq!(
        shown["open_jobs"],
        json!([{ "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 2 }]),
        "{shown}"
    );

    server.deployments.fail.store(true, Ordering::SeqCst);
    let (status, shown) = preview(&server, &sha256).await;
    server.deployments.fail.store(false, Ordering::SeqCst);
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(
        shown["open_jobs"],
        Value::Null,
        "unknown jobs, never none: {shown}"
    );
    assert_eq!(shown["rollout_ids"], Value::Null, "{shown}");
    assert_eq!(shown["vehicles"]["running"], json!([1]), "{shown}");
}
