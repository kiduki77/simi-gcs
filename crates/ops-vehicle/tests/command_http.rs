//! `POST /api/ops/v1/vehicles/{sysid}/commands` through the HTTP gate: a request that does not
//! parse is still an input to the vehicle (spec A-5).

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
