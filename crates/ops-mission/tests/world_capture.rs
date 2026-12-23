//! G4-08 world capture (MIS-34): the plan of one site over a terrain world, its quality report,
//! and the capture manifest an upload records.

mod building_support;
mod safety_support;
mod upload_support;

use ops_api::FixType;
use ops_mission::plan::MissionPlan;
use ops_mission::qgc;
use ops_mission::survey::profiles::compose;
use ops_mission::survey::world_capture::{PassView, PlannedWorldCapture, WorldCaptureRequest};
use ops_mission::{Checks, PlanFences, PlanIssue, PlanIssueCode, validate};
use safety_support::Vehicle;
use serde_json::{Value, json};
use simi_mavlink::Firmware;
use upload_support::{GROUND_M, UploadRig, flat, ground, request, step, takeoff};

const FRONT: f64 = 0.8;
const SIDE: f64 = 0.7;
const GSD: f64 = 0.02;
const IMAGE_START_CAPTURE: u64 = 2000;
const IMAGE_STOP_CAPTURE: u64 = 2001;
const DO_CHANGE_SPEED: u64 = 178;

/// About 170 by 160 m north-east of the upload rig's home.
fn site() -> Value {
    json!([
        { "lat_deg": 37.5010, "lon_deg": 127.4410 },
        { "lat_deg": 37.5010, "lon_deg": 127.4428 },
        { "lat_deg": 37.5025, "lon_deg": 127.4428 },
        { "lat_deg": 37.5025, "lon_deg": 127.4410 },
    ])
}

fn intent(profile: &Value, trigger: &Value, altitude: &Value) -> Value {
    json!({
        "site": site(),
        "profiles": [profile],
        "altitude": altitude,
        "camera": {
            "label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
            "focal_length_mm": 12.29, "image_width_px": 5280, "image_height_px": 3956,
        },
        "trigger": trigger,
        "exposure": { "shutter_max_s": 0.002, "iso_max": 400 },
        "targets": {
            "gsd_m_per_px": GSD, "front_overlap": FRONT, "side_overlap": SIDE,
            "min_views": 9, "stereo_angle_deg": [5.0, 45.0],
        },
        "ground_checks": [{ "lat_deg": 37.5015, "lon_deg": 127.4415 }],
    })
}

fn nadir() -> Value {
    json!({ "kind": "nadir", "angle_deg": 20.0 })
}

fn five_dir() -> Value {
    json!({
        "kind": "five_dir_oblique", "grid": { "angle_deg": 20.0 }, "pitch_deg": -45.0,
        "headings": [0.0, 90.0, 180.0, 270.0],
    })
}

fn distance() -> Value {
    json!({ "kind": "distance", "m": 2.0 })
}

fn fixed() -> Value {
    json!({ "kind": "fixed" })
}

async fn plan_site(
    height: impl Fn(f64, f64) -> f32,
    intent: Value,
) -> Result<PlannedWorldCapture, PlanIssue> {
    let world = ground(height);
    let request = WorldCaptureRequest {
        intent: serde_json::from_value(intent).expect("an intent"),
        home: Some(upload_support::HOME),
    };
    let buildings = building_support::FakeBuildings::none_around();
    compose(&buildings.world(&world.terrain), request).await
}

fn within(what: &str, got: f64, want: f64) {
    assert!(
        (got - want).abs() <= 0.01,
        "{what} {got} is not within 1 % of the target {want}"
    );
}

#[tokio::test]
async fn world_capture_overlap() {
    for profile in [nadir(), five_dir()] {
        let planned = plan_site(flat, intent(&profile, &distance(), &fixed()))
            .await
            .unwrap_or_else(|issue| panic!("{profile}: {issue:?}"));
        let path = planned.step.path.as_ref().expect("planned");
        let quality = &path.manifest.quality;
        let ground = &quality.surfaces[0];
        within("front overlap", ground.front_overlap, FRONT);
        within("side overlap", ground.side_overlap, SIDE);
        assert!(quality.gaps.is_empty(), "{profile}: {:?}", quality.gaps);
        assert!(quality.meets_targets, "{profile}: {quality:?}");
        assert!(ground.min_views >= 9, "{profile}: {ground:?}");
        let (finest, _, _) = ground.gsd_m_per_px.expect("the site is seen");
        if profile == nadir() {
            assert!(
                (finest - GSD).abs() <= GSD * 0.05,
                "a nadir photo straight above keeps the target GSD: {finest}"
            );
        } else {
            assert!(finest <= GSD, "an oblique's near edge is finer: {finest}");
        }
        assert_eq!(quality.expected_photos as usize, planned.photos.len());
    }
}

#[tokio::test]
async fn five_dir_has_four_obliques_and_nadir() {
    let planned = plan_site(flat, intent(&five_dir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let passes = &planned.step.path.as_ref().expect("planned").passes;
    assert_eq!(passes.len(), 5);
    assert_eq!(passes[0].view, PassView::Nadir);
    assert_eq!(passes[0].gimbal_pitch_deg, -90.0);
    let headings: Vec<f64> = passes[1..]
        .iter()
        .map(|pass| match pass.view {
            PassView::Oblique { heading_deg } => heading_deg,
            other => panic!("a pass that is not oblique: {other:?}"),
        })
        .collect();
    assert_eq!(headings, [0.0, 90.0, 180.0, 270.0]);
    for pass in &passes[1..] {
        assert_eq!(pass.gimbal_pitch_deg, -45.0);
        assert!(
            pass.alt.m < passes[0].alt.m,
            "an oblique flies lower to keep the slant range: {} vs {}",
            pass.alt.m,
            passes[0].alt.m
        );
        let yaws: Vec<f64> = pass.lines.iter().map(|line| line.gimbal_yaw_deg).collect();
        assert!(
            yaws.chunks(2)
                .all(|pair| pair[0] == 0.0 && pair.get(1).is_none_or(|y| *y == 180.0)),
            "the camera faces the heading on every line: {yaws:?}"
        );
    }
}

/// Ground falling north from home: [`GROUND_M`] at home's latitude, 120 m lower one post (1/120
/// degree) north. The site's south edge is about 14 m under home and its north edge about 36 m.
fn falling_north(lat: f64, _: f64) -> f32 {
    let drop = ((lat - upload_support::HOME.lat_deg) * 14_400.0).max(0.0);
    (f64::from(GROUND_M) - drop) as f32
}

/// From a fixed altitude above home the photos see the low north of the site too coarsely to
/// count, so the report shows a gap there. Following the ground keeps the GSD everywhere.
#[tokio::test]
async fn fixed_altitude_over_falling_ground_leaves_a_gap() {
    let planned = plan_site(falling_north, intent(&nadir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let quality = &planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality;
    assert!(!quality.meets_targets);
    let north = quality
        .gaps
        .iter()
        .flatten()
        .map(|p| p.lat_deg)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        north > 37.5024,
        "the low north edge is a gap: {:?}",
        quality.gaps
    );

    let terrain_follow = json!({
        "kind": "terrain_follow", "clearance_ratio": 0.2, "max_spacing_m": 30.0,
    });
    let followed = plan_site(
        falling_north,
        intent(&nadir(), &distance(), &terrain_follow),
    )
    .await
    .expect("planned");
    let quality = &followed
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality;
    assert!(quality.gaps.is_empty(), "{:?}", quality.gaps);
    assert!(followed.home.is_none());
}

#[tokio::test]
async fn camera_slower_than_the_overlap_needs_is_refused() {
    let slow = json!({ "kind": "distance", "m": 40.0 });
    let refused = plan_site(flat, intent(&nadir(), &slow, &fixed()))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::CaptureTriggerTooFast);
}

#[tokio::test]
async fn unknown_ground_refuses_the_plan() {
    let void = upload_support::void_at(37.50175, 127.4419);
    let refused = plan_site(void, intent(&nadir(), &distance(), &fixed()))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::TerrainUnknown);
}

#[tokio::test]
async fn manifest_travels_with_upload_record() {
    let planned = plan_site(flat, intent(&nadir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let mut manifest = serde_json::to_value(&planned.step.path.as_ref().expect("planned").manifest)
        .expect("a manifest");
    assert_eq!(manifest["sortie"], Value::Null, "a plan names no sortie");
    manifest["sortie"] = json!({ "index": 0, "count": 1 });
    let plan = capture_plan(&planned);
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(plan).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    assert_eq!(record["capture"], json!([manifest]));
    assert_eq!(up.records().await, [record]);
    assert!(
        up.uploads.logical()[0].len() > 10,
        "the passes were sent with the record"
    );
}

/// G6-20: the field analyser reads a landed sortie's capture from the record it flew.
#[tokio::test]
async fn upload_capture_reads_the_records_manifests() {
    let planned = plan_site(flat, intent(&nadir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(capture_plan(&planned)).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    let id = record["id"].as_i64().expect("an id");

    let read = ops_mission::upload::upload_capture(&up.rig.store, id)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!(serde_json::to_value(&read).unwrap(), record["capture"]);
    assert_eq!(read.len(), 1, "one world capture flown");

    let hop = up.save(upload_support::hop()).await;
    let (status, plain) = up.upload(&request(&hop, 1)).await;
    assert_eq!(status, 200, "{plain}");
    let none = ops_mission::upload::upload_capture(&up.rig.store, plain["id"].as_i64().unwrap())
        .await
        .unwrap();
    assert_eq!(none, Some(Vec::new()), "a record of no world capture");
    assert_eq!(
        ops_mission::upload::upload_capture(&up.rig.store, id + 100)
            .await
            .unwrap(),
        None,
        "no such record"
    );
}

fn warning_codes(record: &Value) -> Vec<&str> {
    record["warnings"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|warning| warning["code"].as_str().expect("a code"))
        .collect()
}

#[tokio::test]
async fn capture_without_rtk_fix_uploads_with_world_accuracy_low() {
    let planned = plan_site(flat, intent(&five_dir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(capture_plan(&planned)).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    let low: Vec<&Value> = record["warnings"]
        .as_array()
        .expect("a list")
        .iter()
        .filter(|warning| warning["code"] == "world_accuracy_low")
        .collect();
    assert_eq!(
        low,
        [&json!({
            "code": "world_accuracy_low", "severity": "warning",
            "slot": null, "step_index": null, "params": { "fix": "unknown" },
        })],
        "{record}"
    );
    assert!(
        warning_codes(&record).contains(&"capture_capability_unchecked"),
        "{record}"
    );
}

#[tokio::test]
async fn rtk_fixed_capture_uploads_without_world_accuracy_low() {
    let planned = plan_site(flat, intent(&five_dir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    up.uploads.set_gps_fix(Some(FixType::RtkFixed));
    let key = up.save(capture_plan(&planned)).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    let codes = warning_codes(&record);
    assert!(!codes.contains(&"world_accuracy_low"), "{record}");
    assert!(codes.contains(&"capture_capability_unchecked"), "{record}");
}

#[tokio::test]
async fn rtk_float_names_the_fix() {
    let planned = plan_site(flat, intent(&nadir(), &distance(), &fixed()))
        .await
        .expect("planned");
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    up.uploads.set_gps_fix(Some(FixType::RtkFloat));
    let key = up.save(capture_plan(&planned)).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    let low: Vec<&Value> = record["warnings"]
        .as_array()
        .expect("a list")
        .iter()
        .filter(|warning| warning["code"] == "world_accuracy_low")
        .collect();
    assert_eq!(low.len(), 1, "{record}");
    assert_eq!(low[0]["params"], json!({ "fix": "rtk_float" }), "{record}");
}

/// A plan flying `planned` between a takeoff and a return.
fn capture_plan(planned: &PlannedWorldCapture) -> Value {
    json!({
        "version": 1, "name": "world capture", "fences": [],
        "safety": { "rtl_alt_m": 40.0 },
        "head": [
            takeoff(30.0),
            step("capture", json!({
                "kind": "intent",
                "intent": { "kind": "world_capture", "intent": planned.step.intent, "path": planned.step.path },
            })),
        ],
        "lanes": [],
        "tail": [step("end", json!({ "kind": "rtl" }))],
    })
}

#[tokio::test]
async fn time_trigger_expands_to_interval() {
    let every_2_s = json!({ "kind": "time", "s": 2.0 });
    let planned = plan_site(flat, intent(&five_dir(), &every_2_s, &fixed()))
        .await
        .expect("planned");
    let plan: MissionPlan = serde_json::from_value(capture_plan(&planned)).expect("a plan");

    let file = qgc::export(&plan, None, &PlanFences::Loaded(Vec::new())).expect("exported");

    let items = serde_json::to_value(&file.mission.items).expect("items");
    let commands: Vec<u64> = items
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["command"].as_u64().expect("a command"))
        .collect();
    let starts: Vec<&Value> = items
        .as_array()
        .expect("a list")
        .iter()
        .filter(|item| item["command"] == IMAGE_START_CAPTURE)
        .collect();
    assert_eq!(starts.len(), 5, "one start per pass: {commands:?}");
    for start in &starts {
        assert_eq!(start["params"][1], 2.0, "every 2 s: {start}");
        assert_eq!(start["params"][2], 0.0, "until stopped: {start}");
    }
    let stops = commands
        .iter()
        .filter(|c| **c == IMAGE_STOP_CAPTURE)
        .count();
    assert_eq!(stops, 5);
    let passes = &planned.step.path.as_ref().expect("planned").passes;
    let speeds: Vec<f64> = items
        .as_array()
        .expect("a list")
        .iter()
        .filter(|item| item["command"] == DO_CHANGE_SPEED)
        .map(|item| item["params"][1].as_f64().expect("a speed"))
        .collect();
    let planned_speeds: Vec<f64> = passes
        .iter()
        .map(|pass| f64::from(pass.speed_mps.expect("a speed") as f32))
        .collect();
    assert_eq!(speeds, planned_speeds, "each pass flies at its own speed");

    for firmware in [Firmware::ArduPilot, Firmware::Px4] {
        let checks = Checks {
            firmware: Some(firmware),
            ..Checks::default()
        };
        let issues = validate(&plan, &checks);
        assert!(
            issues
                .iter()
                .any(|issue| issue.code == PlanIssueCode::FirmwareUnsupported
                    && issue.params["command"] == IMAGE_START_CAPTURE),
            "no SITL round trip has verified timed capture yet: {issues:?}"
        );
    }
}
