//! Calibration sessions over HTTP (G5-17, spec FLT-31): the frozen rows of the design's behaviour
//! table. The vehicle is the fake link of `calibration_support`; each test scripts its answers and
//! writes its frames. Time passes only on tokio's paused clock.

mod calibration_support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use calibration_support::*;
use ops_api::{EarlierCopies, QueuedBy, TargetComponent, VehicleResult};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MagCalStatus, MavResult};
use simi_mavlink::{Firmware, ParamValue};
use tokio::sync::Notify;

type Arrange = fn(&Gcs);

const KINDS: [&str; 5] = ["gyro", "level", "accel", "compass", "rc"];
const SYNC_KINDS: [&str; 3] = ["gyro", "level", "accel"];

/// Channel 1 and 3 swing 1000 to 2000, channel 4 too; channel 2 moves 100 µs, channel 5 reads
/// 2500 once. The last sample is the neutral one.
const SWEEP: [&[u16]; 3] = [
    &[1000, 1450, 1000, 1000, 1000],
    &[2000, 1550, 2000, 2000, 2500],
    &[1500, 1500, 1050, 1500, 1500],
];

/// ArduCopter answers the RC calibration start UNSUPPORTED by design and everything else
/// ACCEPTED.
fn ardupilot(sent: &Sent) -> Reply {
    if sent.is_rc_start() {
        Reply::refused(VehicleResult::Unsupported)
    } else {
        Reply::accepted()
    }
}

/// PX4 accepts every command these tests send unless a test says otherwise.
fn answer_as_the_firmware(gcs: &Gcs) {
    if gcs.firmware == Firmware::ArduPilot {
        gcs.answer(ardupilot);
    }
}

fn stops_after_rc_start(gcs: &Gcs) -> usize {
    let sent = gcs.sent();
    let start = sent
        .iter()
        .position(Sent::is_rc_start)
        .expect("an RC start was sent");
    sent[start + 1..]
        .iter()
        .filter(|sent| sent.is_calibration_stop())
        .count()
}

async fn running(gcs: &Gcs, kind: &str) -> Value {
    let (status, started) = gcs.start(kind).await;
    assert_eq!(status, StatusCode::CREATED, "{kind}: {started}");
    assert_eq!(started["state"], "running", "{kind}: {started}");
    started
}

/// Starts an RC session, sends `samples`, and waits until the session shows channel 1 as they
/// leave it.
async fn rc_session(gcs: &Gcs, samples: &[&[u16]]) -> Value {
    let started = running(gcs, "rc").await;
    for sample in samples {
        gcs.feed.rc(sample);
    }
    let ch1: Vec<u16> = samples.iter().map(|sample| sample[0]).collect();
    let (min, max, current) = (
        *ch1.iter().min().unwrap(),
        *ch1.iter().max().unwrap(),
        *ch1.last().unwrap(),
    );
    let id = started["id"].clone();
    gcs.view_until(move |view| {
        view["id"] == id
            && view["rc_channels"].as_array().is_some_and(|channels| {
                channels.iter().any(|channel| {
                    channel["channel"] == 1
                        && channel["min"].as_f64() == Some(f64::from(min))
                        && channel["max"].as_f64() == Some(f64::from(max))
                        && channel["current"].as_f64() == Some(f64::from(current))
                })
            })
    })
    .await
}

fn rows_by_name(applied: &Value) -> BTreeMap<String, Value> {
    applied["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("rows in {applied}"))
        .iter()
        .map(|row| (row["name"].as_str().unwrap().to_owned(), row.clone()))
        .collect()
}

fn skipped_channels(applied: &Value) -> BTreeSet<u64> {
    applied["skipped"]
        .as_array()
        .unwrap_or_else(|| panic!("skipped in {applied}"))
        .iter()
        .map(|skipped| skipped["channel"].as_u64().unwrap())
        .collect()
}

/// Shows the vehicle as `shape` from inside a fake link call.
fn put_later(gcs: &Gcs, shape: Shape) -> Box<dyn FnOnce() + Send> {
    let fleet = gcs.putter();
    Box::new(move || fleet(shape))
}

#[tokio::test]
async fn b_site_calibration_start() {
    let gcs = Gcs::ardupilot().await;
    let ready = gcs.ready();

    let (status, body) = gcs
        .call(
            "POST",
            &format!("/vehicles/{STRANGER}/calibrations"),
            json!({ "kind": "gyro" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code(&body), "unknown_vehicle", "checked before the guard");

    for (blocked, reason) in ready.blocked() {
        gcs.put(blocked);
        for kind in KINDS {
            let (status, body) = gcs.start(kind).await;
            assert_eq!(status, StatusCode::CONFLICT, "{kind}, {reason}: {body}");
            assert_eq!(code(&body), "vehicle_armed", "{kind}, {reason}: {body}");
            assert_eq!(body["params"]["reason"], reason, "{kind}: {body}");
        }
    }
    assert!(gcs.sent().is_empty(), "nothing reached the vehicle");
    assert!(gcs.view().is_none(), "no session");
    assert!(gcs.audits("fleet.calibration").await.is_empty(), "no audit");

    gcs.put(ready);
    let (status, body) = gcs
        .caller
        .call(
            OPERATOR,
            "POST",
            &format!("/vehicles/{S1}/calibrations"),
            json!({ "kind": "gyro" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.sent().is_empty());

    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(gcs.sent().len(), 1);
}

#[tokio::test]
async fn a_session_ends_and_sends_nothing_once_the_guard_blocks() {
    let gcs = Gcs::px4().await;
    let ready = gcs.ready();
    let mut sessions = 0;
    for (blocked, reason) in [
        (ready.armed(), "armed"),
        (ready.armed_unknown(), "armed_unknown"),
        (ready.stale(), "stale"),
        (ready.link_lost(), "link_lost"),
    ] {
        gcs.put(ready);
        let started = running(&gcs, "gyro").await;
        sessions += 1;
        let sent = gcs.sent().len();
        gcs.put(blocked);
        let ended = gcs.until_ended(&started["id"]).await;
        assert_eq!(ended["state"], "interrupted", "{reason}: {ended}");
        assert_eq!(ended["interrupted_reason"], reason, "{ended}");
        assert_eq!(ended["note"], "may_still_calibrate", "{ended}");
        assert_eq!(gcs.sent().len(), sent, "{reason}: no cancel once blocked");
        let audits = gcs.until_audits("fleet.calibration", sessions).await;
        assert_eq!(audits.len(), sessions, "{audits:?}");
    }

    gcs.put(ready);
    let started = running(&gcs, "gyro").await;
    sessions += 1;
    let sent = gcs.sent().len();
    gcs.put(ready.armed());
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "a cancel in the race: {body}");
    assert_eq!(body["state"], "interrupted", "{body}");
    assert_eq!(body["interrupted_reason"], "armed", "{body}");
    assert_eq!(body["note"], "may_still_calibrate", "{body}");
    assert_eq!(gcs.sent().len(), sent, "the cancel sent nothing");
    let audits = gcs.until_audits("fleet.calibration", sessions).await;
    assert_eq!(audits.len(), sessions, "{audits:?}");
}

#[tokio::test]
async fn b_site_calibration_rc_apply() {
    for (block, reason) in Shape::blocks() {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(ardupilot);
        let session = rc_session(&gcs, &SWEEP).await;
        gcs.put(block(gcs.ready()));
        let (status, body) = gcs.apply(&session["id"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {body}");
        assert_eq!(code(&body), "vehicle_armed", "{reason}: {body}");
        assert_eq!(body["params"]["reason"], reason, "{body}");
        assert!(gcs.param_writes().is_empty(), "{reason}: nothing written");
    }

    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    let (status, body) = gcs
        .caller
        .call(
            OPERATOR,
            "POST",
            &format!("/vehicles/{S1}/rc-calibration/apply"),
            json!({ "session_id": session["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.param_writes().is_empty());

    *gcs.link.on_write.lock().unwrap() = Some(put_later(&gcs, gcs.ready().armed()));
    let (status, applied) = gcs.apply(&session["id"]).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["outcome"], "stopped", "{applied}");
    let rows = applied["rows"].as_array().unwrap();
    assert!(rows.len() > 1, "{applied}");
    assert_eq!(rows[0]["outcome"], "written", "{applied}");
    for row in &rows[1..] {
        assert_eq!(row["outcome"], "not_attempted", "after the arm: {applied}");
    }
    assert_eq!(gcs.param_writes().len(), 1, "{:?}", gcs.param_writes());
}

#[tokio::test]
async fn a_second_start_never_sends_a_second_command() {
    let gcs = Gcs::ardupilot().await;
    let (reply, answer) = Reply::later();
    let mut reply = Some(reply);
    gcs.answer(move |_| reply.take().unwrap_or_else(Reply::accepted));
    let mut first = gcs.spawn_start("gyro");
    before(&mut first, gcs.until_sent(1)).await;
    let mut running_id = Value::Null;
    for kind in KINDS {
        let (status, body) = gcs.start(kind).await;
        assert_eq!(status, StatusCode::CONFLICT, "{kind}: {body}");
        assert_eq!(code(&body), "calibration_running", "{kind}: {body}");
        assert_eq!(body["params"]["kind"], "gyro", "{body}");
        assert!(body["params"]["id"].is_u64(), "{body}");
        running_id = body["params"]["id"].clone();
    }
    assert_eq!(gcs.sent().len(), 1, "one command");
    answer.send(Ok(())).unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["id"], running_id);

    let gcs = Gcs::px4().await;
    let started = running(&gcs, "gyro").await;
    let (status, body) = gcs.start("level").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "calibration_running", "{body}");
    assert_eq!(body["params"]["id"], started["id"], "{body}");
    assert_eq!(gcs.sent().len(), 1, "one command");
}

#[tokio::test]
async fn a_session_and_a_param_write_never_overlap() {
    let gcs = Gcs::ardupilot().await;
    let hold = Arc::new(Notify::new());
    *gcs.link.hold_write.lock().unwrap() = Some(Arc::clone(&hold));
    let list = gcs.list().await;
    let mut write = gcs.spawn_write("WPNAV_SPEED", 500.0, &list["revision"]);
    before(&mut write, gcs.until_param_writes(1)).await;
    for kind in KINDS {
        let (status, body) = gcs.start(kind).await;
        assert_eq!(status, StatusCode::CONFLICT, "{kind}: {body}");
        assert_eq!(code(&body), "vehicle_setup_busy", "{kind}: {body}");
    }
    assert!(
        gcs.sent().is_empty(),
        "nothing sent while a write holds the turn"
    );
    *gcs.link.hold_write.lock().unwrap() = None;
    hold.notify_one();
    let (status, body) = write.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    *gcs.link.hold_write.lock().unwrap() = Some(Arc::clone(&hold));
    let caller = gcs.caller.clone();
    let mut esc = tokio::spawn(async move {
        caller
            .call(
                ADMIN,
                "POST",
                &format!("/vehicles/{S1}/esc-calibration"),
                json!({ "props_removed": true }),
            )
            .await
    });
    before(&mut esc, gcs.until_param_writes(2)).await;
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        code(&body),
        "vehicle_setup_busy",
        "an ESC calibration: {body}"
    );
    assert!(gcs.sent().is_empty());
    *gcs.link.hold_write.lock().unwrap() = None;
    hold.notify_one();
    let (status, body) = esc.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    let writes = gcs.param_writes().len();
    running(&gcs, "compass").await;
    let (status, body) = gcs.write("WPNAV_SPEED", 600.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "param_write_busy", "{body}");
    let (status, body) = gcs
        .call(
            "POST",
            &format!("/vehicles/{S1}/esc-calibration"),
            json!({ "props_removed": true }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "param_write_busy", "{body}");
    assert_eq!(
        gcs.param_writes().len(),
        writes,
        "nothing written during a session"
    );
}

#[tokio::test]
async fn a_new_epoch_ends_the_session_unknown() {
    let gcs = Gcs::px4().await;
    let started = running(&gcs, "gyro").await;
    gcs.put(gcs.ready().reconnected());
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "link_lost", "{ended}");
    assert_eq!(ended["note"], "may_still_calibrate", "{ended}");
    gcs.feed.statustext("[cal] calibration done: gyro");
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(gcs.view().unwrap()["state"], "link_lost", "never success");
    assert_eq!(gcs.sent().len(), 1, "nothing sent to the new epoch");
    let audits = gcs.until_audits("fleet.calibration", 1).await;
    assert_eq!(audits[0]["outcome"], "link_lost", "{audits:?}");

    let gcs = Gcs::ardupilot().await;
    let started = running(&gcs, "compass").await;
    gcs.feed.mag_progress(0, 1, 40);
    gcs.put(gcs.ready().reconnected());
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "link_lost", "{ended}");
    assert_eq!(ended["note"], "may_still_calibrate", "{ended}");
    gcs.feed
        .mag_report(0, 1, MagCalStatus::MAG_CAL_SUCCESS, 8.0);
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(gcs.view().unwrap()["state"], "link_lost", "never success");
    let ids: Vec<u32> = gcs.sent().iter().map(Sent::id).collect();
    assert_eq!(ids, [START_MAG_CAL], "no compass cancel to the new epoch");
}

#[tokio::test]
async fn a_missing_answer_never_decides() {
    let px4_no_ack = Gcs::px4().await;
    let px4_ambiguous = Gcs::px4().await;
    let compass_no_ack = Gcs::ardupilot().await;
    let compass_ambiguous = Gcs::ardupilot().await;
    let compass_cancel = Gcs::ardupilot().await;
    let gyro_no_ack = Gcs::ardupilot().await;
    tokio::time::pause();

    px4_no_ack.answer(|sent| {
        if sent.is_start() {
            Reply::no_ack()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&px4_no_ack, "gyro").await;
    tokio::time::sleep(PAST_GYRO_DEADLINE).await;
    let ended = px4_no_ack.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "unanswered", "PX4 start NoAck: {ended}");

    px4_ambiguous.answer(|sent| {
        if sent.is_start() {
            Reply::ambiguous()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&px4_ambiguous, "accel").await;
    px4_ambiguous
        .feed
        .statustext("[cal] calibration done: accel");
    let ended = px4_ambiguous.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "succeeded", "judged by the text: {ended}");

    compass_no_ack.answer(|sent| {
        if sent.is_start() {
            Reply::no_ack()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&compass_no_ack, "compass").await;
    tokio::time::sleep(PAST_COMPASS_DEADLINE).await;
    let ended = compass_no_ack.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "unanswered", "compass start NoAck: {ended}");

    compass_ambiguous.answer(|sent| {
        if sent.is_start() {
            Reply::ambiguous()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&compass_ambiguous, "compass").await;
    compass_ambiguous.feed.mag_progress(0, 1, 50);
    compass_ambiguous
        .feed
        .mag_report(0, 1, MagCalStatus::MAG_CAL_SUCCESS, 9.0);
    let ended = compass_ambiguous.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "succeeded", "judged by MAG_CAL: {ended}");

    let started = running(&compass_cancel, "compass").await;
    compass_cancel.answer(|sent| {
        if sent.id() == CANCEL_MAG_CAL {
            Reply::no_ack()
        } else {
            Reply::accepted()
        }
    });
    let (status, body) = compass_cancel.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "unanswered", "compass cancel NoAck: {body}");

    gyro_no_ack.answer(|sent| {
        if sent.is_start() {
            Reply::no_ack()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&gyro_no_ack, "gyro").await;
    tokio::time::sleep(PAST_GYRO_DEADLINE).await;
    let ended = gyro_no_ack.until_ended(&started["id"]).await;
    assert_eq!(
        ended["state"], "unanswered",
        "ArduCopter sync NoAck: {ended}"
    );
}

#[tokio::test]
async fn the_vehicle_s_failure_is_reported_as_it_said_it() {
    let gcs = Gcs::ardupilot().await;
    gcs.answer(|sent| {
        if sent.is_start() {
            Reply::refused(VehicleResult::Failed)
        } else {
            Reply::accepted()
        }
    });
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["state"], "failed",
        "the synchronous ACK is the verdict: {body}"
    );

    let gcs = Gcs::ardupilot().await;
    let started = running(&gcs, "compass").await;
    gcs.feed.mag_progress(0, 0b11, 30);
    gcs.feed.mag_progress(1, 0b11, 30);
    gcs.feed
        .mag_report(0, 0b11, MagCalStatus::MAG_CAL_SUCCESS, 12.5);
    gcs.feed
        .mag_report(1, 0b11, MagCalStatus::MAG_CAL_FAILED_RADIUS, 99.0);
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "failed", "{ended}");
    let compasses: BTreeMap<u64, &Value> = ended["compasses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|compass| (compass["id"].as_u64().unwrap(), compass))
        .collect();
    assert_eq!(compasses.len(), 2, "{ended}");
    assert!(!compasses[&0]["status"].is_null(), "{ended}");
    assert!(!compasses[&1]["status"].is_null(), "{ended}");
    assert_ne!(compasses[&0]["status"], compasses[&1]["status"], "{ended}");
    assert!(compasses[&1]["fitness"].is_number(), "{ended}");

    let gcs = Gcs::ardupilot().await;
    let started = running(&gcs, "compass").await;
    gcs.feed.mag_progress(0, 1, 30);
    gcs.feed
        .mag_report(0, 1, MagCalStatus::MAG_CAL_FAILED, 50.0);
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "failed", "status 5: {ended}");

    let gcs = Gcs::px4().await;
    let started = running(&gcs, "gyro").await;
    gcs.feed.statustext("[cal] progress <40>");
    gcs.feed
        .statustext("[cal] calibration failed: offset too high");
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "failed", "{ended}");
    let said = ended["vehicle_said"].as_str().unwrap_or_default();
    assert!(said.contains("offset too high"), "verbatim: {ended}");
}

#[tokio::test]
async fn a_compass_session_waits_for_every_compass() {
    let gcs = Gcs::ardupilot().await;
    let started = running(&gcs, "compass").await;
    gcs.feed.mag_progress(0, 0b11, 60);
    gcs.feed.mag_progress(1, 0b11, 20);
    gcs.feed
        .mag_report(0, 0b11, MagCalStatus::MAG_CAL_SUCCESS, 7.0);
    let id = started["id"].clone();
    let one_done = gcs
        .view_until(move |view| {
            view["id"] == id
                && view["compasses"].as_array().is_some_and(|compasses| {
                    compasses
                        .iter()
                        .any(|compass| compass["id"] == 0 && !compass["status"].is_null())
                })
        })
        .await;
    assert_eq!(
        one_done["state"], "running",
        "compass 1 still runs: {one_done}"
    );

    gcs.feed
        .mag_report(1, 0b11, MagCalStatus::MAG_CAL_SUCCESS, 9.0);
    let ended = gcs.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(ended["reboot"], "required", "{ended}");
}

#[tokio::test]
async fn a_late_ack_decides_and_an_earlier_one_never_does() {
    for (start_answer, late, expected) in [
        (
            Reply::no_ack as Answer,
            MavResult::MAV_RESULT_ACCEPTED,
            "succeeded",
        ),
        (Reply::ambiguous, MavResult::MAV_RESULT_FAILED, "failed"),
    ] {
        let gcs = Gcs::ardupilot().await;
        let opposite = if late == MavResult::MAV_RESULT_ACCEPTED {
            MavResult::MAV_RESULT_FAILED
        } else {
            MavResult::MAV_RESULT_ACCEPTED
        };
        gcs.feed.ack(PREFLIGHT_CALIBRATION, opposite);
        gcs.feed.statustext("Calibrating gyros");
        gcs.answer(move |sent| {
            if sent.is_start() {
                start_answer()
            } else {
                Reply::accepted()
            }
        });
        let started = running(&gcs, "gyro").await;

        gcs.feed
            .by_component(2, ack_message(PREFLIGHT_CALIBRATION, opposite, (255, 0)));
        gcs.feed.ack_to(PREFLIGHT_CALIBRATION, opposite, (254, 0));
        gcs.feed.ack(400, opposite);
        gcs.feed.ack(PREFLIGHT_CALIBRATION, late);
        let ended = gcs.until_ended(&started["id"]).await;
        assert_eq!(ended["state"], expected, "{ended}");
    }
}

#[tokio::test]
async fn px4_cancel_is_judged_by_what_the_vehicle_says() {
    fn px4_cancel(feed: Feed) -> impl FnMut(&Sent) -> Reply + Send + 'static {
        move |sent| {
            if sent.is_calibration_stop() {
                feed.ack(PREFLIGHT_CALIBRATION, MavResult::MAV_RESULT_ACCEPTED);
                Reply::refused(VehicleResult::TemporarilyRejected)
            } else {
                Reply::accepted()
            }
        }
    }

    let said = Gcs::px4().await;
    let silent = Gcs::px4().await;
    let compass = Gcs::ardupilot().await;

    said.answer(px4_cancel(said.feed.clone()));
    let started = running(&said, "gyro").await;
    let (status, body) = said.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(body["state"], "succeeded", "{body}");
    said.feed.statustext("[cal] calibration cancelled");
    let ended = said.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "cancelled", "{ended}");

    let started = running(&compass, "compass").await;
    let (status, body) = compass.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ended = compass.until_ended(&started["id"]).await;
    assert_eq!(
        ended["state"], "cancelled",
        "ArduCopter compass cancel ACCEPTED: {ended}"
    );
    assert!(
        compass
            .sent()
            .iter()
            .any(|sent| sent.id() == CANCEL_MAG_CAL)
    );

    silent.answer(px4_cancel(silent.feed.clone()));
    let started = running(&silent, "gyro").await;
    let (status, body) = silent.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tokio::time::pause();
    tokio::time::sleep(PAST_GYRO_DEADLINE).await;
    let ended = silent.until_ended(&started["id"]).await;
    assert_eq!(
        ended["state"], "unanswered",
        "no text by the deadline: {ended}"
    );
}

#[tokio::test]
async fn a_rejected_start_is_recorded_and_refused() {
    let refusals = [
        (VehicleResult::Failed, "failed"),
        (VehicleResult::Denied, "denied"),
        (VehicleResult::TemporarilyRejected, "temporarily_rejected"),
        (VehicleResult::Unsupported, "unsupported"),
    ];
    let px4 = Gcs::px4().await;
    let ardupilot = Gcs::ardupilot().await;
    for (gcs, kinds) in [(&px4, &KINDS[..]), (&ardupilot, &["compass"][..])] {
        let mut audited = 0;
        for kind in kinds {
            for (result, name) in refusals {
                gcs.answer(move |sent| {
                    if sent.is_start() {
                        Reply::refused(result)
                    } else {
                        Reply::accepted()
                    }
                });
                let (status, body) = gcs.start(kind).await;
                assert_eq!(status, StatusCode::CONFLICT, "{kind} {name}: {body}");
                assert_eq!(code(&body), "calibration_rejected", "{kind} {name}: {body}");
                assert_eq!(body["params"]["result"], name, "{body}");
                let id = body["params"]["id"].clone();
                assert!(id.is_u64(), "{body}");
                let view = gcs.until_ended(&id).await;
                assert_eq!(view["state"], "rejected", "{view}");
                audited += 1;
                let audits = gcs.until_audits("fleet.calibration", audited).await;
                let audit = &audits[audited - 1];
                assert_eq!(audit["sysid"], S1, "{audit}");
                assert_eq!(audit["outcome"], "rejected", "{audit}");
            }
        }
    }

    let gcs = Gcs::ardupilot().await;
    let mut audited = 0;
    for kind in SYNC_KINDS {
        let cases: [(Answer, StatusCode, &str); 5] = [
            (Reply::accepted, StatusCode::CREATED, "succeeded"),
            (
                || Reply::refused(VehicleResult::Failed),
                StatusCode::CREATED,
                "failed",
            ),
            (
                || Reply::refused(VehicleResult::Denied),
                StatusCode::CONFLICT,
                "rejected",
            ),
            (
                || Reply::refused(VehicleResult::TemporarilyRejected),
                StatusCode::CONFLICT,
                "rejected",
            ),
            (
                || Reply::refused(VehicleResult::Unsupported),
                StatusCode::CONFLICT,
                "rejected",
            ),
        ];
        for (reply, status, state) in cases {
            gcs.answer(move |sent| {
                if sent.is_start() {
                    reply()
                } else {
                    Reply::accepted()
                }
            });
            let (got, body) = gcs.start(kind).await;
            assert_eq!(got, status, "{kind} {state}: {body}");
            if status == StatusCode::CREATED {
                assert_eq!(body["state"], state, "{kind}: {body}");
            } else {
                assert_eq!(code(&body), "calibration_rejected", "{kind}: {body}");
                let view = gcs.until_ended(&body["params"]["id"]).await;
                assert_eq!(view["state"], "rejected", "{view}");
            }
            audited += 1;
            let audits = gcs.until_audits("fleet.calibration", audited).await;
            assert_eq!(audits[audited - 1]["outcome"], state, "{kind}: {audits:?}");
        }
    }
}

#[tokio::test]
async fn ardupilot_rc_start_runs_although_the_ack_is_unsupported() {
    let running_answers: [Answer; 4] = [
        || Reply::refused(VehicleResult::Unsupported),
        Reply::accepted,
        Reply::no_ack,
        Reply::ambiguous,
    ];
    for answer in running_answers {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(move |sent| {
            if sent.is_rc_start() {
                answer()
            } else {
                Reply::accepted()
            }
        });
        let (status, body) = gcs.start("rc").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["state"], "running", "{body}");
        assert!(body["rc_input_restored"].is_null(), "{body}");
    }

    for result in [VehicleResult::Failed, VehicleResult::Denied] {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(move |sent| {
            if sent.is_rc_start() {
                Reply::refused(result)
            } else {
                Reply::accepted()
            }
        });
        let (status, body) = gcs.start("rc").await;
        assert_eq!(status, StatusCode::CONFLICT, "{result:?}: {body}");
        assert_eq!(code(&body), "calibration_rejected", "{body}");
    }
}

#[tokio::test]
async fn cancel_of_an_ardupilot_step_claims_nothing() {
    for kind in SYNC_KINDS {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(|sent| {
            if sent.is_start() {
                Reply::no_ack()
            } else {
                Reply::accepted()
            }
        });
        let started = running(&gcs, kind).await;
        let (status, body) = gcs.cancel(&started["id"]).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
        assert_eq!(body["state"], "cancelled", "{kind}: {body}");
        assert_eq!(body["note"], "result_may_be_applied", "{kind}: {body}");
        assert_eq!(gcs.sent().len(), 1, "{kind}: the cancel sent nothing");
        let audits = gcs.until_audits("fleet.calibration", 1).await;
        assert_eq!(audits[0]["outcome"], "cancelled", "{audits:?}");
    }
}

#[tokio::test]
async fn a_late_ack_from_an_ended_session_never_decides_the_next() {
    let gcs = Gcs::ardupilot().await;
    gcs.answer(|sent| {
        if sent.is_start() {
            Reply::no_ack()
        } else {
            Reply::accepted()
        }
    });
    let started = running(&gcs, "gyro").await;
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for kind in ["level", "accel", "rc", "gyro"] {
        let (status, body) = gcs.start(kind).await;
        assert_eq!(status, StatusCode::CONFLICT, "{kind}: {body}");
        assert_eq!(code(&body), "calibration_settling", "{kind}: {body}");
        let until = body["params"]["until"].as_i64().unwrap_or_default();
        let started_at = started["started_at"].as_i64().unwrap();
        assert!(until > started_at, "{body} after {started}");
    }
    assert_eq!(gcs.sent().len(), 1, "nothing sent while settling");
    gcs.feed
        .ack(PREFLIGHT_CALIBRATION, MavResult::MAV_RESULT_FAILED);

    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(31)).await;
    let next = running(&gcs, "level").await;
    assert_eq!(gcs.sent().len(), 2, "the window closed 30 s after the send");
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let view = gcs.view().unwrap();
    assert_eq!(view["id"], next["id"]);
    assert_eq!(
        view["state"], "running",
        "the late ACK is no verdict: {view}"
    );
}

#[tokio::test]
async fn an_ended_session_stops_the_vehicle_s_calibration_when_allowed() {
    let compass = Gcs::ardupilot().await;
    let px4 = Gcs::px4().await;
    let compass_blocked = Gcs::ardupilot().await;
    let px4_blocked = Gcs::px4().await;
    tokio::time::pause();

    let started = running(&compass, "compass").await;
    tokio::time::sleep(PAST_COMPASS_DEADLINE).await;
    let ended = compass.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "unanswered", "{ended}");
    let ids: Vec<u32> = compass.sent().iter().map(Sent::id).collect();
    assert_eq!(
        ids,
        [START_MAG_CAL, CANCEL_MAG_CAL],
        "guarded compass cancel"
    );

    let started = running(&px4, "gyro").await;
    tokio::time::sleep(PAST_GYRO_DEADLINE).await;
    let ended = px4.until_ended(&started["id"]).await;
    assert_eq!(ended["state"], "unanswered", "{ended}");
    let sent = px4.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent[1].is_calibration_stop(),
        "guarded PX4 cancel: {sent:?}"
    );

    for gcs in [&compass_blocked, &px4_blocked] {
        let kind = if gcs.firmware == Firmware::ArduPilot {
            "compass"
        } else {
            "gyro"
        };
        let started = running(gcs, kind).await;
        gcs.clock.advance(Duration::from_secs(10));
        tokio::time::sleep(PAST_COMPASS_DEADLINE).await;
        let ended = gcs.until_ended(&started["id"]).await;
        assert!(
            ended["state"] == "unanswered" || ended["state"] == "interrupted",
            "{ended}"
        );
        assert_eq!(ended["note"], "may_still_calibrate", "{ended}");
        assert_eq!(gcs.sent().len(), 1, "blocked: nothing sent");
    }
}

#[tokio::test]
async fn a_calibration_stops_earlier_arm_copies() {
    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let started = running(&gcs, "compass").await;
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gcs.until_ended(&started["id"]).await;
    let started = running(&gcs, "rc").await;
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gcs.until_ended(&started["id"]).await;
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<u32> = gcs.sent().iter().map(Sent::id).collect();
    for id in [
        PREFLIGHT_CALIBRATION,
        START_MAG_CAL,
        CANCEL_MAG_CAL,
        REBOOT_SHUTDOWN,
    ] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
    }
    assert!(
        gcs.sent().iter().any(Sent::is_calibration_stop),
        "RC restore"
    );

    let px4 = Gcs::px4().await;
    let feed = px4.feed.clone();
    px4.answer(move |sent| {
        if sent.is_calibration_stop() {
            feed.statustext("[cal] calibration cancelled");
        }
        Reply::accepted()
    });
    let started = running(&px4, "gyro").await;
    let (status, body) = px4.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    px4.until_ended(&started["id"]).await;
    let (status, body) = px4.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(px4.sent().len(), 3, "{:?}", px4.sent());

    for sent in gcs.sent().iter().chain(px4.sent().iter()) {
        assert_eq!(sent.by, QueuedBy::Operator, "{sent:?}");
        assert_eq!(sent.earlier, EarlierCopies::Stop, "{sent:?}");
        assert_eq!(sent.component, TargetComponent::Autopilot, "{sent:?}");
    }
}

#[tokio::test]
async fn rc_apply_writes_only_measured_channels() {
    let gcs = Gcs::new(
        Firmware::ArduPilot,
        without(copter(), &["RC4_MIN", "RC4_MAX", "RC4_TRIM"]),
    )
    .await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    let (status, applied) = gcs.apply(&session["id"]).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["outcome"], "applied", "{applied}");
    let wanted: BTreeMap<&str, f64> = [
        ("RC1_MIN", 1000.0),
        ("RC1_MAX", 2000.0),
        ("RC1_TRIM", 1500.0),
        ("RC3_MIN", 1000.0),
        ("RC3_MAX", 2000.0),
        ("RC3_TRIM", 1050.0),
    ]
    .into();
    let rows = rows_by_name(&applied);
    assert_eq!(
        rows.keys().map(String::as_str).collect::<Vec<_>>(),
        wanted.keys().copied().collect::<Vec<_>>(),
        "{applied}"
    );
    for (name, value) in &wanted {
        let row = &rows[*name];
        assert_eq!(row["outcome"], "written", "{row}");
        assert_eq!(row["value"], *value, "{row}");
        assert_eq!(row["previous"].as_f64(), Some(name_previous(name)), "{row}");
        assert_eq!(gcs.held(name), ParamValue::Int(*value as i64), "{name}");
    }
    let skipped = skipped_channels(&applied);
    for channel in [2, 4, 5] {
        assert!(skipped.contains(&channel), "channel {channel}: {applied}");
    }
    let written: BTreeSet<String> = gcs
        .param_writes()
        .iter()
        .map(|write| write.split('=').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        written,
        wanted.keys().map(|name| (*name).to_owned()).collect(),
        "only measured channels are written"
    );

    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &[&[1450, 1450], &[1550, 1550], &[1500, 1500]]).await;
    let (status, body) = gcs.apply(&session["id"]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "rc_not_measured", "{body}");
    assert!(gcs.param_writes().is_empty());

    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    gcs.clock.advance(Duration::from_secs(2));
    gcs.put(gcs.ready());
    let (status, body) = gcs.apply(&session["id"]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "rc_sample_stale", "{body}");
    assert!(gcs.param_writes().is_empty());
}

/// The value `copter()` and `px4()` give every RC range parameter.
fn name_previous(name: &str) -> f64 {
    if name.ends_with("_MIN") {
        1101.0
    } else if name.ends_with("_MAX") {
        1901.0
    } else {
        1501.0
    }
}

#[tokio::test]
async fn rc_apply_never_hides_rc_loss() {
    let overlap = |firmware, params, channel: u64, threshold: f64| async move {
        let gcs = Gcs::new(firmware, params).await;
        answer_as_the_firmware(&gcs);
        let session = rc_session(&gcs, &SWEEP).await;
        let (status, body) = gcs.apply(&session["id"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "rc_failsafe_overlap", "{body}");
        assert_eq!(body["params"]["channel"], channel, "{body}");
        assert_eq!(body["params"]["min"], 1000.0, "{body}");
        assert_eq!(body["params"]["max"], 2000.0, "{body}");
        assert_eq!(body["params"]["threshold"], threshold, "{body}");
        assert!(gcs.param_writes().is_empty(), "nothing written");
    };
    overlap(
        Firmware::ArduPilot,
        with(copter(), "FS_THR_VALUE", 995.0),
        3,
        995.0,
    )
    .await;
    overlap(
        Firmware::Px4,
        with(px4(), "RC_FAILS_THR", 1050.0),
        3,
        1050.0,
    )
    .await;
    overlap(
        Firmware::Px4,
        with(with(px4(), "RC_FAILS_THR", 1050.0), "RC_MAP_FAILSAFE", 4.0),
        4,
        1050.0,
    )
    .await;

    let unknown = |firmware, params, name: &'static str| async move {
        let gcs = Gcs::new(firmware, params).await;
        answer_as_the_firmware(&gcs);
        let session = rc_session(&gcs, &SWEEP).await;
        let (status, body) = gcs.apply(&session["id"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "rc_failsafe_unknown", "{body}");
        assert_eq!(body["params"]["name"], name, "{body}");
        assert!(gcs.param_writes().is_empty(), "nothing written");
    };
    unknown(
        Firmware::ArduPilot,
        without(copter(), &["FS_THR_VALUE"]),
        "FS_THR_VALUE",
    )
    .await;
    unknown(
        Firmware::Px4,
        without(px4(), &["RC_FAILS_THR"]),
        "RC_FAILS_THR",
    )
    .await;

    for (firmware, params) in [
        (
            Firmware::ArduPilot,
            with(with(copter(), "FS_THR_VALUE", 995.0), "FS_THR_ENABLE", 0.0),
        ),
        (Firmware::Px4, with(px4(), "RC_FAILS_THR", 950.0)),
    ] {
        let gcs = Gcs::new(firmware, params).await;
        answer_as_the_firmware(&gcs);
        let session = rc_session(&gcs, &SWEEP).await;
        let (status, body) = gcs.apply(&session["id"]).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{firmware:?}: a loss the vehicle still sees: {body}"
        );
    }
}

#[tokio::test]
async fn a_stopped_rc_apply_shows_every_row() {
    let cases: [(&str, Arrange, &str); 2] = [
        (
            "RC3_MIN",
            |gcs| {
                gcs.link
                    .vehicle
                    .lock()
                    .unwrap()
                    .clamps
                    .insert("RC3_MIN".to_owned(), ParamValue::Int(1100));
            },
            "rejected",
        ),
        (
            "RC1_TRIM",
            |gcs| {
                gcs.link
                    .vehicle
                    .lock()
                    .unwrap()
                    .unreadable
                    .insert("RC1_TRIM".to_owned());
            },
            "unknown",
        ),
    ];
    for (stopper, arrange, outcome) in cases {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(ardupilot);
        let session = rc_session(&gcs, &SWEEP).await;
        arrange(&gcs);
        let (status, applied) = gcs.apply(&session["id"]).await;
        assert_eq!(status, StatusCode::OK, "{applied}");
        assert_eq!(applied["outcome"], "stopped", "{applied}");
        let rows = applied["rows"].as_array().unwrap();
        let k = rows
            .iter()
            .position(|row| row["name"] == stopper)
            .unwrap_or_else(|| panic!("{stopper} in {applied}"));
        assert_eq!(rows[k]["outcome"], outcome, "{applied}");
        if outcome == "rejected" {
            assert_eq!(rows[k]["read_back"], 1100.0, "{applied}");
        }
        for row in &rows[..k] {
            assert_eq!(row["outcome"], "written", "before the stop: {applied}");
            assert_eq!(
                row["read_back"].as_f64(),
                row["value"].as_f64(),
                "{applied}"
            );
        }
        for row in &rows[k + 1..] {
            assert_eq!(row["outcome"], "not_attempted", "after the stop: {applied}");
        }
        for row in rows {
            let name = row["name"].as_str().unwrap();
            assert_eq!(row["previous"].as_f64(), Some(name_previous(name)), "{row}");
        }
        let written: Vec<String> = gcs
            .param_writes()
            .iter()
            .map(|write| write.split('=').next().unwrap().to_owned())
            .collect();
        let attempted: Vec<String> = rows[..=k]
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(written, attempted, "nothing written after the stop");

        let ended = gcs.until_ended(&session["id"]).await;
        assert_eq!(ended["state"], "failed", "{ended}");
        let audits = gcs.until_audits("fleet.calibration", 1).await;
        assert_eq!(audits.len(), 1, "{audits:?}");
        let audit = audits[0].to_string();
        for row in rows {
            assert!(
                audit.contains(row["name"].as_str().unwrap()),
                "every row in the audit: {audit}"
            );
        }
        assert_eq!(audits[0]["sysid"], S1);
    }
}

#[tokio::test]
async fn an_rc_session_always_tries_to_give_rc_back() {
    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    let (status, applied) = gcs.apply(&session["id"]).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let ended = gcs.until_ended(&session["id"]).await;
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert!(stops_after_rc_start(&gcs) >= 1, "restore after apply");
    assert!(ended["rc_input_restored"].is_null(), "{ended}");
    assert_eq!(ended["reboot"], "advised", "{ended}");

    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    let (status, body) = gcs.cancel(&session["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ended = gcs.until_ended(&session["id"]).await;
    assert!(stops_after_rc_start(&gcs) >= 1, "restore after cancel");
    assert!(ended["rc_input_restored"].is_null(), "{ended}");
    assert_eq!(ended["reboot"], "advised", "{ended}");

    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let session = rc_session(&gcs, &SWEEP).await;
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ended = gcs.until_ended(&session["id"]).await;
    assert_eq!(ended["state"], "ended_by_reboot", "{ended}");
    assert!(stops_after_rc_start(&gcs) >= 1, "restore before the reboot");
    assert!(ended["rc_input_restored"].is_null(), "{ended}");
    assert_eq!(ended["reboot"], "advised", "{ended}");

    for (answer, restored, reboot) in [
        (Reply::accepted as Answer, json!(true), "none"),
        (
            || Reply::refused(VehicleResult::Denied),
            json!(false),
            "advised",
        ),
    ] {
        let gcs = Gcs::px4().await;
        gcs.answer(move |sent| {
            if sent.is_calibration_stop() {
                answer()
            } else {
                Reply::accepted()
            }
        });
        let session = rc_session(&gcs, &SWEEP).await;
        let (status, body) = gcs.cancel(&session["id"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ended = gcs.until_ended(&session["id"]).await;
        assert!(stops_after_rc_start(&gcs) >= 1, "restore after cancel");
        assert_eq!(ended["rc_input_restored"], restored, "{ended}");
        assert_eq!(ended["reboot"], reboot, "{ended}");
    }

    for end in [Shape::armed, Shape::reconnected] {
        let gcs = Gcs::px4().await;
        let session = rc_session(&gcs, &SWEEP).await;
        gcs.put(end(gcs.ready()));
        let ended = gcs.until_ended(&session["id"]).await;
        assert_eq!(
            stops_after_rc_start(&gcs),
            0,
            "blocked: no restore: {ended}"
        );
        assert_eq!(ended["rc_input_restored"], false, "{ended}");
        assert_eq!(ended["reboot"], "advised", "{ended}");
    }

    let gcs = Gcs::px4().await;
    tokio::time::pause();
    let session = rc_session(&gcs, &SWEEP).await;
    tokio::time::sleep(PAST_RC_DEADLINE).await;
    let ended = gcs.until_ended(&session["id"]).await;
    assert!(stops_after_rc_start(&gcs) >= 1, "restore at the deadline");
    assert_eq!(ended["rc_input_restored"], true, "{ended}");
}

#[tokio::test]
async fn every_session_end_is_audited_with_its_sysid() {
    let gcs = Gcs::ardupilot().await;
    gcs.answer(ardupilot);
    let mut ended = Vec::new();
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    ended.push(gcs.until_ended(&body["id"]).await);
    let started = running(&gcs, "compass").await;
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    ended.push(gcs.until_ended(&started["id"]).await);
    let started = running(&gcs, "rc").await;
    let (status, body) = gcs.cancel(&started["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    ended.push(gcs.until_ended(&started["id"]).await);

    let px4 = Gcs::px4().await;
    let started = running(&px4, "gyro").await;
    px4.feed.statustext("[cal] calibration failed: no sensor");
    let mut px4_ended = vec![px4.until_ended(&started["id"]).await];
    px4.answer(|sent| {
        if sent.is_start() {
            Reply::refused(VehicleResult::Denied)
        } else {
            Reply::accepted()
        }
    });
    let (status, body) = px4.start("level").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    px4_ended.push(px4.until_ended(&body["params"]["id"]).await);
    px4.answer(|_| Reply::accepted());
    let started = running(&px4, "accel").await;
    px4.put(px4.ready().armed());
    px4_ended.push(px4.until_ended(&started["id"]).await);

    for (gcs, ended) in [(&gcs, ended), (&px4, px4_ended)] {
        let audits = gcs.until_audits("fleet.calibration", ended.len()).await;
        assert_eq!(audits.len(), ended.len(), "one row per session: {audits:?}");
        for (audit, view) in audits.iter().zip(&ended) {
            assert_eq!(audit["sysid"], S1, "{audit}");
            assert_eq!(audit["kind"], view["kind"], "{audit}");
            assert_eq!(audit["outcome"], view["state"], "{audit}");
            assert!(!audit["firmware"].is_null(), "{audit}");
        }
    }
}
