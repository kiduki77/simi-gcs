//! G5-23 table B: the record-trust fingerprint list (`/model-record-signers`) and what it
//! changes in evidence, approval and the sim gate.

mod support;

use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fleet_models::{GateError, Seams, Target};
use serde_json::{Value, json};
use simi_wire::ai::ApprovalState;
use support::{ADMIN, OPERATOR, PREFIX, Server, StudioKey, passing, server, sha256_hex};

const ADD: &str = "fleet.models.record_signer_add";
const REMOVE: &str = "fleet.models.record_signer_remove";
const REASON: &str = "passed the simulation set";
const SIGNERS: &str = "/model-record-signers";

/// 64 lowercase hex characters, another per `n`.
fn fp(n: u32) -> String {
    sha256_hex(format!("listed-fingerprint-{n}").as_bytes())
}

fn colons(hex: &str) -> String {
    hex.as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).unwrap())
        .collect::<Vec<_>>()
        .join(":")
}

#[track_caller]
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, code: &str, params: &Value) {
    let (got, body) = answer;
    assert_eq!(*got, status, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert_eq!(&body["params"], params, "{body}");
}

async fn add(server: &Server, name: &str, fingerprint: &str) -> (StatusCode, Value) {
    server
        .post_json(
            SIGNERS,
            ADMIN,
            &json!({ "name": name, "fingerprint": fingerprint }),
        )
        .await
}

async fn list_signer(server: &Server, name: &str, fingerprint: &str) {
    let (status, body) = add(server, name, fingerprint).await;
    assert_eq!(status, StatusCode::CREATED, "listing {name}: {body}");
}

async fn remove(server: &Server, fingerprint: &str) -> (StatusCode, Value) {
    server
        .delete(&format!("{SIGNERS}/{fingerprint}"), ADMIN)
        .await
}

/// The listed entries, newest first.
async fn listed(server: &Server) -> Vec<Value> {
    let (status, body) = server.get(SIGNERS, ADMIN).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["signers"].as_array().expect("signers").clone()
}

async fn listed_fingerprints(server: &Server) -> Vec<String> {
    listed(server)
        .await
        .iter()
        .map(|signer| signer["fingerprint"].as_str().unwrap().to_owned())
        .collect()
}

async fn rows(server: &Server) -> i64 {
    server
        .count("SELECT count(*) FROM model_record_signers")
        .await
}

async fn evidence_rows(server: &Server) -> i64 {
    server.count("SELECT count(*) FROM model_evidence").await
}

fn results(audit: &[(String, Value)]) -> Vec<&str> {
    audit.iter().map(|(result, _)| result.as_str()).collect()
}

/// An import that must be accepted. Answers the response body.
async fn import(server: &Server, key: &StudioKey, sha256: &str, size: u64, run: u32) -> Value {
    let (status, body) = server
        .import(sha256, key.sign(&passing(sha256, size, run)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "import: {body}");
    body
}

async fn lifecycle(server: &Server, sha256: &str) -> Value {
    let (status, model) = server.get(&format!("/models/{sha256}"), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "{model}");
    model["lifecycle"].clone()
}

async fn assert_pending(server: &Server, sha256: &str) {
    assert_eq!(
        lifecycle(server, sha256).await["approval"],
        json!({ "state": "pending" }),
        "state unchanged"
    );
}

async fn gate(server: &Server, sha256: &str, target: Target) -> Result<ApprovalState, GateError> {
    server
        .models
        .gate(sha256, target)
        .await
        .map(|deployable| deployable.approval_state)
}

/// Starts `start` and waits until it is blocked inside the pairing port, runs `change`, then
/// lets the request finish.
async fn around_the_port<R, T>(
    server: &Server,
    start: impl std::future::Future<Output = R>,
    change: impl AsyncFnOnce() -> T,
) -> (R, T) {
    let pause = server.signers.pause_next();
    tokio::pin!(start);
    tokio::select! {
        biased;
        () = pause.entered.notified() => {}
        _ = &mut start => panic!("the request finished without asking the pairing port"),
    }
    let changed = change().await;
    pause.release.notify_one();
    (start.await, changed)
}

/// A request with no session cookie and no actor.
async fn without_session(server: &Server, method: Method, path: &str) -> StatusCode {
    let is_add = method == Method::POST;
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "localhost");
    let body = if is_add {
        request = request.header(header::CONTENT_TYPE, "application/json");
        Body::from(json!({ "name": "No Session", "fingerprint": fp(99) }).to_string())
    } else {
        Body::empty()
    };
    server.send(request.body(body).unwrap()).await.0
}

#[tokio::test]
async fn an_admin_adds_a_record_signer() {
    let server = server().await;
    let before = listed(&server).await;
    assert!(before.is_empty(), "a fresh store lists nothing: {before:?}");

    let first = fp(1);
    let (status, body) = add(&server, "Field Studio", &first).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["created"], true, "{body}");
    let signer = &body["signer"];
    assert_eq!(signer["fingerprint"], first, "{body}");
    assert_eq!(signer["name"], "Field Studio", "{body}");
    assert!(
        signer["added_by"]
            .as_str()
            .is_some_and(|by| by.contains(ADMIN)),
        "the actor is recorded: {body}"
    );
    assert!(
        signer["added_at_ms"].as_i64().is_some_and(|at| at > 0),
        "added_at_ms: {body}"
    );
    assert_eq!(
        signer
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["added_at_ms", "added_by", "fingerprint", "name"]
            .map(String::from)
            .into(),
        "the signer carries exactly its four fields: {signer}"
    );
    assert_eq!(
        server.audit(ADD).await,
        [(
            "accepted".to_owned(),
            json!({ "fingerprint": first, "name": "Field Studio", "created": true })
        )]
    );

    list_signer(&server, "Second Studio", &fp(2)).await;
    list_signer(&server, "Third Studio", &fp(3)).await;
    let signers = listed(&server).await;
    assert_eq!(
        signers
            .iter()
            .map(|signer| signer["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["Third Studio", "Second Studio", "Field Studio"],
        "newest first: {signers:?}"
    );
    assert_eq!(signers[2], *signer, "the list shows the entry as added");
}

#[tokio::test]
async fn fingerprint_spellings_are_one_entry() {
    let server = server().await;
    let hex = fp(1);

    let (status, body) = add(
        &server,
        "Lab",
        &format!("  {}  ", colons(&hex.to_uppercase())),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["signer"]["fingerprint"], hex,
        "stored as 64 lowercase hex: {body}"
    );

    for spelling in [
        hex.clone(),
        hex.to_uppercase(),
        colons(&hex),
        format!(" {} ", hex.to_uppercase()),
    ] {
        let (status, body) = add(&server, "Lab", &spelling).await;
        assert_eq!(status, StatusCode::OK, "{spelling:?}: {body}");
        assert_eq!(body["created"], false, "{spelling:?}: {body}");
        assert_eq!(body["signer"]["fingerprint"], hex, "{spelling:?}: {body}");
    }
    assert_eq!(rows(&server).await, 1, "one row for every spelling");
    assert_eq!(listed_fingerprints(&server).await, [hex]);
}

#[tokio::test]
async fn bad_record_signer_input_is_422() {
    let server = server().await;
    let valid = fp(1);
    let mut non_hex = valid.clone();
    non_hex.replace_range(5..6, "g");
    let mut mixed_separators = colons(&valid);
    mixed_separators.replace_range(2..3, "-");

    for (case, fingerprint) in [
        ("63 hex", valid[..63].to_owned()),
        ("65 hex", format!("{valid}0")),
        ("a non-hex character", non_hex),
        ("mixed separators", mixed_separators),
        ("31 pairs", colons(&valid[..62])),
        ("empty", String::new()),
        ("only spaces", "  ".to_owned()),
    ] {
        let answer = add(&server, "Field Studio", &fingerprint).await;
        assert_error(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_record_signer",
            &json!({ "field": "fingerprint" }),
        );
        assert_eq!(rows(&server).await, 0, "{case}: nothing stored");
    }

    for (case, name) in [
        ("empty", String::new()),
        ("only spaces", "   ".to_owned()),
        ("65 characters", "a".repeat(65)),
        ("65 Hangul characters", "가".repeat(65)),
        ("a control character", "Field\u{7}Studio".to_owned()),
        ("a line feed", "Field\nStudio".to_owned()),
        ("a right-to-left override", "Field\u{202E}oiduts".to_owned()),
        ("an isolate", "Field\u{2066}Studio".to_owned()),
        ("a right-to-left mark", "Field\u{200F}Studio".to_owned()),
    ] {
        let answer = add(&server, &name, &valid).await;
        assert_error(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_record_signer",
            &json!({ "field": "name" }),
        );
        assert_eq!(rows(&server).await, 0, "{case}: nothing stored");
    }

    let (status, body) = add(&server, &"가".repeat(64), &valid).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a name of 64 characters (not bytes) is accepted: {body}"
    );
    assert_eq!(rows(&server).await, 1);
}

#[tokio::test]
async fn adding_a_signer_twice_is_one_entry() {
    let server = server().await;
    let fingerprint = fp(1);
    let (status, first) = add(&server, "Field Studio", &fingerprint).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");

    let (status, again) = add(&server, "Field Studio", &fingerprint).await;

    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["created"], false, "{again}");
    assert_eq!(
        again["signer"], first["signer"],
        "the retry shows the entry as first added"
    );
    assert_eq!(rows(&server).await, 1, "one row");
    let audit = server.audit(ADD).await;
    assert_eq!(results(&audit), ["accepted", "accepted"]);
    assert_eq!(
        audit[1].1,
        json!({ "fingerprint": fingerprint, "name": "Field Studio", "created": false })
    );
}

#[tokio::test]
async fn a_listed_fingerprint_keeps_its_name() {
    let server = server().await;
    let fingerprint = fp(1);
    list_signer(&server, "Field Studio", &fingerprint).await;
    let before = listed(&server).await;

    let answer = add(&server, "Another Name", &fingerprint).await;

    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "record_signer_exists",
        &json!({ "name": "Field Studio" }),
    );
    assert_eq!(listed(&server).await, before, "the entry is unchanged");
    assert_eq!(
        results(&server.audit(ADD).await),
        ["accepted", "rejected"],
        "the refusal is audited"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_adds_store_one_entry() {
    let server = server().await;

    let same = fp(1);
    let (a, b) = tokio::join!(
        add(&server, "Field Studio", &same),
        add(&server, "Field Studio", &same)
    );
    let mut answers = [a, b];
    answers.sort_by_key(|(status, _)| *status);
    assert_eq!(answers[0].0, StatusCode::OK, "{}", answers[0].1);
    assert_eq!(answers[0].1["created"], false);
    assert_eq!(answers[1].0, StatusCode::CREATED, "{}", answers[1].1);
    assert_eq!(answers[1].1["created"], true);
    assert_eq!(
        answers[0].1["signer"], answers[1].1["signer"],
        "both see the one entry"
    );
    assert_eq!(rows(&server).await, 1, "one row, same name");

    let other = fp(2);
    let (a, b) = tokio::join!(
        add(&server, "Studio One", &other),
        add(&server, "Studio Two", &other)
    );
    let mut answers = [a, b];
    answers.sort_by_key(|(status, _)| *status);
    assert_eq!(answers[0].0, StatusCode::CREATED, "{}", answers[0].1);
    let winner = answers[0].1["signer"]["name"].clone();
    assert_error(
        &answers[1],
        StatusCode::CONFLICT,
        "record_signer_exists",
        &json!({ "name": winner }),
    );
    assert_eq!(rows(&server).await, 2, "one row for the second fingerprint");
}

#[tokio::test]
async fn record_signers_are_capped() {
    let server = server().await;
    for n in 0..64 {
        list_signer(&server, &format!("Studio {n}"), &fp(n)).await;
    }

    let answer = add(&server, "One Too Many", &fp(64)).await;

    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "too_many_record_signers",
        &json!({ "limit": 64 }),
    );
    assert_eq!(rows(&server).await, 64, "the 65th is not stored");

    let (status, body) = remove(&server, &fp(0)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    list_signer(&server, "One Too Many", &fp(64)).await;
    assert_eq!(rows(&server).await, 64, "room again after a removal");
}

#[tokio::test]
async fn an_admin_removes_a_record_signer() {
    let server = server().await;
    let (first, second) = (fp(1), fp(2));
    list_signer(&server, "Field Studio", &first).await;
    list_signer(&server, "Lab Studio", &second).await;
    let entry = listed(&server).await[1].clone();
    assert_eq!(entry["fingerprint"], first);

    let (status, body) = remove(&server, &first).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, entry, "the answer is the removed entry");
    assert_eq!(
        listed_fingerprints(&server).await,
        [second],
        "only the other entry is left"
    );
    assert_eq!(
        server.audit(REMOVE).await,
        [(
            "accepted".to_owned(),
            json!({ "fingerprint": first, "name": "Field Studio" })
        )]
    );
}

#[tokio::test]
async fn removing_twice_answers_404() {
    let server = server().await;
    let fingerprint = fp(1);
    list_signer(&server, "Field Studio", &fingerprint).await;
    let (status, body) = remove(&server, &fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let again = remove(&server, &fingerprint).await;
    assert_error(
        &again,
        StatusCode::NOT_FOUND,
        "unknown_record_signer",
        &json!({}),
    );
    let never = remove(&server, &fp(2)).await;
    assert_error(
        &never,
        StatusCode::NOT_FOUND,
        "unknown_record_signer",
        &json!({}),
    );
    assert_eq!(rows(&server).await, 0, "the end state is the same");

    list_signer(&server, "Field Studio", &fingerprint).await;
    for path_parameter in [
        fingerprint.to_uppercase(),
        fingerprint[..63].to_owned(),
        format!("{fingerprint}0"),
        colons(&fingerprint).replace(':', "%3A"),
        format!("%20{fingerprint}"),
        "..".to_owned(),
    ] {
        let answer = remove(&server, &path_parameter).await;
        assert_error(
            &answer,
            StatusCode::NOT_FOUND,
            "unknown_record_signer",
            &json!({}),
        );
        assert_eq!(
            listed_fingerprints(&server).await,
            std::slice::from_ref(&fingerprint),
            "{path_parameter:?} removed nothing"
        );
    }
}

#[tokio::test]
async fn operators_cannot_see_or_edit_record_signers() {
    let server = server().await;
    let fingerprint = fp(1);
    list_signer(&server, "Field Studio", &fingerprint).await;
    assert_eq!(listed(&server).await.len(), 1, "an admin sees the list");
    let body = json!({ "name": "Operator Studio", "fingerprint": fp(2) });

    let answers = [
        server.get(SIGNERS, OPERATOR).await,
        server.post_json(SIGNERS, OPERATOR, &body).await,
        server
            .delete(&format!("{SIGNERS}/{fingerprint}"), OPERATOR)
            .await,
    ];
    for (status, body) in &answers {
        assert_eq!(*status, StatusCode::FORBIDDEN, "an operator: {body}");
    }

    for (method, path) in [
        (Method::GET, SIGNERS.to_owned()),
        (Method::POST, SIGNERS.to_owned()),
        (Method::DELETE, format!("{SIGNERS}/{fingerprint}")),
    ] {
        assert_eq!(
            without_session(&server, method.clone(), &path).await,
            StatusCode::UNAUTHORIZED,
            "{method} {path} without a session"
        );
    }
    assert_eq!(
        listed_fingerprints(&server).await,
        [fingerprint],
        "nothing changed"
    );
}

#[tokio::test]
async fn a_record_signer_edit_without_audit_changes_nothing() {
    let server = server().await;
    let kept = fp(1);
    list_signer(&server, "Field Studio", &kept).await;
    server.refuse_audit_writes().await;

    let added = add(&server, "Lab Studio", &fp(2)).await;
    let removed = remove(&server, &kept).await;

    for answer in [&added, &removed] {
        assert_error(
            answer,
            StatusCode::SERVICE_UNAVAILABLE,
            "audit_unavailable",
            &json!({}),
        );
    }
    assert_eq!(
        listed_fingerprints(&server).await,
        [kept],
        "the list is unchanged"
    );
}

#[tokio::test]
async fn untrusted_signature_rejected() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Another Studio", &fp(1)).await;

    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;

    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signer_untrusted",
        &json!({ "signer_fingerprint": key.fingerprint }),
    );
    assert_eq!(
        evidence_rows(&server).await,
        0,
        "a list that holds another fingerprint stores nothing"
    );
}

#[tokio::test]
async fn a_listed_signer_record_is_imported() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    let refused = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    list_signer(&server, "Offline Studio", &key.fingerprint).await;

    let body = import(&server, &key, &sha256, size, 1).await;

    let signer = json!({
        "fingerprint": key.fingerprint,
        "paired_name": null,
        "listed_name": "Offline Studio",
        "trusted": true,
    });
    assert_eq!(body["signer"], signer, "{body}");
    assert_eq!(body["counts"], true, "{body}");
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["evidence"][0]["signer"], signer, "{view}");
    assert_eq!(view["evidence"][0]["counts"], true, "{view}");
    assert_eq!(view["stage"], "validated", "{view}");
    assert_eq!(evidence_rows(&server).await, 1);
}

#[tokio::test]
async fn records_from_a_signer_removed_later_do_not_count() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    import(&server, &key, &sha256, size, 1).await;
    let (status, body) = remove(&server, &key.fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, view) = server.view(&sha256).await;

    assert_eq!(status, StatusCode::OK, "{view}");
    let evidence = view["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 1, "{view}");
    assert_eq!(evidence[0]["counts"], false, "{view}");
    assert_eq!(
        evidence[0]["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": null, "trusted": false }),
        "no listed_name once the entry is gone"
    );
    assert_eq!(view["stage"], "imported", "{view}");
    let token = view["approval_token"].as_str().unwrap();
    let answer = server.approve(&sha256, token, REASON).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "validation_record_required",
        &json!({}),
    );
    assert_pending(&server, &sha256).await;
}

#[tokio::test]
async fn removing_a_signer_makes_an_open_approval_stale() {
    let server = server().await;
    let paired = StudioKey::new();
    let offline = StudioKey::new();
    server.signers.trust(&paired, "Paired Studio");
    let (sha256, size) = server.onnx(1).await;
    list_signer(&server, "Offline Studio", &offline.fingerprint).await;
    import(&server, &paired, &sha256, size, 1).await;
    import(&server, &offline, &sha256, size, 2).await;
    let token = server.token(&sha256).await;

    let (status, body) = remove(&server, &offline.fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let stale = server.approve(&sha256, &token, REASON).await;
    assert_error(&stale, StatusCode::CONFLICT, "approval_stale", &json!({}));
    assert_pending(&server, &sha256).await;
    let fresh = server.token(&sha256).await;
    assert_ne!(
        fresh, token,
        "the standing of a record is part of the token"
    );
    let (status, approved) = server.approve(&sha256, &fresh, REASON).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(
        approved["model"]["lifecycle"]["approval"]["approval"]["counted"],
        json!({ "studio": 1, "person": 0 }),
        "only the paired record counts"
    );
}

#[tokio::test]
async fn a_removal_racing_an_approve_is_caught_in_the_write() {
    let server = server().await;
    let paired = StudioKey::new();
    let offline = StudioKey::new();
    server.signers.trust(&paired, "Paired Studio");
    let (sha256, size) = server.onnx(1).await;
    list_signer(&server, "Offline Studio", &offline.fingerprint).await;
    import(&server, &paired, &sha256, size, 1).await;
    import(&server, &offline, &sha256, size, 2).await;
    let token = server.token(&sha256).await;

    let (answer, removed) = around_the_port(
        &server,
        server.approve(&sha256, &token, REASON),
        async || remove(&server, &offline.fingerprint).await,
    )
    .await;

    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_error(&answer, StatusCode::CONFLICT, "approval_stale", &json!({}));
    assert_pending(&server, &sha256).await;
}

#[tokio::test]
async fn a_removal_racing_an_import_is_caught_in_the_write() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    let file = key.sign(&passing(&sha256, size, 1));

    let (answer, removed) = around_the_port(&server, server.import(&sha256, file), async || {
        remove(&server, &key.fingerprint).await
    })
    .await;

    assert_eq!(removed.0, StatusCode::OK, "{}", removed.1);
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signer_untrusted",
        &json!({ "signer_fingerprint": key.fingerprint }),
    );
    assert_eq!(evidence_rows(&server).await, 0, "nothing stored");
}

#[tokio::test]
async fn the_sim_gate_follows_the_record_signer_list() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    import(&server, &key, &sha256, size, 1).await;

    assert_eq!(
        gate(&server, &sha256, Target::Sim).await,
        Ok(ApprovalState::Validated),
        "a listed signer's passing record validates the model for a sim vehicle"
    );
    assert_eq!(
        gate(&server, &sha256, Target::Real).await,
        Err(GateError::ApprovalRequired),
        "a real vehicle needs approval"
    );

    let (status, body) = remove(&server, &key.fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        gate(&server, &sha256, Target::Sim).await,
        Ok(ApprovalState::Imported),
        "the record stopped counting"
    );
    assert_eq!(
        gate(&server, &sha256, Target::Real).await,
        Err(GateError::ApprovalRequired)
    );
}

#[tokio::test]
async fn an_approval_stays_when_its_signer_is_removed() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    import(&server, &key, &sha256, size, 1).await;
    let token = server.token(&sha256).await;
    let (status, approved) = server.approve(&sha256, &token, REASON).await;
    assert_eq!(status, StatusCode::OK, "{approved}");

    let (status, body) = remove(&server, &key.fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        lifecycle(&server, &sha256).await["approval"]["state"],
        "approved",
        "the decision stands"
    );
    assert_eq!(
        gate(&server, &sha256, Target::Real).await,
        Ok(ApprovalState::Approved)
    );
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["stage"], "approved", "{view}");
    assert_eq!(view["evidence"][0]["counts"], false, "{view}");
    assert_eq!(
        view["evidence"][0]["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": null, "trusted": false })
    );
}

#[tokio::test]
async fn paired_and_listed_names_both_show() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Paired Name");
    list_signer(&server, "Listed Name", &key.fingerprint).await;

    let body = import(&server, &key, &sha256, size, 1).await;

    assert_eq!(
        body["signer"],
        json!({
            "fingerprint": key.fingerprint,
            "paired_name": "Paired Name",
            "listed_name": "Listed Name",
            "trusted": true,
        }),
        "{body}"
    );
    let (status, body) = remove(&server, &key.fingerprint).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        view["evidence"][0]["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": "Paired Name", "trusted": true }),
        "the pairing still trusts it"
    );
    assert_eq!(view["evidence"][0]["counts"], true, "{view}");
    assert_eq!(view["stage"], "validated", "{view}");
}

#[tokio::test]
async fn a_pairing_port_failure_is_503_even_for_listed_signers() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    let file = key.sign(&passing(&sha256, size, 1));
    let unavailable = (
        StatusCode::SERVICE_UNAVAILABLE,
        "signer_trust_unavailable",
        json!({}),
    );

    server.signers.fail.store(true, Ordering::SeqCst);
    let import_answer = server.import(&sha256, file).await;
    assert_error(&import_answer, unavailable.0, unavailable.1, &unavailable.2);
    assert_eq!(evidence_rows(&server).await, 0, "nothing stored");

    server.signers.fail.store(false, Ordering::SeqCst);
    import(&server, &key, &sha256, size, 1).await;
    let token = server.token(&sha256).await;
    server.signers.fail.store(true, Ordering::SeqCst);
    let view = server.view(&sha256).await;
    assert_error(&view, unavailable.0, unavailable.1, &unavailable.2);
    let approve = server.approve(&sha256, &token, REASON).await;
    assert_error(&approve, unavailable.0, unavailable.1, &unavailable.2);
    assert_pending(&server, &sha256).await;

    server.signers.fail.store(false, Ordering::SeqCst);
    let (status, approved) = server.approve(&sha256, &token, REASON).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
}

/// Passes before G5-23 too: `listed_name` is never serialized for an unlisted signer.
#[tokio::test]
async fn signer_json_has_no_listed_name_when_unlisted() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Field Studio");

    let body = import(&server, &key, &sha256, size, 1).await;
    let paired =
        json!({ "fingerprint": key.fingerprint, "paired_name": "Field Studio", "trusted": true });
    assert_eq!(body["signer"], paired, "{body}");
    assert!(body["signer"].get("listed_name").is_none(), "{body}");

    server.signers.untrust(&key);
    let (status, view) = server.view(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let unpaired = json!({ "fingerprint": key.fingerprint, "paired_name": null, "trusted": false });
    assert_eq!(view["evidence"][0]["signer"], unpaired, "{view}");
    assert!(
        view["evidence"][0]["signer"].get("listed_name").is_none(),
        "{view}"
    );
    let (status, detail) = server
        .get(
            &format!("/models/{sha256}/evidence/{}", body["id"]),
            OPERATOR,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["evidence"]["signer"], unpaired, "{detail}");
    assert!(
        detail["evidence"]["signer"].get("listed_name").is_none(),
        "{detail}"
    );
}

#[tokio::test]
async fn record_signers_survive_restart() {
    let server = server().await;
    list_signer(&server, "Field Studio", &fp(1)).await;
    let key = StudioKey::new();
    list_signer(&server, "Offline Studio", &key.fingerprint).await;
    let (sha256, size) = server.onnx(1).await;
    let before = listed(&server).await;
    assert_eq!(before.len(), 2);

    let server = server.restart_with(Seams::default()).await;

    assert_eq!(
        listed(&server).await,
        before,
        "the entries are as they were"
    );
    import(&server, &key, &sha256, size, 1).await;
    let (status, body) = remove(&server, &fp(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        listed_fingerprints(&server).await,
        std::slice::from_ref(&key.fingerprint)
    );
}
