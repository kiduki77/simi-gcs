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
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();
    let post = |body: &'static str| {
        Request::post("/api/ops/v1/vehicles/1/commands")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };

    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(LOITER, false));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let response = router
        .clone()
        .oneshot(post(r#"{"verb":"disarm"}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT, "already_disarmed");
    assert_eq!(link.stopped(), [sysid(1)]);
    assert!(link.sent().is_empty());

    let response = router
        .oneshot(post(r#"{"verb":"fly_away"}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(link.stopped(), [sysid(1), sysid(1)]);
}
