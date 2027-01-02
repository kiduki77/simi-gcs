//! issue-106 rows U1 to U7. A mission that ends in a return to launch is refused at upload when
//! the straight return from its last points to home crosses a ridge, on ArduCopter and PX4 alike.
//! With no return altitude in the plan the vehicle's own is judged; a vehicle that has none, or
//! reports one that is not a finite number, is refused before anything is written.
//!
//! The mission goes north, east, then south to the hill's latitude: the outbound path never nears
//! a hill at 127.50E, the straight return from `w2` to home crosses it.

mod safety_support;
mod upload_support;

use safety_support::{Vehicle, int, real};
use serde_json::{Value, json};
use upload_support::{
    Ground, HOME, POST_DEG, UploadRig, flat, ground, hill, hop, plan, refusal, request, takeoff,
    void_at, waypoint,
};

const W2: (f64, f64) = (37.5, 127.60);

/// `[TAKEOFF 30, w0, w1, w2, RTL]`, every point 50 m above home, with the safety profile `safety`.
fn around(safety: &Value) -> Value {
    plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.56, 127.44, 50.0, "relative"),
            waypoint("w1", 37.56, 127.60, 50.0, "relative"),
            waypoint("w2", W2.0, W2.1, 50.0, "relative"),
        ],
        "rtl",
        safety,
    )
}

fn planned_rtl_alt(m: f64) -> Value {
    json!({ "rtl_alt_m": m })
}

/// A hill `top_m` over the ground on the straight return from `w2` to home.
fn ridge(top_m: f64) -> Ground {
    ground(hill(37.5, 127.5, top_m, 0.02))
}

async fn upload(up: &UploadRig, plan: Value) -> (u16, Value) {
    let key = up.save(plan).await;
    up.upload(&request(&key, 1)).await
}

/// No safety value written, no mission transaction, no upload row.
async fn untouched(up: &UploadRig) {
    assert!(up.param_sets().is_empty(), "no safety value written");
    assert!(
        up.uploads.logical().is_empty(),
        "no mission transaction began"
    );
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
    assert!(up.records().await.is_empty(), "no upload row");
}

fn issues(body: &Value) -> &[Value] {
    body["params"]["issues"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// The issue of `code` on the RTL step toward home.
fn on_the_rtl_step<'a>(body: &'a Value, code: &str) -> Option<&'a Value> {
    issues(body).iter().find(|issue| {
        issue["code"] == code
            && issue["slot"] == json!({ "kind": "tail" })
            && issue["step_index"] == 0
            && issue["params"]["target"] == "home"
    })
}

fn refused_over_the_ridge(status: u16, body: &Value) {
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(body).0, "rtl_below_terrain", "{body}");
    assert!(
        on_the_rtl_step(body, "rtl_below_terrain").is_some(),
        "the return leg's refusal sits on the RTL step toward home: {body}"
    );
}

fn about(value: &Value, want: f64) -> bool {
    value.as_f64().is_some_and(|got| (got - want).abs() < 1e-6)
}

fn accepted(up: &UploadRig, status: u16, body: &Value) {
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        up.uploads.received().len(),
        1,
        "the vehicle got one mission"
    );
}

/// U1.
#[tokio::test]
async fn an_rtl_over_a_ridge_is_refused() {
    let up = UploadRig::new(Vehicle::ardupilot(), ridge(400.0)).await;

    let (status, body) = upload(&up, around(&planned_rtl_alt(40.0))).await;

    refused_over_the_ridge(status, &body);
    untouched(&up).await;
}

/// U2. The fixture's `RTL_CONE_ANG` 45 stays on.
#[tokio::test]
async fn a_px4_rtl_over_a_ridge_is_refused() {
    let vehicle = Vehicle::px4();
    assert_eq!(vehicle.held("RTL_CONE_ANG"), int(45));
    let up = UploadRig::new(vehicle, ridge(400.0)).await;

    let (status, body) = upload(&up, around(&planned_rtl_alt(40.0))).await;

    refused_over_the_ridge(status, &body);
    untouched(&up).await;
}

/// U3. A ridge 80 m over the ground: a return 60 m above home clips it, one 100 m above clears it.
#[tokio::test]
async fn the_vehicles_return_altitude_is_judged() {
    let mut centimetres = Vehicle::ardupilot();
    centimetres.put("RTL_ALT", int(6000));
    let mut metres = Vehicle::ardupilot_47();
    metres.put("RTL_ALT_M", real(60.0));
    for (case, vehicle) in [("RTL_ALT 6000 cm", centimetres), ("RTL_ALT_M 60 m", metres)] {
        let up = UploadRig::new(vehicle, ridge(80.0)).await;

        let (status, body) = upload(&up, around(&json!({}))).await;

        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(refusal(&body).0, "rtl_below_terrain", "{case}: {body}");
        assert!(
            about(&body["params"]["return_alt_m"], 60.0),
            "{case}: the vehicle's 60 m is judged: {body}"
        );
        let leg = on_the_rtl_step(&body, "rtl_below_terrain")
            .unwrap_or_else(|| panic!("{case}: the RTL step is refused: {body}"));
        assert!(
            about(&leg["params"]["return_alt_m"], 60.0),
            "{case}: the return leg flies the vehicle's 60 m: {body}"
        );
        untouched(&up).await;
    }

    let mut higher = Vehicle::ardupilot();
    higher.put("RTL_ALT", int(10_000));
    let up = UploadRig::new(higher, ridge(80.0)).await;
    let (status, body) = upload(&up, around(&json!({}))).await;
    accepted(&up, status, &body);
}

/// U4.
#[tokio::test]
async fn an_unknown_return_altitude_is_refused() {
    let mut ardupilot = Vehicle::ardupilot();
    ardupilot.params.remove("RTL_ALT");
    assert!(!ardupilot.params.contains_key("RTL_ALT_M"));
    let mut px4 = Vehicle::px4();
    px4.params.remove("RTL_RETURN_ALT");
    for (case, vehicle) in [("ArduCopter", ardupilot), ("PX4", px4)] {
        let up = UploadRig::new(vehicle, ground(flat)).await;

        let (status, body) = upload(&up, around(&json!({}))).await;

        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(refusal(&body).0, "safety_param_missing", "{case}: {body}");
        assert_eq!(body["params"]["field"], "rtl_alt", "{case}: {body}");
        untouched(&up).await;
    }
}

/// U5. The unknown posts lie on the straight return from `w2` to home, at least two posts from
/// home and from every stretch the mission flies.
#[tokio::test]
async fn unknown_ground_under_the_return_is_refused() {
    let void = (W2.0, 127.52);
    assert!((void.1 - HOME.lon_deg).abs() >= 2.0 * POST_DEG);
    assert!((void.1 - W2.1).abs() >= 2.0 * POST_DEG);
    assert!((37.56 - void.0).abs() >= 2.0 * POST_DEG);
    let up = UploadRig::new(Vehicle::ardupilot(), ground(void_at(void.0, void.1))).await;

    let (status, body) = upload(&up, around(&planned_rtl_alt(40.0))).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "terrain_unknown", "{body}");
    assert_eq!(body["params"]["target"], "home", "{body}");
    assert!(
        issues(&body)
            .iter()
            .any(|issue| issue["code"] == "terrain_unknown" && issue["params"]["target"] == "home"),
        "the return toward home is what is unknown: {body}"
    );
    assert!(
        up.uploads.logical().is_empty(),
        "no mission transaction began"
    );
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
}

/// U6.
#[tokio::test]
async fn a_refused_return_releases_the_vehicle() {
    let up = UploadRig::new(Vehicle::ardupilot(), ridge(400.0)).await;
    let (status, body) = upload(&up, around(&planned_rtl_alt(40.0))).await;
    refused_over_the_ridge(status, &body);

    let (status, body) = upload(&up, hop()).await;

    accepted(&up, status, &body);
}

/// U7.
#[tokio::test]
async fn a_non_finite_return_altitude_is_refused() {
    let mut nan_47 = Vehicle::ardupilot_47();
    nan_47.put("RTL_ALT_M", real(f32::NAN));
    let mut nan_px4 = Vehicle::px4();
    nan_px4.put("RTL_RETURN_ALT", real(f32::NAN));
    let mut infinite_47 = Vehicle::ardupilot_47();
    infinite_47.put("RTL_ALT_M", real(f32::INFINITY));
    let cases = [
        ("ArduCopter 4.7 NaN", nan_47, "RTL_ALT_M"),
        ("PX4 NaN", nan_px4, "RTL_RETURN_ALT"),
        ("ArduCopter 4.7 infinity", infinite_47, "RTL_ALT_M"),
    ];
    for (case, vehicle, name) in cases {
        let up = UploadRig::new(vehicle, ground(flat)).await;

        let (status, body) = upload(&up, around(&json!({}))).await;

        assert_eq!(status, 422, "{case}: {body}");
        assert_eq!(refusal(&body).0, "param_value_invalid", "{case}: {body}");
        assert_eq!(body["params"]["name"], name, "{case}: {body}");
        assert_eq!(body["params"]["reason"], "not_finite", "{case}: {body}");
        untouched(&up).await;

        let (status, body) = upload(&up, hop()).await;
        accepted(&up, status, &body);
    }
}
