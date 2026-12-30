//! G4-36 rows C1 to C6: the altitude limit on operator commands (spec appendix C-9). Takeoff,
//! goto and change_altitude above the limit are refused before anything is sent, and pass with an
//! approval number that the audit row keeps. Reading the limit never holds the vehicle's turn,
//! and the emergency verbs never read it.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use ops_api::IdentityState;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_store::Store;
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use support::*;

const HOME_LAT_E7: i32 = 375_000_000;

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

/// The command route over an issuer that reads its altitude limit from `altitude`, with the
/// audit store.
async fn route(
    dir: &TempDir,
    rig: &Rig,
    link: &FakeControl,
    altitude: &FakeAltitude,
) -> (axum::Router, Store) {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let commander = commander_altitude(rig, link, altitude);
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();
    (router, store)
}

/// Vehicle 1 flies 20 m above home in GUIDED, armed, with home and position known.
async fn airborne(rig: &Rig) {
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(
        L1,
        1,
        MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
            lat: HOME_LAT_E7,
            lon: 1_270_000_000,
            relative_alt: 20_000,
            hdg: 9_000,
            ..GLOBAL_POSITION_INT_DATA::DEFAULT
        }),
    );
    settle().await;
}

fn post(body: &str) -> Request<Body> {
    Request::post("/api/ops/v1/vehicles/1/commands")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn decoded(response: Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

async fn send(router: &axum::Router, body: &str) -> (StatusCode, serde_json::Value) {
    decoded(router.clone().oneshot(post(body)).await.unwrap()).await
}

async fn answer(
    request: JoinHandle<Result<Response, std::convert::Infallible>>,
) -> (StatusCode, serde_json::Value) {
    decoded(request.await.unwrap().unwrap()).await
}

/// The result and params of the first `count` closed audit rows, in id order. Waits for the
/// rows, which close on the store's own thread after the answer.
async fn closed_rows(store: &Store, count: usize) -> Vec<(String, serde_json::Value)> {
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
                .take(count)
                .map(|(result, params)| (result, serde_json::from_str(&params).unwrap()))
                .collect();
        }
        std::thread::sleep(Duration::from_millis(1));
        settle().await;
    }
}

fn verbs(link: &FakeControl) -> Vec<MavCmd> {
    link.sent()
        .iter()
        .map(|sent| sent.command.command())
        .collect()
}

fn goto(alt_m: f64) -> String {
    format!(r#"{{"verb":"goto","lat":37.5003,"lon":127.0,"alt_m":{alt_m}}}"#)
}

const PERMIT: &str = r#""altitude_permit":{"number":"2026-0142","note":"관제 협의 완료"}"#;

/// The body with the approval number added.
fn permitted(body: &str) -> String {
    format!("{},{PERMIT}}}", body.trim_end_matches('}'))
}

/// C1. A goto above the limit is refused with the limit and nothing is sent; with an approval
/// number it goes out at the asked altitude, and the audit row keeps the number.
#[tokio::test]
async fn command_altitude_above_limit_needs_permit() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(150);
    let (router, store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;

    let (status, body) = send(&router, &goto(200.0)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "altitude_above_limit", "{body}");
    assert_eq!(body["params"]["limit_m"], 150, "{body}");
    assert!(link.sent().is_empty(), "nothing goes out without a permit");

    let (status, body) = send(&router, &permitted(&goto(200.0))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let [MavMessage::COMMAND_INT(sent)] = &link.messages()[..] else {
        panic!("one goto, got {:?}", link.messages());
    };
    assert_eq!(sent.command, MavCmd::MAV_CMD_DO_REPOSITION);
    assert_eq!(sent.z, 200.0, "the asked altitude, not the limit");

    let rows = closed_rows(&store, 2).await;
    let (result, refused) = &rows[0];
    assert_eq!(result, "rejected");
    assert_eq!(
        refused["outcome"]["code"], "altitude_above_limit",
        "{refused}"
    );
    assert_eq!(refused["outcome"]["params"]["limit_m"], 150, "{refused}");
    assert_eq!(
        refused["outcome"]["limit_m"], 150,
        "the limit it was judged by"
    );
    let (result, passed) = &rows[1];
    assert_eq!(result, "accepted");
    let outcome = &passed["outcome"];
    assert_eq!(outcome["sysid"], 1, "{passed}");
    assert_eq!(outcome["alt_m"], 200.0, "{passed}");
    assert_eq!(outcome["limit_m"], 150, "{passed}");
    assert_eq!(
        outcome["altitude_permit"],
        serde_json::json!({"number": "2026-0142", "note": "관제 협의 완료"}),
        "{passed}"
    );
}

/// C2. Takeoff and change_altitude check the limit too: above it refused, at it sent.
#[tokio::test]
async fn every_altitude_verb_checks_limit() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(150);
    let (router, _store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;

    for (verb, frame) in [
        ("takeoff", MavCmd::MAV_CMD_NAV_TAKEOFF),
        ("change_altitude", MavCmd::MAV_CMD_DO_REPOSITION),
        ("goto", MavCmd::MAV_CMD_DO_REPOSITION),
    ] {
        let body = |alt_m: f64| match verb {
            "goto" => goto(alt_m),
            _ => format!(r#"{{"verb":"{verb}","alt_m":{alt_m}}}"#),
        };
        let before = link.sent().len();
        let (status, answer) = send(&router, &body(150.5)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{verb}: {answer}");
        assert_eq!(answer["code"], "altitude_above_limit", "{verb}: {answer}");
        assert_eq!(answer["params"]["limit_m"], 150, "{verb}: {answer}");
        assert_eq!(
            link.sent().len(),
            before,
            "{verb}: nothing sent above the limit"
        );

        let (status, answer) = send(&router, &body(150.0)).await;
        assert_eq!(status, StatusCode::OK, "{verb} at the limit: {answer}");
        assert_eq!(link.sent().len(), before + 1, "{verb}: sent at the limit");
        assert_eq!(verbs(&link).last(), Some(&frame), "{verb}");
    }
}

/// C3. A raised limit lets a higher goto through without a permit.
#[tokio::test]
async fn command_raised_limit_passes() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(400);
    let (router, store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;

    let (status, body) = send(&router, &goto(300.0)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(verbs(&link), [MavCmd::MAV_CMD_DO_REPOSITION]);
    let rows = closed_rows(&store, 1).await;
    assert_eq!(rows[0].1["outcome"]["limit_m"], 400, "{:?}", rows[0]);
}

/// C4. Unreadable settings refuse every altitude verb with `altitude_limit_unknown`, never a
/// made-up limit; a permit sends it and the audit row says no limit was known. Return, land,
/// mode change, pause, continue and speed change go out without reading the limit (spec A-26).
#[tokio::test]
async fn unreadable_limit_refuses_never_blocks_emergency() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::unreadable();
    let (router, store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;
    let _mission = rig.mission_reports(&link, 1, 5);
    settle().await;

    for body in [
        r#"{"verb":"takeoff","alt_m":30}"#.to_owned(),
        goto(30.0),
        r#"{"verb":"change_altitude","alt_m":30}"#.to_owned(),
    ] {
        let (status, answer) = send(&router, &body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}: {answer}");
        assert_eq!(answer["code"], "altitude_limit_unknown", "{body}: {answer}");
    }
    assert!(link.sent().is_empty(), "no altitude verb went out");

    let (status, answer) = send(&router, &permitted(&goto(30.0))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(verbs(&link), [MavCmd::MAV_CMD_DO_REPOSITION]);
    let rows = closed_rows(&store, 4).await;
    let outcome = &rows[3].1["outcome"];
    assert_eq!(rows[3].0, "accepted");
    assert!(
        outcome
            .get("limit_m")
            .is_some_and(serde_json::Value::is_null),
        "no limit was known: {outcome}"
    );
    assert_eq!(outcome["altitude_permit"]["number"], "2026-0142");

    let reads = altitude.reads();
    for body in [
        r#"{"verb":"rtl"}"#,
        r#"{"verb":"land"}"#,
        r#"{"verb":"set_mode","mode":"LOITER"}"#,
        r#"{"verb":"pause"}"#,
        r#"{"verb":"continue"}"#,
        r#"{"verb":"change_speed","mps":5}"#,
    ] {
        let before = link.sent().len();
        let (status, answer) = send(&router, body).await;
        assert_eq!(status, StatusCode::OK, "{body}: {answer}");
        assert_eq!(link.sent().len(), before + 1, "{body} went out");
    }
    assert_eq!(altitude.reads(), reads, "no emergency verb read the limit");
}

/// C5. Only an altitude verb takes a permit, and a bad number is refused by field. Nothing is
/// sent.
#[tokio::test]
async fn malformed_permit_refused() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(150);
    let (router, _store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;

    for body in [
        format!(r#"{{"verb":"land",{PERMIT}}}"#),
        format!(r#"{{"verb":"land_here","lat":37.5003,"lon":127.0,{PERMIT}}}"#),
    ] {
        let (status, answer) = send(&router, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(answer["code"], "invalid_command", "{body}: {answer}");
    }

    let long = "1".repeat(65);
    let note = "가".repeat(501);
    for (permit, field) in [
        (r#"{"number":""}"#.to_owned(), "altitude_permit.number"),
        (r#"{"number":"   "}"#.to_owned(), "altitude_permit.number"),
        (
            format!(r#"{{"number":"{long}"}}"#),
            "altitude_permit.number",
        ),
        (
            r#"{"number":"12\u0007"}"#.to_owned(),
            "altitude_permit.number",
        ),
        (
            r#"{"number":"12\u202e43"}"#.to_owned(),
            "altitude_permit.number",
        ),
        (
            format!(r#"{{"number":"2026-0142","note":"{note}"}}"#),
            "altitude_permit.note",
        ),
    ] {
        let body = format!(
            r#"{{"verb":"goto","lat":37.5003,"lon":127.0,"alt_m":200,"altitude_permit":{permit}}}"#
        );
        let (status, answer) = send(&router, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{permit}: {answer}");
        assert_eq!(answer["code"], "invalid_param", "{permit}: {answer}");
        assert_eq!(answer["params"]["field"], field, "{permit}: {answer}");
    }
    assert!(link.sent().is_empty(), "nothing went out");
}

/// C6. A takeoff waits in the limit read outside the vehicle's turn: a return to the same
/// vehicle goes to the link meanwhile, and the takeoff, overtaken, never goes out (spec A-19,
/// A-26).
#[tokio::test]
async fn limit_read_never_holds_the_turn() {
    let dir = TempDir::new().unwrap();
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(150);
    let (router, _store) = route(&dir, &rig, &link, &altitude).await;
    airborne(&rig).await;

    let read = altitude.hold();
    let takeoff = tokio::spawn(
        router
            .clone()
            .oneshot(post(r#"{"verb":"takeoff","alt_m":30}"#)),
    );
    settle().await;
    assert!(read.reached(), "the takeoff waits in the limit read");

    let rtl = tokio::spawn(router.clone().oneshot(post(r#"{"verb":"rtl"}"#)));
    for _ in 0..8 {
        settle().await;
    }
    assert_eq!(
        verbs(&link),
        [MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH],
        "the return went to the link while the takeoff read the limit"
    );
    let (status, body) = answer(rtl).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    read.release();
    let (status, body) = answer(takeoff).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "overtaken", "{body}");
    assert!(
        !verbs(&link).contains(&MavCmd::MAV_CMD_NAV_TAKEOFF),
        "the overtaken takeoff never went out: {:?}",
        verbs(&link)
    );
}
