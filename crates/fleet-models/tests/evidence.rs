//! Evidence for approval: `POST .../validation-records`, `POST .../bench-records` and
//! `GET .../evidence/{id}` (G5-22 table B).

mod support;

use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use fleet_models::{MAX_EVIDENCE_PER_MODEL, MAX_SIGNED_BYTES_PER_MODEL};
use record_api::model_validation::{MAX_FILE_BYTES, ModelValidation, RecordStatus};
use serde_json::{Value, json};
use simi_store::{Durability, StoreError};
use support::{ADMIN, OPERATOR, Server, StudioKey, passing, payload, server, sha256_hex};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const VALIDATION_RECORD: &str = "fleet.models.validation_record";
const BENCH_RECORD: &str = "fleet.models.bench_record";

/// Keys only a Studio-signed item may carry.
const SIGNED_ONLY_KEYS: [&str; 8] = [
    "signer",
    "claimed_name",
    "studio",
    "produced_at_ms",
    "fidelity",
    "verdict",
    "record_counts",
    "file_sha256",
];

fn assert_error(answer: &(StatusCode, Value), status: StatusCode, code: &str, params: &Value) {
    let (got, body) = answer;
    assert_eq!(*got, status, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert_eq!(body["status"], status.as_u16(), "{body}");
    assert_eq!(&body["params"], params, "{body}");
}

/// Audit rows of `kind` once every queued second phase has committed. The writer runs jobs in
/// submission order, so an empty write queued now finishes after them.
async fn audits(server: &Server, kind: &str) -> Vec<(String, Value)> {
    server
        .store
        .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
        .await
        .unwrap();
    server.audit(kind).await
}

async fn evidence_rows(server: &Server) -> i64 {
    server.count("SELECT count(*) FROM model_evidence").await
}

async fn signed_bytes(server: &Server, sha256: &str) -> i64 {
    server
        .count(&format!(
            "SELECT coalesce(sum(signed_bytes), 0) FROM model_evidence \
             WHERE model_sha256 = '{sha256}'"
        ))
        .await
}

/// Stores `n` person-entered items for `sha256` straight into the table.
async fn fill_person(server: &Server, sha256: &str, n: u32) {
    let sha256 = sha256.to_owned();
    server
        .store
        .write(Durability::Normal, move |tx| {
            for i in 0..n {
                tx.execute(
                    "INSERT INTO model_evidence (model_sha256, source, digest, verdict, \
                     signed_bytes, summary, added_by, added_at) \
                     VALUES (?1, 'person_entered', ?2, 'pass', 0, ?3, 'admin', ?4)",
                    (
                        &sha256,
                        sha256_hex(format!("filler-{i}").as_bytes()),
                        json!({ "kind": "bench", "passed": true, "summary": "filler", "metrics": [] })
                            .to_string(),
                        1_765_000_000_000_i64 + i64::from(i),
                    ),
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// Stores one Studio-signed item for `sha256` whose stored file is `bytes` long.
async fn fill_signed(server: &Server, sha256: &str, bytes: i64) {
    let sha256 = sha256.to_owned();
    server
        .store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO model_evidence (model_sha256, source, digest, verdict, \
                 signer_fingerprint, file_sha256, signed_file, signed_bytes, summary, added_by, \
                 added_at) \
                 VALUES (?1, 'studio_simulation', ?2, 'pass', ?3, ?4, zeroblob(?5), ?5, '{}', \
                 'admin', 1765000000000)",
                (
                    &sha256,
                    sha256_hex(b"filler-payload"),
                    sha256_hex(b"filler-certificate"),
                    sha256_hex(b"filler-file"),
                    bytes,
                ),
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// Starts an import on its own task, so the test can act while it runs.
fn spawn_import(server: &Server, sha256: &str, file: Vec<u8>) -> JoinHandle<(StatusCode, Value)> {
    let router = server.router.clone();
    let request = support::request(
        Method::POST,
        &format!("/models/{sha256}/validation-records"),
        ADMIN,
    )
    .header(header::CONTENT_TYPE, "application/octet-stream")
    .body(Body::from(file))
    .unwrap();
    tokio::spawn(async move {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    })
}

/// The same file with one character of its base64 payload changed and the signature kept.
fn tamper(file: &[u8]) -> Vec<u8> {
    let mut envelope: Value = serde_json::from_slice(file).unwrap();
    let mut text: Vec<char> = envelope["payload"].as_str().unwrap().chars().collect();
    let middle = text.len() / 2;
    text[middle] = if text[middle] == 'A' { 'B' } else { 'A' };
    envelope["payload"] = Value::String(text.into_iter().collect());
    serde_json::to_vec(&envelope).unwrap()
}

fn records_json(payload: &ModelValidation) -> Value {
    serde_json::to_value(&payload.records).unwrap()
}

async fn post_person(server: &Server, sha256: &str, body: &Value) -> (StatusCode, Value) {
    server
        .post_json(&format!("/models/{sha256}/bench-records"), ADMIN, body)
        .await
}

#[tokio::test]
async fn a_paired_studio_record_is_imported() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let payload = payload(
        &sha256,
        size,
        &[
            RecordStatus::Pass,
            RecordStatus::Pass,
            RecordStatus::NoReferenceData,
            RecordStatus::Inconclusive,
        ],
    );
    let file = key.sign(&payload);

    let (status, body) = server.import(&sha256, file.clone()).await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["source"], "studio_simulation", "{body}");
    assert!(body["id"].is_i64(), "evidence id: {body}");
    assert_eq!(body["added_by"], ADMIN, "{body}");
    assert!(body["added_at_ms"].is_i64(), "added_at_ms: {body}");
    assert_eq!(body["counts"], true, "a trusted signer counts: {body}");
    assert_eq!(
        body["signer"],
        json!({ "fingerprint": key.fingerprint, "paired_name": "Lab Studio", "trusted": true }),
        "the signer is named by its pairing, not by the file"
    );
    assert_eq!(
        body["claimed_name"], "Claimed Studio",
        "the file's own claim is kept apart: {body}"
    );
    assert_eq!(
        body["studio"],
        json!({
            "instance_id": "studio-instance-1",
            "name": "Claimed Studio",
            "software_version": "0.9.0",
        })
    );
    assert_eq!(body["produced_at_ms"], 1_765_000_000_000_i64);
    assert_eq!(
        body["fidelity"],
        json!([{ "axis": "sensor", "level": "rendered" }])
    );
    assert_eq!(
        body["verdict"], "inconclusive",
        "no fail and not every record passes"
    );
    assert_eq!(
        body["record_counts"],
        json!({ "pass": 2, "fail": 0, "no_reference_data": 1, "inconclusive": 1 })
    );
    assert_eq!(body["file_sha256"], sha256_hex(&file));
    assert_eq!(evidence_rows(&server).await, 1);

    let rows = audits(&server, VALIDATION_RECORD).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (result, outcome) = &rows[0];
    assert_eq!(result, "accepted");
    assert_eq!(outcome["evidence_id"], body["id"], "{outcome}");
    assert_eq!(outcome["source"], "studio_simulation", "{outcome}");
}

#[tokio::test]
async fn validation_record_signature_checked() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    let other = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    server.signers.trust(&other, "Other Studio");
    let payload = passing(&sha256, size, 1);

    let changed_payload = tamper(&key.sign(&payload));
    let answer = server.import(&sha256, changed_payload).await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signature_invalid",
        &json!({}),
    );

    let another_key = key.sign_as(&other, &payload);
    let answer = server.import(&sha256, another_key).await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signature_invalid",
        &json!({}),
    );

    assert_eq!(
        evidence_rows(&server).await,
        0,
        "a tampered file stores nothing"
    );
    let rows = audits(&server, VALIDATION_RECORD).await;
    let results: Vec<&str> = rows.iter().map(|(result, _)| result.as_str()).collect();
    assert_eq!(results, ["rejected", "rejected"], "{rows:?}");
}

#[tokio::test]
async fn a_record_from_an_unpaired_studio_is_refused() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();

    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signer_untrusted",
        &json!({ "signer_fingerprint": key.fingerprint }),
    );

    server.signers.trust(&key, "Lab Studio");
    server.signers.untrust(&key);
    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size, 2)))
        .await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_signer_untrusted",
        &json!({ "signer_fingerprint": key.fingerprint }),
    );

    assert_eq!(evidence_rows(&server).await, 0);
}

#[tokio::test]
async fn trust_lookup_failure_stores_nothing() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    server.signers.fail.store(true, Ordering::SeqCst);

    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;

    assert_error(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "signer_trust_unavailable",
        &json!({}),
    );
    assert_eq!(evidence_rows(&server).await, 0);
}

#[tokio::test]
async fn a_record_for_another_model_is_refused() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let (other_sha256, other_size) = server.onnx(2).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");

    let answer = server
        .import(&sha256, key.sign(&passing(&other_sha256, other_size, 1)))
        .await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_subject_mismatch",
        &json!({
            "record_sha256": other_sha256,
            "record_size": other_size,
            "model_sha256": sha256,
            "model_size": size,
        }),
    );

    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size + 1, 1)))
        .await;
    assert_error(
        &answer,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation_record_subject_mismatch",
        &json!({
            "record_sha256": sha256,
            "record_size": size + 1,
            "model_sha256": sha256,
            "model_size": size,
        }),
    );

    assert_eq!(evidence_rows(&server).await, 0);
}

#[tokio::test]
async fn the_same_file_twice_is_one_record() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let file = key.sign(&passing(&sha256, size, 1));

    let (status, first) = server.import(&sha256, file.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = server.import(&sha256, file).await;

    assert_eq!(status, StatusCode::OK, "a replay answers 200: {second}");
    assert_eq!(second["id"], first["id"], "the stored evidence answers");
    assert_eq!(second["source"], "studio_simulation");
    assert_eq!(evidence_rows(&server).await, 1);
    let rows = audits(&server, VALIDATION_RECORD).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (result, outcome) = &rows[1];
    assert_eq!(result, "accepted");
    assert_eq!(outcome["evidence_id"], first["id"], "{outcome}");
    assert_eq!(outcome["source"], "studio_simulation", "{outcome}");
    assert_eq!(outcome["created"], false, "{outcome}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_imports_of_one_file_store_one_record() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let file = key.sign(&passing(&sha256, size, 1));

    let (a, b) = tokio::join!(
        server.import(&sha256, file.clone()),
        server.import(&sha256, file)
    );

    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CREATED],
        "one creates, one finds it: {} {}",
        a.1,
        b.1
    );
    assert_eq!(a.1["id"], b.1["id"]);
    assert_eq!(evidence_rows(&server).await, 1);
}

#[tokio::test]
async fn an_oversized_record_upload_is_refused() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;

    let answer = server.import(&sha256, vec![b' '; MAX_FILE_BYTES + 1]).await;

    assert_error(
        &answer,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        &json!({}),
    );
    assert_eq!(evidence_rows(&server).await, 0);
}

#[tokio::test]
async fn evidence_per_model_is_capped() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    fill_person(&server, &sha256, MAX_EVIDENCE_PER_MODEL).await;

    let answer = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "too_many_validation_records",
        &json!({ "limit": 256 }),
    );

    let answer = server.bench(&sha256, true, "one more").await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "too_many_validation_records",
        &json!({ "limit": 256 }),
    );

    assert_eq!(evidence_rows(&server).await, 256);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_racing_a_delete_leaves_no_orphan() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let file = key.sign(&passing(&sha256, size, 1));
    let pause = server.signers.pause_next();

    let mut import = spawn_import(&server, &sha256, file);
    tokio::select! {
        () = pause.entered.notified() => {}
        answer = &mut import => panic!("the import answered {answer:?} without a trust lookup"),
    }
    let deleted = sha256.clone();
    server
        .store
        .write(Durability::Normal, move |tx| {
            tx.execute("DELETE FROM models WHERE sha256 = ?1", [&deleted])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    pause.release.notify_one();
    let answer = import.await.unwrap();

    assert_error(&answer, StatusCode::NOT_FOUND, "unknown_model", &json!({}));
    assert_eq!(
        evidence_rows(&server).await,
        0,
        "no evidence without a model"
    );
}

#[tokio::test]
async fn a_bench_record_is_kept_apart_from_simulation() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let metrics = json!([
        { "name": "mAP50", "value": 0.81, "unit": null },
        { "name": "latency", "value": 42.5, "unit": "ms" },
    ]);

    let (status, body) = post_person(
        &server,
        &sha256,
        &json!({
            "kind": "bench",
            "passed": true,
            "summary": "Jetson bench, 500 frames",
            "metrics": metrics,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["source"], "person_entered", "{body}");
    assert!(body["id"].is_i64(), "evidence id: {body}");
    assert_eq!(body["kind"], "bench");
    assert_eq!(body["passed"], true);
    assert_eq!(body["summary"], "Jetson bench, 500 frames");
    assert_eq!(body["metrics"], metrics);
    assert_eq!(body["added_by"], ADMIN, "the author is the session's admin");
    assert!(body["added_at_ms"].is_i64(), "added_at_ms: {body}");
    assert_eq!(body["counts"], true, "a person's record always counts");
    for key in SIGNED_ONLY_KEYS {
        assert!(
            body.get(key).is_none(),
            "a person record has no {key}: {body}"
        );
    }

    let (status, field) = post_person(
        &server,
        &sha256,
        &json!({ "kind": "field", "passed": false, "summary": "Field trial, dusk", "metrics": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{field}");
    assert_eq!(field["source"], "person_entered");
    assert_eq!(field["kind"], "field");
    assert_eq!(field["passed"], false);

    assert_eq!(
        server
            .count(
                "SELECT count(*) FROM model_evidence WHERE source = 'person_entered' \
                 AND signer_fingerprint IS NULL AND signed_file IS NULL"
            )
            .await,
        2
    );
    let rows = audits(&server, BENCH_RECORD).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (result, outcome) = &rows[0];
    assert_eq!(result, "accepted");
    assert_eq!(outcome["evidence_id"], body["id"], "{outcome}");
    assert_eq!(outcome["source"], "person_entered", "{outcome}");
}

#[tokio::test]
async fn a_reformatted_copy_of_a_record_is_the_same_record() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let file = key.sign(&passing(&sha256, size, 1));
    let envelope: Value = serde_json::from_slice(&file).unwrap();
    let reformatted = serde_json::to_string_pretty(&envelope)
        .unwrap()
        .replace('\n', "\r\n")
        .into_bytes();
    assert_ne!(reformatted, file, "the copy has other bytes");

    let (status, first) = server.import(&sha256, file).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = server.import(&sha256, reformatted).await;

    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["id"], first["id"], "dedup is on the signed payload");
    assert_eq!(evidence_rows(&server).await, 1);
}

#[tokio::test]
async fn a_bench_record_posted_twice_is_two_statements() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;

    let (status, first) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{second}");

    assert_ne!(first["id"], second["id"], "each post is its own statement");
    assert!(first["added_at_ms"].is_i64(), "{first}");
    assert!(second["added_at_ms"].is_i64(), "{second}");
    assert_eq!(evidence_rows(&server).await, 2);
}

#[tokio::test]
async fn person_entered_evidence_never_reads_as_signed() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let (status, bench) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{bench}");
    for run in 1..=2 {
        let (status, body) = server
            .import(&sha256, key.sign(&passing(&sha256, size, run)))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let (status, view) = server.view(&sha256).await;

    assert_eq!(status, StatusCode::OK, "{view}");
    let evidence = view["evidence"].as_array().unwrap();
    let sources: Vec<&str> = evidence
        .iter()
        .map(|item| item["source"].as_str().unwrap())
        .collect();
    assert_eq!(
        sources,
        ["studio_simulation", "studio_simulation", "person_entered"],
        "the older bench record still comes after every signed item"
    );
    let person = &evidence[2];
    assert_eq!(person["id"], bench["id"]);
    for key in SIGNED_ONLY_KEYS {
        assert!(
            person.get(key).is_none(),
            "a person item has no {key}: {person}"
        );
    }
}

#[tokio::test]
async fn signed_bytes_per_model_are_capped() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let fits = key.sign(&passing(&sha256, size, 1));
    let over = key.sign(&passing(&sha256, size, 2));
    let limit = i64::try_from(MAX_SIGNED_BYTES_PER_MODEL).unwrap();
    assert_eq!(limit, 67_108_864);
    fill_signed(&server, &sha256, limit - fits.len() as i64).await;

    let (status, body) = server.import(&sha256, fits).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a file that reaches the cap exactly fits: {body}"
    );
    let answer = server.import(&sha256, over).await;

    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "validation_records_too_large",
        &json!({ "limit_bytes": 67_108_864 }),
    );
    assert_eq!(evidence_rows(&server).await, 2);
    assert_eq!(signed_bytes(&server, &sha256).await, limit);
}

#[tokio::test]
async fn evidence_detail_returns_every_record() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let mut payload = payload(
        &sha256,
        size,
        &[
            RecordStatus::Pass,
            RecordStatus::Fail,
            RecordStatus::NoReferenceData,
            RecordStatus::Inconclusive,
        ],
    );
    payload.records[1].value = None;
    payload.records[2].unit = Some("%".to_owned());
    payload.records[3].limitations = vec!["night only".to_owned(), "no rain".to_owned()];
    let (status, imported) = server.import(&sha256, key.sign(&payload)).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    let id = imported["id"].as_i64().unwrap();

    let (status, detail) = server
        .get(&format!("/models/{sha256}/evidence/{id}"), OPERATOR)
        .await;

    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["evidence"], imported,
        "the same evidence as the import"
    );
    assert_eq!(
        detail["records"],
        records_json(&payload),
        "every record, verbatim"
    );

    let (status, bench) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{bench}");
    let (status, detail) = server
        .get(
            &format!("/models/{sha256}/evidence/{}", bench["id"]),
            OPERATOR,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["evidence"]["source"], "person_entered");
    assert_eq!(detail["records"], json!([]), "a person record has no file");
}

#[tokio::test]
async fn evidence_of_another_model_is_404() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let (other, _) = server.onnx(2).await;
    let (status, bench) = server.bench(&sha256, true, "bench pass").await;
    assert_eq!(status, StatusCode::CREATED, "{bench}");
    let id = bench["id"].as_i64().unwrap();

    let (status, body) = server
        .get(&format!("/models/{sha256}/evidence/{id}"), OPERATOR)
        .await;
    assert_eq!(status, StatusCode::OK, "its own model shows it: {body}");

    let answer = server
        .get(&format!("/models/{other}/evidence/{id}"), OPERATOR)
        .await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "unknown_evidence",
        &json!({}),
    );

    let answer = server
        .get(
            &format!("/models/{sha256}/evidence/{}", id + 1000),
            OPERATOR,
        )
        .await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "unknown_evidence",
        &json!({}),
    );
}

#[tokio::test]
async fn bench_record_input_is_checked() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let record = |summary: String, metrics: Value| json!({ "kind": "bench", "passed": true, "summary": summary, "metrics": metrics });
    let metric = |name: String| json!({ "name": name, "value": 1.0, "unit": "ms" });
    let many = |n: usize| Value::Array((0..n).map(|i| metric(format!("{i:0>128}"))).collect());

    let cases = [
        ("summary", record(String::new(), json!([]))),
        ("summary", record("a".repeat(2001), json!([]))),
        ("metrics", record("ok".to_owned(), many(65))),
        (
            "metrics",
            record("ok".to_owned(), json!([metric("m".repeat(129))])),
        ),
        (
            "metrics",
            record("ok".to_owned(), json!([metric(String::new())])),
        ),
        (
            "metrics",
            record(
                "ok".to_owned(),
                json!([{ "name": "latency", "value": 1.0, "unit": "u".repeat(33) }]),
            ),
        ),
    ];
    for (field, body) in &cases {
        let answer = post_person(&server, &sha256, body).await;
        assert_error(
            &answer,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_person_record",
            &json!({ "field": field }),
        );
    }
    assert_eq!(
        evidence_rows(&server).await,
        0,
        "a refused record stores nothing"
    );

    let (status, body) = post_person(&server, &sha256, &record("가".repeat(2000), many(64))).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "2000 characters and 64 metrics of 128 characters fit: {body}"
    );
    assert_eq!(evidence_rows(&server).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_imports_do_not_pass_the_cap() {
    let server = server().await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");

    let (sha256, size) = server.onnx(1).await;
    fill_person(&server, &sha256, MAX_EVIDENCE_PER_MODEL - 1).await;
    let (a, b) = tokio::join!(
        server.import(&sha256, key.sign(&passing(&sha256, size, 1))),
        server.import(&sha256, key.sign(&passing(&sha256, size, 2)))
    );
    let (created, refused) = if a.0 == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    assert_error(
        &refused,
        StatusCode::CONFLICT,
        "too_many_validation_records",
        &json!({ "limit": 256 }),
    );
    assert_eq!(
        server
            .count(&format!(
                "SELECT count(*) FROM model_evidence WHERE model_sha256 = '{sha256}'"
            ))
            .await,
        256
    );

    let (sha256, size) = server.onnx(2).await;
    let first = key.sign(&passing(&sha256, size, 1));
    let second = key.sign(&passing(&sha256, size, 2));
    assert_eq!(first.len(), second.len());
    let limit = i64::try_from(MAX_SIGNED_BYTES_PER_MODEL).unwrap();
    fill_signed(&server, &sha256, limit - first.len() as i64).await;
    let (a, b) = tokio::join!(
        server.import(&sha256, first),
        server.import(&sha256, second)
    );
    let (created, refused) = if a.0 == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    assert_error(
        &refused,
        StatusCode::CONFLICT,
        "validation_records_too_large",
        &json!({ "limit_bytes": 67_108_864 }),
    );
    assert_eq!(signed_bytes(&server, &sha256).await, limit);
}

#[tokio::test]
async fn evidence_detail_needs_the_trust_port() {
    let server = server().await;
    let (sha256, size) = server.onnx(1).await;
    let key = StudioKey::new();
    server.signers.trust(&key, "Lab Studio");
    let (status, imported) = server
        .import(&sha256, key.sign(&passing(&sha256, size, 1)))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    server.signers.fail.store(true, Ordering::SeqCst);

    let answer = server
        .get(
            &format!("/models/{sha256}/evidence/{}", imported["id"]),
            OPERATOR,
        )
        .await;

    assert_error(
        &answer,
        StatusCode::SERVICE_UNAVAILABLE,
        "signer_trust_unavailable",
        &json!({}),
    );
}
