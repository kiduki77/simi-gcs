//! A reboot ordered while a calibration start still waits for the vehicle's answer (G5-17, S9).

mod calibration_support;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use calibration_support::*;
use ops_api::{LinkUnavailable, SendError};

#[tokio::test]
async fn a_reboot_ordered_while_a_start_is_refused_by_the_link_still_runs_and_frees_the_vehicle() {
    let gcs = Gcs::px4().await;
    let (held, start_answer) = Reply::later();
    let held = Arc::new(Mutex::new(Some(held)));
    gcs.answer(move |sent| {
        if sent.is_start() {
            if let Some(held) = held.lock().unwrap().take() {
                return held;
            }
            return Reply::accepted();
        }
        Reply::Now(Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute)))
    });

    let start = gcs.spawn_start("gyro");
    gcs.until_sent(1).await;
    let mut first = gcs.spawn_reboot();
    let mut second = gcs.spawn_reboot();
    let (refused, mut ordered) = tokio::select! {
        refused = &mut first => (refused, second),
        refused = &mut second => (refused, first),
    };
    let (status, body) = refused.unwrap();
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "one reboot is ordered: {body}"
    );
    assert_eq!(code(&body), "reboot_in_progress", "{body}");

    start_answer
        .send(Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute)))
        .unwrap();
    let (status, body) = start.await.unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    before(&mut ordered, gcs.until_sent(2)).await;
    let (status, body) = ordered.await.unwrap();
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the reboot ran: {body}"
    );
    assert_eq!(gcs.sent()[1].id(), REBOOT_SHUTDOWN);

    let (status, body) = gcs.start("gyro").await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the vehicle is free again: {body}"
    );
}
