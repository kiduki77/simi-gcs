mod support;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use record_api::model_validation::{ModelValidation, RecordStatus};
use serde_json::{Value, json};
use simi_store::{Durability, StoreError};
use support::{
    ADMIN, OPERATOR, Server, StudioKey, passing, payload, report_empty, report_with_slot, seen,
    server, vehicle,
};

use fleet_models::Observed;

const REASON: &str = "passed the simulation set";
const APPROVE: &str = "fleet.models.approve";
const REVOKE: &str = "fleet.models.revoke";

#[track_caller]
fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

#[track_caller]
fn assert_ok(answer: &(StatusCode, Value)) {
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
}

fn sysids(list: &Value) -> Vec<u64> {
    let mut ids: Vec<u64> = list
        .as_array()
        .unwrap_or_else(|| panic!("not a sysid list: {list}"))
        .iter()
        .map(|id| id.as_u64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

async fn import(server: &Server, key: &StudioKey, record: &ModelValidation) {
    let (status, body) = server.import(&record.model.sha256, key.sign(record)).await;
    assert_eq!(status, StatusCode::CREATED, "import: {body}");
}

async fn person_record(server: &Server, sha256: &str, kind: &str, passed: bool) {
    let (status, body) = server
        .post_json(
            &format!("/models/{sha256}/bench-records"),
            ADMIN,
            &json!({ "kind": kind, "passed": passed, "summary": format!("{kind} run"), "metrics": [] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{kind} record: {body}");
}

/// The model's `lifecycle` as `GET /models/{sha256}` shows it.
async fn lifecycle(server: &Server, sha256: &str) -> Value {
    let (status, model) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{model}");
    model["lifecycle"].clone()
}

async fn assert_pending(server: &Server, sha256: &str) {
    let lifecycle = lifecycle(server, sha256).await;
    assert_eq!(
        lifecycle["approval"],
        json!({ "state": "pending" }),
        "state unchanged: {lifecycle}"
    );
}

/// Audit rows of `kind` once every queued second phase has been written. The writer runs jobs
/// in order, so an empty write queued now finishes after them.
async fn settled_audit(server: &Server, kind: &str) -> Vec<(String, Value)> {
    server
        .store
        .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
        .await
        .unwrap();
    server.audit(kind).await
}

fn results(rows: &[(String, Value)]) -> Vec<&str> {
    rows.iter().map(|(result, _)| result.as_str()).collect()
}

/// Sends approve, waits until it is blocked inside its trust lookup, runs `change`, then lets
/// approve finish.
async fn approve_around<T>(
    server: &Server,
    sha256: &str,
    token: &str,
    change: impl AsyncFnOnce() -> T,
) -> ((StatusCode, Value), T) {
    let pause = server.signers.pause_next();
    let approving = server.approve(sha256, token, REASON);
    tokio::pin!(approving);
    tokio::select! {
        biased;
        () = pause.entered.notified() => {}
        (status, body) = &mut approving => {
            panic!("approve answered {status} {body} without waiting on a trust lookup")
        }
    }
    let changed = change().await;
    pause.release.notify_one();
    (approving.await, changed)
}

#[tokio::test]
async fn approval_requires_record() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let token = server.token(&sha256).await;

    let standard = server.approve(&sha256, &token, REASON).await;
    assert_refused(
        &standard,
        StatusCode::CONFLICT,
        "validation_record_required",
    );
    let exception = server
        .approve_exception(&sha256, &token, "approved without any test on record", true)
        .await;
    assert_refused(
        &exception,
        StatusCode::CONFLICT,
        "validation_record_required",
    );

    assert_pending(&server, &sha256).await;
    assert_eq!(
        results(&settled_audit(&server, APPROVE).await),
        ["rejected", "rejected"]
    );
}

#[tokio::test]
async fn a_passing_record_approves() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let (sha256, size) = server.onnx(1).await;
    import(&server, &key, &passing(&sha256, size, 1)).await;
    let token = server.token(&sha256).await;

    let answer = server.approve(&sha256, &token, REASON).await;
    assert_ok(&answer);
    let view = &answer.1;
    assert_eq!(view["model"]["sha256"], sha256);
    assert_eq!(view["stage"], "approved");
    let approval = &view["model"]["lifecycle"]["approval"];
    assert_eq!(approval["state"], "approved", "{view}");
    assert_eq!(approval["approval"]["basis"], "standard");
    assert_eq!(approval["approval"]["by"], "user:admin");
    assert_eq!(approval["approval"]["reason"], REASON);
    assert!(
        approval["approval"]["at_ms"]
            .as_i64()
            .is_some_and(|at| at > 0),
        "approved_at_ms: {approval}"
    );
    assert_eq!(
        approval["approval"]["counted"],
        json!({ "studio": 1, "person": 0 })
    );
    assert_eq!(view["model"]["lifecycle"]["archived"], Value::Null);

    assert_eq!(lifecycle(&server, &sha256).await["approval"], *approval);
    let audit = settled_audit(&server, APPROVE).await;
    assert_eq!(results(&audit), ["accepted"]);
}

#[tokio::test]
async fn exception_approval_needs_failed_evidence_ack_and_reason() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let reason = "night set fails, cleared for a supervised bench trial";

    let (signed_fail, size) = server.onnx(1).await;
    import(
        &server,
        &key,
        &payload(&signed_fail, size, &[RecordStatus::Fail]),
    )
    .await;
    let (signed_inconclusive, size) = server.onnx(2).await;
    import(
        &server,
        &key,
        &payload(
            &signed_inconclusive,
            size,
            &[RecordStatus::Pass, RecordStatus::NoReferenceData],
        ),
    )
    .await;
    let (bench_fail, _) = server.onnx(3).await;
    person_record(&server, &bench_fail, "bench", false).await;

    for (sha256, counted) in [
        (&signed_fail, json!({ "studio": 1, "person": 0 })),
        (&signed_inconclusive, json!({ "studio": 1, "person": 0 })),
        (&bench_fail, json!({ "studio": 0, "person": 1 })),
    ] {
        let token = server.token(sha256).await;
        let standard = server.approve(sha256, &token, REASON).await;
        assert_refused(&standard, StatusCode::CONFLICT, "approval_evidence_failed");
        assert_pending(&server, sha256).await;

        let exception = server.approve_exception(sha256, &token, reason, true).await;
        assert_ok(&exception);
        let approval = &exception.1["model"]["lifecycle"]["approval"];
        assert_eq!(approval["state"], "approved", "{approval}");
        assert_eq!(approval["approval"]["basis"], "exception");
        assert_eq!(approval["approval"]["reason"], reason);
        assert_eq!(approval["approval"]["counted"], counted, "{sha256}");
        assert_eq!(exception.1["stage"], "approved");
    }
    assert_eq!(
        results(&settled_audit(&server, APPROVE).await),
        [
            "rejected", "accepted", "rejected", "accepted", "rejected", "accepted"
        ]
    );
}

#[tokio::test]
async fn exception_approval_input_is_checked() {
    let server = server().await;
    let (failing, _) = server.onnx(1).await;
    person_record(&server, &failing, "bench", false).await;
    let (passing_model, _) = server.onnx(2).await;
    person_record(&server, &passing_model, "bench", true).await;
    let failing_token = server.token(&failing).await;
    let passing_token = server.token(&passing_model).await;
    let long = "a".repeat(501);

    for (reason, acknowledge, field) in [
        ("nine char", true, "reason"),
        ("", true, "reason"),
        (long.as_str(), true, "reason"),
        (
            "reviewed the failing night set",
            false,
            "acknowledge_failed_evidence",
        ),
    ] {
        let answer = server
            .approve_exception(&failing, &failing_token, reason, acknowledge)
            .await;
        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_approval",
        );
        assert_eq!(
            answer.1["params"],
            json!({ "field": field }),
            "exception reason {reason:?}, acknowledge {acknowledge}"
        );
    }
    for reason in ["", long.as_str()] {
        let answer = server.approve(&passing_model, &passing_token, reason).await;
        assert_refused(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_approval",
        );
        assert_eq!(
            answer.1["params"],
            json!({ "field": "reason" }),
            "standard reason of {} chars",
            reason.chars().count()
        );
    }
    assert_pending(&server, &failing).await;
    assert_pending(&server, &passing_model).await;
    assert_eq!(
        results(&settled_audit(&server, APPROVE).await),
        ["rejected"; 6]
    );

    let exception = server
        .approve_exception(&failing, &failing_token, "ten chars!", true)
        .await;
    assert_ok(&exception);
    let standard = server
        .approve(&passing_model, &passing_token, &"가".repeat(500))
        .await;
    assert_ok(&standard);
}

#[tokio::test]
async fn a_stale_approval_token_changes_nothing() {
    let server = server().await;
    let first = StudioKey::new();
    let second = StudioKey::new();
    server.signers.trust(&first, "Studio One");
    server.signers.trust(&second, "Studio Two");
    let (sha256, size) = server.onnx(1).await;
    import(&server, &first, &passing(&sha256, size, 1)).await;
    import(&server, &second, &passing(&sha256, size, 2)).await;
    let token = server.token(&sha256).await;

    server.signers.untrust(&second);
    let stale = server.approve(&sha256, &token, REASON).await;
    assert_refused(&stale, StatusCode::CONFLICT, "approval_stale");
    assert_pending(&server, &sha256).await;

    let fresh = server.token(&sha256).await;
    assert_ne!(fresh, token, "unpairing a signer changes the token");
    let approved = server.approve(&sha256, &fresh, REASON).await;
    assert_ok(&approved);
    assert_eq!(
        approved.1["model"]["lifecycle"]["approval"]["approval"]["counted"],
        json!({ "studio": 1, "person": 0 })
    );

    let (added, _) = server.onnx(2).await;
    person_record(&server, &added, "bench", true).await;
    let token = server.token(&added).await;
    person_record(&server, &added, "field", true).await;
    let stale = server.approve(&added, &token, REASON).await;
    assert_refused(&stale, StatusCode::CONFLICT, "approval_stale");
    assert_pending(&server, &added).await;
}

#[tokio::test]
async fn records_from_a_studio_unpaired_later_do_not_count() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let (sha256, size) = server.onnx(1).await;
    import(&server, &key, &passing(&sha256, size, 1)).await;
    server.signers.untrust(&key);

    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let evidence = view["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 1, "{view}");
    assert_eq!(evidence[0]["source"], "studio_simulation");
    assert_eq!(evidence[0]["counts"], false);
    assert_eq!(
        evidence[0]["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": null, "trusted": false })
    );
    assert_eq!(view["stage"], "imported");
    assert_eq!(
        view["options"],
        json!({
            "can_approve": false,
            "can_approve_exception": false,
            "refusal": "validation_record_required",
        })
    );

    let token = view["approval_token"].as_str().unwrap();
    let answer = server.approve(&sha256, token, REASON).await;
    assert_refused(&answer, StatusCode::CONFLICT, "validation_record_required");
    assert_pending(&server, &sha256).await;
}

#[tokio::test]
async fn trust_failure_during_approval_changes_nothing() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let (sha256, size) = server.onnx(1).await;
    import(&server, &key, &passing(&sha256, size, 1)).await;
    let token = server.token(&sha256).await;

    server.signers.fail.store(true, Ordering::SeqCst);
    let view = server.view(&sha256).await;
    assert_refused(
        &view,
        StatusCode::SERVICE_UNAVAILABLE,
        "signer_trust_unavailable",
    );
    let answer = server.approve(&sha256, &token, REASON).await;
    assert_refused(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "signer_trust_unavailable",
    );
    assert_pending(&server, &sha256).await;

    server.signers.fail.store(false, Ordering::SeqCst);
    let approved = server.approve(&sha256, &token, REASON).await;
    assert_ok(&approved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_approval_approves_once() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    person_record(&server, &sha256, "bench", true).await;
    let token = server.token(&sha256).await;

    let first = server.approve(&sha256, &token, REASON).await;
    assert_ok(&first);
    let approved_at = first.1["model"]["lifecycle"]["approval"]["approval"]["at_ms"].clone();
    let second = server.approve(&sha256, &token, REASON).await;
    assert_refused(&second, StatusCode::CONFLICT, "already_approved");
    assert_eq!(
        lifecycle(&server, &sha256).await["approval"]["approval"]["at_ms"],
        approved_at,
        "one approved_at_ms"
    );
    assert_eq!(
        results(&settled_audit(&server, APPROVE).await),
        ["accepted", "rejected"]
    );

    let (raced, _) = server.onnx(2).await;
    person_record(&server, &raced, "bench", true).await;
    let token = server.token(&raced).await;
    let (a, b) = tokio::join!(
        server.approve(&raced, &token, REASON),
        server.approve(&raced, &token, REASON),
    );
    let mut answers = [a, b];
    answers.sort_by_key(|(status, _)| *status);
    assert_ok(&answers[0]);
    assert_refused(&answers[1], StatusCode::CONFLICT, "already_approved");
    assert_eq!(
        lifecycle(&server, &raced).await["approval"]["approval"]["at_ms"],
        answers[0].1["model"]["lifecycle"]["approval"]["approval"]["at_ms"]
    );
    let audit = settled_audit(&server, APPROVE).await;
    let mut raced_rows = results(&audit)[2..].to_vec();
    raced_rows.sort_unstable();
    assert_eq!(raced_rows, ["accepted", "rejected"]);
}

#[tokio::test]
async fn the_approval_view_shows_evidence_usage_and_options() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let (sha256, size) = server.onnx(1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
        vehicle(2, seen(report_empty(), 5)),
        vehicle(3, Observed::Never),
        vehicle(4, Observed::NoCompanion),
        vehicle(5, seen(report_empty(), 120)),
    ]);
    server.deployments.add(&sha256, "job-1", "rollout-1", 2);

    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["stage"], "imported");
    assert_eq!(view["evidence"], json!([]));
    assert_eq!(
        view["options"],
        json!({
            "can_approve": false,
            "can_approve_exception": false,
            "refusal": "validation_record_required",
        })
    );

    import(&server, &key, &passing(&sha256, size, 1)).await;
    person_record(&server, &sha256, "bench", true).await;
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["model"]["sha256"], sha256);
    assert_eq!(
        view["model"]["lifecycle"],
        json!({ "approval": { "state": "pending" }, "archived": null })
    );
    assert_eq!(view["stage"], "validated");

    let evidence = view["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 2, "{view}");
    let signed = &evidence[0];
    assert_eq!(signed["source"], "studio_simulation", "signed items first");
    assert_eq!(signed["counts"], true);
    assert_eq!(
        signed["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": "Field Studio", "trusted": true })
    );
    assert_eq!(signed["claimed_name"], "Claimed Studio");
    assert_eq!(signed["verdict"], "pass");
    assert_eq!(
        signed["record_counts"],
        json!({ "pass": 1, "fail": 0, "no_reference_data": 0, "inconclusive": 0 })
    );
    assert!(
        signed.get("records").is_none(),
        "no record bodies: {signed}"
    );
    let person = &evidence[1];
    assert_eq!(person["source"], "person_entered");
    assert_eq!(person["counts"], true);
    assert!(person.get("signer").is_none(), "{person}");

    let usage = &view["usage"];
    assert_eq!(sysids(&usage["active_sysids"]), [1], "{usage}");
    assert_eq!(sysids(&usage["installed_sysids"]), [0u64; 0]);
    assert_eq!(sysids(&usage["unknown_sysids"]), [3]);
    assert_eq!(sysids(&usage["unpaired_sysids"]), [4]);
    assert_eq!(sysids(&usage["stale_sysids"]), [5]);
    assert_eq!(sysids(&usage["rollback_recommended"]), [0u64; 0]);
    assert_eq!(
        usage["open_jobs"],
        json!([{ "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 2 }])
    );
    assert_eq!(
        view["options"],
        json!({ "can_approve": true, "can_approve_exception": false, "refusal": null })
    );
    let token = view["approval_token"].as_str().unwrap();
    assert!(
        token.len() == 64
            && token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "token is 64 lowercase hex: {token}"
    );

    assert_ok(&server.approve(&sha256, token, REASON).await);
    let (_, view) = server.view(&sha256).await;
    assert_eq!(view["stage"], "approved");
    assert_eq!(
        view["options"],
        json!({ "can_approve": false, "can_approve_exception": false, "refusal": "already_approved" })
    );

    assert_ok(&server.revoke(&sha256, "drift in the field").await);
    let (_, view) = server.view(&sha256).await;
    assert_eq!(view["stage"], "revoked");
    assert_eq!(view["options"]["can_approve"], false);
    assert_eq!(view["options"]["can_approve_exception"], false);
    assert_eq!(view["options"]["refusal"], "model_revoked");

    let (failing, _) = server.onnx(2).await;
    person_record(&server, &failing, "bench", false).await;
    let (status, view) = server.view(&failing).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["stage"], "imported");
    assert_eq!(
        view["options"],
        json!({
            "can_approve": false,
            "can_approve_exception": true,
            "refusal": "approval_evidence_failed",
        })
    );
}

#[tokio::test]
async fn a_change_between_trust_and_write_changes_nothing() {
    let server = server().await;
    let key = StudioKey::new();
    let other = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    server.signers.trust(&other, "Second Studio");

    let (archived, size) = server.onnx(1).await;
    import(&server, &key, &passing(&archived, size, 1)).await;
    let token = server.token(&archived).await;
    let (answer, archive) = approve_around(&server, &archived, &token, async || {
        server.archive(&archived).await
    })
    .await;
    assert_ok(&archive);
    assert_refused(&answer, StatusCode::CONFLICT, "model_archived");
    let after = lifecycle(&server, &archived).await;
    assert_eq!(after["approval"], json!({ "state": "pending" }), "{after}");
    assert!(after["archived"].is_object(), "the archive stays: {after}");

    let (benched, size) = server.onnx(2).await;
    import(&server, &key, &passing(&benched, size, 1)).await;
    let token = server.token(&benched).await;
    let (answer, ()) = approve_around(&server, &benched, &token, async || {
        person_record(&server, &benched, "bench", true).await;
    })
    .await;
    assert_refused(&answer, StatusCode::CONFLICT, "approval_stale");
    assert_pending(&server, &benched).await;

    let (signed, size) = server.onnx(3).await;
    import(&server, &key, &passing(&signed, size, 1)).await;
    let token = server.token(&signed).await;
    let (answer, ()) = approve_around(&server, &signed, &token, async || {
        import(&server, &other, &passing(&signed, size, 2)).await;
    })
    .await;
    assert_refused(&answer, StatusCode::CONFLICT, "approval_stale");
    assert_pending(&server, &signed).await;
}

#[tokio::test]
async fn usage_failure_after_commit_still_answers_200() {
    let server = server().await;
    let mut n = 0;
    for (facts_fail, deployments_fail) in [(true, true), (true, false), (false, true)] {
        n += 1;
        let (sha256, _) = server.onnx(n).await;
        server.facts.set(vec![
            vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
            vehicle(2, Observed::Never),
            vehicle(3, seen(report_empty(), 5)),
        ]);
        server.deployments.clear();
        server.deployments.add(&sha256, "job-1", "rollout-1", 3);
        person_record(&server, &sha256, "bench", true).await;
        let token = server.token(&sha256).await;

        server.facts.fail.store(facts_fail, Ordering::SeqCst);
        server
            .deployments
            .fail
            .store(deployments_fail, Ordering::SeqCst);
        let answer = server.approve(&sha256, &token, REASON).await;
        server.facts.fail.store(false, Ordering::SeqCst);
        server.deployments.fail.store(false, Ordering::SeqCst);

        let case = format!("facts fail {facts_fail}, deployments fail {deployments_fail}");
        assert_eq!(answer.0, StatusCode::OK, "{case}: {}", answer.1);
        assert_eq!(
            answer.1["model"]["lifecycle"]["approval"]["state"], "approved",
            "{case}"
        );
        assert_eq!(
            lifecycle(&server, &sha256).await["approval"]["state"],
            "approved",
            "{case}: committed"
        );
        let usage = &answer.1["usage"];
        if deployments_fail {
            assert_eq!(usage["open_jobs"], Value::Null, "{case}: {usage}");
        } else {
            assert_eq!(
                usage["open_jobs"],
                json!([{ "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 3 }]),
                "{case}"
            );
        }
        if facts_fail {
            for list in [
                "active_sysids",
                "installed_sysids",
                "stale_sysids",
                "unpaired_sysids",
                "rollback_recommended",
            ] {
                assert_eq!(sysids(&usage[list]), [0u64; 0], "{case}: {list} {usage}");
            }
            assert!(
                sysids(&usage["unknown_sysids"])
                    .iter()
                    .all(|id| [1, 2, 3].contains(id)),
                "{case}: unknown names only known vehicles: {usage}"
            );
        } else {
            assert_eq!(sysids(&usage["active_sysids"]), [1], "{case}: {usage}");
            assert_eq!(sysids(&usage["unknown_sysids"]), [2], "{case}: {usage}");
        }
    }
}

#[tokio::test]
async fn an_approval_on_person_evidence_says_so() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");
    let (sha256, size) = server.onnx(1).await;
    import(&server, &key, &passing(&sha256, size, 1)).await;
    server.signers.untrust(&key);
    person_record(&server, &sha256, "bench", true).await;
    person_record(&server, &sha256, "field", true).await;
    let token = server.token(&sha256).await;

    let answer = server.approve(&sha256, &token, REASON).await;
    assert_ok(&answer);
    let person_only = json!({ "studio": 0, "person": 2 });
    assert_eq!(
        answer.1["model"]["lifecycle"]["approval"]["approval"]["counted"],
        person_only
    );
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        view["model"]["lifecycle"]["approval"]["approval"]["counted"],
        person_only
    );
}

#[tokio::test]
async fn revoke_reports_vehicles_running_the_model() {
    let server = server().await;
    let (sha256, _) = server.approved(1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
        vehicle(2, seen(report_with_slot(&sha256, "previous"), 5)),
        vehicle(3, seen(report_with_slot(&sha256, "staging"), 5)),
        vehicle(4, Observed::Never),
        vehicle(5, seen(report_empty(), 5)),
        vehicle(6, Observed::NoCompanion),
    ]);
    server.deployments.add(&sha256, "job-7", "rollout-7", 7);

    let reason = "detections drift on the new camera";
    let (status, body) = server.revoke(&sha256, reason).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    let view = &body["approval"];
    assert_eq!(view["stage"], "revoked");
    let approval = &view["model"]["lifecycle"]["approval"];
    assert_eq!(approval["state"], "revoked", "{approval}");
    assert_eq!(approval["approval"]["basis"], "standard");
    assert_eq!(approval["revocation"]["by"], "user:admin");
    assert_eq!(approval["revocation"]["reason"], reason);
    assert!(
        approval["revocation"]["at_ms"]
            .as_i64()
            .is_some_and(|at| at > 0)
    );

    let usage = &view["usage"];
    assert_eq!(sysids(&usage["active_sysids"]), [1], "{usage}");
    assert_eq!(sysids(&usage["installed_sysids"]), [2, 3]);
    assert_eq!(sysids(&usage["unknown_sysids"]), [4]);
    assert_eq!(sysids(&usage["unpaired_sysids"]), [6]);
    assert_eq!(sysids(&usage["rollback_recommended"]), [1]);
    assert_eq!(
        usage["open_jobs"],
        json!([{ "job_id": "job-7", "rollout_id": "rollout-7", "sysid": 7 }])
    );

    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM model_revocations \
                 WHERE sha256 = '{sha256}' AND revoked_by = 'user:admin' AND reason = '{reason}'"
            ))
            .await,
        1,
        "tombstone written with the revocation"
    );
    assert_eq!(lifecycle(&server, &sha256).await["approval"], *approval);

    let audit = settled_audit(&server, REVOKE).await;
    assert_eq!(results(&audit), ["accepted"]);
    let audited = sysids(&audit[0].1["sysids"]);
    for id in [1, 2, 3] {
        assert!(audited.contains(&id), "audit sysids {audited:?} name {id}");
    }
}

#[tokio::test]
async fn revoking_twice_keeps_the_first_revocation() {
    let server = server().await;
    let (sha256, _) = server.approved(1).await;

    let (status, first) = server.revoke(&sha256, "first reason").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["changed"], true);
    let revocation = first["approval"]["model"]["lifecycle"]["approval"]["revocation"].clone();
    assert_eq!(revocation["reason"], "first reason");

    let (status, second) = server.revoke(&sha256, "second reason").await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["changed"], false);
    let approval = &second["approval"]["model"]["lifecycle"]["approval"];
    assert_eq!(approval["state"], "revoked");
    assert_eq!(
        approval["revocation"], revocation,
        "the first revocation stays"
    );
    assert_eq!(
        lifecycle(&server, &sha256).await["approval"]["revocation"],
        revocation
    );
    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM model_revocations \
                 WHERE sha256 = '{sha256}' AND reason = 'first reason'"
            ))
            .await,
        1
    );
    assert_eq!(
        server.count("SELECT count(*) FROM model_revocations").await,
        1
    );
    assert_eq!(
        results(&settled_audit(&server, REVOKE).await),
        ["accepted", "accepted"]
    );
}

#[tokio::test]
async fn revoke_commits_even_when_usage_is_unknown() {
    let server = server().await;
    let mut n = 0;
    for (facts_fail, deployments_fail) in [(true, true), (true, false), (false, true)] {
        n += 1;
        let (sha256, _) = server.approved(n).await;
        server.facts.set(vec![
            vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
            vehicle(2, Observed::Never),
        ]);
        server.deployments.clear();
        server.deployments.add(&sha256, "job-1", "rollout-1", 2);

        server.facts.fail.store(facts_fail, Ordering::SeqCst);
        server
            .deployments
            .fail
            .store(deployments_fail, Ordering::SeqCst);
        let answer = server.revoke(&sha256, "pulled from service").await;
        server.facts.fail.store(false, Ordering::SeqCst);
        server.deployments.fail.store(false, Ordering::SeqCst);

        let case = format!("facts fail {facts_fail}, deployments fail {deployments_fail}");
        assert_eq!(answer.0, StatusCode::OK, "{case}: {}", answer.1);
        assert_eq!(answer.1["changed"], true, "{case}");
        assert_eq!(
            lifecycle(&server, &sha256).await["approval"]["state"],
            "revoked",
            "{case}: committed"
        );
        assert_eq!(
            server
                .count(&format!(
                    "SELECT count(*) FROM model_revocations WHERE sha256 = '{sha256}'"
                ))
                .await,
            1,
            "{case}: tombstone"
        );
        let usage = &answer.1["approval"]["usage"];
        if deployments_fail {
            assert_eq!(usage["open_jobs"], Value::Null, "{case}: {usage}");
        } else {
            assert_eq!(
                usage["open_jobs"],
                json!([{ "job_id": "job-1", "rollout_id": "rollout-1", "sysid": 2 }]),
                "{case}"
            );
        }
        if facts_fail {
            for list in [
                "active_sysids",
                "installed_sysids",
                "stale_sysids",
                "unpaired_sysids",
                "rollback_recommended",
            ] {
                assert_eq!(sysids(&usage[list]), [0u64; 0], "{case}: {list} {usage}");
            }
            assert!(
                sysids(&usage["unknown_sysids"])
                    .iter()
                    .all(|id| [1, 2].contains(id)),
                "{case}: unknown names only known vehicles: {usage}"
            );
        } else {
            assert_eq!(sysids(&usage["active_sysids"]), [1], "{case}: {usage}");
            assert_eq!(sysids(&usage["rollback_recommended"]), [1], "{case}");
            assert_eq!(sysids(&usage["unknown_sysids"]), [2], "{case}: {usage}");
        }

        let retry = server.revoke(&sha256, "pulled from service").await;
        assert_ok(&retry);
        assert_eq!(
            retry.1["changed"], false,
            "{case}: a retry finds it revoked"
        );
    }
}

#[tokio::test]
async fn revoke_sends_nothing_to_vehicles() {
    let server = server().await;
    let (sha256, _) = server.approved(1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_with_slot(&sha256, "active"), 5)),
        vehicle(2, seen(report_empty(), 5)),
    ]);

    let (status, body) = server.revoke(&sha256, "pulled from service").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(server.facts.agent_calls(), 0, "revoke asks no vehicle");
    assert_eq!(
        sysids(&body["approval"]["usage"]["rollback_recommended"]),
        [1]
    );
    assert_eq!(sysids(&body["approval"]["usage"]["active_sysids"]), [1]);

    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(sysids(&view["usage"]["rollback_recommended"]), [1]);
    assert_eq!(server.facts.agent_calls(), 0, "the view asks no vehicle");

    let (status, report) = server
        .post(&format!("/models/{sha256}/compatibility/refresh"), OPERATOR)
        .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(
        server.facts.agent_calls(),
        1,
        "a refresh is seen as vehicle I/O"
    );
}

#[tokio::test]
async fn revoke_preview_of_a_pending_model_names_the_refusal() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let (status, shown) = server
        .get(&format!("/models/{sha256}/revoke-preview"), OPERATOR)
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["refusal"], "model_not_approved", "{shown}");
    assert!(server.audit(REVOKE).await.is_empty());
}
