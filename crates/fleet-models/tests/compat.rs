mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use fleet_models::{Observed, VehicleAi, VehicleKind};
use serde_json::{Value, json};
use support::*;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const AT_MS: i64 = 1_765_000_000_000;

fn compatibility_path(sha256: &str) -> String {
    format!("/models/{sha256}/compatibility")
}

fn refresh_path(sha256: &str) -> String {
    format!("/models/{sha256}/compatibility/refresh")
}

async fn compatibility(server: &Server, sha256: &str) -> Value {
    let (status, body) = server.get(&compatibility_path(sha256), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "GET compatibility: {body}");
    assert_eq!(body["sha256"], sha256, "the report names its model");
    body
}

async fn refresh(server: &Server, sha256: &str) -> Value {
    let (status, body) = server.post(&refresh_path(sha256), OPERATOR).await;
    assert_eq!(status, StatusCode::OK, "POST compatibility/refresh: {body}");
    assert_eq!(body["sha256"], sha256, "the report names its model");
    body
}

/// A refresh sent on its own task, so a test can hold it mid-flight.
fn refresh_task(server: &Server, sha256: &str) -> JoinHandle<(StatusCode, Value)> {
    let router = server.router.clone();
    let request = request(Method::POST, &refresh_path(sha256), OPERATOR)
        .body(Body::empty())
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

fn row(report: &Value, sysid: u8) -> &Value {
    report["rows"]
        .as_array()
        .expect("rows is a list")
        .iter()
        .find(|row| row["sysid"] == sysid)
        .unwrap_or_else(|| panic!("no row for sysid {sysid}: {report}"))
}

/// Every count zero except the ones named.
fn counts(nonzero: &[(&str, u32)]) -> Value {
    let mut counts = json!({
        "total": 0, "active": 0, "installed": 0, "available": 0, "build_required": 0,
        "setup_required": 0, "unavailable": 0, "unknown": 0, "deployable_now": 0, "stale": 0
    });
    for (name, value) in nonzero {
        counts[*name] = json!(value);
    }
    counts
}

fn unknown(reason: &str) -> Value {
    json!({ "state": "unknown", "reason": reason })
}

fn available(backend: &str) -> Value {
    json!({ "state": "available", "backend": backend })
}

fn simulated_report(simulated: Option<bool>) -> simi_wire::ai::CapabilityReport {
    let mut ai = json!({
        "schema_version": 1,
        "backends": ["onnxruntime"],
        "storage": { "free_mb": 100_000 }
    });
    if let Some(simulated) = simulated {
        ai["simulated"] = json!(simulated);
    }
    report(json!({ "ai": ai }))
}

#[tokio::test]
async fn vehicles_never_asked_are_unknown() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![
        vehicle(1, Observed::Never),
        vehicle(2, Observed::Never),
    ]);

    let report = compatibility(&server, &sha256).await;

    assert_eq!(report["rows"].as_array().unwrap().len(), 2, "{report}");
    for sysid in [1, 2] {
        let row = row(&report, sysid);
        assert_eq!(row["verdict"], unknown("never_observed"), "sysid {sysid}");
        assert_eq!(row["observed_at_ms"], Value::Null, "sysid {sysid}");
        assert_eq!(row["stale"], false, "sysid {sysid}");
        assert_eq!(
            row["asked"],
            Value::Null,
            "a GET asks nobody: sysid {sysid}"
        );
        assert_eq!(row["deployable_now"], false, "sysid {sysid}");
    }
    assert_eq!(report["counts"], counts(&[("total", 2), ("unknown", 2)]));
    assert_eq!(server.facts.agent_calls(), 0, "a GET reaches no vehicle");
}

#[tokio::test]
async fn old_facts_are_marked_stale() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_empty(), 61)),
        vehicle(2, seen(report_empty(), 60)),
    ]);

    let report = compatibility(&server, &sha256).await;

    let old = row(&report, 1);
    assert_eq!(
        old["verdict"],
        available("onnxruntime"),
        "verdict from the last report"
    );
    assert_eq!(old["stale"], true, "a report older than 60 s is stale");
    assert_eq!(
        old["deployable_now"], false,
        "stale facts are not deployable now"
    );
    assert_eq!(old["observed_at_ms"], AT_MS);
    let fresh = row(&report, 2);
    assert_eq!(fresh["verdict"], available("onnxruntime"));
    assert_eq!(fresh["stale"], false, "a report 60 s old is not stale");
    assert_eq!(fresh["deployable_now"], true);
    assert_eq!(
        report["counts"],
        counts(&[
            ("total", 2),
            ("available", 2),
            ("deployable_now", 1),
            ("stale", 1)
        ])
    );
    assert_eq!(server.facts.agent_calls(), 0, "a GET reaches no vehicle");
}

#[tokio::test]
async fn concurrent_refreshes_ask_once() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![
        vehicle(1, seen(report_empty(), 1)),
        vehicle(2, seen(report_with_slot(&sha256, "active"), 1)),
    ]);
    let pause = Pause::default();
    *server.facts.pause_refresh.lock().unwrap() = Some(pause.clone());

    let mut first = refresh_task(&server, &sha256);
    tokio::select! {
        () = pause.entered.notified() => {}
        answer = &mut first => panic!("the first refresh answered without asking: {answer:?}"),
    }
    let second = refresh_task(&server, &sha256);
    // The second request has no port call to wait on when it joins the first, so give it the
    // same store round trips its handler makes before it is released.
    for _ in 0..20 {
        if second.is_finished() || server.facts.refreshes() > 1 {
            break;
        }
        let (status, _) = server.get("/models", OPERATOR).await;
        assert_eq!(status, StatusCode::OK);
    }
    pause.release.notify_one();
    let (first_status, first_body) = first.await.unwrap();
    let (second_status, second_body) = second.await.unwrap();

    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    assert_eq!(second_status, StatusCode::OK, "{second_body}");
    assert_eq!(
        server.facts.refreshes(),
        1,
        "two refreshes at once ask the vehicles once"
    );
    assert_eq!(
        first_body, second_body,
        "both callers get the one fan-out's answer"
    );
    assert_eq!(row(&first_body, 1)["asked"], "reached");
    assert_eq!(
        row(&first_body, 2)["verdict"],
        json!({ "state": "active", "backend": null })
    );
}

#[tokio::test]
async fn facts_port_failure_is_503() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![vehicle(1, seen(report_empty(), 1))]);
    server.facts.fail.store(true, Ordering::SeqCst);

    let (status, body) = server.get(&compatibility_path(&sha256), OPERATOR).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "GET: {body}");
    assert_eq!(body["code"], "vehicle_facts_unavailable", "GET: {body}");

    let (status, body) = server.post(&refresh_path(&sha256), OPERATOR).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "refresh: {body}");
    assert_eq!(body["code"], "vehicle_facts_unavailable", "refresh: {body}");
}

#[tokio::test]
async fn an_empty_fleet_has_no_rows() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(Vec::new());

    let report = compatibility(&server, &sha256).await;
    assert_eq!(report["rows"], json!([]), "GET");
    assert_eq!(report["counts"], counts(&[]), "GET");

    let report = refresh(&server, &sha256).await;
    assert_eq!(report["rows"], json!([]), "refresh");
    assert_eq!(report["counts"], counts(&[]), "refresh");
}

#[tokio::test]
async fn origin_comes_from_the_registry() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    let with_origin = |sysid: u8, origin: VehicleKind, simulated: Option<bool>| VehicleAi {
        origin,
        ..vehicle(sysid, seen(simulated_report(simulated), 1))
    };
    server.facts.set(vec![
        with_origin(1, VehicleKind::Sim, Some(false)),
        with_origin(2, VehicleKind::Real, Some(true)),
        with_origin(3, VehicleKind::Sim, None),
    ]);

    let report = compatibility(&server, &sha256).await;

    let expected = [
        (1, "sim", json!(false)),
        (2, "real", json!(true)),
        (3, "sim", Value::Null),
    ];
    for (sysid, origin, reported) in expected {
        let row = row(&report, sysid);
        assert_eq!(
            row["origin"], origin,
            "origin from the registry: sysid {sysid}"
        );
        assert_eq!(
            row["reported_simulated"], reported,
            "the agent's own word is shown: sysid {sysid}"
        );
        assert_eq!(
            row["verdict"],
            available("onnxruntime"),
            "the agent's word decides nothing: sysid {sysid}"
        );
        assert_eq!(row["deployable_now"], true, "sysid {sysid}");
    }
}

#[tokio::test]
async fn unreadable_reports_are_unknown() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![vehicle(
        1,
        Observed::Unreadable {
            at_ms: AT_MS,
            age: Duration::from_secs(5),
        },
    )]);

    let report = compatibility(&server, &sha256).await;

    let row = row(&report, 1);
    assert_eq!(row["verdict"], unknown("facts_unreadable"));
    assert_eq!(row["deployable_now"], false);
}

#[tokio::test]
async fn compatibility_ignores_approval() {
    let server = server().await;
    let (pending_archived, _) = server.onnx(1).await;
    let (approved_archived, _) = server.approved(2).await;
    let (revoked, _) = server.approved(3).await;
    let (revoked_archived, _) = server.approved(4).await;
    for sha256 in [&revoked, &revoked_archived] {
        let (status, body) = server.revoke(sha256, "false positives").await;
        assert_eq!(status, StatusCode::OK, "revoke: {body}");
    }
    for sha256 in [&pending_archived, &approved_archived, &revoked_archived] {
        let (status, body) = server.archive(sha256).await;
        assert_eq!(status, StatusCode::OK, "archive: {body}");
    }

    for (case, sha256) in [
        ("pending, archived", &pending_archived),
        ("approved, archived", &approved_archived),
        ("revoked", &revoked),
        ("revoked, archived", &revoked_archived),
    ] {
        server.facts.set(vec![
            vehicle(1, seen(report_with_slot(sha256, "active"), 1)),
            vehicle(2, seen(report_empty(), 1)),
        ]);
        let report = compatibility(&server, sha256).await;
        let running = row(&report, 1);
        assert_eq!(
            running["verdict"],
            json!({ "state": "active", "backend": null }),
            "{case}: operators see where it runs"
        );
        let free = row(&report, 2);
        assert_eq!(
            free["verdict"],
            available("onnxruntime"),
            "{case}: technical only"
        );
        assert_eq!(
            free["deployable_now"], true,
            "{case}: approval lives in the gate"
        );
    }
}

#[tokio::test]
async fn a_vehicle_without_a_companion_is_named() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![
        vehicle(1, Observed::NoCompanion),
        vehicle(2, seen(report_empty(), 1)),
    ]);

    let report = compatibility(&server, &sha256).await;
    let alone = row(&report, 1);
    assert_eq!(alone["verdict"], unknown("no_companion"), "GET");
    assert_eq!(alone["asked"], Value::Null, "GET");
    assert_eq!(alone["deployable_now"], false, "GET");

    let report = refresh(&server, &sha256).await;
    let alone = row(&report, 1);
    assert_eq!(alone["verdict"], unknown("no_companion"), "refresh");
    assert_eq!(
        alone["asked"],
        Value::Null,
        "nothing is asked of a vehicle without a companion"
    );
    assert_eq!(
        row(&report, 2)["asked"],
        "reached",
        "the paired vehicle is asked"
    );
}

#[tokio::test]
async fn an_agent_without_capabilities_is_named() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![vehicle(
        1,
        Observed::AgentTooOld {
            at_ms: AT_MS,
            age: Duration::from_secs(5),
        },
    )]);

    let report = compatibility(&server, &sha256).await;

    let row = row(&report, 1);
    assert_eq!(row["verdict"], unknown("agent_too_old"));
    assert_eq!(row["deployable_now"], false);
}

#[tokio::test]
async fn a_back_to_back_refresh_reuses_the_last_answer() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    server.facts.set(vec![vehicle(1, seen(report_empty(), 1))]);
    tokio::time::pause();

    let first = refresh(&server, &sha256).await;
    assert_eq!(
        server.facts.refreshes(),
        1,
        "the first refresh asks the vehicles"
    );
    assert_eq!(row(&first, 1)["verdict"], available("onnxruntime"));

    server.facts.set(vec![vehicle(
        1,
        seen(report_with_slot(&sha256, "active"), 1),
    )]);
    tokio::time::advance(Duration::from_millis(1_500)).await;
    let second = refresh(&server, &sha256).await;
    assert_eq!(
        server.facts.agent_calls(),
        1,
        "a refresh 1.5 s after the last fan-out reaches no vehicle"
    );
    assert_eq!(second, first, "it answers the last fan-out's result");

    tokio::time::advance(Duration::from_millis(1_000)).await;
    let third = refresh(&server, &sha256).await;
    assert_eq!(
        server.facts.refreshes(),
        2,
        "a refresh 2.5 s after the last fan-out asks again"
    );
    assert_eq!(
        row(&third, 1)["verdict"],
        json!({ "state": "active", "backend": null }),
        "the new fan-out's answer"
    );
}
