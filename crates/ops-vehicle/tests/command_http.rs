//! `POST /api/ops/v1/vehicles/{sysid}/commands` through the HTTP gate: a request that does not
//! parse is still an input to the vehicle (spec A-5, A-19).

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::IdentityState;
use ops_vehicle::{Command, CommandSource, Lat, Lon};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

use support::*;

const HOME_LAT_E7: i32 = 375_000_000;
const TARGET_LAT_E7: i32 = HOME_LAT_E7 + 5_000;

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

fn report(lat_e7: i32) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: lat_e7,
        lon: 1_270_000_000,
        relative_alt: 20_000,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn lands(link: &FakeControl) -> usize {
    link.messages()
        .iter()
        .filter(
            |m| matches!(m, MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_NAV_LAND),
        )
        .count()
}

#[tokio::test]
async fn a05_unparsed_request_during_the_ack_cancels_land_here() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest(
            "/api/ops/v1",
            ops_vehicle::command::http::routes(commander.clone()),
        )
        .into_parts();

    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse(L1, 1, GUIDED);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7));
    tokio::time::sleep(Duration::from_millis(100)).await;

    link.delay(Duration::from_secs(1));
    let issuing = commander.clone();
    let move_sent = tokio::spawn(async move {
        let land_here = Command::LandHere {
            lat: Lat::new(f64::from(TARGET_LAT_E7) / 1e7).unwrap(),
            lon: Lon::new(127.0).unwrap(),
        };
        issuing
            .issue(sysid(1), land_here, CommandSource::Operator)
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let unparsed = Request::post("/api/ops/v1/vehicles/1/commands")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"verb":"fly_away"}"#))
        .unwrap();
    let response = router.oneshot(unparsed).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    move_sent.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        rig.vehicle(1).pending.land_here.is_none(),
        "the move's ACK came after the request"
    );
    rig.send(L1, 1, report(TARGET_LAT_E7));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(lands(&link), 0);
}

async fn router_with(commander: &ops_vehicle::Commander) -> (axum::Router, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest(
            "/api/ops/v1",
            ops_vehicle::command::http::routes(commander.clone()),
        )
        .into_parts();
    (router, dir)
}

async fn post_command(router: &axum::Router, body: &str) -> (StatusCode, serde_json::Value) {
    let request = Request::post("/api/ops/v1/vehicles/1/commands")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// G4-22 V2, V4: a start the safety check refuses is 409 `safety_unverified` with its cause.
#[tokio::test]
async fn unverified_start_is_safety_unverified() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    let (router, _dir) = router_with(&commander).await;
    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse(L1, 1, GUIDED);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7));
    tokio::time::sleep(Duration::from_millis(100)).await;

    safety.answer(Err(ops_api::UnverifiedCause::Differs {
        name: ops_api::ParamName::new("RTL_ALT").unwrap(),
    }));
    let (status, body) = post_command(&router, r#"{"verb":"mission_start"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "safety_unverified");
    assert_eq!(body["params"]["cause"], "differs");
    assert_eq!(body["params"]["name"], "RTL_ALT");

    safety.answer(Err(ops_api::UnverifiedCause::NeverPushed));
    let (status, body) = post_command(&router, r#"{"verb":"mission_start"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["params"]["cause"], "never_pushed");
    assert!(link.sent().is_empty());
}

/// G4-22 V14: a start overtaken while its check ran is 409 `overtaken`.
#[tokio::test]
async fn start_overtaken_while_checked_is_overtaken() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let release = safety.hold();
    let commander = commander_safety(&rig, &link, None, &safety);
    let (router, _dir) = router_with(&commander).await;
    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse(L1, 1, GUIDED);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let start = tokio::spawn({
        let router = router.clone();
        async move { post_command(&router, r#"{"verb":"mission_start"}"#).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    commander
        .issue(sysid(1), ops_vehicle::Command::Rtl, CommandSource::Operator)
        .await
        .unwrap();
    release.notify_one();
    let (status, body) = start.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "overtaken");
}

const LOITER: u32 = 5;

/// The `outcome` the audit row of each command request carries, in order.
async fn audited_outcomes(store: &Store, count: usize) -> Vec<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT params_json FROM audit_events WHERE result != 'result_unknown'
                     ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap();
        if rows.len() == count {
            return rows
                .iter()
                .map(|row| {
                    serde_json::from_str::<serde_json::Value>(row).unwrap()["outcome"].clone()
                })
                .collect();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "audit rows never closed: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// An incident review tells a command the vehicle's ACK confirmed from one its telemetry did,
/// and sees why one failed.
#[tokio::test]
async fn a19_the_audit_row_says_how_the_command_was_confirmed() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();
    let set_mode = |mode: &str| {
        Request::post("/api/ops/v1/vehicles/1/commands")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"verb":"set_mode","mode":"{mode}"}}"#
            )))
            .unwrap()
    };

    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(LOITER, true));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let response = router.clone().oneshot(set_mode("GUIDED")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    tokio::time::sleep(Duration::from_millis(50)).await;

    link.delay(Duration::from_millis(300));
    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let lost = tokio::spawn(router.clone().oneshot(set_mode("LOITER")));
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.send(L1, 1, heartbeat(LOITER, true));
    let response = lost.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let response = router.oneshot(set_mode("GUIDED")).await.unwrap();
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);

    assert_eq!(
        audited_outcomes(&store, 3).await,
        [
            serde_json::json!({"confirmed_by": "ack"}),
            serde_json::json!({"confirmed_by": "telemetry", "ack": "ack_timeout"}),
            serde_json::json!({"code": "ack_timeout"}),
        ]
    );
}

/// Spec A-19. The operator aborts an arm whose frame was lost with a disarm, which validation
/// refuses because the vehicle still shows disarmed. The arm's copies stop anyway, before the
/// operator hears the refusal, and so they do for a request that does not parse.
#[tokio::test]
async fn a19_a_refused_request_still_stops_the_copies_of_earlier_commands() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, None)).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(LOITER, false));
    tokio::time::sleep(Duration::from_millis(50)).await;

    for abort in [r#"{"verb":"disarm"}"#, r#"{"verb":"fly_away"}"#] {
        link.answer(None);
        let _arm = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(link.resending(sysid(1)).is_some());
        let response = router.clone().oneshot(post(abort)).await.unwrap();
        assert!(response.status().is_client_error(), "{abort}");
        assert_eq!(link.resending(sysid(1)), None, "{abort}");
    }
    assert_eq!(link.sent().len(), 2, "only the arms went out");
}

/// The command route over `commander`, with its audit store in `dir`.
async fn command_route(dir: &TempDir, commander: ops_vehicle::Commander) -> axum::Router {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();
    router
}

fn post(body: &str) -> Request<Body> {
    Request::post("/api/ops/v1/vehicles/1/commands")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

/// Spec A-19. The operator presses the same button twice. The first command's frame was lost
/// and it waits for its ACK, so the link refuses the repeat as `request_in_flight`. The first
/// command's copies go on: the repeat asked for the same thing.
#[tokio::test]
async fn a19_a_repeat_of_the_waiting_command_keeps_its_copies() {
    for (body, armed, verb) in [
        (
            r#"{"verb":"rtl"}"#,
            true,
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
        ),
        (r#"{"verb":"land"}"#, true, MavCmd::MAV_CMD_NAV_LAND),
        (
            r#"{"verb":"set_mode","mode":"LOITER"}"#,
            true,
            MavCmd::MAV_CMD_DO_SET_MODE,
        ),
        (
            r#"{"verb":"arm"}"#,
            false,
            MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let rig = Rig::new();
        let link = FakeControl::default();
        let router = command_route(&dir, commander(&rig, &link, None)).await;
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, heartbeat(GUIDED, armed));
        rig.send(L1, 1, home(HOME_LAT_E7));
        rig.send(L1, 1, report(HOME_LAT_E7));
        tokio::time::sleep(Duration::from_millis(50)).await;

        link.answer(None);
        let _first = tokio::spawn(router.clone().oneshot(post(body)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        link.answer(Some(Err(ops_api::SendError::RequestInFlight {
            by: Some(ops_api::QueuedBy::Operator),
        })));
        let response = router.oneshot(post(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{body}");
        let first = link.sent()[0].command;
        assert_eq!(first.command(), verb, "{body}");
        assert_eq!(
            link.resending(sysid(1)),
            Some(first.wire()),
            "{body}: the first command's copies go on"
        );
    }
}

/// Spec A-19. A camera or gimbal request cannot contradict a flight command, so a return whose
/// frame was lost keeps its copies.
#[tokio::test]
async fn a19_a_payload_request_keeps_the_copies_of_a_flight_command() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, None)).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7));
    tokio::time::sleep(Duration::from_millis(50)).await;

    link.answer(None);
    let _rtl = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let rtl = link.sent()[0].command.wire();
    for body in [
        r#"{"verb":"capture"}"#,
        r#"{"verb":"gimbal","pitch_deg":-30,"yaw_deg":10}"#,
    ] {
        let response = router.clone().oneshot(post(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{body}");
        assert_eq!(link.resending(sysid(1)), Some(rtl), "{body}");
    }
}

struct SlowCompanion;

impl ops_vehicle::LogYield for SlowCompanion {
    fn pause_log_download(&self, _: ops_api::Sysid) -> ops_api::link::BoxFuture<'_, bool> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            true
        })
    }
}

/// Spec A-23. A request that does not parse is still a request to the vehicle, so it cancels an
/// arm that waits for the log download.
#[tokio::test]
async fn a23_a_request_that_does_not_parse_cancels_a_waiting_arm() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, Some(Arc::new(SlowCompanion)))).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.send(L1, 1, home(HOME_LAT_E7));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let arm = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let response = router
        .oneshot(post(r#"{"verb":"fly_away"}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = arm.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(link.sent().is_empty(), "no arm went out");
}

/// The command route over `commander` and its audit store in `dir`.
async fn command_api(dir: &TempDir, commander: ops_vehicle::Commander) -> (axum::Router, Store) {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();
    (router, store)
}

/// Vehicle 1 flies in GUIDED with home and position known.
async fn airborne(rig: &Rig) {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(HOME_LAT_E7));
    settle().await;
}

/// The status and the JSON body of an answer that came within five seconds.
async fn answered(
    request: tokio::task::JoinHandle<Result<axum::response::Response, std::convert::Infallible>>,
) -> (StatusCode, serde_json::Value) {
    let response = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("answered within 5 s")
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// The result and params of each closed audit row, in id order, once `count` rows closed within
/// five seconds.
async fn closed_rows(store: &Store, count: usize) -> Vec<(String, serde_json::Value)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT result, params_json FROM audit_events WHERE result != 'result_unknown'
                     ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap();
        if rows.len() >= count {
            return rows
                .into_iter()
                .map(|(result, params)| (result, serde_json::from_str(&params).unwrap()))
                .collect();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "audit rows never closed: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Lets spawned tasks, blocking threads included, run until `link` has `count` commands. False if
/// that never happens within two seconds.
async fn sent_soon(link: &FakeControl, count: usize) -> bool {
    for _ in 0..2_000 {
        if link.sent().len() >= count {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
        settle().await;
    }
    false
}

/// Spec A-26, A-17. The operator double-clicks return and the UI aborts the first fetch. The first
/// return already took its place, so it still goes out with its copies; the second is the same
/// request in flight. The same holds for a goto still waiting for its clamp.
#[tokio::test]
async fn a26_an_aborted_first_click_still_sends_the_rtl() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, None)).await;
    airborne(&rig).await;
    link.answer(None);
    link.answer(Some(Err(ops_api::SendError::RequestInFlight {
        by: Some(ops_api::QueuedBy::Operator),
    })));
    let arrival = link.hold_stop(sysid(1));
    let first = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
    settle().await;
    assert!(arrival.reached(), "the first return holds the turn");
    let second = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
    settle().await;
    first.abort();
    settle().await;
    arrival.release();
    let (status, body) = answered(second).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "request_in_flight");
    assert_eq!(body["params"]["source"], "operator");
    let sent = link.sent();
    assert_eq!(sent.len(), 2, "the first return and the refused repeat");
    assert_eq!(
        sent[0].command.command(),
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
    );
    assert_eq!(
        link.copies(sysid(1)),
        [sent[0].command.wire()],
        "the first return keeps its copies"
    );

    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, None)).await;
    airborne(&rig).await;
    let goto = r#"{"verb":"goto","lat":37.5003,"lon":127.0,"alt_m":30}"#;
    let arrival = link.hold_stop(sysid(1));
    let first = tokio::spawn(router.clone().oneshot(post(goto)));
    settle().await;
    assert!(arrival.reached(), "the first goto holds the turn");
    let second = tokio::spawn(router.clone().oneshot(post(goto)));
    for _ in 0..8 {
        settle().await;
    }
    arrival.release();
    let (status, body) = answered(second).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "request_in_flight");
    assert_eq!(body["params"]["source"], "operator");
    first.abort();
    assert!(sent_soon(&link, 1).await, "the first goto still went out");
    assert_eq!(
        link.sent()
            .iter()
            .map(|sent| sent.command.command())
            .collect::<Vec<_>>(),
        [MavCmd::MAV_CMD_DO_REPOSITION]
    );
}

/// Spec A-17. A `request_in_flight` answer names who queued the command already in flight: the
/// operator, a pad order or a land_here. The audit row keeps it.
#[tokio::test]
async fn a17_request_in_flight_names_who_queued_the_command() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) = command_api(&dir, commander(&rig, &link, None)).await;
    airborne(&rig).await;
    let sources = [
        (ops_api::QueuedBy::PadOrder, "pad_order"),
        (ops_api::QueuedBy::LandHere, "land_here"),
        (ops_api::QueuedBy::Operator, "operator"),
    ];
    for (by, source) in sources {
        link.answer(Some(Err(ops_api::SendError::RequestInFlight {
            by: Some(by),
        })));
        let request = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
        let (status, body) = answered(request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{source}");
        assert_eq!(body["params"]["source"], source);
    }
    let rows = closed_rows(&store, 3).await;
    for ((result, params), (_, source)) in rows.iter().zip(sources) {
        assert_eq!(result, "rejected");
        assert_eq!(
            params["outcome"],
            serde_json::json!({"code": "request_in_flight", "params": {"source": source}})
        );
    }

    // The same arm again while the first still waits for the log download.
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) =
        command_api(&dir, commander(&rig, &link, Some(Arc::new(SlowCompanion)))).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.send(L1, 1, home(HOME_LAT_E7));
    settle().await;
    let first = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
    settle().await;
    let repeat = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
    let (status, body) = answered(repeat).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "request_in_flight");
    assert_eq!(body["params"]["source"], "operator");
    assert_eq!(answered(first).await.0, StatusCode::OK);
    let rows = closed_rows(&store, 2).await;
    assert_eq!(rows[1].0, "rejected");
    assert_eq!(
        rows[1].1["outcome"],
        serde_json::json!({"code": "request_in_flight", "params": {"source": "operator"}})
    );
}

/// Spec A-26. A vehicle with 16 requests already waiting for its turn answers the next one
/// `vehicle_busy` with no params, and the audit row says so.
#[tokio::test]
async fn a26_a_full_lane_answers_vehicle_busy() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) = command_api(&dir, commander(&rig, &link, None)).await;
    airborne(&rig).await;
    let turn = link.hold_queue(sysid(1));
    let photo = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"capture"}"#)));
    settle().await;
    assert!(turn.reached(), "the photo holds the turn");
    let waiting: Vec<_> = (0..16)
        .map(|_| tokio::spawn(router.clone().oneshot(post(r#"{"verb":"hold_yaw"}"#))))
        .collect();
    for _ in 0..8 {
        settle().await;
    }
    let busy = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"hold_yaw"}"#)));
    let (status, body) = answered(busy).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "vehicle_busy");
    assert_eq!(body["params"], serde_json::json!({}));
    turn.release();
    assert_eq!(answered(photo).await.0, StatusCode::OK);
    for request in waiting {
        assert_eq!(answered(request).await.0, StatusCode::OK);
    }
    let rows = closed_rows(&store, 18).await;
    let refused: Vec<_> = rows
        .iter()
        .filter(|(result, _)| result == "rejected")
        .map(|(_, params)| params["outcome"].clone())
        .collect();
    assert_eq!(refused, [serde_json::json!({"code": "vehicle_busy"})]);
}

/// The audit row of a command whose client went away still records how the command ended:
/// accepted with its confirmation, or rejected with its code.
#[tokio::test]
async fn a19_a_request_whose_client_left_records_its_outcome() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) =
        command_api(&dir, commander(&rig, &link, Some(Arc::new(SlowCompanion)))).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, false));
    rig.send(L1, 1, home(HOME_LAT_E7));
    settle().await;

    let left = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
    settle().await;
    left.abort();
    let rows = closed_rows(&store, 1).await;
    assert_eq!(rows[0].0, "accepted");
    assert_eq!(
        rows[0].1["outcome"],
        serde_json::json!({"confirmed_by": "ack"})
    );
    assert_eq!(link.sent().len(), 1, "the arm went out");

    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    let left = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"arm"}"#)));
    settle().await;
    left.abort();
    let unparsed = router
        .clone()
        .oneshot(post(r#"{"verb":"fly_away"}"#))
        .await
        .unwrap();
    assert_eq!(unparsed.status(), StatusCode::BAD_REQUEST);
    let rows = closed_rows(&store, 3).await;
    assert_eq!(rows[1].0, "rejected", "the overtaken arm");
    assert_eq!(
        rows[1].1["outcome"],
        serde_json::json!({"code": "overtaken"})
    );
    assert_eq!(link.sent().len(), 1, "the second arm never went out");
}

/// Spec A-19, A-13. The take-back of the map pointing never stops the copies of a return whose
/// frame was lost: its stop and the gimbal angles keep every copy.
#[tokio::test]
async fn a19_a_take_back_keeps_the_copies_of_a_flight_command() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let router = command_route(&dir, commander(&rig, &link, None)).await;
    airborne(&rig).await;
    let address = |component| ops_api::ComponentAddress {
        sysid: sysid(1),
        component: std::num::NonZeroU8::new(component).unwrap(),
    };
    rig.fleet
        .target_intel(
            sysid(1),
            Some(ops_api::TargetIntel {
                available: true,
                pointing: true,
                tracking_component: Some(address(25)),
                gimbal_manager: Some(address(154)),
            }),
        )
        .await;
    settle().await;
    let point = router
        .clone()
        .oneshot(post(
            r#"{"verb":"point_gimbal_at","lat":37.51,"lon":127.01}"#,
        ))
        .await
        .unwrap();
    assert_eq!(point.status(), StatusCode::OK);
    settle().await;

    link.answer(None);
    let _rtl = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
    assert!(sent_soon(&link, 2).await);
    let rtl = link.sent()[1].command.wire();
    let response = router
        .oneshot(post(r#"{"verb":"gimbal","pitch_deg":-30,"yaw_deg":10}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = link.sent();
    let verbs: Vec<_> = sent.iter().map(|sent| sent.command.command()).collect();
    assert_eq!(
        verbs[2..],
        [
            MavCmd::MAV_CMD_CAMERA_STOP_TRACKING,
            MavCmd::MAV_CMD_DO_GIMBAL_MANAGER_PITCHYAW
        ]
    );
    assert!(
        sent[2..]
            .iter()
            .all(|sent| sent.earlier == ops_api::EarlierCopies::Keep),
        "{sent:?}"
    );
    assert_eq!(link.copies(sysid(1)), [rtl], "the return keeps its copies");
}

const PX4_TAKEOFF: u32 = (4 << 16) | (2 << 24);
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
const PX4_MISSION: u32 = (4 << 16) | (4 << 24);
const PX4_LAND: u32 = (4 << 16) | (6 << 24);
/// A PX4 custom mode no table row decodes.
const PX4_UNKNOWN: u32 = (4 << 16) | (9 << 24);

fn on_the_ground() -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: 0,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// The status and JSON body of an answer that came within ten seconds.
async fn answered_slowly(
    request: tokio::task::JoinHandle<Result<axum::response::Response, std::convert::Infallible>>,
) -> (StatusCode, serde_json::Value) {
    let response = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("answered within 10 s")
        .unwrap()
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// Design 111 C1 to C4. A PX4 takeoff whose ACK was lost, confirmed by the TAKEOFF mode, answers
/// 200 and says telemetry confirmed it; one the vehicle left for another mode answers that mode,
/// a mode no table knows by its number. A mission_start is never confirmed by telemetry, nor
/// answered with the mission mode the vehicle shows.
#[tokio::test]
async fn a19_a_takeoff_confirmed_by_telemetry_says_so() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) = command_api(&dir, commander(&rig, &link, None)).await;
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, home(HOME_LAT_E7));
    let ready = |mode: u32| {
        rig.send(L1, 1, px4_heartbeat(mode, true));
        rig.send(L1, 1, on_the_ground());
    };
    let takeoff = r#"{"verb":"takeoff","alt_m":15}"#;

    ready(PX4_LOITER);
    tokio::time::sleep(Duration::from_millis(50)).await;
    link.delay(Duration::from_millis(300));
    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let request = tokio::spawn(router.clone().oneshot(post(takeoff)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.send(L1, 1, px4_heartbeat(PX4_TAKEOFF, true));
    let (status, body) = answered_slowly(request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"confirmed_by": "telemetry", "adjusted": null, "log_download_paused": false})
    );

    for (then, mode) in [
        (PX4_LAND, serde_json::json!("LAND")),
        (PX4_UNKNOWN, serde_json::Value::Null),
    ] {
        ready(PX4_LOITER);
        tokio::time::sleep(Duration::from_millis(50)).await;
        link.answer(Some(Err(ops_api::SendError::NoAck)));
        let request = tokio::spawn(router.clone().oneshot(post(takeoff)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        rig.send(L1, 1, px4_heartbeat(PX4_TAKEOFF, true));
        tokio::time::sleep(Duration::from_millis(100)).await;
        rig.send(L1, 1, px4_heartbeat(then, true));
        let (status, body) = answered_slowly(request).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
        assert_eq!(body["code"], "vehicle_in_other_mode", "{body}");
        assert_eq!(body["params"]["ack"], "ack_timeout", "{body}");
        assert_eq!(body["params"]["mode"], mode, "{body}");
        if then == PX4_UNKNOWN {
            assert_eq!(body["params"]["custom_mode"], PX4_UNKNOWN, "{body}");
        }
    }

    ready(PX4_LOITER);
    tokio::time::sleep(Duration::from_millis(50)).await;
    link.answer(Some(Err(ops_api::SendError::NoAck)));
    let request = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"mission_start"}"#)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.send(L1, 1, px4_heartbeat(PX4_MISSION, true));
    let (status, body) = answered_slowly(request).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["code"], "ack_timeout", "{body}");
    assert_eq!(
        body["params"]["stage"], "set_current",
        "#126: MISSION_CURRENT never showed the PX4 start's item: {body}"
    );

    // A takeoff's row also keeps the altitude limit it was judged by (spec C-9).
    let outcomes = audited_outcomes(&store, 4).await;
    assert_eq!(
        outcomes[0],
        serde_json::json!({"confirmed_by": "telemetry", "ack": "ack_timeout", "limit_m": 10_000})
    );
    assert_eq!(
        outcomes[1],
        serde_json::json!({
            "code": "vehicle_in_other_mode",
            "params": {"ack": "ack_timeout", "mode": "LAND"},
            "limit_m": 10_000
        })
    );
    assert_eq!(
        outcomes[3],
        serde_json::json!({"code": "ack_timeout", "params": {"stage": "set_current"}})
    );
}

const AUTO: u32 = 3;
const BRAKE: u32 = 17;

/// Waits, however long it takes, until vehicle `id` shows a mode.
async fn mode_seen(rig: &Rig, id: u8) {
    while rig
        .snapshot(id)
        .is_none_or(|vehicle| vehicle.mode.value().is_none())
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Vehicle `id`, its identity trusted, armed in `custom_mode` 20 m up and heartbeating once a
/// second, so its mode stays fresh however long the test takes.
async fn paused_in(rig: &Rig, id: u8, custom_mode: u32) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, custom_mode);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(HOME_LAT_E7));
    mode_seen(rig, id).await;
    pulse
}

async fn post_to(
    router: &axum::Router,
    id: u8,
    body: &'static str,
) -> (StatusCode, serde_json::Value) {
    let request = Request::post(format!("/api/ops/v1/vehicles/{id}/commands"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// The `outcome` of every audit row, in request order, once `count` rows closed. It waits as long
/// as that takes.
async fn outcomes(store: &Store, count: usize) -> Vec<serde_json::Value> {
    loop {
        let rows = store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT params_json FROM audit_events WHERE result != 'result_unknown'
                     ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap();
        if rows.len() >= count {
            return rows
                .iter()
                .map(|row| {
                    serde_json::from_str::<serde_json::Value>(row).unwrap()["outcome"].clone()
                })
                .collect();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// #125, S16. Both frames accepted: one 200 and one audit row, confirmed by the ACK.
#[tokio::test]
async fn a11_two_frame_start_answers_once() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let (router, store) = command_api(&dir, commander(&rig, &link, None)).await;
    let _pulse = paused_in(&rig, 1, BRAKE).await;

    let (status, body) = post_to(&router, 1, r#"{"verb":"mission_start"}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["confirmed_by"], "ack", "{body}");
    let commands: Vec<MavCmd> = link
        .messages()
        .iter()
        .map(|message| match message {
            MavMessage::COMMAND_LONG(c) => c.command,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        commands,
        [
            MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT,
            MavCmd::MAV_CMD_MISSION_START
        ]
    );
    assert_eq!(
        outcomes(&store, 1).await,
        [serde_json::json!({"confirmed_by": "ack"})]
    );
    let rows: i64 = store
        .read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM audit_events", [], |row| row.get(0))
                .map_err(simi_store::StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(rows, 1, "one audit row for the request");
}

/// #125, S19. `params.stage` is there exactly when the item frame may have gone out to the
/// vehicle, and names the frame the error is about. The audit row keeps the same params.
#[tokio::test]
async fn a11_stage_only_when_the_item_frame_may_have_gone_out() {
    use ops_api::{LinkUnavailable, SendError, VehicleResult};
    use serde_json::json;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{
        HEARTBEAT_DATA, MavAutopilot, MavModeFlag, MavType,
    };

    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (router, store) = command_api(&dir, commander.clone()).await;
    let _paused = paused_in(&rig, 1, BRAKE).await;
    let _flying_its_mission = paused_in(&rig, 2, AUTO).await;
    rig.identity(3, IdentityState::Ok);
    let no_custom_mode = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode: BRAKE,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        base_mode: MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED,
        ..HEARTBEAT_DATA::DEFAULT
    });
    let beating = tokio::spawn({
        let frames = rig.frames.clone();
        async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(1));
            loop {
                ticks.tick().await;
                let _ = frames.send(frame(L1, 3, 1, no_custom_mode.clone()));
            }
        }
    });
    mode_seen(&rig, 3).await;

    let start = r#"{"verb":"mission_start"}"#;
    let link_error = |error| Some(Err(error));
    let mut expected = Vec::new();
    let mut check = |case: &str,
                     (status, body): (StatusCode, serde_json::Value),
                     want: (StatusCode, &str, serde_json::Value)| {
        assert_eq!(status, want.0, "{case}: {body}");
        assert_eq!(body["code"], want.1, "{case}: {body}");
        assert_eq!(body["params"], want.2, "{case}: {body}");
        expected.push(if want.2 == json!({}) {
            json!({"code": want.1})
        } else {
            json!({"code": want.1, "params": want.2})
        });
    };

    check(
        "refused before any frame: a later item",
        post_to(&router, 1, r#"{"verb":"mission_start","first_item":2}"#).await,
        (
            StatusCode::BAD_REQUEST,
            "invalid_param",
            json!({"field": "first_item"}),
        ),
    );
    check(
        "refused before any frame: flying its mission",
        post_to(&router, 2, start).await,
        (
            StatusCode::CONFLICT,
            "vehicle_in_mission_mode",
            json!({"mode": "AUTO"}),
        ),
    );
    check(
        "refused before any frame: a mode that means nothing",
        post_to(&router, 3, start).await,
        (
            StatusCode::CONFLICT,
            "observation_unknown",
            json!({"field": "mode"}),
        ),
    );

    link.answer(link_error(SendError::LinkUnavailable(
        LinkUnavailable::Congested,
    )));
    check(
        "the link refused the item frame before queuing it",
        post_to(&router, 1, start).await,
        (StatusCode::SERVICE_UNAVAILABLE, "link_congested", json!({})),
    );
    link.answer(link_error(SendError::NoAck));
    check(
        "the item frame's ACK was lost",
        post_to(&router, 1, start).await,
        (
            StatusCode::GATEWAY_TIMEOUT,
            "ack_timeout",
            json!({"stage": "set_current"}),
        ),
    );
    link.answer(link_error(SendError::VehicleRejected(
        VehicleResult::Denied,
    )));
    check(
        "the vehicle refused the item frame",
        post_to(&router, 1, start).await,
        (
            StatusCode::CONFLICT,
            "vehicle_rejected",
            json!({"result": "denied", "stage": "set_current"}),
        ),
    );
    link.answer(link_error(SendError::LinkUnavailable(
        LinkUnavailable::IdentityConflict,
    )));
    check(
        "a second device ended the item frame on the wire",
        post_to(&router, 1, start).await,
        (
            StatusCode::CONFLICT,
            "vehicle_identity_conflict",
            json!({"stage": "set_current"}),
        ),
    );
    link.answer(Some(Ok(())));
    link.answer(link_error(SendError::NoAck));
    check(
        "the start frame's ACK was lost",
        post_to(&router, 1, start).await,
        (
            StatusCode::GATEWAY_TIMEOUT,
            "ack_timeout",
            json!({"stage": "start"}),
        ),
    );
    link.answer(Some(Ok(())));
    link.answer(link_error(SendError::LinkUnavailable(
        LinkUnavailable::Congested,
    )));
    check(
        "the link refused the start frame",
        post_to(&router, 1, start).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "link_congested",
            json!({"stage": "start"}),
        ),
    );

    let item = link.answer_held(Some(Ok(())));
    let queued = link.sent().len();
    let overtaken = tokio::spawn({
        let router = router.clone();
        async move { post_to(&router, 1, start).await }
    });
    link.until_queued(queued + 1).await;
    commander
        .issue(sysid(1), Command::Rtl, CommandSource::Operator)
        .await
        .unwrap();
    item.release();
    check(
        "a return came between the frames",
        overtaken.await.unwrap(),
        (StatusCode::CONFLICT, "overtaken", json!({"stage": "start"})),
    );

    beating.abort();
    assert_eq!(outcomes(&store, expected.len()).await, expected);
}
