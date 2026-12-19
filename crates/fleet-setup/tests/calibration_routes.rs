//! Calibration and reboot routes outside the frozen rows (G5-17): bodies, sessions that do not
//! exist or already ended, and what a session keeps of the vehicle's words.

mod calibration_support;

use axum::http::StatusCode;
use calibration_support::*;
use serde_json::{Value, json};

#[tokio::test]
async fn a_body_the_route_cannot_read_is_refused_and_sends_nothing() {
    let gcs = Gcs::ardupilot().await;
    for (path, body) in [
        (
            format!("/vehicles/{S1}/calibrations"),
            json!({ "kind": "magnetometer" }),
        ),
        (format!("/vehicles/{S1}/calibrations"), json!({})),
        (format!("/vehicles/{S1}/rc-calibration/apply"), json!({})),
        (format!("/vehicles/{S1}/reboot"), json!({})),
        (
            format!("/vehicles/{S1}/reboot"),
            json!({ "link_drop_acknowledged": true, "force": true }),
        ),
    ] {
        let (status, body) = gcs.call("POST", &path, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
    }
    assert!(gcs.sent().is_empty());
}

#[tokio::test]
async fn a_session_that_is_not_there_or_ended_is_named_as_such() {
    let gcs = Gcs::px4().await;
    let (status, body) = gcs.cancel(&json!(77)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code(&body), "calibration_not_found", "{body}");

    let (status, gyro) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "{gyro}");
    let (status, body) = gcs.apply(&gyro["id"]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not an RC session: {body}");
    assert_eq!(code(&body), "calibration_not_found", "{body}");

    gcs.feed.statustext("[cal] calibration done: gyro");
    gcs.until_state(&gyro["id"], "succeeded").await;
    let (status, body) = gcs.cancel(&gyro["id"]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "calibration_finished", "{body}");

    let (status, rc) = gcs.start("rc").await;
    assert_eq!(status, StatusCode::CREATED, "{rc}");
    let (status, body) = gcs.cancel(&rc["id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gcs.until_ended(&rc["id"]).await;
    let (status, body) = gcs.apply(&rc["id"]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "calibration_finished", "{body}");
    assert!(gcs.param_writes().is_empty());
}

#[tokio::test]
async fn a_session_keeps_the_vehicle_s_newest_60_lines_verbatim() {
    let gcs = Gcs::px4().await;
    let (status, started) = gcs.start("accel").await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    for n in 0..70 {
        gcs.feed
            .statustext(&format!("[cal] down side done, rotate {n}"));
    }
    gcs.feed.statustext("[cal] progress <17>");
    let id = started["id"].clone();
    let view = gcs
        .view_until(move |view| view["id"] == id && view["progress_pct"] == 17)
        .await;
    let messages: Vec<&str> = view["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    assert_eq!(messages.len(), 60, "{view}");
    assert_eq!(messages[0], "[cal] down side done, rotate 11");
    assert_eq!(messages[59], "[cal] progress <17>");
    assert_eq!(view["state"], "running");
}

#[tokio::test]
async fn an_ardupilot_compass_shows_each_compass_progress() {
    let gcs = Gcs::ardupilot().await;
    let (status, started) = gcs.start("compass").await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    gcs.feed.mag_progress(0, 0b11, 40);
    gcs.feed.mag_progress(1, 0b11, 25);
    let id = started["id"].clone();
    let view = gcs
        .view_until(move |view| {
            view["id"] == id && view["compasses"].as_array().unwrap().len() == 2
        })
        .await;
    let progress: Vec<&Value> = view["compasses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|compass| &compass["progress_pct"])
        .collect();
    assert_eq!(progress, [&json!(40), &json!(25)]);
    assert_eq!(view["progress_pct"], 25, "the slowest compass");
}
