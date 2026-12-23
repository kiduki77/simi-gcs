//! G4-31 4D separation (spec MIS-46): plans spread over time with the flight model, the moments two
//! vehicles come closer than the minimum, and the start delays and altitude layers that clear
//! them.
//!
//! Expected times come from the flight model's 3 m/s climb, 1.5 m/s descent and 2 m/s²
//! acceleration. Two vehicles at 10 m/s whose straight paths cross at right angles, one `d`
//! seconds after the other, come no closer than `10 d / √2` metres.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use design_api::read_design;
use ops_mission::endurance::estimate;
use ops_mission::http::{FenceSource, MissionFirmware};
use ops_mission::plan::PlanPoint;
use ops_mission::separation::{SeparationMinimum, separation};
use ops_mission::separation_4d::{
    LegTiming, MAX_LEGS, NotTimed, Refusal, Suggestion, Timeline, conflicts_4d, suggest, timelines,
};
use ops_mission::validate::PlanFences;
use ops_mission::{MissionPlan, PlanIssueCode, expand};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_mavlink::Firmware;
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: LonLat = LonLat {
    lon: 127.44,
    lat: 37.5,
};
const MIN_H: f64 = 30.0;
const MIN_V: f64 = 15.0;
/// Climb to 40 m, then 5 s speeding up over 25 m, then 375 m at 10 m/s to the crossing.
const CROSSING_S: f64 = 40.0 / 3.0 + 5.0 + 37.5;

/// `east` and `north` metres from the origin on the UTM-K grid.
fn p(east: f64, north: f64) -> PlanPoint {
    let o = to_utmk(ORIGIN);
    let ll = from_utmk(Utmk {
        x: o.x + east,
        y: o.y + north,
    });
    PlanPoint {
        lat_deg: ll.lat,
        lon_deg: ll.lon,
    }
}

fn at(point: PlanPoint) -> Value {
    json!({ "lat_deg": point.lat_deg, "lon_deg": point.lon_deg })
}

fn relative(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

fn takeoff(alt_m: f64) -> Value {
    json!({ "id": "takeoff", "item": { "kind": "takeoff", "alt": relative(alt_m) } })
}

fn waypoint(id: &str, point: PlanPoint, alt_m: f64) -> Value {
    json!({ "id": id, "item": {
        "kind": "waypoint", "at": at(point), "alt": relative(alt_m), "hold_s": 0.0, "accept_radius_m": 0.0,
    } })
}

fn land() -> Value {
    json!({ "id": "land", "item": { "kind": "land" } })
}

fn plan_json(name: &str, steps: &[Value]) -> Value {
    json!({
        "version": 1, "name": name, "fences": [], "safety": {},
        "head": steps, "lanes": [], "tail": [],
    })
}

fn plan(name: &str, steps: &[Value]) -> MissionPlan {
    serde_json::from_value(plan_json(name, steps)).expect("a v1 plan")
}

/// West to east along the origin's row, at `alt_m`, from a launch 400 m west. The first waypoint
/// is over the launch, so leg separation sees the whole leg and the timeline does not slow there.
fn eastbound(alt_m: f64) -> MissionPlan {
    plan(
        "east",
        &[
            takeoff(alt_m),
            waypoint("w", p(-400.0, 0.0), alt_m),
            waypoint("e", p(400.0, 0.0), alt_m),
            land(),
        ],
    )
}

/// South to north along the origin's column, at `alt_m`, from a launch 400 m south.
fn northbound(alt_m: f64) -> MissionPlan {
    plan(
        "north",
        &[
            takeoff(alt_m),
            waypoint("s", p(0.0, -400.0), alt_m),
            waypoint("n", p(0.0, 400.0), alt_m),
            land(),
        ],
    )
}

fn leg(plan: usize, launch: PlanPoint, start_s: f64) -> LegTiming {
    LegTiming {
        plan,
        lane: None,
        firmware: MissionFirmware::Ardupilot,
        launch,
        speed_mps: 10.0,
        start_s,
    }
}

/// The eastbound vehicle leaves at 0 s, the northbound one at `north_start_s`. They cross at the
/// origin.
fn crossing(north_start_s: f64, north_alt_m: f64) -> Vec<Timeline> {
    timelines(
        &[eastbound(40.0), northbound(north_alt_m)],
        &[
            leg(0, p(-400.0, 0.0), 0.0),
            leg(1, p(0.0, -400.0), north_start_s),
        ],
    )
    .expect("both legs are timed")
}

#[test]
fn crossing_paths_conflict_only_when_simultaneous() {
    let together = conflicts_4d(&crossing(0.0, 40.0), MIN_H, MIN_V);
    let [conflict] = together.as_slice() else {
        panic!("one conflict at the crossing: {together:?}")
    };
    assert_eq!(conflict.lanes, [0, 1]);
    assert!(
        (conflict.t_s - CROSSING_S).abs() < 0.1,
        "closest at the crossing, {} s",
        conflict.t_s
    );
    assert!(conflict.distance_m < 0.5, "{}", conflict.distance_m);
    assert_eq!(conflict.vertical_m, 0.0);
    assert!(conflict.from_s < conflict.t_s && conflict.t_s < conflict.to_s);

    let two_seconds_apart = conflicts_4d(&crossing(2.0, 40.0), MIN_H, MIN_V);
    assert_eq!(
        two_seconds_apart.len(),
        1,
        "2 s apart they pass 14 m from each other"
    );

    let minutes_apart = conflicts_4d(&crossing(120.0, 40.0), MIN_H, MIN_V);
    assert!(
        minutes_apart.is_empty(),
        "the same paths flown two minutes apart never meet: {minutes_apart:?}"
    );
    let legs = separation(
        &[eastbound(40.0), northbound(40.0)],
        SeparationMinimum::default(),
    )
    .unwrap();
    assert!(
        legs.approaches[0].conflict,
        "leg separation still reports the crossing without time"
    );
}

#[test]
fn start_delay_clears_conflict() {
    let suggestions = suggest(&crossing(0.0, 40.0), MIN_H, MIN_V);
    let delay = suggestions
        .iter()
        .find_map(|suggestion| match suggestion {
            Suggestion::StartDelay { lane, s } => Some((*lane, *s)),
            Suggestion::AltitudeLayer { .. } => None,
        })
        .expect("a start delay is suggested");
    assert_eq!(
        delay,
        (1, 5),
        "the later lane waits the fewest whole seconds that clear 30 m"
    );
    assert!(conflicts_4d(&crossing(5.0, 40.0), MIN_H, MIN_V).is_empty());
    assert!(
        !conflicts_4d(&crossing(4.0, 40.0), MIN_H, MIN_V).is_empty(),
        "one second less still meets"
    );
}

#[test]
fn altitude_layer_clears_conflict() {
    let suggestions = suggest(&crossing(0.0, 40.0), MIN_H, MIN_V);
    let layer = suggestions
        .iter()
        .find_map(|suggestion| match suggestion {
            Suggestion::AltitudeLayer { lane, alt_m } => Some((*lane, *alt_m)),
            Suggestion::StartDelay { .. } => None,
        })
        .expect("an altitude layer is suggested");
    assert_eq!(layer, (1, 55.0), "15 m above the 40 m it meets");
    assert!(conflicts_4d(&crossing(0.0, 55.0), MIN_H, MIN_V).is_empty());
}

#[test]
fn no_conflict_no_suggestion() {
    let apart = crossing(120.0, 40.0);
    assert!(suggest(&apart, MIN_H, MIN_V).is_empty());
}

#[test]
fn a_hold_keeps_the_vehicle_where_it_waits() {
    let hover = plan(
        "hover",
        &[
            takeoff(40.0),
            json!({ "id": "wait", "item": {
                "kind": "loiter_time", "at": at(p(0.0, 0.0)), "alt": relative(40.0), "time_s": 300.0,
            } }),
            land(),
        ],
    );
    let passing = timelines(
        &[hover, northbound(40.0)],
        &[leg(0, p(-400.0, 0.0), 0.0), leg(1, p(0.0, -400.0), 120.0)],
    )
    .unwrap();
    let conflicts = conflicts_4d(&passing, MIN_H, MIN_V);
    assert_eq!(
        conflicts.len(),
        1,
        "the hovering vehicle is still over the crossing when the other passes"
    );
}

#[test]
fn vehicles_on_the_ground_are_not_in_the_air() {
    let line = timelines(
        &[eastbound(40.0), eastbound(40.0)],
        &[leg(0, p(-400.0, 0.0), 0.0), leg(1, p(-400.0, 0.0), 600.0)],
    )
    .unwrap();
    assert!(
        conflicts_4d(&line, MIN_H, MIN_V).is_empty(),
        "the second leaves the same pad after the first has landed"
    );
    let first = &line[0];
    let last = first.samples.last().unwrap();
    assert_eq!(first.samples[0].t_s, 0.0);
    assert_eq!(first.samples[0].alt_m, 0.0);
    assert_eq!(last.alt_m, 0.0);
    let flight_s = CROSSING_S + 37.5 + 5.0 + 40.0 / 1.5;
    assert!(
        (last.t_s - flight_s).abs() < 0.01,
        "slows down to land at the last waypoint: {} s",
        last.t_s
    );
    assert_eq!(line[1].samples[0].t_s, 600.0);
}

#[test]
fn timeline_lasts_as_long_as_the_endurance_estimate() {
    let steps = [
        takeoff(30.0),
        json!({ "id": "speed", "item": { "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": 7.0 } }),
        waypoint("a", p(300.0, 0.0), 30.0),
        waypoint("b", p(300.0, 200.0), 45.0),
        waypoint("c", p(100.0, 250.0), 45.0),
        json!({ "id": "rtl", "item": { "kind": "rtl" } }),
    ];
    let launch = p(0.0, 0.0);
    let mission = plan("route", &steps);
    let [timed] = timelines(std::slice::from_ref(&mission), &[leg(0, launch, 0.0)])
        .unwrap()
        .try_into()
        .unwrap();
    let bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../design-api/tests/fixtures/quad_x.simidesign"
    ))
    .unwrap();
    let design = read_design(&bytes).unwrap().design().clone();
    let ordered = expand(&mission, Firmware::ArduPilot, None, launch).unwrap();
    let flight_s = estimate(&ordered, &design, None).unwrap().flight_s;
    let last = timed.samples.last().unwrap();
    assert!(
        (last.t_s - flight_s).abs() < 1e-6,
        "{} against {flight_s}",
        last.t_s
    );
    assert!(
        timed.samples.windows(2).all(|w| w[0].t_s <= w[1].t_s),
        "samples run forward in time"
    );
}

fn refusal(plans: &[MissionPlan], legs: &[LegTiming]) -> Refusal {
    timelines(plans, legs).expect_err("refused")
}

#[test]
fn legs_that_cannot_be_timed_say_why() {
    let endless = plan(
        "endless",
        &[
            takeoff(40.0),
            json!({ "id": "stay", "item": { "kind": "loiter_unlimited", "at": at(p(0.0, 0.0)), "alt": relative(40.0) } }),
        ],
    );
    assert!(matches!(
        refusal(
            &[eastbound(40.0), endless],
            &[leg(0, p(-400.0, 0.0), 0.0), leg(1, p(0.0, 0.0), 0.0)]
        ),
        Refusal::NotTimed {
            leg: 1,
            reason: NotTimed::Endless { .. }
        }
    ));

    let amsl = plan(
        "amsl",
        &[
            takeoff(40.0),
            json!({ "id": "w", "item": {
                "kind": "waypoint", "at": at(p(100.0, 0.0)), "alt": { "m": 200.0, "frame": "amsl" },
                "hold_s": 0.0, "accept_radius_m": 0.0,
            } }),
            land(),
        ],
    );
    assert!(matches!(
        refusal(&[amsl], &[leg(0, p(0.0, 0.0), 0.0)]),
        Refusal::NotTimed {
            leg: 0,
            reason: NotTimed::AltitudeNotRelative { .. }
        }
    ));
}

#[test]
fn requests_out_of_bounds_are_rejected_with_the_issue() {
    let code = |refusal: Refusal| match refusal {
        Refusal::Rejected { leg, issues } => (leg, issues[0].code),
        other => panic!("{other:?}"),
    };
    let mut lane = leg(0, p(-400.0, 0.0), 0.0);
    lane.lane = Some("missing".into());
    assert_eq!(
        code(refusal(&[eastbound(40.0)], &[lane])),
        (Some(0), PlanIssueCode::UnknownLane)
    );
    assert_eq!(
        code(refusal(&[eastbound(40.0)], &[leg(1, p(0.0, 0.0), 0.0)])),
        (Some(0), PlanIssueCode::ValueOutOfRange),
        "no plan 1"
    );
    for (speed_mps, start_s) in [(0.0, 0.0), (f64::NAN, 0.0), (10.0, -1.0)] {
        let mut bad = leg(0, p(-400.0, 0.0), start_s);
        bad.speed_mps = speed_mps;
        assert_eq!(
            code(refusal(&[eastbound(40.0)], &[bad])),
            (Some(0), PlanIssueCode::ValueOutOfRange)
        );
    }
    let many = vec![leg(0, p(-400.0, 0.0), 0.0); MAX_LEGS + 1];
    assert_eq!(
        code(refusal(&[eastbound(40.0)], &many)),
        (None, PlanIssueCode::TooManyItems)
    );
}

struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        _: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "kim".into(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct NoFences;

impl FenceSource for NoFences {
    fn plan_fences(&self) -> PlanFences {
        PlanFences::Loaded(Vec::new())
    }
}

async fn server() -> (Router, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(FakeAuth)))
        .nest("/api/ops/v1", ops_mission::http::routes(Arc::new(NoFences)))
        .into_parts();
    (router, dir)
}

async fn post(router: &Router, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/ops/v1/missions/separation-4d")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn leg_json(plan: usize, launch: PlanPoint, start_s: f64) -> Value {
    json!({
        "plan": plan, "lane": null, "firmware": "ardupilot", "launch": at(launch),
        "speed_mps": 10.0, "start_s": start_s,
    })
}

#[tokio::test]
async fn route_reports_conflicts_and_suggestions() {
    let (router, _dir) = server().await;
    let plans = json!([
        serde_json::to_value(eastbound(40.0)).unwrap(),
        serde_json::to_value(northbound(40.0)).unwrap(),
    ]);
    let (status, body) = post(
        &router,
        json!({
            "plans": plans,
            "legs": [leg_json(0, p(-400.0, 0.0), 0.0), leg_json(1, p(0.0, -400.0), 0.0)],
            "minimum": null,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "measured");
    assert_eq!(
        body["minimum"],
        json!({ "horizontal_m": 30.0, "vertical_m": 15.0 })
    );
    assert_eq!(body["timelines"].as_array().unwrap().len(), 2);
    assert_eq!(body["timelines"][1]["lane"]["name"], "north");
    assert_eq!(body["conflicts"][0]["lanes"], json!([0, 1]));
    assert_eq!(
        body["suggestions"][0],
        json!({ "kind": "start_delay", "lane": 1, "s": 5 })
    );

    let (status, body) = post(
        &router,
        json!({
            "plans": plans,
            "legs": [leg_json(0, p(-400.0, 0.0), 0.0), leg_json(1, p(0.0, -400.0), 5.0)],
            "minimum": null,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["conflicts"], json!([]));
    assert_eq!(body["suggestions"], json!([]));

    let (status, body) = post(
        &router,
        json!({ "plans": plans, "legs": [leg_json(3, p(0.0, 0.0), 0.0)], "minimum": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "rejected");
    assert_eq!(body["leg"], 0);
    assert_eq!(body["issues"][0]["code"], "value_out_of_range");
}
