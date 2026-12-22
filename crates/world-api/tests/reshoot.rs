//! G4-34 reshoot request format (MIS-48): the fixture Studio writes the same way, and the requests
//! `parse` refuses before anything stores them.

use std::path::PathBuf;

use serde_json::{Value, json};
use world_api::reshoot::{
    AnalysisStage, GeoPoint, GeoPoint3, Look, MAX_REQUEST_BYTES, RequestSource, ReshootReason,
    ReshootRequest, check, parse,
};

fn fixture_bytes() -> Vec<u8> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reshoot-minimal.json");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn fixture() -> Value {
    serde_json::from_slice(&fixture_bytes()).expect("the fixture is JSON")
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// The field `parse` names for `value`, which it must refuse.
fn refused_field(value: &Value) -> String {
    match parse(&bytes(value)) {
        Ok(request) => panic!("parsed {request:?}"),
        Err(error) => {
            assert!(!error.reason.is_empty(), "{error:?} gives a reason");
            error.field
        }
    }
}

#[test]
fn request_fixture_parses_same_as_studio() {
    let request: ReshootRequest = parse(&fixture_bytes()).expect("the fixture parses");

    assert_eq!(
        request.id.to_string(),
        "6f1c2b9e-4a3d-4c8e-9b7a-1d2e3f405162"
    );
    let world = request.world.as_ref().expect("a world");
    assert_eq!(world.world_id, "yeouido-west");
    assert_eq!(world.version, 3);
    assert_eq!(request.capture.as_str(), "cap-2026-12-22.a");
    assert_eq!(request.round, 2);
    assert_eq!(request.created_at, 1_766_390_400_000);
    assert_eq!(
        request.source,
        RequestSource::GcsField {
            gcs: "field-gcs-01".to_owned(),
            sorties: vec!["s-0001".to_owned(), "s-0002".to_owned()],
        }
    );
    assert_eq!(
        request.analysis,
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
    );

    assert_eq!(request.budget.max_images, 400);
    assert_eq!(request.budget.max_path_m, 6000.0);
    assert_eq!(request.budget.max_time_s, 1500.0);
    assert_eq!(request.budget.alt_agl_m, (20.0, 120.0));

    let camera = &request.basis.camera;
    assert_eq!(camera.label, "M3E wide");
    assert_eq!(camera.sensor_width_mm, 17.3);
    assert_eq!(camera.sensor_height_mm, 13.0);
    assert_eq!(camera.focal_length_mm, 12.3);
    assert_eq!(camera.image_width_px, 5280);
    assert_eq!(camera.image_height_px, 3956);
    assert_eq!(request.basis.exposure.shutter_max_s, 0.002);
    assert_eq!(request.basis.exposure.iso_max, 800);
    let targets = &request.basis.targets;
    assert_eq!(targets.gsd_m_per_px, 0.015);
    assert_eq!(targets.front_overlap, 0.8);
    assert_eq!(targets.side_overlap, 0.7);
    assert_eq!(targets.min_views, 3);
    assert_eq!(targets.stereo_angle_deg, (8.0, 60.0));

    assert_eq!(request.targets.len(), 2);
    let wall = &request.targets[0];
    assert_eq!(wall.id.as_str(), "wall_N-01");
    assert_eq!(wall.region.len(), 4);
    assert_eq!(
        wall.region[1],
        GeoPoint {
            lat: 37.5010,
            lon: 127.4423
        }
    );
    assert_eq!(
        wall.centroid,
        GeoPoint3 {
            lat: 37.5011,
            lon: 127.44215,
            h_ellipsoid_m: 131.5
        }
    );
    assert_eq!(wall.reason, ReshootReason::FewViews { have: 2 });
    assert_eq!(wall.confidence, 0.82);
    assert_eq!(wall.min_new_views, 3);
    assert_eq!(wall.stereo_angle_deg, (8.0, 60.0));
    assert_eq!(wall.views.len(), 1);
    let view = &wall.views[0];
    assert_eq!(
        view.position,
        GeoPoint3 {
            lat: 37.5008,
            lon: 127.44215,
            h_ellipsoid_m: 161.5
        }
    );
    assert_eq!(
        view.look,
        Look {
            heading_deg: 0.0,
            pitch_deg: -30.0
        }
    );
    assert_eq!(view.gsd_m_per_px, 0.012);
    assert_eq!(wall.strips.len(), 1);
    let strip = &wall.strips[0];
    assert_eq!(
        strip.start,
        GeoPoint3 {
            lat: 37.5007,
            lon: 127.4420,
            h_ellipsoid_m: 160.0
        }
    );
    assert_eq!(
        strip.end,
        GeoPoint3 {
            lat: 37.5007,
            lon: 127.4424,
            h_ellipsoid_m: 162.5
        }
    );
    assert_eq!(strip.gimbal_pitch_deg, -20.0);
    assert_eq!(strip.spacing_m, 3.5);

    let roof = &request.targets[1];
    assert_eq!(roof.id.as_str(), "roof.gap.2");
    assert_eq!(roof.region.len(), 3);
    assert_eq!(roof.reason, ReshootReason::Gap);
    assert_eq!(roof.confidence, 0.5);
    assert_eq!(roof.min_new_views, 4);
    assert_eq!(roof.stereo_angle_deg, (10.0, 45.0));
    assert!(roof.views.is_empty() && roof.strips.is_empty());

    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        fixture(),
        "written back, the request is the fixture's JSON"
    );
    assert_eq!(
        check(&request),
        Ok(()),
        "the typed request passes the same checks"
    );
}

#[test]
fn bad_request_refused_before_store() {
    let mut oversized = fixture_bytes();
    let end = oversized.len() - 1;
    oversized.splice(end..end, std::iter::repeat_n(b' ', MAX_REQUEST_BYTES));
    assert!(oversized.len() > MAX_REQUEST_BYTES);
    assert!(
        serde_json::from_slice::<Value>(&oversized).is_ok(),
        "still JSON, only too large"
    );
    assert!(parse(&oversized).is_err(), "over 1 MiB is refused");
    assert_eq!(MAX_REQUEST_BYTES, 1_048_576);

    let mut unknown = fixture();
    unknown["auto_upload"] = json!(true);
    refused_field(&unknown);
    let mut unknown = fixture();
    unknown["targets"][0]["fly"] = json!(true);
    refused_field(&unknown);

    let mut confidence = fixture();
    confidence["targets"][0]["confidence"] = json!(1.5);
    assert!(refused_field(&confidence).contains("confidence"));
    let mut latitude = fixture();
    latitude["targets"][1]["centroid"]["lat"] = json!(95.0);
    assert!(refused_field(&latitude).contains("centroid"));
    let mut views = fixture();
    let view = views["targets"][0]["views"][0].clone();
    views["targets"][0]["views"] = Value::Array(vec![view; 17]);
    assert!(refused_field(&views).contains("views"));
    let mut no_targets = fixture();
    no_targets["targets"] = json!([]);
    assert!(refused_field(&no_targets).contains("targets"));
    let mut bad_id = fixture();
    bad_id["targets"][0]["id"] = json!("wall 1");
    assert!(refused_field(&bad_id).contains("id"));

    let mut duplicate = fixture();
    duplicate["targets"][1]["id"] = json!("wall_N-01");
    assert!(refused_field(&duplicate).contains("id"));
    let typed: ReshootRequest =
        serde_json::from_value(duplicate).expect("the duplicate is well formed");
    let error = check(&typed).expect_err("check refuses a typed duplicate too");
    assert!(error.field.contains("id"), "{error:?}");

    let mut bow_tie = fixture();
    bow_tie["targets"][0]["region"] = json!([
        { "lat": 37.5010, "lon": 127.4420 },
        { "lat": 37.5012, "lon": 127.4423 },
        { "lat": 37.5010, "lon": 127.4423 },
        { "lat": 37.5012, "lon": 127.4420 }
    ]);
    assert!(refused_field(&bow_tie).contains("region"));

    for alt in [[3.0, 120.0], [501.0, 600.0], [60.0, 40.0]] {
        let mut range = fixture();
        range["budget"]["alt_agl_m"] = json!(alt);
        assert!(
            refused_field(&range).contains("alt_agl_m"),
            "alt_agl_m {alt:?}"
        );
    }
    for alt in [[5.0, 5.0], [500.0, 20000.0]] {
        let mut range = fixture();
        range["budget"]["alt_agl_m"] = json!(alt);
        assert!(
            parse(&bytes(&range)).is_ok(),
            "alt_agl_m {alt:?} is in range"
        );
    }
}
