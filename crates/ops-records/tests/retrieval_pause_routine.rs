//! G8-09 implementer-owned rows of `POST /retrievals/{id}/pause`: who may pause, the paused state
//! in the list, a deletion of a sortie with a paused job, and two pauses at once.

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use simi_http::{AssistantClass, Role};
use support::*;

const PAUSE_AUDIT: &str = "records.retrieval_pause";
const PATH: &str = "logs/fc.bin";
const LOG3: &[u8] = b"0123456789ab";

async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn pause(gcs: &Gcs, id: i64) -> (StatusCode, Value) {
    gcs.call("POST", &format!("/retrievals/{id}/pause"), None)
        .await
}

fn partial(gcs: &Gcs, id: i64) -> std::path::PathBuf {
    gcs.archive.root().join(".partial").join(id.to_string())
}

#[tokio::test]
async fn a_pause_is_for_operators_and_never_for_the_assistant() {
    let gcs = gcs().await;
    let id = gcs
        .insert_job(
            S1,
            1,
            "interrupted",
            Some("companion_unreachable"),
            &[(PATH, LOG3)],
        )
        .await;
    assert_eq!(
        gcs.assistant_class("POST", "/retrievals/{id}/pause"),
        AssistantClass::Forbidden
    );

    gcs.sign_out();
    let (status, refused) = pause(&gcs, id).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{refused}");
    gcs.sign_in();
    assert_eq!(gcs.job_state(id).await.0, "interrupted");

    gcs.act_as(Role::Operator);
    let (status, paused) = pause(&gcs, id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["state"], "paused");
}

#[tokio::test]
async fn paused_jobs_are_listed_by_their_state() {
    let gcs = gcs().await;
    let id = gcs
        .insert_job(S1, 1, "failed", Some("hash_mismatch"), &[(PATH, LOG3)])
        .await;
    gcs.insert_job(
        S2,
        1,
        "interrupted",
        Some("companion_unreachable"),
        &[(PATH, LOG3)],
    )
    .await;
    assert_eq!(pause(&gcs, id).await.0, StatusCode::OK);

    let (status, page) = gcs.call("GET", "/retrievals?state=paused", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<&Value> = page["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| &job["id"])
        .collect();
    assert_eq!(ids, [&json!(id)], "{page}");
}

#[tokio::test]
async fn deleting_a_sortie_cancels_its_paused_job_and_its_partial() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    let id = gcs
        .insert_job(
            S1,
            1,
            "interrupted",
            Some("companion_unreachable"),
            &[(PATH, LOG3)],
        )
        .await;
    std::fs::create_dir_all(partial(&gcs, id)).unwrap();
    std::fs::write(partial(&gcs, id).join("kept.part"), b"0123").unwrap();
    assert_eq!(pause(&gcs, id).await.0, StatusCode::OK);

    let (status, deleted) = gcs.delete(S1, json!({"reason": "시험 비행"})).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(
        gcs.job_state(id).await,
        ("cancelled".to_owned(), Some("sortie_deleted".to_owned()))
    );
    let dir = partial(&gcs, id);
    eventually(async || (!dir.exists()).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_pauses_of_a_running_job_write_one_audit_row() {
    let gcs = gcs().await;
    gcs.companion
        .list(vec![Listed::new(S1, 1, &[(PATH, LOG3)])]);
    let gate = gcs.companion.pace();
    let (status, job) = gcs
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": S1})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();
    gate.add_permits(1);
    eventually(async || (gcs.listed_job(id).await["received_bytes"] == CHUNK).then_some(())).await;

    let (first, second) = tokio::join!(pause(&gcs, id), pause(&gcs, id));
    let answers = [first, second];
    let paused = answers
        .iter()
        .filter(|(status, body)| *status == StatusCode::OK && body["state"] == "paused")
        .count();
    let refused = answers
        .iter()
        .filter(|(status, body)| {
            *status == StatusCode::CONFLICT && body["code"] == "retrieval_in_progress"
        })
        .count();
    assert!(paused >= 1, "{answers:?}");
    assert_eq!(paused + refused, 2, "{answers:?}");
    assert_eq!(gcs.audits(PAUSE_AUDIT).await.len(), 1, "one audit row");
    assert_eq!(gcs.job_state(id).await.0, "paused");
    assert_eq!(gcs.companion.fetched.lock().unwrap().len(), 1);
}
