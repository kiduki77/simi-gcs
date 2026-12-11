//! Archive and delete over HTTP (G5-22 section 2 table E).

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use fleet_models::{Asked, Observed, VehicleAi};
use serde_json::{Value, json};
use simi_store::{Durability, StoreError};
use support::{
    ADMIN, OPERATOR, Server, onnx_model, report_empty, report_with_slot, seen, server, sha256_hex,
    vehicle,
};

const AT_MS: i64 = 1_765_000_000_000;

fn agent_too_old() -> Observed {
    Observed::AgentTooOld {
        at_ms: AT_MS,
        age: Duration::from_secs(5),
    }
}

fn unreadable() -> Observed {
    Observed::Unreadable {
        at_ms: AT_MS,
        age: Duration::from_secs(5),
    }
}

fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

/// A sysid list from a body or params, sorted: the design names sets, not an order.
fn sysids(list: &Value) -> Vec<u64> {
    let mut ids: Vec<u64> = list
        .as_array()
        .unwrap_or_else(|| panic!("a sysid list, got {list}"))
        .iter()
        .map(|id| id.as_u64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

async fn archived(server: &Server, n: u32) -> (String, u64) {
    let (sha256, size) = server.onnx(n).await;
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    (sha256, size)
}

async fn delete_with(server: &Server, sha256: &str, acknowledge: &str) -> (StatusCode, Value) {
    server
        .delete(
            &format!("/models/{sha256}?acknowledge_unobserved={acknowledge}"),
            ADMIN,
        )
        .await
}

async fn model_rows(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM models WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn evidence_rows(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM model_evidence WHERE model_sha256 = '{sha256}'"
        ))
        .await
}

async fn tombstones(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT count(*) FROM model_revocations WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn revoked_at(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT revoked_at FROM model_revocations WHERE sha256 = '{sha256}'"
        ))
        .await
}

async fn assert_kept(server: &Server, sha256: &str) {
    assert_eq!(model_rows(server, sha256).await, 1, "the row stays");
    assert!(server.blob(sha256).exists(), "the blob stays");
}

async fn assert_gone(server: &Server, sha256: &str) {
    assert_eq!(model_rows(server, sha256).await, 0, "the row is gone");
    assert_eq!(evidence_rows(server, sha256).await, 0, "evidence is gone");
    assert!(!server.blob(sha256).exists(), "the blob is gone");
}

/// The newest delete audit row, after the audit's second phase has committed.
async fn last_delete_audit(server: &Server) -> (String, Value) {
    server
        .store
        .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
        .await
        .unwrap();
    server
        .audit("fleet.models.delete")
        .await
        .pop()
        .expect("a delete audit row")
}

async fn approval_of(server: &Server, sha256: &str) -> Value {
    let (status, body) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["lifecycle"]["approval"].clone()
}

/// A pending live model with one passing bench record, and its current approval token.
async fn approvable(server: &Server, n: u32) -> (String, String) {
    let (sha256, _) = server.onnx(n).await;
    let (status, body) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "bench: {body}");
    let token = server.token(&sha256).await;
    (sha256, token)
}

/// An approved model, then revoked and archived.
async fn revoked_archived(server: &Server, n: u32) -> String {
    let (sha256, _) = server.approved(n).await;
    let (status, body) = server.revoke(&sha256, "field failure").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    sha256
}

#[tokio::test]
async fn archive_is_idempotent() {
    let server = server().await;
    let (pending, _) = server.onnx(1).await;
    let (approved, _) = server.approved(2).await;
    let (revoked, _) = server.approved(3).await;
    let (status, body) = server.revoke(&revoked, "field failure").await;
    assert_eq!(status, StatusCode::OK, "revoke: {body}");

    for (sha256, state) in [
        (&pending, "pending"),
        (&approved, "approved"),
        (&revoked, "revoked"),
    ] {
        let before = approval_of(&server, sha256).await;
        assert_eq!(before["state"], state, "{before}");

        let (status, first) = server.archive(sha256).await;
        assert_eq!(status, StatusCode::OK, "first archive of {state}: {first}");
        assert_eq!(first["changed"], true, "{first}");
        assert_eq!(first["model"]["sha256"], sha256.as_str(), "{first}");
        let archival = first["model"]["lifecycle"]["archived"].clone();
        assert_eq!(archival["by"], "user:admin", "{first}");
        assert!(archival["at_ms"].as_i64().unwrap() > 0, "{first}");
        assert_eq!(
            first["model"]["lifecycle"]["approval"], before,
            "archive leaves the approval state of a {state} model unchanged"
        );

        let (status, second) = server.archive(sha256).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "second archive of {state}: {second}"
        );
        assert_eq!(second["changed"], false, "{second}");
        assert_eq!(
            second["model"]["lifecycle"]["archived"], archival,
            "the first archival stays"
        );
        assert_eq!(second["model"]["lifecycle"]["approval"], before, "{second}");

        let (status, listed) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["lifecycle"]["archived"], archival, "{listed}");
    }
}

#[tokio::test]
async fn deleting_an_unused_archived_model_removes_row_and_file() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let (status, body) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "bench: {body}");
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    let other = sha256_hex(b"another model");
    server.facts.set(vec![
        vehicle(1, seen(report_empty(), 0)),
        vehicle(2, Observed::NoCompanion),
        vehicle(3, seen(report_with_slot(&other, "active"), 0)),
    ]);

    let (status, body) = server.delete_model(&sha256).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "sha256": sha256,
            "files_deferred": false,
            "stale_sysids": [],
            "unpaired_sysids": [2],
            "acknowledged_sysids": [],
        })
    );
    assert_gone(&server, &sha256).await;
    assert!(
        server.files("blobs").is_empty(),
        "{:?}",
        server.files("blobs")
    );
    let (status, body) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_refused(&(status, body), StatusCode::NOT_FOUND, "unknown_model");

    let (result, outcome) = last_delete_audit(&server).await;
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(outcome["approval_state"], "pending", "{outcome}");
    assert_eq!(outcome["evidence_count"], 1, "{outcome}");
    assert_eq!(
        sysids(&outcome["stale_sysids"]),
        Vec::<u64>::new(),
        "{outcome}"
    );
    assert_eq!(sysids(&outcome["unpaired_sysids"]), vec![2], "{outcome}");
    assert_eq!(
        sysids(&outcome["acknowledged_sysids"]),
        Vec::<u64>::new(),
        "{outcome}"
    );
}

#[tokio::test]
async fn a_model_on_a_vehicle_is_not_deleted() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    let other = sha256_hex(b"another model");
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 0)),
        vehicle(2, seen(report_with_slot(&sha256, "previous"), 0)),
        vehicle(3, seen(report_with_slot(&sha256, "staging"), 0)),
        vehicle(4, seen(report_with_slot(&other, "active"), 0)),
        vehicle(5, seen(report_empty(), 0)),
    ]);

    let answer = server.delete_model(&sha256).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_in_use");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![1, 2, 3],
        "{}",
        answer.1
    );
    assert_kept(&server, &sha256).await;
}

#[tokio::test]
async fn a_model_being_deployed_is_not_deleted() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    let other = sha256_hex(b"another model");
    server.facts.set(vec![vehicle(4, seen(report_empty(), 0))]);
    server.deployments.add(&sha256, "job-1", "rollout-1", 4);
    server.deployments.add(&sha256, "job-3", "rollout-1", 6);
    server.deployments.add(&other, "job-2", "rollout-2", 5);

    let answer = server.delete_model(&sha256).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_in_deployment");
    let mut jobs = answer.1["params"]["jobs"]
        .as_array()
        .unwrap_or_else(|| panic!("jobs: {}", answer.1))
        .clone();
    jobs.sort_by_key(|job| job["job_id"].as_str().unwrap_or_default().to_owned());
    assert_eq!(
        jobs,
        vec![
            json!({ "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 4 }),
            json!({ "job_id": "job-3", "rollout_id": "rollout-1", "sysid": 6 }),
        ]
    );
    assert_kept(&server, &sha256).await;
}

#[tokio::test]
async fn a_paired_vehicle_never_observed_blocks_deletion() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![
        vehicle(1, Observed::Never),
        vehicle(2, agent_too_old()),
        vehicle(3, unreadable()),
        vehicle(4, seen(report_empty(), 0)),
        vehicle(5, Observed::NoCompanion),
    ]);

    let answer = server.delete_model(&sha256).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![1, 2, 3],
        "{}",
        answer.1
    );
    assert_kept(&server, &sha256).await;
}

#[tokio::test]
async fn stale_facts_do_not_block_deletion_but_are_named() {
    let server = server().await;
    let (held, _) = archived(&server, 1).await;
    let (free, _) = archived(&server, 2).await;

    let stale_holding = vehicle(7, seen(report_with_slot(&held, "staging"), 120));
    server.facts.set(vec![stale_holding.clone()]);
    server
        .facts
        .set_refreshed(vec![(stale_holding, Some(Asked::TimedOut))]);
    let answer = server.delete_model(&held).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_in_use");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![7],
        "a stale report is still used: {}",
        answer.1
    );
    assert_kept(&server, &held).await;

    let stale = vehicle(5, seen(report_empty(), 120));
    let fresh = vehicle(6, seen(report_empty(), 0));
    server.facts.set(vec![stale.clone(), fresh.clone()]);
    server.facts.set_refreshed(vec![
        (stale, Some(Asked::TimedOut)),
        (fresh, Some(Asked::Reached)),
    ]);
    let (status, body) = server.delete_model(&free).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(sysids(&body["stale_sysids"]), vec![5], "{body}");
    assert_eq!(body["files_deferred"], false, "{body}");
    assert_gone(&server, &free).await;
    let (result, outcome) = last_delete_audit(&server).await;
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(sysids(&outcome["stale_sysids"]), vec![5], "{outcome}");
}

#[tokio::test]
async fn delete_refuses_when_usage_is_unavailable() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![vehicle(1, seen(report_empty(), 0))]);

    server.deployments.fail.store(true, Ordering::SeqCst);
    let answer = server.delete_model(&sha256).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_use_unavailable",
    );
    assert_kept(&server, &sha256).await;
    server.deployments.fail.store(false, Ordering::SeqCst);

    server.facts.fail.store(true, Ordering::SeqCst);
    let answer = server.delete_model(&sha256).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "model_use_unavailable",
    );
    assert_kept(&server, &sha256).await;
    server.facts.fail.store(false, Ordering::SeqCst);

    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "with both ports back the delete runs: {body}"
    );
    assert_gone(&server, &sha256).await;
}

#[tokio::test]
async fn deleting_twice_answers_404_the_second_time() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;

    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "first delete: {body}");
    assert_gone(&server, &sha256).await;

    let answer = server.delete_model(&sha256).await;
    assert_refused(&answer, StatusCode::NOT_FOUND, "unknown_model");
    assert_gone(&server, &sha256).await;
}

/// Holds `path` open with no sharing at all, as an antivirus scanner or indexer can. std and
/// tokio open with delete sharing on Windows, so only this blocks a remove.
#[cfg(windows)]
fn hold_without_sharing(path: &std::path::Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
#[tokio::test]
async fn a_locked_blob_defers_removal() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    let handle = hold_without_sharing(&server.blob(&sha256));

    let (status, body) = server.delete_model(&sha256).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files_deferred"], true, "{body}");
    assert_eq!(model_rows(&server, &sha256).await, 0, "the row is gone");
    let (status, body) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_refused(&(status, body), StatusCode::NOT_FOUND, "unknown_model");

    drop(handle);
    let server = server.restart().await;
    assert!(
        !server.blob(&sha256).exists(),
        "the next start removes the deferred blob"
    );
}

#[tokio::test]
async fn orphan_blobs_are_swept_at_open() {
    let server = server().await;
    let (kept, _) = server.onnx(1).await;
    let leftover = b"bytes left by a delete that stopped before its file remove";
    let orphan = sha256_hex(leftover);
    std::fs::write(server.blob(&orphan), leftover).unwrap();

    let server = server.restart().await;

    assert!(
        !server.blob(&orphan).exists(),
        "a blob with no models row is removed at open"
    );
    assert!(server.blob(&kept).exists(), "a blob with a row stays");
    assert_eq!(std::fs::read(server.blob(&kept)).unwrap(), onnx_model(1));
    let (status, body) = server.get(&format!("/models/{kept}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_deleted_revoked_model_cannot_be_uploaded_again() {
    let server = server().await;
    let sha256 = revoked_archived(&server, 1).await;
    let revoked_at_ms = revoked_at(&server, &sha256).await;

    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tombstones(&server, &sha256).await, 1, "the tombstone stays");

    let answer = server.upload_raw("det-1.onnx", &onnx_model(1)).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_revoked");
    assert_eq!(
        answer.1["params"],
        json!({ "revoked_at_ms": revoked_at_ms }),
        "{}",
        answer.1
    );
    assert_eq!(model_rows(&server, &sha256).await, 0, "no row comes back");
    assert!(server.files("tmp").is_empty(), "{:?}", server.files("tmp"));
    assert!(
        server.files("blobs").is_empty(),
        "{:?}",
        server.files("blobs")
    );
}

#[tokio::test]
async fn a_deleted_model_uploads_again_as_new() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let (status, body) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "bench: {body}");
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = server.upload_raw("det-1.onnx", &onnx_model(1)).await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sha256"], sha256.as_str(), "{body}");
    assert_eq!(
        body["lifecycle"],
        json!({ "approval": { "state": "pending" }, "archived": null }),
        "{body}"
    );
    assert_eq!(
        evidence_rows(&server, &sha256).await,
        0,
        "no evidence carries over"
    );
    assert_eq!(std::fs::read(server.blob(&sha256)).unwrap(), onnx_model(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_and_approve_race_leaves_a_consistent_row() {
    let server = server().await;

    let (first, token) = approvable(&server, 1).await;
    let (status, body) = server.archive(&first).await;
    assert_eq!(status, StatusCode::OK, "archive: {body}");
    let (status, body) = server.delete_model(&first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = server.approve(&first, &token, "bench passed").await;
    assert_refused(&answer, StatusCode::NOT_FOUND, "unknown_model");
    assert_gone(&server, &first).await;

    let (second, token) = approvable(&server, 2).await;
    let (status, body) = server.approve(&second, &token, "bench passed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = server.delete_model(&second).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_not_archived");
    assert_kept(&server, &second).await;
    assert_eq!(approval_of(&server, &second).await["state"], "approved");

    for n in 100..120 {
        let (sha256, token) = approvable(&server, n).await;
        let (archive_then_delete, approve) = tokio::join!(
            async {
                let archived = server.archive(&sha256).await;
                let deleted = server.delete_model(&sha256).await;
                (archived, deleted)
            },
            server.approve(&sha256, &token, "bench passed"),
        );
        let ((archive_status, archive_body), (delete_status, delete_body)) = archive_then_delete;
        assert_eq!(archive_status, StatusCode::OK, "run {n}: {archive_body}");
        assert_eq!(delete_status, StatusCode::OK, "run {n}: {delete_body}");
        let (approve_status, approve_body) = approve;
        let approve_code = approve_body["code"].as_str().unwrap_or_default();
        assert!(
            approve_status == StatusCode::OK
                || (approve_status == StatusCode::CONFLICT && approve_code == "model_archived")
                || (approve_status == StatusCode::NOT_FOUND && approve_code == "unknown_model"),
            "run {n}: approve answered {approve_status} {approve_body}"
        );
        assert_gone(&server, &sha256).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_racing_a_delete_never_leaves_a_row_without_bytes() {
    let server = server().await;

    let (sha256, _) = archived(&server, 1).await;
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = server.upload_raw("det-1.onnx", &onnx_model(1)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "delete first, then upload: {body}"
    );
    assert_kept(&server, &sha256).await;
    assert_eq!(std::fs::read(server.blob(&sha256)).unwrap(), onnx_model(1));

    let (sha256, _) = archived(&server, 2).await;
    let (status, body) = server.upload_raw("det-2.onnx", &onnx_model(2)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "upload of an existing archived model: {body}"
    );
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "upload first, then delete: {body}");
    assert_gone(&server, &sha256).await;

    for n in 200..220 {
        let data = onnx_model(n);
        let filename = format!("det-{n}.onnx");
        let (sha256, _) = archived(&server, n).await;
        let ((delete_status, delete_body), (upload_status, upload_body)) = tokio::join!(
            server.delete_model(&sha256),
            server.upload_raw(&filename, &data),
        );
        assert_eq!(delete_status, StatusCode::OK, "run {n}: {delete_body}");
        assert!(
            upload_status == StatusCode::OK || upload_status == StatusCode::CREATED,
            "run {n}: upload answered {upload_status} {upload_body}"
        );
        let row = model_rows(&server, &sha256).await == 1;
        let blob = server.blob(&sha256).exists();
        assert_eq!(
            row, blob,
            "run {n}: a row exists exactly when its blob does"
        );
        assert_eq!(
            row,
            upload_status == StatusCode::CREATED,
            "run {n}: only an upload after the delete leaves a row"
        );
        if row {
            assert_eq!(
                std::fs::read(server.blob(&sha256)).unwrap(),
                data,
                "run {n}"
            );
        }
        assert!(
            server.files("tmp").is_empty(),
            "run {n}: {:?}",
            server.files("tmp")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_racing_a_revoked_delete_never_revives_it() {
    let server = server().await;

    let sha256 = revoked_archived(&server, 1).await;
    let (status, body) = server.upload_raw("det-1.onnx", &onnx_model(1)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "upload first answers the existing row: {body}"
    );
    assert_eq!(body["lifecycle"]["approval"]["state"], "revoked", "{body}");
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(model_rows(&server, &sha256).await, 0);
    assert_eq!(
        tombstones(&server, &sha256).await,
        1,
        "only the tombstone stays"
    );
    assert!(
        server.files("blobs").is_empty(),
        "{:?}",
        server.files("blobs")
    );

    let sha256 = revoked_archived(&server, 2).await;
    let revoked_at_ms = revoked_at(&server, &sha256).await;
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer = server.upload_raw("det-2.onnx", &onnx_model(2)).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_revoked");
    assert_eq!(
        answer.1["params"],
        json!({ "revoked_at_ms": revoked_at_ms })
    );
    assert_eq!(model_rows(&server, &sha256).await, 0);
    assert_eq!(tombstones(&server, &sha256).await, 1);
    assert!(
        server.files("blobs").is_empty(),
        "{:?}",
        server.files("blobs")
    );

    for n in 300..320 {
        let sha256 = revoked_archived(&server, n).await;
        let revoked_at_ms = revoked_at(&server, &sha256).await;
        let (filename, data) = (format!("det-{n}.onnx"), onnx_model(n));
        let ((delete_status, delete_body), (upload_status, upload_body)) = tokio::join!(
            server.delete_model(&sha256),
            server.upload_raw(&filename, &data),
        );
        assert_eq!(delete_status, StatusCode::OK, "run {n}: {delete_body}");
        match upload_status {
            StatusCode::OK => assert_eq!(
                upload_body["lifecycle"]["approval"]["state"], "revoked",
                "run {n}: upload first answers the existing revoked row: {upload_body}"
            ),
            StatusCode::CONFLICT => {
                assert_eq!(
                    upload_body["code"], "model_revoked",
                    "run {n}: {upload_body}"
                );
                assert_eq!(
                    upload_body["params"],
                    json!({ "revoked_at_ms": revoked_at_ms }),
                    "run {n}"
                );
            }
            other => panic!("run {n}: upload answered {other} {upload_body}"),
        }
        assert_eq!(
            model_rows(&server, &sha256).await,
            0,
            "run {n}: never a pending row"
        );
        assert_eq!(
            tombstones(&server, &sha256).await,
            1,
            "run {n}: the tombstone stays"
        );
        assert!(
            server.files("blobs").is_empty(),
            "run {n}: {:?}",
            server.files("blobs")
        );
        assert!(
            server.files("tmp").is_empty(),
            "run {n}: {:?}",
            server.files("tmp")
        );
    }
}

/// The port calls made since `from`, keeping only the open-jobs read and the fan-out.
fn usage_calls(server: &Server, from: usize) -> Vec<&'static str> {
    server.log.calls()[from..]
        .iter()
        .copied()
        .filter(|call| matches!(*call, "deployments.open_jobs" | "facts.refresh"))
        .collect()
}

fn set_slot(vehicles: &mut [VehicleAi], sysid: u8, sha256: &str, slot: &str) {
    let vehicle = vehicles
        .iter_mut()
        .find(|vehicle| vehicle.sysid == sysid)
        .expect("the vehicle is registered");
    vehicle.observed = seen(report_with_slot(sha256, slot), 0);
}

#[tokio::test]
async fn a_job_finishing_during_delete_is_caught() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![vehicle(4, seen(report_empty(), 0))]);

    // The job is still open when the delete reads jobs and finishes as the fan-out starts.
    server.deployments.add(&sha256, "job-1", "rollout-1", 4);
    let deployments = Arc::clone(&server.deployments);
    let finished = sha256.clone();
    *server.facts.on_refresh.lock().unwrap() = Some(Box::new(move |vehicles| {
        deployments.clear();
        set_slot(vehicles, 4, &finished, "active");
    }));
    let from = server.log.calls().len();
    let answer = server.delete_model(&sha256).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_in_deployment");
    assert_eq!(
        usage_calls(&server, from).first(),
        Some(&"deployments.open_jobs"),
        "open jobs are read before any fan-out"
    );
    assert_kept(&server, &sha256).await;

    // The job finished before the delete read jobs; only a fan-out started after that read
    // sees the vehicle's new slot. The refresh just before would show the old report.
    *server.facts.on_refresh.lock().unwrap() = None;
    server.deployments.clear();
    server.facts.set(vec![vehicle(4, seen(report_empty(), 0))]);
    let (status, body) = server
        .post(&format!("/models/{sha256}/compatibility/refresh"), OPERATOR)
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a refresh that finished just now: {body}"
    );
    let finished = sha256.clone();
    *server.facts.on_refresh.lock().unwrap() = Some(Box::new(move |vehicles| {
        set_slot(vehicles, 4, &finished, "active");
    }));
    let from = server.log.calls().len();
    let answer = server.delete_model(&sha256).await;

    assert_refused(&answer, StatusCode::CONFLICT, "model_in_use");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![4],
        "{}",
        answer.1
    );
    assert_eq!(
        usage_calls(&server, from),
        vec!["deployments.open_jobs", "facts.refresh"],
        "the delete reads open jobs, then starts exactly one fresh fan-out"
    );
    assert_kept(&server, &sha256).await;
}

#[tokio::test]
async fn a_vehicle_without_a_companion_does_not_block_deletion() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![
        vehicle(4, Observed::NoCompanion),
        vehicle(5, Observed::NoCompanion),
        vehicle(6, seen(report_empty(), 0)),
    ]);

    let (status, body) = server.delete_model(&sha256).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(sysids(&body["unpaired_sysids"]), vec![4, 5], "{body}");
    assert_gone(&server, &sha256).await;
    let (result, outcome) = last_delete_audit(&server).await;
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(sysids(&outcome["unpaired_sysids"]), vec![4, 5], "{outcome}");
}

#[tokio::test]
async fn an_exact_acknowledgement_lets_the_delete_proceed() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![
        vehicle(3, Observed::Never),
        vehicle(7, agent_too_old()),
        vehicle(9, seen(report_empty(), 0)),
    ]);
    let answer = server.delete_model(&sha256).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![3, 7],
        "{}",
        answer.1
    );

    let (status, body) = delete_with(&server, &sha256, "7,3").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(sysids(&body["acknowledged_sysids"]), vec![3, 7], "{body}");
    assert_gone(&server, &sha256).await;
    let (result, outcome) = last_delete_audit(&server).await;
    assert_eq!(result, "accepted", "{outcome}");
    assert_eq!(
        sysids(&outcome["acknowledged_sysids"]),
        vec![3, 7],
        "{outcome}"
    );
}

#[tokio::test]
async fn a_stale_or_partial_acknowledgement_is_refused() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    let unobserved = vec![
        vehicle(3, Observed::Never),
        vehicle(7, unreadable()),
        vehicle(5, Observed::NoCompanion),
        vehicle(9, seen(report_empty(), 0)),
    ];
    server.facts.set(unobserved.clone());

    for (acknowledge, why) in [
        ("3", "misses vehicle 7"),
        ("3,7,9", "names vehicle 9, which reported"),
        ("3,7,5", "names vehicle 5, which has no companion"),
    ] {
        let answer = delete_with(&server, &sha256, acknowledge).await;
        assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
        assert_eq!(
            sysids(&answer.1["params"]["sysids"]),
            vec![3, 7],
            "{why}: {}",
            answer.1
        );
        assert_kept(&server, &sha256).await;
    }

    server.facts.set(vec![
        vehicle(3, Observed::Never),
        vehicle(7, seen(report_empty(), 0)),
    ]);
    let answer = delete_with(&server, &sha256, "3,7").await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![3],
        "vehicle 7 reported since the acknowledgement: {}",
        answer.1
    );
    assert_kept(&server, &sha256).await;

    server.facts.set(vec![
        vehicle(3, seen(report_empty(), 0)),
        vehicle(7, seen(report_empty(), 0)),
    ]);
    let answer = delete_with(&server, &sha256, "3").await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        answer.1["params"]["sysids"],
        json!([]),
        "no vehicle is unobserved now: {}",
        answer.1
    );
    assert_kept(&server, &sha256).await;

    server.facts.set(unobserved);
    let (status, body) = delete_with(&server, &sha256, "3,7").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the exact current set proceeds: {body}"
    );
    assert_gone(&server, &sha256).await;
}

#[tokio::test]
async fn a_malformed_acknowledgement_is_422() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![vehicle(3, Observed::Never)]);
    let too_many = (1..=250)
        .chain([1])
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");

    for acknowledge in ["abc", "3,x", "-3", "0", "251", "300", "3,7,3", &too_many] {
        let answer = delete_with(&server, &sha256, acknowledge).await;
        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_acknowledgement",
        );
        assert_kept(&server, &sha256).await;
    }
}

#[tokio::test]
async fn delete_refusals_follow_the_step_order() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 0)),
        vehicle(2, Observed::Never),
    ]);
    server.deployments.add(&sha256, "job-1", "rollout-1", 1);

    let answer = delete_with(&server, &sha256, "2").await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_in_deployment");
    assert_kept(&server, &sha256).await;

    server.deployments.clear();
    let answer = delete_with(&server, &sha256, "2").await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_in_use");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![1],
        "{}",
        answer.1
    );
    assert_kept(&server, &sha256).await;

    server.facts.set(vec![
        vehicle(1, seen(report_empty(), 0)),
        vehicle(2, Observed::Never),
    ]);
    let answer = server.delete_model(&sha256).await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![2],
        "{}",
        answer.1
    );
    assert_kept(&server, &sha256).await;
}

#[tokio::test]
async fn an_empty_acknowledgement_is_an_empty_list() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    server.facts.set(vec![vehicle(3, Observed::Never)]);

    let answer = delete_with(&server, &sha256, "").await;
    assert_refused(&answer, StatusCode::CONFLICT, "model_use_unknown");
    assert_eq!(
        sysids(&answer.1["params"]["sysids"]),
        vec![3],
        "{}",
        answer.1
    );
    assert_kept(&server, &sha256).await;

    server.facts.set(vec![vehicle(3, seen(report_empty(), 0))]);
    let (status, body) = delete_with(&server, &sha256, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acknowledged_sysids"], json!([]), "{body}");
    assert_gone(&server, &sha256).await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_reupload_reuses_a_deferred_blob() {
    let server = server().await;
    let (sha256, _) = archived(&server, 1).await;
    let handle = hold_without_sharing(&server.blob(&sha256));
    let (status, body) = server.delete_model(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files_deferred"], true, "{body}");
    assert!(
        server.blob(&sha256).exists(),
        "the deferred blob is still on disk"
    );

    let (status, body) = server.upload_raw("det-1.onnx", &onnx_model(1)).await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["lifecycle"]["approval"]["state"], "pending", "{body}");
    assert_eq!(model_rows(&server, &sha256).await, 1);
    assert!(server.files("tmp").is_empty(), "{:?}", server.files("tmp"));

    drop(handle);
    let server = server.restart().await;
    assert!(
        server.blob(&sha256).exists(),
        "the sweep keeps a blob that has a row"
    );
    assert_eq!(std::fs::read(server.blob(&sha256)).unwrap(), onnx_model(1));
    let (status, body) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
