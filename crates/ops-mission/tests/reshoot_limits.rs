//! G4-34 reshoot rows the implementer owns: the 750 item budget, an unknown request, and the
//! decision bodies' own limits. The frozen rows are in `tests/reshoot.rs`.

mod building_support;
mod safety_support;
mod upload_support;

use std::sync::Arc;

use axum::Router;
use building_support::{FakeBuildings, at};
use ops_api::AltitudeLimit;
use ops_mission::http::FenceSource;
use ops_mission::reshoot::{Geoid, ReshootInputs, reshoots};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext};
use upload_support::{GROUND_M, Operator, PREFIX, UploadRig, call_router};

const REQUESTS: &str = "/api/ops/v1/reshoot-requests";
const N_M: f64 = 25.0;

struct FlatGeoid;

impl Geoid for FlatGeoid {
    fn undulation_m(&self, _: f64, _: f64) -> Option<f64> {
        Some(N_M)
    }
}

async fn rig() -> (UploadRig, Router) {
    let up = UploadRig::ardupilot().await;
    let inputs = ReshootInputs {
        terrain: up.ground.terrain.clone(),
        buildings: Arc::new(FakeBuildings::none_around()),
        spatial: up.spatial.clone(),
        spatial_host: Arc::clone(&up.api.spatial_host),
        fences: Arc::clone(&up.fences) as Arc<dyn FenceSource>,
        limit: Arc::clone(&up.limit) as Arc<dyn AltitudeLimit>,
        geoid: Arc::new(FlatGeoid),
    };
    let (intake, decisions) = reshoots(up.rig.store.clone(), inputs, up.library.clone());
    let router = Api::new(ApiContext::new(up.rig.store.clone(), Arc::new(Operator)))
        .nest(
            PREFIX,
            ops_mission::reshoot::http::routes(intake, decisions),
        )
        .into_parts()
        .0;
    up.keep_airspace(&[]).await;
    (up, router)
}

fn id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// Sixteen views 40 m over flat ground, from points 8 m around `(east_m, north_m)`.
fn target(name: &str, east_m: f64, north_m: f64) -> Value {
    let p = at(east_m, north_m);
    let ground = f64::from(GROUND_M);
    let views: Vec<Value> = (0..16)
        .map(|i| {
            let from = at(east_m, north_m + 8.0 - f64::from(i));
            json!({
                "position": { "lat": from.lat_deg, "lon": from.lon_deg, "h_ellipsoid_m": ground + 40.0 + N_M },
                "look": { "heading_deg": 0.0, "pitch_deg": -45.0 },
                "gsd_m_per_px": 0.01,
            })
        })
        .collect();
    let corner = |e: f64, n: f64| {
        let q = at(east_m + e, north_m + n);
        json!({ "lat": q.lat_deg, "lon": q.lon_deg })
    };
    json!({
        "id": name,
        "region": [corner(-10.0, -10.0), corner(10.0, -10.0), corner(10.0, 10.0), corner(-10.0, 10.0)],
        "centroid": { "lat": p.lat_deg, "lon": p.lon_deg, "h_ellipsoid_m": ground + N_M },
        "reason": { "kind": "few_views", "have": 1 },
        "confidence": 0.7,
        "min_new_views": 3,
        "stereo_angle_deg": [8.0, 60.0],
        "views": views,
        "strips": [],
    })
}

fn request(n: u32, targets: &[Value]) -> Value {
    json!({
        "id": id(n),
        "world": null,
        "capture": "cap-1",
        "round": 1,
        "created_at": 1_766_390_400_000_i64,
        "source": { "kind": "gcs_field", "gcs": "field-gcs", "sorties": [] },
        "analysis": ["geometry"],
        "budget": {
            "max_images": 100_000, "max_path_m": 100_000.0, "max_time_s": 100_000.0,
            "alt_agl_m": [20.0, 150.0],
        },
        "basis": {
            "camera": {
                "label": "M3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
                "focal_length_mm": 12.3, "image_width_px": 5280, "image_height_px": 3956,
            },
            "exposure": { "shutter_max_s": 0.002, "iso_max": 800 },
            "targets": {
                "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.7, "min_views": 3,
                "stereo_angle_deg": [8.0, 60.0],
            },
        },
        "targets": targets,
    })
}

#[tokio::test]
async fn past_750_items_a_target_drops_over_budget() {
    let (_up, router) = rig().await;
    // Each target expands to 16 passes of 5 items; with the takeoff and the return, nine fit.
    let targets: Vec<Value> = (0..10)
        .map(|n| target(&format!("t{n}"), 0.0, 60.0 * f64::from(n)))
        .collect();
    let (status, answer) =
        call_router(&router, "POST", REQUESTS, Some(&request(1, &targets))).await;
    assert_eq!(status, 201, "{answer}");
    let plan = &answer["plan"];
    assert_eq!(plan["kept"].as_array().unwrap().len(), 9, "{plan}");
    assert_eq!(
        plan["dropped"],
        json!([{ "target": "t9", "reason": "over_budget", "params": { "limit": "items" } }])
    );
    let mission: ops_mission::MissionPlan =
        serde_json::from_value(plan["mission"].clone()).unwrap();
    let issues = ops_mission::validate(&mission, &ops_mission::Checks::default());
    assert!(issues.is_empty(), "{issues:?}");
}

#[tokio::test]
async fn unknown_request_is_not_found() {
    let (_up, router) = rig().await;
    for path in [
        format!("{REQUESTS}/{}/plan", id(7)),
        format!("{REQUESTS}/not-a-uuid/plan"),
    ] {
        let (status, body) = call_router(&router, "GET", &path, None).await;
        assert_eq!(status, 404, "{path}: {body}");
        assert_eq!(body["code"], "unknown_reshoot_request");
    }
    let (status, body) = call_router(
        &router,
        "POST",
        &format!("{REQUESTS}/{}/approve", id(7)),
        Some(&json!({ "sysid": 1, "accepted": ["t0"] })),
    )
    .await;
    assert_eq!(status, 404, "{body}");
}

#[tokio::test]
async fn decision_bodies_are_checked_before_anything_is_stored() {
    let (up, router) = rig().await;
    let (status, _) = call_router(
        &router,
        "POST",
        REQUESTS,
        Some(&request(1, &[target("t0", 0.0, 0.0)])),
    )
    .await;
    assert_eq!(status, 201);
    let approve = format!("{REQUESTS}/{}/approve", id(1));
    let reject = format!("{REQUESTS}/{}/reject", id(1));

    let long = "x".repeat(501);
    let (status, body) = call_router(
        &router,
        "POST",
        &approve,
        Some(&json!({ "sysid": 1, "accepted": ["t0"], "note": long })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "invalid_approval");
    assert_eq!(body["params"]["field"], "note");

    let (status, body) = call_router(
        &router,
        "POST",
        &approve,
        Some(&json!({ "sysid": 1, "accepted": ["t0"], "altitude_permit": { "number": " " } })),
    )
    .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "invalid_permit");
    assert_eq!(body["params"]["field"], "altitude_permit.number");

    let (status, body) =
        call_router(&router, "POST", &reject, Some(&json!({ "note": long }))).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "invalid_rejection");
    let (status, body) = call_router(&router, "POST", &reject, Some(&json!({ "why": "no" }))).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "invalid_rejection");

    assert!(up.audits("ops.mission.reshoot_approve").await.is_empty());
    assert!(up.audits("ops.mission.reshoot_reject").await.is_empty());
    assert!(up.library.list().await.unwrap().is_empty());
    let (status, _) =
        call_router(&router, "GET", &format!("{REQUESTS}/{}/plan", id(1)), None).await;
    assert_eq!(status, 200, "still undecided");
}

#[tokio::test]
async fn the_mission_lands_where_it_took_off() {
    let (_up, router) = rig().await;
    let (_, answer) = call_router(
        &router,
        "POST",
        REQUESTS,
        Some(&request(1, &[target("t0", 0.0, 0.0)])),
    )
    .await;
    let mission = &answer["plan"]["mission"];
    assert_eq!(mission["head"][0]["item"]["kind"], "takeoff");
    assert_eq!(
        mission["head"][0]["item"]["alt"],
        json!({ "m": 20.0, "frame": "relative" })
    );
    assert_eq!(
        mission["tail"],
        json!([{ "id": "rtl", "item": { "kind": "rtl" } }])
    );
}
