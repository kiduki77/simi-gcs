//! Autopilot reboot over HTTP (G5-17, spec FLT-32): the frozen rows of the design's behaviour
//! table. The vehicle is the fake link of `calibration_support`. Time passes only on tokio's
//! paused clock, and only after the reboot answer is in.

mod calibration_support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use calibration_support::*;
use ops_api::{LinkUnavailable, SendError, TargetComponent, VehicleResult};
use serde_json::{Value, json};
use simi_mavlink::CommandLong;
use tokio::sync::Notify;

/// ArduCopter answers the RC calibration start UNSUPPORTED by design.
fn ardupilot(sent: &Sent) -> Reply {
    if sent.is_rc_start() {
        Reply::refused(VehicleResult::Unsupported)
    } else {
        Reply::accepted()
    }
}

fn reboots(gcs: &Gcs) -> Vec<Sent> {
    gcs.sent()
        .into_iter()
        .filter(|sent| sent.id() == REBOOT_SHUTDOWN)
        .collect()
}

const REBOOT_PARAMS: [f32; 7] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

fn bits(params: [f32; 7]) -> [u32; 7] {
    params.map(f32::to_bits)
}

/// Waits until the vehicle has a list again with another revision than `old`.
async fn until_new_list(gcs: &Gcs, old: &Value) -> Value {
    loop {
        let list = gcs.list().await;
        if list.is_object() && list["revision"] != *old {
            return list;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn b_site_autopilot_reboot() {
    let gcs = Gcs::ardupilot().await;
    let ready = gcs.ready();
    for (blocked, reason) in ready.blocked() {
        gcs.put(blocked);
        let (status, body) = gcs.reboot().await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {body}");
        assert_eq!(code(&body), "vehicle_armed", "{reason}: {body}");
        assert_eq!(body["params"]["reason"], reason, "{body}");
    }
    assert!(gcs.sent().is_empty(), "nothing reached the vehicle");
    assert!(gcs.list().await.is_object(), "the list stays");

    gcs.put(ready);
    let (status, body) = gcs
        .caller
        .call(
            OPERATOR,
            "POST",
            &format!("/vehicles/{S1}/reboot"),
            json!({ "link_drop_acknowledged": true }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.sent().is_empty());

    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "accepted", "{body}");
    assert_eq!(reboots(&gcs).len(), 1);
}

#[tokio::test]
async fn reboot_never_forces() {
    let constructed = CommandLong::reboot_autopilot();
    assert_eq!(constructed.command() as u32, REBOOT_SHUTDOWN);
    assert_eq!(bits(constructed.params()), bits(REBOOT_PARAMS));

    let ardupilot_gcs = Gcs::ardupilot().await;
    let px4_gcs = Gcs::px4().await;
    let in_session = Gcs::ardupilot().await;
    in_session.answer(ardupilot);
    let (status, body) = in_session.start("rc").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    for gcs in [&ardupilot_gcs, &px4_gcs, &in_session] {
        let (status, body) = gcs.reboot().await;
        assert_eq!(status, StatusCode::OK, "{:?}: {body}", gcs.firmware);
        let sent = reboots(gcs);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(bits(sent[0].params()), bits(REBOOT_PARAMS), "{sent:?}");
        assert_eq!(sent[0].component, TargetComponent::Autopilot);
        for sent in gcs.sent() {
            assert!(
                !sent.params().contains(&FORCE_REBOOT),
                "never the force value: {sent:?}"
            );
        }
    }
}

#[tokio::test]
async fn reboot_needs_the_link_drop_acknowledged() {
    let gcs = Gcs::ardupilot().await;
    let list = gcs.list().await;
    let (status, body) = gcs
        .call(
            "POST",
            &format!("/vehicles/{S1}/reboot"),
            json!({ "link_drop_acknowledged": false }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "reboot_not_confirmed", "{body}");
    assert!(gcs.sent().is_empty(), "nothing sent");
    assert_eq!(
        gcs.list().await["revision"],
        list["revision"],
        "the list stays"
    );
}

#[tokio::test]
async fn reboot_during_a_session_ends_it_first() {
    let gcs = Gcs::ardupilot().await;
    let (reply, answer) = Reply::later();
    let mut reply = Some(reply);
    gcs.answer(move |sent| {
        if sent.id() == REBOOT_SHUTDOWN {
            reply.take().unwrap_or_else(Reply::accepted)
        } else {
            ardupilot(sent)
        }
    });
    let (status, session) = gcs.start("rc").await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let mut first = gcs.spawn_reboot();
    while reboots(&gcs).is_empty() {
        let count = gcs.sent().len();
        before(&mut first, gcs.until_sent(count + 1)).await;
    }
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "reboot_in_progress", "{body}");
    answer.send(Ok(())).unwrap();
    let (status, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    let ended = gcs.until_ended(&session["id"]).await;
    assert_eq!(ended["state"], "ended_by_reboot", "{ended}");
    let sent = gcs.sent();
    let restore = sent
        .iter()
        .position(Sent::is_calibration_stop)
        .unwrap_or_else(|| panic!("RC restore in {sent:?}"));
    let reboot = sent
        .iter()
        .position(|sent| sent.id() == REBOOT_SHUTDOWN)
        .unwrap();
    assert!(restore < reboot, "the session ends first: {sent:?}");
    assert_eq!(reboots(&gcs).len(), 1, "one reboot");
}

#[tokio::test]
async fn reboot_waits_for_a_write_or_fetch_in_flight() {
    let gcs = Gcs::ardupilot().await;
    let hold = Arc::new(Notify::new());
    *gcs.link.hold_write.lock().unwrap() = Some(Arc::clone(&hold));
    let list = gcs.list().await;
    let mut write = gcs.spawn_write("WPNAV_SPEED", 500.0, &list["revision"]);
    before(&mut write, gcs.until_param_writes(1)).await;
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "vehicle_setup_busy", "{body}");
    assert!(gcs.sent().is_empty());
    *gcs.link.hold_write.lock().unwrap() = None;
    hold.notify_one();
    let (status, body) = write.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    *gcs.link.hold_fetch.lock().unwrap() = Some(Arc::clone(&hold));
    let (status, body) = gcs
        .call("POST", &format!("/vehicles/{S1}/params/fetch"), Value::Null)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "param_list_busy", "{body}");
    assert!(gcs.sent().is_empty());
    *gcs.link.hold_fetch.lock().unwrap() = None;
    hold.notify_one();
}

#[tokio::test]
async fn a_rejected_reboot_changes_nothing() {
    let cases: [(Answer, StatusCode, &str, Option<&str>); 4] = [
        (
            || Reply::refused(VehicleResult::Failed),
            StatusCode::CONFLICT,
            "reboot_rejected",
            Some("failed"),
        ),
        (
            || Reply::refused(VehicleResult::Denied),
            StatusCode::CONFLICT,
            "reboot_rejected",
            Some("denied"),
        ),
        (
            || Reply::Now(Err(SendError::LinkUnavailable(LinkUnavailable::NoRoute))),
            StatusCode::SERVICE_UNAVAILABLE,
            "link_down",
            None,
        ),
        (
            || Reply::Now(Err(SendError::RequestInFlight { by: None })),
            StatusCode::CONFLICT,
            "reboot_in_progress",
            None,
        ),
    ];
    for (reply, status, error, result) in cases {
        let gcs = Gcs::px4().await;
        let before = gcs.list().await;
        gcs.answer(move |sent| {
            if sent.id() == REBOOT_SHUTDOWN {
                reply()
            } else {
                Reply::accepted()
            }
        });
        let (got, body) = gcs.reboot().await;
        assert_eq!(got, status, "{error}: {body}");
        assert_eq!(code(&body), error, "{body}");
        if let Some(result) = result {
            assert_eq!(body["params"]["result"], result, "{body}");
        }
        assert_eq!(
            gcs.list().await["revision"],
            before["revision"],
            "{error}: the list stays"
        );
        let (got, body) = gcs.write("MPC_XY_CRUISE", 4.0).await;
        assert_eq!(got, StatusCode::OK, "{error}: the turn is free: {body}");
        let (got, body) = gcs.start("gyro").await;
        assert_eq!(got, StatusCode::CREATED, "{error}: {body}");
    }
}

#[tokio::test]
async fn after_a_reboot_the_list_is_fetched_again() {
    let gcs = Gcs::px4().await;
    let before = gcs.list().await;
    gcs.feed.system_time(600_000);
    gcs.feed.attitude(600_000);
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "accepted", "{body}");
    assert!(gcs.list().await.is_null(), "the list is dropped at once");
    let (status, body) = gcs.write("MPC_XY_CRUISE", 4.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "params_not_loaded", "{body}");

    gcs.feed.heartbeat();
    gcs.feed.system_time(600_400);
    gcs.feed.heartbeat();
    gcs.feed.attitude(600_500);
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert!(
        gcs.list().await.is_null(),
        "pre-reboot frames fetch nothing"
    );
    gcs.link.evidence_sent.store(true, Ordering::SeqCst);
    gcs.feed.rebooted();
    let after = until_new_list(&gcs, &before["revision"]).await;
    assert_ne!(after["revision"], before["revision"]);
    let fetches = gcs.fetches();
    assert!(
        fetches[1..].iter().all(|after_evidence| *after_evidence),
        "every refetch started on reboot evidence: {fetches:?}"
    );
    loop {
        let (status, body) = gcs.start("gyro").await;
        if status == StatusCode::CREATED {
            break;
        }
        assert_eq!(code(&body), "vehicle_setup_busy", "{body}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    for (reply, label) in [
        (Reply::no_ack as Answer, "NoAck"),
        (Reply::ambiguous, "AckAmbiguous"),
    ] {
        let gcs = Gcs::ardupilot().await;
        let before = gcs.list().await;
        gcs.answer(move |sent| {
            if sent.id() == REBOOT_SHUTDOWN {
                reply()
            } else {
                Reply::accepted()
            }
        });
        let (status, body) = gcs.reboot().await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{label}: {body}");
        assert_eq!(code(&body), "reboot_unconfirmed", "{label}: {body}");
        assert!(gcs.list().await.is_null(), "{label}: the list is dropped");
        let (status, body) = gcs.write("WPNAV_SPEED", 500.0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "params_not_loaded", "{label}: {body}");
        gcs.put(gcs.ready().reconnected());
        until_new_list(&gcs, &before["revision"]).await;
    }
}

#[tokio::test]
async fn a_failed_refetch_keeps_the_list_dropped_and_retries() {
    let gcs = Gcs::px4().await;
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gcs.link.fail_fetches.store(true, Ordering::SeqCst);
    let fetched = gcs.fetches().len();
    tokio::time::pause();

    gcs.put(gcs.ready().reconnected());
    gcs.until_fetches(fetched + 1).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        gcs.fetches().len() >= fetched + 2,
        "a failed refetch is retried: {:?}",
        gcs.fetches()
    );
    assert!(gcs.list().await.is_null(), "the list stays dropped");
    let (status, body) = gcs.write("MPC_XY_CRUISE", 4.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(gcs.param_writes().is_empty());
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "vehicle_setup_busy", "{body}");
    assert!(
        reboots(&gcs).len() == gcs.sent().len(),
        "nothing but the reboot sent"
    );

    tokio::time::sleep(PAST_REBOOT_GIVE_UP).await;
    let given_up = gcs.fetches().len();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(gcs.fetches().len(), given_up, "no retry after the give-up");
    assert!(gcs.list().await.is_null(), "the list stays dropped");
    let (status, body) = gcs.start("gyro").await;
    assert_eq!(status, StatusCode::CREATED, "the turn is released: {body}");
}

#[tokio::test]
async fn the_reboot_window_admits_no_start_or_write() {
    let gcs = Gcs::px4().await;
    let before = gcs.list().await;
    gcs.feed.system_time(600_000);
    let hold = Arc::new(Notify::new());
    *gcs.link.hold_fetch.lock().unwrap() = Some(Arc::clone(&hold));
    let (status, body) = gcs.reboot().await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let refused_everything = |stage: &'static str| {
        let gcs = &gcs;
        async move {
            for kind in ["gyro", "level", "accel", "compass", "rc"] {
                let (status, body) = gcs.start(kind).await;
                assert_eq!(status, StatusCode::CONFLICT, "{stage} {kind}: {body}");
                assert_eq!(code(&body), "vehicle_setup_busy", "{stage} {kind}: {body}");
            }
            let (status, body) = gcs.write("MPC_XY_CRUISE", 4.0).await;
            assert_eq!(status, StatusCode::CONFLICT, "{stage}: {body}");
            assert!(
                ["params_not_loaded", "param_list_busy", "param_write_busy"].contains(&code(&body)),
                "{stage}: {body}"
            );
            assert!(gcs.param_writes().is_empty(), "{stage}: nothing written");
            assert_eq!(gcs.sent().len(), 1, "{stage}: only the reboot was sent");
        }
    };
    refused_everything("before the evidence").await;

    gcs.link.evidence_sent.store(true, Ordering::SeqCst);
    gcs.feed.rebooted();
    gcs.until_fetches(2).await;
    refused_everything("while the refetch runs").await;

    *gcs.link.hold_fetch.lock().unwrap() = None;
    hold.notify_one();
    until_new_list(&gcs, &before["revision"]).await;
    loop {
        let (status, body) = gcs.start("gyro").await;
        if status == StatusCode::CREATED {
            break;
        }
        assert_eq!(code(&body), "vehicle_setup_busy", "{body}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn every_reboot_is_audited_with_its_sysid() {
    let answers: [(Answer, StatusCode); 3] = [
        (Reply::accepted, StatusCode::OK),
        (
            || Reply::refused(VehicleResult::Failed),
            StatusCode::CONFLICT,
        ),
        (Reply::no_ack, StatusCode::GATEWAY_TIMEOUT),
    ];
    for (reply, expected) in answers {
        let gcs = Gcs::ardupilot().await;
        gcs.answer(move |sent| {
            if sent.id() == REBOOT_SHUTDOWN {
                reply()
            } else {
                Reply::accepted()
            }
        });
        let (status, body) = gcs.reboot().await;
        assert_eq!(status, expected, "{body}");
        let audits = gcs.until_audits("fleet.reboot", 1).await;
        assert_eq!(audits.len(), 1, "{status}: {body}: {audits:?}");
        assert_eq!(audits[0]["sysid"], S1, "{audits:?}");
        assert!(!audits[0]["outcome"].is_null(), "{audits:?}");
    }
}
