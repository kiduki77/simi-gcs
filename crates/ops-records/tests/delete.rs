//! Deleting held sorties (spec REC-22): `DELETE /sorties/{device_id}/{sortie_id}`,
//! `POST /sorties/delete` and `GET /sorties/deletion-candidates` (G6-10a rows D, C and X3).

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use ops_api::{Armed, Sysid};
use ops_records::index::{RESTORED_MARKER, SortieIndexRow};
use ops_records::retrieval::{RetrievalReason, RetrievalState};
use serde_json::{Value, json};
use simi_http::{AssistantClass, Role};
use support::*;

const AUDIT: &str = "records.sortie_delete";

fn reason() -> Value {
    json!({"reason": "시험 비행"})
}

fn with_flag() -> Value {
    json!({"reason": "시험 비행", "confirm_last_copy": true})
}

/// The sortie is held as before: its row, its file rows and its files, and no record of a delete.
async fn assert_untouched(gcs: &Gcs, sortie: &str, files: &[(&str, &[u8])], what: &str) {
    let key = key(sortie);
    let held = gcs.held(&key).await;
    assert!(held.is_some(), "{what}: the index row stays");
    assert_eq!(
        gcs.file_rows(&key).await,
        files.len() as i64,
        "{what}: the file rows stay"
    );
    let dir = gcs.generation_dir(&key, held.unwrap().row.generation.get());
    for (path, bytes) in files {
        assert_eq!(
            std::fs::read(dir.join(path)).ok().as_deref(),
            Some(*bytes),
            "{what}: {path} stays on disk"
        );
    }
    assert!(
        gcs.tombstones(&key).await.is_empty(),
        "{what}: no tombstone"
    );
    assert!(
        gcs.audits(AUDIT)
            .await
            .iter()
            .all(|audit| audit["sortie_id"] != sortie),
        "{what}: no audit row"
    );
}

/// Waits until the deletion book holds an entry for `sortie`, and returns it with its sequence.
async fn until_book_entry(gcs: &Gcs, sortie: &str) -> (u64, Value) {
    let mut book = gcs.deletions.book();
    let found = tokio::time::timeout(
        Duration::from_secs(5),
        book.wait_for(|book| {
            book.recent
                .iter()
                .any(|(_, entry)| entry.sortie_id == sortie)
        }),
    )
    .await
    .expect("the deletion book gains the sortie")
    .expect("the deletions hold the sender");
    let (seq, entry) = found
        .recent
        .iter()
        .find(|(_, entry)| entry.sortie_id == sortie)
        .unwrap();
    (*seq, serde_json::to_value(entry).unwrap())
}

#[tokio::test]
async fn delete_removes_index_then_files_and_audits_with_sysid() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let before = gcs.deletions.book().borrow().next_seq;

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["outcome"], "deleted");
    assert_eq!(deleted["device_id"], DEVICE);
    assert_eq!(deleted["sortie_id"], S1);
    assert_eq!(deleted["generation"], 1);
    assert_eq!(deleted["file_count"], 3);
    assert_eq!(deleted["bytes"], bytes_of(&files));
    assert_eq!(deleted["release_state"], Value::Null);
    assert_eq!(deleted["last_copy_confirmed"], false);

    assert!(gcs.held(&key).await.is_none(), "the index row is gone");
    assert_eq!(gcs.file_rows(&key).await, 0, "its file rows are gone");
    let tombstones = gcs.tombstones(&key).await;
    assert_eq!(tombstones.len(), 1, "{tombstones:?}");
    assert_eq!(tombstones[0]["generation"], 1);
    assert_eq!(tombstones[0]["sysid"], 3);
    assert_eq!(tombstones[0]["file_count"], 3);
    assert_eq!(tombstones[0]["bytes"], bytes_of(&files));
    assert_eq!(tombstones[0]["reason"], "시험 비행");
    assert_eq!(tombstones[0]["cancelled_jobs"], json!([]));
    assert_eq!(tombstones[0]["last_copy_confirmed"], 0);

    let audits = gcs.audits(AUDIT).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(
        audits[0],
        json!({
            "sysid": 3,
            "device_id": DEVICE,
            "sortie_id": S1,
            "generation": 1,
            "files": 3,
            "bytes": bytes_of(&files),
            "reason": "시험 비행",
            "release_state": null,
            "confirm_last_copy": false,
            "cancelled_jobs": [],
        })
    );
    assert_eq!(gcs.audit_results(AUDIT).await, vec!["accepted".to_owned()]);

    let (seq, entry) = until_book_entry(&gcs, S1).await;
    assert!(
        seq >= before,
        "the entry is newer than the book before the delete"
    );
    assert_eq!(
        entry,
        json!({"device_id": DEVICE, "sortie_id": S1, "generation": 1, "sysid": 3})
    );
    assert_eq!(gcs.deletions.book().borrow().recent.len(), 1, "one entry");

    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
    gcs.until_gone(&gcs.sortie_dir(&key)).await;
    gcs.until_gone(&gcs.archive.root().join(DEVICE)).await;
}

#[tokio::test]
async fn delete_requires_a_reason() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    let refused = [
        json!({}),
        json!({"reason": ""}),
        json!({"reason": "  \t "}),
        json!({"reason": "가".repeat(501)}),
        json!({"reason": "bell \u{7} rings"}),
        json!({"reason": "delete \u{7f}"}),
        json!({"reason": "next line \u{85}"}),
        json!({"reason": "abc \u{202e} cba"}),
        json!({"reason": "isolate \u{2066} x"}),
    ];
    for body in refused {
        let (status, answer) = gcs.delete(S1, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(answer["code"], "invalid_reason", "{body}");
        assert_eq!(
            answer["params"],
            json!({"min_chars": 1, "max_chars": 500}),
            "{body}"
        );
        assert_untouched(&gcs, S1, &files, &body.to_string()).await;
    }

    let padded = format!("  {}  ", "가".repeat(500));
    let (status, answer) = gcs.delete(S1, json!({"reason": padded})).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "500 Hangul after trimming pass: {answer}"
    );
    assert_eq!(answer["outcome"], "deleted");
    assert_eq!(
        gcs.tombstones(&key(S1)).await[0]["reason"],
        "가".repeat(500),
        "the reason is stored trimmed"
    );
}

#[tokio::test]
async fn delete_is_admin_only() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    assert_eq!(
        gcs.assistant_class("DELETE", "/sorties/{device_id}/{sortie_id}"),
        AssistantClass::Forbidden
    );
    assert_eq!(
        gcs.assistant_class("POST", "/sorties/delete"),
        AssistantClass::Forbidden
    );

    gcs.act_as(Role::Operator);
    let (status, answer) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    let (status, answer) = gcs
        .delete_batch(json!({"keys": [{"device_id": DEVICE, "sortie_id": S1}], "reason": "x"}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_untouched(&gcs, S1, &three_files(), "an operator's delete").await;

    gcs.act_as(Role::Admin);
    let (status, answer) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "an admin deletes it: {answer}");
}

#[tokio::test]
async fn deleting_an_unheld_sortie_is_not_found() {
    let gcs = gcs().await;
    for path in [
        "/sorties/not-a-device/3-20261208T101500Z".to_owned(),
        format!("/sorties/{DEVICE}/..%2F..%2Fetc"),
        format!("/sorties/{DEVICE}/{S2}"),
    ] {
        let (status, answer) = gcs.call("DELETE", &path, Some(reason())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {answer}");
        assert_eq!(answer["code"], "sortie_not_held", "{path}");
    }
    assert_eq!(gcs.all_tombstones().await, 0);
    assert_eq!(gcs.audit_count().await, 0);
}

#[tokio::test]
async fn deleting_twice_answers_already_deleted() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let (status, first) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    gcs.until_gone(&gcs.archive.root().join(DEVICE)).await;

    // A leftover of the tombstone's generation that no row or open job names, as a crash
    // mid-cleanup leaves it.
    gcs.write_files(&key, 1, &[("logs/fc.bin", LOG)]);
    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
    assert_eq!(again["generation"], 1);
    assert_eq!(again["file_count"], 3);
    assert_eq!(again["bytes"], bytes_of(&files));
    assert_eq!(gcs.tombstones(&key).await.len(), 1, "no second tombstone");
    assert_eq!(gcs.audits(AUDIT).await.len(), 1, "no second audit row");
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
    gcs.until_gone(&gcs.archive.root().join(DEVICE)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_deletes_of_one_sortie_delete_once() {
    let gcs = gcs().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let path = format!("/sorties/{DEVICE}/{S1}");
    let first = gcs.call_detached("DELETE", &path, Some(reason()));
    let second = gcs.call_detached("DELETE", &path, Some(reason()));
    let answers = [first.await.unwrap(), second.await.unwrap()];

    let deleted = answers
        .iter()
        .filter(|(status, body)| *status == StatusCode::OK && body["outcome"] == "deleted")
        .count();
    assert_eq!(deleted, 1, "exactly one deletes: {answers:?}");
    for (status, body) in &answers {
        let fine = (*status == StatusCode::OK
            && (body["outcome"] == "deleted" || body["outcome"] == "already_deleted"))
            || (*status == StatusCode::CONFLICT && body["code"] == "sortie_deletion_in_progress");
        assert!(fine, "{status} {body}");
    }
    assert_eq!(gcs.tombstones(&key).await.len(), 1);
    assert_eq!(gcs.audits(AUDIT).await.len(), 1);
}

#[tokio::test]
async fn a_running_retrieval_refuses_the_delete() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    let gate = gcs.companion.pace();
    let (status, job) = gcs.start(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();

    let (status, refused) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retrieval_in_progress");
    assert_eq!(gcs.listed_job(id).await["state"], "running");
    assert!(gcs.held(&key(S1)).await.is_none(), "nothing indexed yet");
    assert_eq!(gcs.all_tombstones().await, 0);

    gate.add_permits(1 << 20);
    gcs.until_job(id, "verified").await;
    assert!(
        gcs.held(&key(S1)).await.is_some(),
        "the job runs on to verified"
    );
}

#[tokio::test]
async fn a_release_in_flight_refuses_the_delete() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    gcs.hold(S1, 1, &files).await;
    let _release = gcs.call_detached(
        "POST",
        &format!("/sorties/{DEVICE}/{S1}/release"),
        Some(json!({"generation": 1})),
    );
    let mut pending = false;
    for _ in 0..500 {
        let rows = gcs
            .store
            .read(|conn| {
                Ok::<_, simi_store::StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM sortie_releases WHERE state = 'pending'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap();
        if rows == 1 {
            pending = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        pending,
        "the release wrote its intent and waits on the vehicle"
    );

    let (status, refused) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_in_progress");
    assert!(gcs.held(&key(S1)).await.is_some());
    assert_eq!(gcs.all_tombstones().await, 0);
}

#[tokio::test]
async fn deleting_cancels_the_open_job_of_the_sortie() {
    for (state, reason_text, at) in [
        ("paused_armed", Some("armed"), 1),
        ("interrupted", Some("companion_unreachable"), 2),
        ("failed", Some("archive_write_failed"), 2),
    ] {
        let gcs = gcs().await;
        let files = three_files();
        let key = gcs.hold(S1, 1, &files).await;
        let id = gcs.insert_job(S1, at, state, reason_text, &files).await;
        let partial = gcs.archive.root().join(".partial").join(id.to_string());
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("logs%2Ffc.bin.part"), b"flight").unwrap();
        if at == 2 {
            // Files a failed commit already moved into the job's generation.
            gcs.write_files(&key, 2, &[("logs/fc.bin", LOG)]);
        }

        let (status, deleted) = gcs.delete(S1, reason()).await;
        assert_eq!(status, StatusCode::OK, "{state}: {deleted}");
        assert_eq!(deleted["outcome"], "deleted");
        assert_eq!(
            gcs.job_state(id).await,
            ("cancelled".to_owned(), Some("sortie_deleted".to_owned())),
            "{state}: cancelled in the delete transaction"
        );
        let listed = gcs.listed_job(id).await;
        assert_eq!(listed["state"], "cancelled", "{state}: {listed}");
        assert_eq!(listed["reason"], "sortie_deleted");
        let mut book = gcs.retrievals.subscribe();
        tokio::time::timeout(
            Duration::from_secs(5),
            book.wait_for(|book| {
                book.get(&id).is_some_and(|job| {
                    job.state == RetrievalState::Cancelled
                        && job.reason == Some(RetrievalReason::SortieDeleted)
                })
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("{state}: the stream book shows the cancel"))
        .unwrap();
        let cancelled = json!([{"id": id, "generation": at}]);
        assert_eq!(gcs.tombstones(&key).await[0]["cancelled_jobs"], cancelled);
        assert_eq!(gcs.audits(AUDIT).await[0]["cancelled_jobs"], cancelled);

        gcs.until_gone(&partial).await;
        gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
        gcs.until_gone(&gcs.generation_dir(&key, 2)).await;

        gcs.companion.list(vec![Listed::new(S1, at, &files)]);
        let (status, again) = gcs.start(S1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{state}: {again}");
        assert_ne!(again["id"], id, "{state}: a person's start is a new job");
    }
}

#[tokio::test]
async fn a_running_row_without_a_task_is_cancelled_by_the_delete() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let id = gcs.insert_job(S1, 1, "running", None, &files).await;
    let listed = gcs.listed_job(id).await;
    assert_eq!(listed["state"], "interrupted", "{listed}");
    assert_eq!(listed["reason"], "task_failed");

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(
        gcs.job_state(id).await,
        ("cancelled".to_owned(), Some("sortie_deleted".to_owned()))
    );
    assert_eq!(
        gcs.tombstones(&key).await[0]["cancelled_jobs"],
        json!([{"id": id, "generation": 1}])
    );
}

#[tokio::test]
async fn a_person_may_retrieve_a_deleted_sortie_again() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    let (_, job) = gcs.start(S1).await;
    gcs.until_job(job["id"].as_i64().unwrap(), "verified").await;
    let key = key(S1);

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;

    let (status, again) = gcs.start(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    gcs.until_job(again["id"].as_i64().unwrap(), "verified")
        .await;
    let held = gcs.held(&key).await.expect("indexed again");
    assert_eq!(held.row.generation.get(), 1);

    let (status, second) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["outcome"], "deleted");
    assert_eq!(gcs.tombstones(&key).await.len(), 2, "a second tombstone");
}

#[tokio::test]
async fn a_crash_after_the_delete_commit_leaves_no_files_after_restart() {
    let gcs = gcs().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let (reached, _release) = gcs.pause_after_commit();
    let _request = gcs.call_detached("DELETE", &format!("/sorties/{DEVICE}/{S1}"), Some(reason()));
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the delete task committed")
        .unwrap();
    gcs.retrievals.stop().await;
    assert!(gcs.held(&key).await.is_none(), "the commit stands");
    assert!(
        gcs.generation_dir(&key, 1).exists(),
        "the task was stopped before its cleanup"
    );

    let gcs = gcs.restart().await;
    assert!(
        !gcs.generation_dir(&key, 1).exists(),
        "the startup sweep removed g1"
    );
    assert!(
        !gcs.sortie_dir(&key).exists(),
        "and the empty sortie directory"
    );
    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
}

#[tokio::test]
async fn a_failed_delete_transaction_changes_nothing() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    let id = gcs
        .insert_job(S1, 1, "paused_armed", Some("armed"), &files)
        .await;
    gcs.exec(
        "CREATE TRIGGER refuse_delete BEFORE INSERT ON sortie_deletions
         BEGIN SELECT RAISE(ABORT, 'delete refused'); END;",
    )
    .await;

    let (status, answer) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(answer["code"], "internal_error");
    assert_untouched(&gcs, S1, &files, "a failed delete transaction").await;
    assert_eq!(
        gcs.job_state(id).await,
        ("paused_armed".to_owned(), Some("armed".to_owned()))
    );

    gcs.exec("DROP TRIGGER refuse_delete").await;
    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the same delete commits once the store takes it: {deleted}"
    );
    assert_eq!(deleted["outcome"], "deleted");
}

#[tokio::test]
async fn a_file_that_cannot_be_removed_becomes_an_orphan_the_check_finds() {
    let gcs = gcs().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let g1 = gcs.generation_dir(&key, 1);
    #[cfg(windows)]
    let held_open = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(g1.join("logs/fc.bin"))
            .unwrap()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&g1, std::fs::Permissions::from_mode(0o500)).unwrap();
    }

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["outcome"], "deleted");
    assert!(gcs.held(&key).await.is_none());
    let check = gcs.full_check().await;
    assert_eq!(
        orphan(&check, &generation_path(S1, 1))["why"],
        "unnamed_generation",
        "{check}"
    );

    #[cfg(windows)]
    drop(held_open);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&g1, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    for _ in 0..500 {
        let (status, again) = gcs.delete(S1, reason()).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["outcome"], "already_deleted");
        if !g1.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("a retry never removed the leftover");
}

#[tokio::test]
async fn deleting_never_removes_a_directory_another_spelling_holds() {
    let gcs = gcs().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let other = key_of(DEVICE, &S1.to_ascii_lowercase());
    assert_ne!(other, key);
    gcs.hold_row(other.clone(), 1, &[("x.bin", b"x")], |row| row)
        .await;

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let check = gcs.full_check().await;
    assert_eq!(
        std::fs::read(gcs.generation_dir(&other, 1).join("x.bin"))
            .ok()
            .as_deref(),
        Some(&b"x"[..]),
        "the other spelling's generation stays"
    );
    assert_eq!(
        gcs.archive_state(&other).await,
        Some(ops_records::index::ArchiveState::Ok)
    );
    assert!(
        !orphan_paths(&check).contains(&generation_path(S1, 1)),
        "the directory another spelling shares is not an orphan: {check}"
    );
    #[cfg(target_os = "linux")]
    assert!(
        gcs.generation_dir(&key, 1).exists(),
        "a case-sensitive volume keeps the deleted key's g1: keys are judged without case"
    );
}

#[tokio::test]
async fn deleting_removes_only_its_own_generations() {
    let gcs = gcs().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    gcs.write_files(&key, 2, &[("logs/fc.bin", b"restored data")]);

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
    assert!(
        gcs.generation_dir(&key, 2).join("logs/fc.bin").is_file(),
        "g2 stays"
    );
    let check = gcs.full_check().await;
    assert_eq!(
        orphan(&check, &generation_path(S1, 2))["why"],
        "unnamed_generation"
    );
}

#[tokio::test]
async fn batch_delete_answers_each_sortie() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    gcs.hold(S4, 1, &files).await;
    gcs.insert_release(S4, 1, "released").await;
    gcs.companion.list(vec![Listed::new(S3, 1, &files)]);
    let gate = gcs.companion.pace();
    let (status, job) = gcs.start(S3).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");

    let keys: Vec<Value> = [S1, S2, S3, S4]
        .iter()
        .map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}))
        .collect();
    let (status, batch) = gcs
        .delete_batch(json!({"keys": keys, "reason": "정리"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 4, "{batch}");
    let sorties: Vec<&Value> = results.iter().map(|result| &result["sortie_id"]).collect();
    assert_eq!(sorties, [S1, S2, S3, S4], "request order");
    assert_eq!(results[0]["deletion"]["outcome"], "deleted");
    assert_eq!(results[0]["refusal"], Value::Null);
    assert_eq!(results[1]["refusal"], "sortie_not_held");
    assert_eq!(results[1]["deletion"], Value::Null);
    assert_eq!(results[2]["refusal"], "retrieval_in_progress");
    assert_eq!(results[3]["refusal"], "last_copy_unconfirmed");
    assert_eq!(results[3]["release_state"], "released");

    assert_eq!(gcs.tombstones(&key(S1)).await[0]["reason"], "정리");
    assert_eq!(gcs.all_tombstones().await, 1);
    let audits = gcs.audits(AUDIT).await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["reason"], "정리");
    assert!(gcs.held(&key(S4)).await.is_some());
    gate.add_permits(1 << 20);
}

#[tokio::test]
async fn batch_delete_limits() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;

    let (status, answer) = gcs.delete_batch(json!({"keys": [], "reason": "x"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["code"], "no_sorties_chosen");

    let many: Vec<Value> = (0..201)
        .map(|i| json!({"device_id": DEVICE, "sortie_id": format!("3-{i:05}")}))
        .collect();
    let (status, answer) = gcs.delete_batch(json!({"keys": many, "reason": "x"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["code"], "too_many_sorties");
    assert_eq!(answer["params"], json!({"max": 200}));
    assert!(gcs.held(&key(S1)).await.is_some());

    let twice = [S1, S2, S1].map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}));
    let (status, batch) = gcs
        .delete_batch(json!({"keys": twice, "reason": "x"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "a repeated key is answered once: {batch}");
    assert_eq!(results[0]["sortie_id"], S1);
    assert_eq!(results[0]["deletion"]["outcome"], "deleted");
    assert_eq!(results[1]["sortie_id"], S2);
    assert_eq!(gcs.tombstones(&key(S1)).await.len(), 1);
}

#[tokio::test]
async fn a_sortie_without_sysid_is_audited_by_its_key() {
    let gcs = gcs().await;
    gcs.hold_row(key(S1), 1, &three_files(), |row| SortieIndexRow {
        sysid: None,
        ..row
    })
    .await;

    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let audits = gcs.audits(AUDIT).await;
    assert_eq!(audits.len(), 1);
    assert!(
        audits[0].get("sysid").is_none(),
        "no sysid key: {}",
        audits[0]
    );
    assert_eq!(audits[0]["device_id"], DEVICE);
    assert_eq!(audits[0]["sortie_id"], S1);
    assert_eq!(gcs.tombstones(&key(S1)).await[0]["sysid"], Value::Null);
}

#[tokio::test]
async fn deleting_the_last_copy_needs_a_confirmation() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    gcs.insert_release(S1, 1, "released").await;

    let (status, refused) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "last_copy_unconfirmed");
    assert_eq!(refused["params"], json!({"release_state": "released"}));
    assert_untouched(&gcs, S1, &files, "an unconfirmed last copy").await;

    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "the slot is free again: {deleted}");
    assert_eq!(deleted["outcome"], "deleted");
    assert_eq!(deleted["release_state"], "released");
    assert_eq!(deleted["last_copy_confirmed"], true);
    let tombstone = &gcs.tombstones(&key).await[0];
    assert_eq!(tombstone["last_copy_confirmed"], 1);
    assert_eq!(tombstone["release_state"], "released");
    let audit = &gcs.audits(AUDIT).await[0];
    assert_eq!(audit["confirm_last_copy"], true);
    assert_eq!(audit["release_state"], "released");
}

#[tokio::test]
async fn releasing_a_deleted_sortie_is_not_found() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");

    let (status, answer) = gcs
        .call(
            "POST",
            &format!("/sorties/{DEVICE}/{S1}/release"),
            Some(json!({"generation": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(answer["code"], "sortie_not_held");
}

#[tokio::test]
async fn a_start_during_cleanup_waits_for_the_delete() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    gcs.hold(S1, 1, &files).await;
    let (reached, release) = gcs.pause_after_commit();
    let request = gcs.call_detached("DELETE", &format!("/sorties/{DEVICE}/{S1}"), Some(reason()));
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the delete task committed")
        .unwrap();

    let (status, refused) = gcs
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": S1})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_deletion_in_progress");

    release.send(()).unwrap();
    let (status, deleted) = request.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{deleted}");
}

#[tokio::test]
async fn unknown_and_leftover_pending_count_as_the_last_copy() {
    for state in ["unknown", "pending"] {
        let gcs = gcs().await;
        let files = three_files();
        let key = gcs.hold(S1, 1, &files).await;
        gcs.insert_release(S1, 1, state).await;
        let (status, refused) = gcs.delete(S1, reason()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{state}: {refused}");
        assert_eq!(refused["code"], "last_copy_unconfirmed");
        assert_eq!(refused["params"], json!({"release_state": state}));
        assert_untouched(&gcs, S1, &files, state).await;
        let (status, deleted) = gcs.delete(S1, with_flag()).await;
        assert_eq!(status, StatusCode::OK, "{state}: {deleted}");
        assert_eq!(gcs.tombstones(&key).await[0]["release_state"], state);
    }

    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    gcs.insert_release(S1, 1, "refused").await;
    gcs.hold(S2, 2, &files).await;
    gcs.insert_release(S2, 1, "released").await;
    gcs.hold(S3, 1, &files).await;
    for sortie in [S1, S2, S3] {
        let (status, deleted) = gcs.delete(sortie, reason()).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{sortie}: a refused release, another generation's row or none needs no flag: {deleted}"
        );
        assert_eq!(deleted["outcome"], "deleted");
    }
}

/// S1 released, S2 refused at the vehicle, S3 never released.
async fn seed(gcs: &Gcs) {
    for sortie in [S1, S2, S3] {
        gcs.hold(sortie, 1, &three_files()).await;
    }
    gcs.insert_release(S1, 1, "released").await;
    gcs.insert_release(S2, 1, "refused").await;
}

#[tokio::test]
async fn batch_delete_asks_the_confirmation_per_sortie() {
    let keys: Vec<Value> = [S1, S2, S3]
        .iter()
        .map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}))
        .collect();
    let without = gcs().await;
    seed(&without).await;
    let (status, batch) = without
        .delete_batch(json!({"keys": keys, "reason": "정리"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results[0]["refusal"], "last_copy_unconfirmed");
    assert_eq!(results[0]["release_state"], "released");
    assert_eq!(results[1]["deletion"]["outcome"], "deleted");
    assert_eq!(results[2]["deletion"]["outcome"], "deleted");

    let with = gcs().await;
    seed(&with).await;
    let (status, batch) = with
        .delete_batch(json!({"keys": keys, "reason": "정리", "confirm_last_copy": true}))
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    for result in batch["results"].as_array().unwrap() {
        assert_eq!(result["deletion"]["outcome"], "deleted", "{result}");
    }
    for sortie in [S1, S2, S3] {
        assert_eq!(
            with.tombstones(&key(sortie)).await[0]["last_copy_confirmed"],
            1
        );
    }
    let audits = with.audits(AUDIT).await;
    assert_eq!(audits.len(), 3);
    assert!(
        audits
            .iter()
            .all(|audit| audit["confirm_last_copy"] == true)
    );
}

#[tokio::test]
async fn a_retry_needs_no_confirmation() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    gcs.insert_release(S1, 1, "released").await;
    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");

    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
}

#[tokio::test]
async fn a_client_that_goes_away_after_the_commit_still_gets_the_cleanup() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let id = gcs
        .insert_job(S1, 1, "paused_armed", Some("armed"), &files)
        .await;
    let (reached, release) = gcs.pause_after_commit();
    let request = gcs.call_detached("DELETE", &format!("/sorties/{DEVICE}/{S1}"), Some(reason()));
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the delete task committed")
        .unwrap();
    request.abort();
    let _ = request.await;
    release.send(()).unwrap();

    gcs.until_job(id, "cancelled").await;
    let mut book = gcs.retrievals.subscribe();
    tokio::time::timeout(
        Duration::from_secs(5),
        book.wait_for(|book| {
            book.get(&id)
                .is_some_and(|job| job.state == RetrievalState::Cancelled)
        }),
    )
    .await
    .expect("the stream book shows the cancel")
    .unwrap();
    until_book_entry(&gcs, S1).await;
    gcs.until_deleted(1).await;
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
}

#[tokio::test]
async fn a_batch_runs_to_the_end_when_its_client_goes_away() {
    let gcs = gcs().await;
    let sorties = [S1, S2, S3, S4, S5];
    for sortie in sorties {
        gcs.hold(sortie, 1, &three_files()).await;
    }
    let (first, release_first) = gcs.pause_after_commit();
    let keys: Vec<Value> = sorties
        .iter()
        .map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}))
        .collect();
    let request = gcs.call_detached(
        "POST",
        "/sorties/delete",
        Some(json!({"keys": keys, "reason": "정리"})),
    );
    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the first key committed")
        .unwrap();
    let (second, release_second) = gcs.pause_after_commit();
    release_first.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("the second key committed")
        .unwrap();
    request.abort();
    let _ = request.await;
    release_second.send(()).unwrap();

    for _ in 0..500 {
        if gcs.all_tombstones().await == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gcs.all_tombstones().await, 5, "every key ends deleted");
    assert_eq!(gcs.audits(AUDIT).await.len(), 5);
    for sortie in sorties {
        assert!(gcs.held(&key(sortie)).await.is_none(), "{sortie}");
    }
}

#[tokio::test]
async fn a_delete_after_stop_is_refused() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    gcs.hold(S2, 1, &files).await;
    gcs.retrievals.stop().await;

    let (status, answer) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(answer["code"], "internal_error");
    let keys = [S1, S2].map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}));
    let (status, batch) = gcs.delete_batch(json!({"keys": keys, "reason": "x"})).await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    for result in batch["results"].as_array().unwrap() {
        assert_eq!(result["refusal"], "internal_error", "{result}");
    }
    assert_untouched(&gcs, S1, &files, "after stop").await;
    assert_untouched(&gcs, S2, &files, "after stop").await;
}

#[tokio::test]
async fn releasing_a_deleted_released_sortie_answers_the_stored_release() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    gcs.insert_release(S1, 1, "released").await;
    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");

    let (status, release) = gcs
        .call(
            "POST",
            &format!("/sorties/{DEVICE}/{S1}/release"),
            Some(json!({"generation": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{release}");
    assert_eq!(release["state"], "released");
    assert_eq!(gcs.companion.release_gate.available_permits(), 0);
}

#[tokio::test]
async fn deleting_an_unreadable_index_row_changes_nothing() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    gcs.corrupt_holding(S1).await;

    let (status, answer) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(answer["code"], "internal_error");
    assert_eq!(gcs.file_rows(&key).await, 3);
    for (path, _) in &files {
        assert!(gcs.generation_dir(&key, 1).join(path).is_file(), "{path}");
    }
    assert!(gcs.tombstones(&key).await.is_empty());
    assert!(gcs.audits(AUDIT).await.is_empty());

    gcs.exec("UPDATE sorties SET holding = 'all'").await;
    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "a readable row deletes: {deleted}");
    assert_eq!(deleted["file_count"], 3);
}

#[tokio::test]
async fn a_retry_never_removes_what_a_new_job_names() {
    let gcs = gcs().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;

    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    let gate = gcs.companion.pace();
    let (status, job) = gcs.start(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();
    gate.add_permits(2);
    let partial = gcs.archive.root().join(".partial").join(id.to_string());
    for _ in 0..500 {
        if partial.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        partial.exists(),
        "the new job fetches into its partial directory"
    );

    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
    assert!(
        partial.exists(),
        "no cleanup while the new job holds the slot"
    );

    gcs.fleet.put(&[(3, Armed::Armed)]);
    gate.add_permits(1 << 20);
    gcs.until_job(id, "paused_armed").await;
    // Files a failed commit already moved into the generation the open job names.
    gcs.write_files(&key, 1, &[("logs/fc.bin", LOG)]);
    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
    gcs.fleet.put(&[(3, Armed::Disarmed)]);
    let check = gcs.full_check().await;
    assert_eq!(check["state"], "done", "{check}");
    assert!(
        gcs.generation_dir(&key, 1).join("logs/fc.bin").is_file(),
        "the open job names g1"
    );
    assert!(partial.exists(), "and its partial directory");
}

#[tokio::test]
async fn with_the_restored_marker_a_delete_removes_only_its_generation() {
    let gcs = gcs().await;
    gcs.mark_restored();
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let id = gcs
        .insert_job(S1, 2, "interrupted", Some("companion_unreachable"), &files)
        .await;
    gcs.write_files(&key, 2, &[("logs/fc.bin", LOG)]);
    let partial = gcs.archive.root().join(".partial").join(id.to_string());
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("x.part"), b"x").unwrap();

    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["outcome"], "deleted");
    gcs.until_gone(&gcs.generation_dir(&key, 1)).await;
    gcs.until_gone(&partial).await;
    assert!(
        gcs.generation_dir(&key, 2).join("logs/fc.bin").is_file(),
        "g2 stays"
    );
    let check = gcs.full_check().await;
    assert_eq!(
        orphan(&check, &generation_path(S1, 2))["why"],
        "unnamed_generation"
    );
    assert!(gcs.archive.root().join(RESTORED_MARKER).is_file());
}

#[tokio::test]
async fn with_the_restored_marker_a_crash_leaves_an_orphan_for_a_person() {
    let gcs = gcs().await;
    gcs.mark_restored();
    let key = gcs.hold(S1, 1, &three_files()).await;
    let (reached, _release) = gcs.pause_after_commit();
    let _request = gcs.call_detached(
        "DELETE",
        &format!("/sorties/{DEVICE}/{S1}"),
        Some(with_flag()),
    );
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the delete task committed")
        .unwrap();
    gcs.retrievals.stop().await;

    let gcs = gcs.restart().await;
    let g1 = gcs.generation_dir(&key, 1);
    assert!(g1.is_dir(), "the sweep keeps g1 while the marker exists");
    gcs.checks.spawn_startup();
    let quick = gcs.until_check_ends().await;
    assert_eq!(
        orphan(&quick, &generation_path(S1, 1))["why"],
        "unnamed_generation"
    );

    let (status, again) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["outcome"], "already_deleted");
    let full = gcs.full_check().await;
    assert!(
        g1.is_dir(),
        "a retry is no evidence while the marker exists"
    );
    assert!(orphan_paths(&full).contains(&generation_path(S1, 1)));

    let (status, removal) = gcs
        .call(
            "POST",
            "/archive/orphans/remove",
            Some(json!({"paths": [generation_path(S1, 1)], "reason": "복원 후 정리"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(removal["results"][0]["outcome"], "removed");
    assert!(!g1.exists());
}

#[tokio::test]
async fn with_the_restored_marker_a_sortie_without_a_release_row_is_the_last_copy() {
    let gcs = gcs().await;
    gcs.mark_restored();
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;

    let (status, refused) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "last_copy_unconfirmed");
    assert_eq!(refused["params"], json!({"release_state": "unknown"}));
    assert_untouched(&gcs, S1, &files, "a restored sortie without the flag").await;

    let (status, deleted) = gcs.delete(S1, with_flag()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let tombstone = &gcs.tombstones(&key).await[0];
    assert_eq!(tombstone["release_state"], "unknown");
    assert_eq!(tombstone["last_copy_confirmed"], 1);
    assert_eq!(gcs.audits(AUDIT).await[0]["release_state"], "unknown");
}

#[tokio::test]
async fn a_generation_precondition_refuses_another_generation() {
    let gcs = gcs().await;
    let files = three_files();
    gcs.hold(S1, 2, &files).await;

    let (status, refused) = gcs
        .delete(S1, json!({"reason": "x", "generation": 1}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_changed");
    assert_eq!(refused["params"], json!({"held_generation": 2}));
    assert_untouched(&gcs, S1, &files, "a stale generation").await;

    let (status, batch) = gcs
        .delete_batch(json!({
            "keys": [{"device_id": DEVICE, "sortie_id": S1, "generation": 1}],
            "reason": "x",
        }))
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    assert_eq!(batch["results"][0]["refusal"], "sortie_changed");
    assert_untouched(&gcs, S1, &files, "a stale batch key").await;

    let (status, deleted) = gcs
        .delete(S1, json!({"reason": "x", "generation": 2}))
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["generation"], 2);
}

/// A (disarmed 400 days ago), B (400 days, open job), C (10 days), D (no GPS stamps, indexed 500
/// days ago).
async fn candidates_gcs() -> Gcs {
    let gcs = gcs().await;
    let now = now_ms();
    let files = three_files();
    for (sortie, days) in [(S1, 400), (S2, 400), (S3, 10)] {
        let at = now - days * DAY_MS;
        gcs.hold_row(key(sortie), 1, &files, |row| SortieIndexRow {
            armed_at_ms: Some(at - 600_000),
            disarmed_at_ms: Some(at),
            ..row
        })
        .await;
    }
    gcs.insert_job(S2, 1, "interrupted", Some("companion_unreachable"), &files)
        .await;
    gcs.write_files(&key(S4), 1, &files);
    let mut indexed: Vec<_> = files
        .iter()
        .map(|(path, bytes)| sortie_file(path, bytes))
        .collect();
    indexed.sort_by(|a, b| a.path.cmp(&b.path));
    gcs.put_row(
        ops_records::index::IndexedSortie {
            row: SortieIndexRow {
                key: key(S4),
                generation: generation(1),
                origin: ops_records::RecordOrigin::Real,
                sysid: Sysid::new(3),
                armed_at_ms: None,
                disarmed_at_ms: None,
                end: ops_records::index::EndReason::Unknown,
                holding: ops_records::index::Holding::All,
                archive: ops_records::index::ArchiveState::Ok,
            },
            files: indexed,
        },
        now - 500 * DAY_MS,
    )
    .await;
    gcs
}

#[tokio::test]
async fn deletion_candidates_are_old_and_not_being_retrieved() {
    let gcs = candidates_gcs().await;
    let (status, page) = gcs
        .call(
            "GET",
            "/sorties/deletion-candidates?older_than_days=365",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let candidates = page["candidates"].as_array().unwrap();
    let sorties: Vec<&Value> = candidates.iter().map(|c| &c["sortie_id"]).collect();
    assert_eq!(
        sorties,
        [S4, S1],
        "oldest first, B open, C too young: {page}"
    );
    assert_eq!(candidates[0]["age_basis"], "indexed");
    assert_eq!(candidates[1]["age_basis"], "disarmed");
    for candidate in candidates {
        assert_eq!(candidate["bytes"], bytes_of(&three_files()));
        assert_eq!(candidate["file_count"], 3);
        assert_eq!(candidate["holding"], "all");
        assert_eq!(candidate["archive"], "ok");
        assert_eq!(candidate["release_state"], Value::Null);
        assert_eq!(candidate["device_id"], DEVICE);
    }
    assert_eq!(page["next_cursor"], Value::Null);
}

#[tokio::test]
async fn deletion_candidates_page_stably() {
    let gcs = candidates_gcs().await;
    let (status, first) = gcs
        .call(
            "GET",
            "/sorties/deletion-candidates?older_than_days=365&limit=1",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["candidates"][0]["sortie_id"], S4);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("a next page")
        .to_owned();

    let older = now_ms() - 600 * DAY_MS;
    gcs.hold_row(key(S5), 1, &three_files(), |row| SortieIndexRow {
        armed_at_ms: Some(older - 600_000),
        disarmed_at_ms: Some(older),
        ..row
    })
    .await;
    let (status, second) = gcs
        .call(
            "GET",
            &format!("/sorties/deletion-candidates?older_than_days=365&limit=1&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let page: Vec<&Value> = second["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["sortie_id"])
        .collect();
    assert_eq!(page, [S1], "the walk goes on after D: {second}");
    if let Some(cursor) = second["next_cursor"].as_str() {
        let (_, third) = gcs
            .call(
                "GET",
                &format!(
                    "/sorties/deletion-candidates?older_than_days=365&limit=1&cursor={cursor}"
                ),
                None,
            )
            .await;
        assert_eq!(third["candidates"], json!([]), "{third}");
    }
}

#[tokio::test]
async fn deletion_candidates_roles_and_bounds() {
    let gcs = candidates_gcs().await;
    for days in [0, 3651] {
        let (status, answer) = gcs
            .call(
                "GET",
                &format!("/sorties/deletion-candidates?older_than_days={days}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{days}: {answer}");
        assert_eq!(answer["code"], "invalid_query");
    }
    gcs.act_as(Role::Operator);
    let (status, _) = gcs.call("GET", "/sorties/deletion-candidates", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    gcs.act_as(Role::Admin);
    let (status, page) = gcs.call("GET", "/sorties/deletion-candidates", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["candidates"].as_array().unwrap().len(),
        2,
        "365 days by default"
    );
}

#[tokio::test]
async fn stop_ends_cleanup_and_the_next_start_finishes_it() {
    let gcs = gcs().await;
    let files = three_files();
    for sortie in [S1, S2, S3] {
        gcs.hold(sortie, 1, &files).await;
    }
    let (reached, _release) = gcs.pause_after_commit();
    let keys = [S1, S2, S3].map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}));
    let _request = gcs.call_detached(
        "POST",
        "/sorties/delete",
        Some(json!({"keys": keys, "reason": "x"})),
    );
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("the first key committed")
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        gcs.checks.stop().await;
        gcs.retrievals.stop().await;
        gcs.deletions.stop().await;
    })
    .await
    .expect("the stop order ends every deletion task");
    assert!(
        gcs.generation_dir(&key(S1), 1).exists(),
        "cleanup was cut short"
    );

    let gcs = gcs.restart().await;
    assert!(
        !gcs.generation_dir(&key(S1), 1).exists(),
        "the next start finishes it"
    );
    assert_eq!(gcs.tombstones(&key(S1)).await.len(), 1);
    assert_untouched(&gcs, S2, &files, "a key the stopped batch never reached").await;
    assert_untouched(&gcs, S3, &files, "a key the stopped batch never reached").await;
}

/// G6-10b row D39 (verification 1, N-1). A batch deduplicates keys by the parsed sortie key, so
/// two spellings of one device id answer once.
#[tokio::test]
async fn a_batch_answers_two_spellings_of_one_sortie_once() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &three_files()).await;

    let keys = json!([
        {"device_id": DEVICE, "sortie_id": S1},
        {"device_id": "DX-0123456789abcdef", "sortie_id": S1},
    ]);
    let (status, batch) = gcs.delete_batch(json!({"keys": keys, "reason": "x"})).await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "one sortie, one answer: {batch}");
    assert_eq!(results[0]["sortie_id"], S1);
    assert_eq!(results[0]["deletion"]["outcome"], "deleted");
    assert_eq!(gcs.tombstones(&key(S1)).await.len(), 1);
    let audits = gcs.audits(AUDIT).await;
    assert_eq!(
        audits
            .iter()
            .filter(|audit| audit["sortie_id"] == S1)
            .count(),
        1
    );
}
