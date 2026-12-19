//! G4-09 mission upload, rows B4 to B7, B10a, B13a, B16 and B20 to B26 of the design: the route
//! over a fake vehicle that hears the same board as the safety push, the order between the push
//! and the mission transaction, what is recorded before and after the send, and what is not sent.
//! The appendix C rows are in `apps/simi-gcs/tests/appendix_c.rs`; the airborne verdict rows in
//! `apps/simi-gcs/tests/mission_upload.rs`.

mod safety_support;
mod upload_support;

use std::sync::Arc;
use std::time::Duration;

use ops_api::{AglLimit, Airborne, LimitUnreadable, LinkUnavailable, MissionError, Onboard};
use ops_mission::safety::Holder;
use ops_mission::upload::{GateRefusal, mark_interrupted};
use safety_support::{S1, Vehicle, code, rtl, sysid, version, with_rtl_alt};
use serde_json::{Map, Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMissionResult;
use upload_support::{
    UploadRig, flat, ground, hill, hop, plan, refusal, request, same_items, takeoff, waypoint,
};

/// The row's outcome is `failed` with this code and what the vehicle holds.
fn failed_with(record: &Value, code: &str, onboard: &str) {
    let outcome = &record["outcome"];
    assert_eq!(outcome["state"], "failed", "{record}");
    assert_eq!(outcome["code"], code, "{record}");
    assert_eq!(outcome["onboard"], onboard, "{record}");
}

fn nothing_sent(up: &UploadRig) {
    assert!(
        up.uploads.logical().is_empty(),
        "no mission transaction began"
    );
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
}

/// B4.
#[tokio::test]
async fn upload_rechecks_airborne_before_send() {
    let up = UploadRig::ardupilot().await;
    let uploads = Arc::clone(&up.uploads);
    // The vehicle takes off while its safety values are written.
    up.rig
        .vehicle
        .after_send(move |_| uploads.set_airborne(Airborne::Yes));

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "vehicle_airborne");
    assert_eq!(body["params"]["state"], "airborne", "{body}");
    assert!(
        !up.param_sets().is_empty(),
        "the push ran before the takeoff"
    );
    nothing_sent(&up);
    let records = up.records().await;
    assert_eq!(records.len(), 1, "the sending row was written: {records:?}");
    failed_with(&records[0], "vehicle_airborne", "untouched");
}

/// B5.
#[tokio::test]
async fn upload_epoch_change_sends_nothing() {
    let up = UploadRig::ardupilot().await;
    let uploads = Arc::clone(&up.uploads);
    // The link to the vehicle drops and comes back while the safety values are written.
    up.rig.vehicle.after_send(move |_| uploads.change_epoch());

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "link_epoch_changed");
    nothing_sent(&up);
    let records = up.records().await;
    assert_eq!(records.len(), 1, "{records:?}");
    failed_with(&records[0], "link_epoch_changed", "untouched");
}

/// B6. With the clock stopped, a second upload that waited for the first would show elapsed time
/// or never return.
#[tokio::test(start_paused = true)]
async fn upload_busy_refused_at_once() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;
    up.uploads.hold_sends();
    let first = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;

    let asked = tokio::time::Instant::now();
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(
        asked.elapsed(),
        Duration::ZERO,
        "the second upload did not wait"
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "mission_busy");
    assert_eq!(up.uploads.logical().len(), 1, "only the first is sending");

    up.uploads.release_sends();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, 200, "the first goes on: {body}");
    assert_eq!(up.uploads.received().len(), 1);
    assert_eq!(up.records().await.len(), 1, "the refused one left no row");
}

/// B7.
#[tokio::test(start_paused = true)]
async fn safety_push_cannot_slip_before_mission() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;
    up.uploads.hold_sends();
    let upload = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;
    let judged = up.rig.held("RTL_ALT");

    let pushed = up.rig.push(&with_rtl_alt(90.0), rtl(10)).await;
    let error = pushed.err().expect("the upload holds the vehicle's turn");
    assert_eq!(code(&error), "safety_busy");
    assert_eq!(
        up.rig.held("RTL_ALT"),
        judged,
        "the vehicle keeps the value the upload judged"
    );

    up.uploads.release_sends();
    let (status, body) = upload.await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(up.uploads.received().len(), 1);
}

/// B10a. The turn is held elsewhere: an upload that took it would wait and answer `safety_busy`.
#[tokio::test]
async fn upload_codec_refusal_writes_nothing() {
    let mut vehicle = Vehicle::px4();
    vehicle.version = Some(version(1, 17, 0));
    let up = UploadRig::new(vehicle, ground(flat)).await;
    let _turn = up
        .rig
        .turns
        .take(sysid(S1), Holder::Preview, Duration::ZERO)
        .await
        .unwrap();

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "codec_unverified");
    assert!(!body["params"]["version"].is_null(), "{body}");
    assert!(up.param_sets().is_empty(), "no safety value written");
    nothing_sent(&up);
    assert!(up.records().await.is_empty());
}

/// B13a. North, east, then south to the hill's latitude, east of a hill at 127.50E: the outbound
/// path never nears the hill, the straight return from the last points crosses it.
#[tokio::test]
async fn upload_rtl_below_terrain_refused() {
    let up = UploadRig::new(Vehicle::ardupilot(), ground(hill(37.5, 127.5, 400.0, 0.02))).await;
    let around = plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.56, 127.44, 50.0, "relative"),
            waypoint("w1", 37.56, 127.60, 50.0, "relative"),
            waypoint("w2", 37.5, 127.60, 50.0, "relative"),
        ],
        "land",
        &json!({ "rtl_alt_m": 40.0 }),
    );
    let key = up.save(around).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "rtl_below_terrain");
    let params = &body["params"];
    for name in ["point", "target", "clearance_m", "return_alt_m"] {
        assert!(!params[name].is_null(), "{name} in {body}");
    }
    assert!(params["issues"].is_array(), "{body}");
    assert!(up.param_sets().is_empty(), "no push");
    nothing_sent(&up);
}

/// B16.
#[tokio::test]
async fn upload_limit_unreadable_refused() {
    let up = UploadRig::ardupilot().await;
    up.limit.set(Err(LimitUnreadable));

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(refusal(&body).0, "altitude_limit_unknown");
    assert!(up.param_sets().is_empty(), "no push");
    nothing_sent(&up);

    up.limit.set(Ok(AglLimit::new(500).unwrap()));
    let (status, body) = up.upload_hop().await;
    assert_eq!(status, 200, "a readable limit lets it through: {body}");
}

/// B20. The turn is held elsewhere, as in B10a.
#[tokio::test]
async fn upload_gate_refusal_sends_nothing() {
    let up = UploadRig::ardupilot().await;
    let mut params = Map::new();
    params.insert("camera".into(), json!("a6000"));
    up.gate.refuse(GateRefusal {
        code: "capture_unsupported",
        params,
    });
    let _turn = up
        .rig
        .turns
        .take(sysid(S1), Holder::Preview, Duration::ZERO)
        .await
        .unwrap();

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "capture_unsupported");
    assert_eq!(body["params"]["camera"], "a6000", "{body}");
    assert_eq!(
        *up.gate.seen.lock().unwrap(),
        [None],
        "the gate saw the mission"
    );
    assert!(up.param_sets().is_empty(), "no safety value written");
    nothing_sent(&up);
}

/// B21.
#[tokio::test]
async fn upload_record_has_wire_items() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    let received = up.uploads.received();
    assert_eq!(received.len(), 1);
    assert!(
        same_items(&record["wire"], &received[0]),
        "the record's wire is what the vehicle got, seq included: {}",
        record["wire"]
    );
    assert_eq!(
        received[0].len(),
        up.uploads.logical()[0].len() + 1,
        "ArduPilot's home item first"
    );
    assert!(same_items(&record["items"], &up.uploads.logical()[0]));

    assert_eq!(record["sysid"], 1);
    assert_eq!(record["library_key"], key.as_str());
    assert_eq!(record["revision"], 1);
    assert!(record["lane_id"].is_null());
    assert_eq!(record["actor"], "operator");
    assert_eq!(record["firmware"], "ardupilot");
    assert_eq!(record["firmware_version"], "4.6.3");
    assert_eq!(record["home"]["position"]["lat_deg"], 37.5);
    assert_eq!(record["home"]["position"]["lon_deg"], 127.44);
    assert_eq!(record["home"]["above_ground_m"], 0.0);
    assert_eq!(record["home"]["reported_amsl_m"], 100.0);
    assert!(record["finished_at_ms"].is_i64());
    assert!(
        record["safety"]["params"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{record}"
    );

    let kept = up.records().await;
    assert_eq!(
        kept,
        std::slice::from_ref(&record),
        "the list keeps what the upload returned"
    );
    let audits = up.audits("ops.mission.upload").await;
    assert_eq!(audits.len(), 2, "start and end: {audits:?}");
    for audit in &audits {
        assert_eq!(audit["sysid"], 1, "{audit}");
        assert_eq!(audit["upload_id"], record["id"], "{audit}");
    }
}

/// B22.
#[tokio::test]
async fn upload_record_written_before_send() {
    let up = UploadRig::ardupilot().await;
    up.execute(
        "CREATE TRIGGER trap BEFORE INSERT ON mission_uploads \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 503, "{body}");
    assert_eq!(refusal(&body).0, "storage_unavailable");
    nothing_sent(&up);
    assert!(up.records().await.is_empty());
    assert!(
        up.audits("ops.mission.airspace_override").await.is_empty(),
        "the acknowledgement is audited only with the row"
    );
}

/// B23.
#[tokio::test]
async fn upload_record_failure_reported() {
    let up = UploadRig::ardupilot().await;
    up.execute(
        "CREATE TRIGGER trap BEFORE UPDATE ON mission_uploads \
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 500, "{body}");
    assert_eq!(refusal(&body).0, "record_failed");
    let received = up.uploads.received();
    assert_eq!(received.len(), 1, "the mission went out");
    let records = up.records().await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["id"], body["params"]["upload_id"], "{body}");
    assert_eq!(records[0]["outcome"]["state"], "sending");
    assert!(same_items(&records[0]["wire"], &received[0]));
}

/// B24.
#[tokio::test]
async fn upload_transfer_failure_recorded() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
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
                result: MavMissionResult::MAV_MISSION_NO_SPACE,
                onboard: Onboard::Untouched,
            },
            502,
            "mission_rejected",
            "untouched",
        ),
        (
            MissionError::IncompleteAck {
                onboard: Onboard::Unknown,
            },
            502,
            "mission_incomplete_ack",
            "unknown",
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
    for (fault, want_status, want_code, onboard) in cases {
        up.uploads.fail_sends([fault]);
        let (status, body) = up.upload(&request(&key, 1)).await;
        assert_eq!(status, want_status, "{want_code}: {body}");
        assert_eq!(refusal(&body).0, want_code);
        assert_eq!(body["params"]["onboard"], onboard, "{body}");
        if want_code == "mission_rejected" {
            assert!(!body["params"]["result"].is_null(), "{body}");
        }
        let records = up.records().await;
        failed_with(&records[0], want_code, onboard);
    }
    assert!(up.uploads.received().is_empty());
    assert_eq!(up.records().await.len(), 4);
}

/// B25. The first run dies with its runtime while the vehicle receives the mission; the next
/// start marks what it left behind.
#[test]
fn interrupted_upload_marked_on_start() {
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let up = first.block_on(async {
        let up = Arc::new(UploadRig::ardupilot().await);
        let key = up.save(hop()).await;
        let (status, body) = up.upload(&request(&key, 1)).await;
        assert_eq!(status, 200, "{body}");
        up.uploads.hold_sends();
        tokio::spawn({
            let up = Arc::clone(&up);
            let body = request(&key, 1);
            async move { up.upload(&body).await }
        });
        up.uploads.reached(2).await;
        up
    });
    drop(first);

    let next = runtime();
    next.block_on(async {
        mark_interrupted(&up.rig.store)
            .await
            .expect("the start cleans up");
        let records = up.records().await;
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0]["outcome"]["state"], "interrupted", "{records:?}");
        assert_eq!(records[1]["outcome"]["state"], "uploaded", "{records:?}");
    });
}

/// B26.
#[tokio::test]
async fn upload_runs_to_end_after_client_leaves() {
    let up = Arc::new(UploadRig::ardupilot().await);
    let key = up.save(hop()).await;
    up.uploads.hold_sends();
    let client = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    up.uploads.release_sends();
    loop {
        let records = up.records().await;
        if records
            .first()
            .is_some_and(|record| record["outcome"]["state"] == "uploaded")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(up.uploads.received().len(), 1, "the mission went out");
}
