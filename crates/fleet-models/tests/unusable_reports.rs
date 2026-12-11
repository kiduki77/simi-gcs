//! Fix round 1, row E27: a capability report that says nothing usable about AI slots (no `ai`
//! block, a block that does not parse, or a block of another schema major) leaves the vehicle
//! unobserved. Delete refuses until an admin names it, and usage lists it as unknown.

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::{ADMIN, Server, report, seen, server, vehicle};

const SYSID: u8 = 3;

fn unusable_reports(sha256: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("an empty report", json!({})),
        (
            "an ai block that is not an object",
            json!({ "ai": "garbage" }),
        ),
        (
            "a schema 2 block whose active slot holds the model",
            json!({ "ai": {
                "schema_version": 2,
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": {
                    "active": { "release_digest": "r1", "blob_sha256": sha256 }
                } } }
            } }),
        ),
    ]
}

fn sysids(value: &Value) -> Vec<u64> {
    let mut sysids: Vec<u64> = value
        .as_array()
        .unwrap_or_else(|| panic!("sysids: {value}"))
        .iter()
        .map(|sysid| sysid.as_u64().unwrap())
        .collect();
    sysids.sort_unstable();
    sysids
}

async fn archived_model(server: &Server, n: u32) -> String {
    let (sha256, _) = server.onnx(n).await;
    let (status, body) = server.archive(&sha256).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sha256
}

#[tokio::test]
async fn a_report_without_usable_ai_facts_blocks_deletion_until_acknowledged() {
    let server = server().await;
    for (n, at) in (1u32..).zip(0..unusable_reports("").len()) {
        let sha256 = archived_model(&server, n).await;
        let (case, body) = unusable_reports(&sha256).swap_remove(at);
        server
            .facts
            .set(vec![vehicle(SYSID, seen(report(body), 5))]);

        let (status, refused) = server.delete_model(&sha256).await;
        assert_eq!(status, StatusCode::CONFLICT, "{case}: {refused}");
        assert_eq!(refused["code"], "model_use_unknown", "{case}: {refused}");
        assert_eq!(
            sysids(&refused["params"]["sysids"]),
            vec![u64::from(SYSID)],
            "{case}: the 409 names the vehicle"
        );
        assert!(server.blob(&sha256).exists(), "{case}: nothing deleted");

        let (status, deleted) = server
            .delete(
                &format!("/models/{sha256}?acknowledge_unobserved={SYSID}"),
                ADMIN,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{case}: {deleted}");
        assert_eq!(
            sysids(&deleted["acknowledged_sysids"]),
            vec![u64::from(SYSID)],
            "{case}: the acknowledged vehicle is named"
        );
        assert!(!server.blob(&sha256).exists(), "{case}: the blob is gone");
    }
}

#[tokio::test]
async fn a_report_without_usable_ai_facts_is_unknown_usage() {
    let server = server().await;
    let (sha256, _) = server.onnx(1).await;
    for (case, body) in unusable_reports(&sha256) {
        server
            .facts
            .set(vec![vehicle(SYSID, seen(report(body), 5))]);
        let (status, view) = server.view(&sha256).await;
        assert_eq!(status, StatusCode::OK, "{case}: {view}");
        let usage = &view["usage"];
        assert_eq!(
            sysids(&usage["unknown_sysids"]),
            vec![u64::from(SYSID)],
            "{case}: {usage}"
        );
        for key in ["active_sysids", "installed_sysids", "stale_sysids"] {
            assert_eq!(sysids(&usage[key]), Vec::<u64>::new(), "{case}: {key}");
        }
    }
}
