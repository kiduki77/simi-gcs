//! G5-31 mission flight time and battery (spec MIS-33): the estimate against hand-computed values
//! for the shared design test file, the cases it refuses to judge, and the route.
//!
//! Hand values use the fixture's 10 Ah battery and 16.8 A hover current, and the flight model's
//! 3 m/s climb, 1.5 m/s descent and 2 m/s² acceleration.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use design_api::{ParamName, VehicleDesign, read_design};
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use ops_mission::endurance::{
    Basis, DesignUnavailable, EnduranceDesigns, NotJudged, SpeedSource, Warning, Wind, estimate,
    warning,
};
use ops_mission::plan::PlanPoint;
use ops_mission::{MissionPlan, OrderedMission, expand};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_mavlink::Firmware;
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const LAUNCH: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};
const CAPACITY_AS: f64 = 10.0 * 3600.0;
const HOVER_A: f64 = 16.8;

fn design() -> VehicleDesign {
    let bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../design-api/tests/fixtures/quad_x.simidesign"
    ))
    .unwrap();
    read_design(&bytes).unwrap().design().clone()
}

fn reserve_after(flight_s: f64) -> f64 {
    100.0 * (1.0 - flight_s * HOVER_A / CAPACITY_AS)
}

/// `metres` east of the launch on the UTM-K grid.
fn east(metres: f64) -> PlanPoint {
    let home = to_utmk(LonLat {
        lon: LAUNCH.lon_deg,
        lat: LAUNCH.lat_deg,
    });
    let p = from_utmk(Utmk {
        x: home.x + metres,
        y: home.y,
    });
    PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

fn at(point: PlanPoint) -> Value {
    json!({ "lat_deg": point.lat_deg, "lon_deg": point.lon_deg })
}

fn relative(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

fn step(id: &str, item: &Value) -> Value {
    json!({ "id": id, "item": item })
}

fn takeoff() -> Value {
    step(
        "takeoff",
        &json!({ "kind": "takeoff", "alt": relative(30.0) }),
    )
}

fn speed(mps: f64) -> Value {
    step(
        "speed",
        &json!({ "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": mps }),
    )
}

fn waypoint(id: &str, point: PlanPoint) -> Value {
    step(
        id,
        &json!({ "kind": "waypoint", "at": at(point), "alt": relative(30.0), "hold_s": 0.0, "accept_radius_m": 0.0 }),
    )
}

fn hover(time_s: f64) -> Value {
    step(
        "hold",
        &json!({ "kind": "loiter_time", "at": at(LAUNCH), "alt": relative(30.0), "time_s": time_s }),
    )
}

fn land() -> Value {
    step("land", &json!({ "kind": "land" }))
}

fn rtl() -> Value {
    step("home", &json!({ "kind": "rtl" }))
}

fn plan_json(steps: &[Value], safety: &Value) -> Value {
    json!({
        "version": 1, "name": "endurance", "fences": [], "safety": safety,
        "head": steps, "lanes": [], "tail": [],
    })
}

fn plan(steps: &[Value]) -> MissionPlan {
    serde_json::from_value(plan_json(steps, &json!({}))).expect("a v1 plan")
}

fn mission(steps: &[Value]) -> OrderedMission {
    expand(&plan(steps), Firmware::ArduPilot, None, LAUNCH).expect("the plan expands")
}

fn route() -> Vec<Value> {
    vec![takeoff(), speed(10.0), waypoint("far", east(1000.0)), rtl()]
}

fn close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance * expected.abs(),
        "{actual} is not within {tolerance} of {expected}"
    );
}

#[test]
fn endurance_hover_case() {
    let estimate = estimate(
        &mission(&[takeoff(), hover(600.0), land()]),
        &design(),
        None,
    )
    .expect("the fixture is judged");
    // 30 m up at 3 m/s, 600 s held, 30 m down at 1.5 m/s.
    let flight_s = 10.0 + 600.0 + 20.0;
    close(estimate.flight_s, flight_s, 0.05);
    close(estimate.reserve_pct, reserve_after(flight_s), 0.05);
    assert!((estimate.reserve_pct - 70.6).abs() < 0.5, "{estimate:?}");
}

#[test]
fn route_counts_acceleration_and_the_way_home() {
    let estimate = estimate(&mission(&route()), &design(), None).unwrap();
    // 1000 m from rest to rest at 10 m/s and 2 m/s²: 5 s up to speed, 5 s down, 95 s between.
    close(estimate.flight_s, 10.0 + 105.0 + 105.0 + 20.0, 0.001);
    close(estimate.reserve_pct, reserve_after(240.0), 0.001);
    assert_eq!(estimate.vehicle_speed.source, SpeedSource::FirmwareDefault);
}

#[test]
fn waypoints_on_a_line_are_flown_through_without_stopping() {
    let through = [
        takeoff(),
        speed(10.0),
        waypoint("half", east(500.0)),
        waypoint("far", east(1000.0)),
        rtl(),
    ];
    close(
        estimate_with(&through, None),
        10.0 + 105.0 + 105.0 + 20.0,
        0.001,
    );
}

#[test]
fn wind_slows_the_headwind_leg_more_than_it_speeds_the_other() {
    let from_east = Wind::new(5.0, 90.0).unwrap();
    let estimate = estimate(&mission(&route()), &design(), Some(from_east)).unwrap();
    // Out at 10 - 5 m/s over the ground, back at 10 + 5.
    close(
        estimate.flight_s,
        10.0 + 105.0 * 2.0 + 105.0 * 10.0 / 15.0 + 20.0,
        0.001,
    );
    let across = estimate_with(&route(), Wind::new(5.0, 0.0));
    // A crosswind leaves sqrt(10² - 5²) along the track both ways.
    let factor = 10.0 / (100.0f64 - 25.0).sqrt();
    close(across, 10.0 + 210.0 * factor + 20.0, 0.001);
}

fn estimate_with(steps: &[Value], wind: Option<Wind>) -> f64 {
    estimate(&mission(steps), &design(), wind).unwrap().flight_s
}

#[test]
fn wind_the_vehicle_cannot_fly_against_is_not_judged() {
    let wind = Wind::new(10.0, 90.0);
    assert!(matches!(
        estimate(&mission(&route()), &design(), wind),
        Err(NotJudged::WindExceedsSpeed { .. })
    ));
}

#[test]
fn wind_out_of_range_is_not_a_wind() {
    assert!(Wind::new(30.0, 359.9).is_some());
    for (speed, from) in [(-1.0, 0.0), (30.1, 0.0), (5.0, 360.0), (f64::NAN, 0.0)] {
        assert!(Wind::new(speed, from).is_none(), "{speed} {from}");
    }
    assert!(serde_json::from_value::<Wind>(json!({ "speed_mps": 31, "from_deg": 0 })).is_err());
}

#[test]
fn speed_comes_from_the_mission_then_the_design_then_the_firmware() {
    let mut design = design();
    design
        .params
        .ardupilot
        .insert(ParamName::parse("WPNAV_SPEED").unwrap(), 500.0);
    let unset = vec![takeoff(), waypoint("far", east(1000.0)), rtl()];
    let estimate = estimate(&mission(&unset), &design, None).unwrap();
    assert_eq!(estimate.vehicle_speed.source, SpeedSource::Design);
    close(estimate.vehicle_speed.mps, 5.0, 1e-9);
    // 1000 m at 5 m/s: 2.5 s up to speed, 2.5 s down, 197.5 s between.
    close(estimate.flight_s, 10.0 + 2.0 * 202.5 + 20.0, 0.001);

    let px4 = expand(&plan(&unset), Firmware::Px4, None, LAUNCH).unwrap();
    let estimate = ops_mission::endurance::estimate(&px4, &self::design(), None).unwrap();
    assert_eq!(estimate.vehicle_speed.source, SpeedSource::FirmwareDefault);
    close(estimate.vehicle_speed.mps, 5.0, 1e-9);
}

#[test]
fn jumps_fly_their_section_again_as_often_as_they_repeat() {
    let looped = vec![
        takeoff(),
        hover(60.0),
        step(
            "again",
            &json!({ "kind": "jump", "target": "hold", "repeat": 2 }),
        ),
        land(),
    ];
    close(
        estimate_with(&looped, None),
        10.0 + 3.0 * 60.0 + 20.0,
        0.001,
    );
}

#[test]
fn a_mission_that_never_ends_is_not_judged() {
    let forever = vec![
        takeoff(),
        step(
            "stay",
            &json!({ "kind": "loiter_unlimited", "at": at(LAUNCH), "alt": relative(30.0) }),
        ),
    ];
    assert!(matches!(
        estimate(&mission(&forever), &design(), None),
        Err(NotJudged::Endless { item: 1 })
    ));
}

#[test]
fn altitudes_not_above_home_are_not_judged() {
    let amsl = vec![
        takeoff(),
        step(
            "high",
            &json!({ "kind": "waypoint", "at": at(east(100.0)), "alt": { "m": 150.0, "frame": "amsl" }, "hold_s": 0.0, "accept_radius_m": 0.0 }),
        ),
        rtl(),
    ];
    assert!(matches!(
        estimate(&mission(&amsl), &design(), None),
        Err(NotJudged::AltitudeNotRelative { item: 1 })
    ));
}

#[test]
fn a_design_without_the_values_is_not_judged() {
    let hovering = mission(&[takeoff(), hover(60.0), land()]);
    let judge = |change: &dyn Fn(&mut VehicleDesign)| {
        let mut design = design();
        change(&mut design);
        estimate(&hovering, &design, None).unwrap_err()
    };
    assert_eq!(judge(&|d| d.battery = None), NotJudged::BatteryUnknown);
    assert_eq!(
        judge(&|d| d.summary.hover_current_a = None),
        NotJudged::HoverCurrentUnknown
    );
    let battery_line = |d: &mut VehicleDesign| -> usize {
        d.parts
            .iter()
            .position(|line| Some(&line.part) == d.battery.as_ref())
            .unwrap()
    };
    assert_eq!(
        judge(&|d| {
            let line = battery_line(d);
            d.parts[line].quantity = 2;
        }),
        NotJudged::BatteryArrangementUnknown
    );
    assert_eq!(
        judge(&|d| {
            let line = battery_line(d);
            d.parts[line].entry.items.remove("capacity_ah");
        }),
        NotJudged::CapacityUnknown
    );
}

#[test]
fn basis_is_the_weakest_grade_of_the_values_used() {
    let hovering = mission(&[takeoff(), hover(60.0), land()]);
    // The summary's hover current carries no grade of its own: an estimate.
    assert_eq!(
        estimate(&hovering, &design(), None).unwrap().basis,
        Basis::Estimated
    );
    let mut graded = design();
    graded.values.insert(
        "hover_current_a".into(),
        json!({ "value": 16.8, "basis": "test_verified" }),
    );
    assert_eq!(
        estimate(&hovering, &graded, None).unwrap().basis,
        Basis::Datasheet
    );
}

#[test]
fn warnings_compare_the_landing_reserve_with_the_floor() {
    assert_eq!(warning(-0.1, 20.0), Some(Warning::Exhausted));
    assert_eq!(warning(19.9, 20.0), Some(Warning::BelowReserve));
    assert_eq!(warning(20.0, 20.0), None);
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

/// Sysid 1 has the fixture design, 2 has none, and 3 cannot be read.
struct Designs;

impl EnduranceDesigns for Designs {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesign>, DesignUnavailable>> {
        Box::pin(async move {
            match sysid.get() {
                1 => Ok(Some(design())),
                2 => Ok(None),
                _ => Err(DesignUnavailable),
            }
        })
    }
}

async fn server() -> (Router, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(FakeAuth)))
        .nest(
            "/api/ops/v1",
            ops_mission::endurance::routes(Arc::new(Designs)),
        )
        .into_parts();
    (router, dir)
}

async fn post(router: &Router, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/ops/v1/missions/endurance")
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

fn request(sysid: u8, steps: &[Value], safety: &Value) -> Value {
    json!({
        "plan": plan_json(steps, safety),
        "lane": null,
        "firmware": "ardupilot",
        "launch": at(LAUNCH),
        "sysid": sysid,
        "wind": null,
    })
}

#[tokio::test]
async fn route_estimates_for_the_vehicles_design_and_warns() {
    let (router, _dir) = server().await;
    let (status, body) = post(
        &router,
        request(1, &[takeoff(), hover(600.0), land()], &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "estimated");
    close(
        body["endurance"]["flight_s"].as_f64().unwrap(),
        630.0,
        0.001,
    );
    assert_eq!(body["endurance"]["basis"], "estimated");
    assert_eq!(body["reserve_floor_pct"], 20.0);
    assert_eq!(body["warning"], Value::Null);

    let long = vec![takeoff(), hover(3000.0), land()];
    let (_, body) = post(&router, request(1, &long, &json!({}))).await;
    assert_eq!(body["warning"], "exhausted", "{body}");

    let floor = json!({ "battery": { "min_percent": 50, "action": "rtl" } });
    let (_, body) = post(
        &router,
        request(1, &[takeoff(), hover(1200.0), land()], &floor),
    )
    .await;
    assert_eq!(body["reserve_floor_pct"], 50.0);
    assert_eq!(body["warning"], "below_reserve", "{body}");
}

#[tokio::test]
async fn route_says_why_it_did_not_judge() {
    let (router, _dir) = server().await;
    let hovering = || vec![takeoff(), hover(60.0), land()];
    let (status, body) = post(&router, request(2, &hovering(), &json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "outcome": "not_judged", "reason": "no_design" })
    );

    let (status, body) = post(&router, request(1, &[hover(60.0), land()], &json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["outcome"], "rejected", "{body}");
    assert!(!body["issues"].as_array().unwrap().is_empty());

    let (status, body) = post(&router, request(3, &hovering(), &json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    let (status, _) = post(&router, request(0, &hovering(), &json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut windy = request(1, &hovering(), &json!({}));
    windy["wind"] = json!({ "speed_mps": 40, "from_deg": 0 });
    let (status, _) = post(&router, windy).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}
