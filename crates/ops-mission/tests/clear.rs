//! G4-11 mission clear, rows D1 to D8 of the design: `DELETE /vehicles/{sysid}/mission` over the
//! upload's fake vehicle. What is refused without sending, the one slot it shares with the upload,
//! the audit row, and the upload records it marks but never deletes.

mod safety_support;
mod upload_support;

use std::sync::Arc;

use ops_api::{Airborne, LinkUnavailable, MissionError, Onboard};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMissionResult;
use tokio::task::JoinHandle;
use upload_support::{UploadRig, hop, refusal, request};

const CLEAR: &str = "ops.mission.clear";

/// The record carries `cleared_at_ms` and it is `null`.
fn uncleared(record: &Value) {
    assert_eq!(
        record.get("cleared_at_ms"),
        Some(&Value::Null),
        "the record says the mission may still be on board: {record}"
    );
}

/// Waits until the clear `client` sent reached the vehicle. A clear that answers first fails the
/// test instead of leaving it waiting.
async fn clear_reached(up: &UploadRig, client: &mut JoinHandle<(u16, Value)>) {
    tokio::select! {
        () = up.uploads.clears_reached(1) => {}
        answered = client => panic!("the clear answered before it reached the vehicle: {answered:?}"),
    }
}

/// Uploads [`hop`] once and returns the record the upload answered.
async fn uploaded(up: &UploadRig) -> Value {
    let (status, record) = up.upload_hop().await;
    assert_eq!(status, 200, "{record}");
    record
}

/// D1.
#[tokio::test]
async fn clear_refused_airborne() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up).await;
    up.uploads.set_airborne(Airborne::Yes);

    let (status, body) = up.clear().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "vehicle_airborne");
    assert_eq!(body["params"]["state"], "airborne", "{body}");
    assert_eq!(up.uploads.clears(), 0, "nothing was sent");
    assert!(
        up.audits(CLEAR).await.is_empty(),
        "a refusal is not audited"
    );
    let records = up.records().await;
    assert_eq!(records.len(), 1, "{records:?}");
    uncleared(&records[0]);
}

/// D2.
#[tokio::test]
async fn clear_airborne_unknown_refused() {
    let up = UploadRig::ardupilot().await;
    up.uploads.set_airborne(Airborne::Unknown);

    let (status, body) = up.clear().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "vehicle_airborne");
    assert_eq!(body["params"]["state"], "unknown", "{body}");
    assert_eq!(up.uploads.clears(), 0, "nothing was sent");
    assert!(
        up.audits(CLEAR).await.is_empty(),
        "a refusal is not audited"
    );
}

/// D3.
#[tokio::test]
async fn clear_audited() {
    let up = UploadRig::ardupilot().await;
    let first = uploaded(&up).await;
    let second = uploaded(&up).await;
    uncleared(&first);
    uncleared(&second);

    let (status, body) = up.clear().await;

    assert_eq!(status, 204, "{body}");
    assert!(body.is_null(), "no body: {body}");
    assert_eq!(up.uploads.clears(), 1);
    let audits = up.audits(CLEAR).await;
    assert_eq!(
        audits,
        [json!({ "sysid": 1, "upload_id": second["id"], "outcome": "cleared" })],
        "one row naming the newest upload"
    );

    let records = up.records().await;
    assert_eq!(records.len(), 2, "no upload row is deleted: {records:?}");
    assert_eq!(records[0]["id"], second["id"]);
    assert_eq!(records[1]["id"], first["id"]);
    let cleared_at = records[0]["cleared_at_ms"].clone();
    assert!(cleared_at.is_i64(), "the newest row is marked: {records:?}");
    assert_eq!(
        records[1]["cleared_at_ms"], cleared_at,
        "every unmarked row gets the same time: {records:?}"
    );
    for record in &records {
        assert_eq!(
            record["outcome"]["state"], "uploaded",
            "the upload's outcome stays: {record}"
        );
    }

    let (status, body) = up.clear().await;

    assert_eq!(status, 204, "{body}");
    assert_eq!(up.uploads.clears(), 2, "a second clear is sent too");
    let records = up.records().await;
    for record in &records {
        assert_eq!(
            record["cleared_at_ms"], cleared_at,
            "a time already kept does not change: {record}"
        );
    }
    let audits = up.audits(CLEAR).await;
    assert_eq!(audits.len(), 2, "{audits:?}");
    assert_eq!(
        audits[1],
        json!({ "sysid": 1, "upload_id": null, "outcome": "cleared" }),
        "no row was left to mark"
    );
}

/// D4.
#[tokio::test]
async fn clear_without_record_still_clears() {
    let up = UploadRig::ardupilot().await;

    let (status, body) = up.clear().await;

    assert_eq!(status, 204, "{body}");
    assert_eq!(up.uploads.clears(), 1, "the vehicle is cleared anyway");
    assert_eq!(
        up.audits(CLEAR).await,
        [json!({ "sysid": 1, "upload_id": null, "outcome": "cleared" })]
    );
    assert!(up.records().await.is_empty());
}

/// D5. The earlier request stays held at the fake's hook while the later ones are answered.
#[tokio::test]
async fn clear_and_upload_share_one_slot() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;

    // An upload holds the slot: a clear is refused before it reads the vehicle.
    up.uploads.hold_sends();
    let upload = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;
    let states = up.uploads.states_read();

    let (status, body) = up.clear().await;
    assert_eq!(status, 409, "upload then clear: {body}");
    assert_eq!(refusal(&body).0, "mission_busy");
    assert_eq!(up.uploads.states_read(), states, "the vehicle was not read");
    assert_eq!(up.uploads.clears(), 0, "nothing was cleared");

    up.uploads.release_sends();
    let (status, body) = upload.await.unwrap();
    assert_eq!(status, 200, "the upload goes on: {body}");
    assert_eq!(up.uploads.received().len(), 1);

    // A clear holds the slot: an upload and a second clear are refused.
    up.uploads.hold_clears();
    let mut clear = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.clear().await }
    });
    clear_reached(&up, &mut clear).await;
    let states = up.uploads.states_read();

    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 409, "clear then upload: {body}");
    assert_eq!(refusal(&body).0, "mission_busy");

    let (status, body) = up.clear().await;
    assert_eq!(status, 409, "clear then clear: {body}");
    assert_eq!(refusal(&body).0, "mission_busy");

    assert_eq!(up.uploads.states_read(), states, "the vehicle was not read");
    assert_eq!(up.uploads.clears(), 1, "only the first clear was sent");
    assert_eq!(up.uploads.logical().len(), 1, "no second mission began");

    up.uploads.release_clears();
    let (status, body) = clear.await.unwrap();
    assert_eq!(status, 204, "the first clear goes on: {body}");
    assert_eq!(
        up.audits(CLEAR).await.len(),
        1,
        "the refused clear left no audit row"
    );
    assert_eq!(
        up.records().await.len(),
        1,
        "the refused upload left no row"
    );
}

/// D6.
#[tokio::test]
async fn clear_failure_keeps_record_uncleared() {
    let up = UploadRig::ardupilot().await;
    let record = uploaded(&up).await;
    let cases = [
        (
            MissionError::NoResponse {
                onboard: Onboard::Unknown,
            },
            504,
            "mission_no_response",
            "unknown",
        ),
        (
            MissionError::Rejected {
                result: MavMissionResult::MAV_MISSION_ERROR,
                onboard: Onboard::Untouched,
            },
            502,
            "mission_rejected",
            "untouched",
        ),
        (
            MissionError::LinkUnavailable {
                reason: LinkUnavailable::NoRoute,
                onboard: Onboard::Untouched,
            },
            503,
            "link_down",
            "untouched",
        ),
    ];
    for (round, (fault, want_status, want_code, onboard)) in cases.into_iter().enumerate() {
        up.uploads.fail_clears([fault]);

        let (status, body) = up.clear().await;

        assert_eq!(status, want_status, "{want_code}: {body}");
        assert_eq!(refusal(&body).0, want_code);
        if want_code != "link_down" {
            assert_eq!(body["params"]["onboard"], onboard, "{body}");
        }
        if want_code == "mission_rejected" {
            assert!(!body["params"]["result"].is_null(), "{body}");
        }
        assert_eq!(up.uploads.clears(), round + 1, "the clear was sent");
        let records = up.records().await;
        assert_eq!(records.len(), 1, "{records:?}");
        uncleared(&records[0]);
        assert_eq!(records[0]["outcome"]["state"], "uploaded");
        let audits = up.audits(CLEAR).await;
        assert_eq!(audits.len(), round + 1, "{audits:?}");
        assert_eq!(
            audits[round],
            json!({
                "sysid": 1,
                "upload_id": record["id"],
                "outcome": "failed",
                "code": want_code,
                "onboard": onboard,
            }),
            "{want_code}"
        );
    }
}

/// D7.
#[tokio::test]
async fn clear_record_failure_reported() {
    let up = UploadRig::ardupilot().await;
    uploaded(&up).await;
    up.execute(
        "CREATE TRIGGER trap BEFORE UPDATE ON mission_uploads \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;

    let (status, body) = up.clear().await;

    assert_eq!(status, 500, "{body}");
    assert_eq!(refusal(&body).0, "record_failed");
    assert_eq!(
        body["params"],
        json!({ "cleared": true }),
        "the vehicle was cleared and no upload id is claimed"
    );
    assert_eq!(up.uploads.clears(), 1, "the clear went out");
    let records = up.records().await;
    assert_eq!(records.len(), 1, "{records:?}");
    uncleared(&records[0]);
    assert!(
        up.audits(CLEAR).await.is_empty(),
        "the audit rolled back with the mark"
    );
}

/// D8.
#[tokio::test]
async fn clear_runs_to_end_after_client_leaves() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let record = uploaded(&up).await;
    up.uploads.hold_clears();
    let mut client = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.clear().await }
    });
    clear_reached(&up, &mut client).await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    up.uploads.release_clears();
    let audits = loop {
        let audits = up.audits(CLEAR).await;
        if !audits.is_empty() {
            break audits;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(
        audits,
        [json!({ "sysid": 1, "upload_id": record["id"], "outcome": "cleared" })]
    );
    assert_eq!(up.uploads.clears(), 1, "the clear went out once");
    let records = up.records().await;
    assert!(
        records[0]["cleared_at_ms"].is_i64(),
        "the mark was written with the audit: {records:?}"
    );
}
