//! G4-10 mission verify, the implementer's rows: refusals before the read and a verify whose
//! caller leaves.

mod safety_support;
mod upload_support;

use std::sync::Arc;
use std::time::Duration;

use ops_api::LinkUnavailable;
use ops_mission::upload::StateRefusal;
use upload_support::{UploadRig, hop, request};

#[tokio::test]
async fn verify_out_of_range_sysid_reads_nothing() {
    let up = UploadRig::ardupilot().await;
    for sysid in [0, 251, 255] {
        let path = format!("/api/ops/v1/vehicles/{sysid}/mission/verify");
        let (status, body) = up.call("POST", &path, None).await;
        assert_eq!(status, 404, "{sysid}: {body}");
        assert_eq!(body["code"], "unknown_vehicle", "{body}");
    }
    assert_eq!(up.uploads.states_read(), 0);
    assert_eq!(up.uploads.downloads(), 0);
}

#[tokio::test]
async fn verify_state_refusals_come_before_the_read() {
    let cases = [
        (StateRefusal::UnknownVehicle, 404, "unknown_vehicle"),
        (
            StateRefusal::Link(LinkUnavailable::NoRoute),
            503,
            "link_down",
        ),
        (
            StateRefusal::Link(LinkUnavailable::IdentityConflict),
            409,
            "vehicle_identity_conflict",
        ),
    ];
    for (refusal, want_status, want_code) in cases {
        let up = UploadRig::ardupilot().await;
        up.uploads.refuse(refusal);
        let (status, body) = up.verify().await;
        assert_eq!(status, want_status, "{want_code}: {body}");
        assert_eq!(body["code"], want_code, "{body}");
        assert_eq!(up.uploads.downloads(), 0, "{want_code}: nothing read");
    }
}

#[tokio::test]
async fn verify_runs_to_its_record_after_the_caller_leaves() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{body}");

    up.uploads.hold_downloads();
    let client = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.verify().await }
    });
    up.uploads.downloads_reached(1).await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    up.uploads.release_downloads();
    loop {
        let records = up.records().await;
        if !records[0]["last_verify"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(up.audits("ops.mission.verify").await.len(), 1);
}
