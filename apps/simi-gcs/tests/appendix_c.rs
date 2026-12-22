//! Spec appendix C on the mission upload route. C-6 to C-9 (G4-09): airspace, terrain and home,
//! the safety push and its read-back, and the altitude limit, each before anything reaches the
//! vehicle. C-1 to C-5 (G5-30): the capture gate, on the route with fake mounts and a fake
//! companion, or called directly. The route runs over `ops-mission`'s fake vehicle and terrain
//! world.

#[path = "../../../crates/ops-mission/tests/safety_support/mod.rs"]
mod safety_support;
#[path = "../src/assembly/upload_gate.rs"]
#[allow(dead_code)]
mod upload_gate;
#[path = "../../../crates/ops-mission/tests/upload_support/mod.rs"]
mod upload_support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use catalog_api::{CameraSpec, Shutter};
use fleet_models::{Asked, Observed};
use ops_api::link::BoxFuture;
use ops_api::{LinkUnavailable, Sysid};
use ops_mission::Expanded;
use ops_mission::OrderedMission;
use ops_mission::plan::{SlotRef, StepRef, SurveyBasis};
use ops_mission::safety::SafetyReader;
use ops_mission::upload::http::routes;
use ops_mission::upload::{GateRefusal, HomeFault, UploadGate};
use safety_support::{I32, REAL, ReadFault, Rig, S1, Vehicle, WriteFault, int, real, sysid};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, ParamValue, WireItem};
use upload_gate::{
    CapabilityAsk, CaptureGate, Companions, Mounted, MountedCamera, Mounts, MountsUnreadable,
    UnknownReason, capability_ask,
};
use upload_support::{
    HomeAnswer, Operator, PREFIX, UPLOAD, UploadRig, advisory_over_hop, call_router, flat, ground,
    hill, hop, plan, prohibited_over_hop, refusal, request, step, takeoff, void_at, waypoint,
};

fn nothing_sent(up: &UploadRig) {
    assert!(
        up.uploads.logical().is_empty(),
        "no mission transaction began"
    );
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
}

/// Nothing written to the vehicle and nothing sent.
fn untouched(up: &UploadRig) {
    assert!(up.param_sets().is_empty(), "no safety value written");
    nothing_sent(up);
}

fn checked_airspace(key: &str) -> Value {
    let mut body = request(key, 1);
    body["airspace_unverified_ack"] = json!(false);
    body
}

fn zone_ids(zones: &Value) -> Vec<&str> {
    zones
        .as_array()
        .expect("a list of zones")
        .iter()
        .filter_map(|zone| zone["feature_id"].as_str())
        .collect()
}

/// A takeoff and one waypoint `m` above home, then a return.
fn one_point(lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    plan(
        &[takeoff(30.0), waypoint("w0", lat, lon, m, frame)],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    )
}

fn number(value: ParamValue) -> f64 {
    match value {
        ParamValue::Int(value) => value as f64,
        ParamValue::Real(value) => f64::from(value),
    }
}

/// C-6, design B11.
#[tokio::test]
async fn c6_airspace_prohibited_refused() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[prohibited_over_hop()]).await;
    let key = up.save(hop()).await;

    let (status, body) = up.upload(&checked_airspace(&key)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "airspace_prohibited");
    assert_eq!(zone_ids(&body["params"]["zones"]), ["p73a"], "{body}");
    untouched(&up);
    assert!(up.records().await.is_empty());
    assert!(up.audits("ops.mission.airspace_override").await.is_empty());
}

/// C-6, design B11. The operator is not an admin.
#[tokio::test]
async fn c6_airspace_permit_recorded() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[prohibited_over_hop()]).await;
    let key = up.save(hop()).await;
    let mut body = checked_airspace(&key);
    body["airspace_permit"] = json!({ "number": "KARI-2026-117", "note": "test range" });

    let (status, record) = up.upload(&body).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["airspace"]["permit"]["number"], "KARI-2026-117");
    assert_eq!(zone_ids(&record["airspace"]["zones"]), ["p73a"]);
    assert_eq!(up.uploads.received().len(), 1);
    let audits = up.audits("ops.mission.airspace_override").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["permit"]["number"], "KARI-2026-117");
    assert_eq!(audits[0]["sysid"], 1);
    assert_eq!(audits[0]["actor"], "operator");
}

/// C-6, design B12. No airspace is kept around the vehicle.
#[tokio::test]
async fn c6_airspace_unverified_needs_ack() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;

    let (status, body) = up.upload(&checked_airspace(&key)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "airspace_unverified");
    assert!(
        body["params"]["reasons"]
            .as_array()
            .is_some_and(|reasons| !reasons.is_empty()),
        "{body}"
    );
    untouched(&up);
    assert!(up.records().await.is_empty());

    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "acknowledged: {record}");
    let unverified = &record["airspace"]["unverified"];
    assert!(
        unverified.as_array().is_some_and(|r| !r.is_empty()),
        "{record}"
    );
    let audits = up.audits("ops.mission.airspace_override").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["unverified"], *unverified);
}

/// C-6, design B13.
#[tokio::test]
async fn c6_airspace_advisory_recorded() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[advisory_over_hop()]).await;
    let key = up.save(hop()).await;

    let (status, record) = up.upload(&checked_airspace(&key)).await;

    assert_eq!(status, 200, "an advisory zone does not block: {record}");
    assert_eq!(zone_ids(&record["airspace"]["zones"]), ["alert-1"]);
    assert!(record["airspace"]["permit"].is_null());
    assert!(up.audits("ops.mission.airspace_override").await.is_empty());
}

/// C-7, design B9: a waypoint above ground nobody knows, away from home.
#[tokio::test]
async fn c7_terrain_unknown_refuses_never_zero() {
    let up = UploadRig::new(
        safety_support::Vehicle::ardupilot(),
        ground(void_at(37.52, 127.46)),
    )
    .await;
    let key = up.save(one_point(37.52, 127.46, 40.0, "terrain")).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "terrain_unknown");
    assert!(!body["params"]["reason"].is_null(), "{body}");
    assert!(!body["params"]["point"].is_null(), "{body}");
    untouched(&up);
}

/// C-7, design B8 and the second half of B8a. With the clock stopped, a home that never comes
/// ends the wait when it runs out, never with the plan's takeoff point.
#[tokio::test(start_paused = true)]
async fn c7_home_unknown_refuses() {
    for (answer, reason) in [
        (HomeAnswer::Never, "no_home"),
        (HomeAnswer::Fault(HomeFault::EpochChanged), "epoch_changed"),
        (
            HomeAnswer::Fault(HomeFault::IdentityUntrusted),
            "identity_untrusted",
        ),
    ] {
        let up = UploadRig::ardupilot().await;
        up.uploads.answer_home(answer);

        let (status, body) = up.upload_hop().await;

        assert_eq!(status, 409, "{reason}: {body}");
        assert_eq!(refusal(&body).0, "home_unknown");
        assert_eq!(body["params"]["reason"], reason, "{body}");
        assert_eq!(up.uploads.homes_asked(), 1);
        untouched(&up);
    }
}

/// C-7, design B10: a leg 50 m above home through a 400 m hill.
#[tokio::test]
async fn c7_clearance_below_ceiling_refuses() {
    let up = UploadRig::new(
        safety_support::Vehicle::ardupilot(),
        ground(hill(37.5, 127.5, 400.0, 0.02)),
    )
    .await;
    let key = up.save(one_point(37.5, 127.56, 50.0, "relative")).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "terrain_clearance");
    assert!(!body["params"]["point"].is_null(), "{body}");
    assert!(
        body["params"]["clearance_m"]
            .as_f64()
            .is_some_and(|m| m < 0.0),
        "{body}"
    );
    untouched(&up);
}

/// C-8, design B17.
#[tokio::test]
async fn c8_safety_readback_mismatch_fails_upload() {
    let up = UploadRig::ardupilot().await;
    up.rig
        .lock()
        .fault_writes("RTL_ALT", [WriteFault::Stores(int(3000))]);

    let (status, body) = up.upload_hop().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "safety_not_verified");
    let params = &body["params"];
    assert_eq!(params["item"], "RTL_ALT", "{body}");
    assert_eq!(params["wanted"]["exact"], "i4000", "{body}");
    assert_eq!(params["read"]["exact"], "i3000", "{body}");
    nothing_sent(&up);
    assert!(up.records().await.is_empty());
}

/// C-8, design B17: whatever stops the push stops the mission.
#[tokio::test]
async fn c8_mission_not_sent_after_safety_failure() {
    let up = UploadRig::ardupilot().await;
    up.rig.lock().fault_writes("RTL_ALT", [WriteFault::Silent]);
    let (status, body) = up.upload_hop().await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(refusal(&body).0, "safety_unconfirmed");
    nothing_sent(&up);
    assert!(up.records().await.is_empty());

    // Armed on the ground with values to write: appendix B refuses the push.
    let up = UploadRig::ardupilot().await;
    up.rig.arm();
    let (status, body) = up.upload_hop().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "maintenance_blocked");
    nothing_sent(&up);
    assert!(up.records().await.is_empty());
}

/// C-8, design B18.
#[tokio::test]
async fn c8_safety_push_skips_equal_values() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{body}");
    up.rig.forget_sends();

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert!(up.param_sets().is_empty(), "the vehicle holds every value");
    assert_eq!(up.uploads.received().len(), 2, "the mission still goes");
    let rows = record["safety"]["params"].as_array().expect("params");
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row["wrote"] == false), "{record}");
}

/// C-8, design B19.
#[tokio::test]
async fn c8_link_loss_values_read_back() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
    let mut body = request(&key, 1);
    body["link_loss"] = json!({ "action": "continue", "gcs_timeout_s": 10 });

    let (status, record) = up.upload(&body).await;

    assert_eq!(status, 200, "{record}");
    let safety = &record["safety"];
    assert_eq!(safety["link_loss"]["choice"]["action"], "continue");
    let rows: Vec<&Value> = safety["params"]
        .as_array()
        .expect("params")
        .iter()
        .filter(|row| {
            row["fields"]
                .as_array()
                .is_some_and(|fields| fields.contains(&json!("gcs_link_loss")))
        })
        .collect();
    assert!(!rows.is_empty(), "{record}");
    for row in rows {
        let name = row["name"].as_str().unwrap();
        assert_eq!(
            row["value"]["value"].as_f64(),
            Some(number(up.rig.held(name))),
            "{name} as written is what the vehicle holds: {row}"
        );
    }
}

/// C-9, design B14: 200 m above flat ground under a 120 m limit.
#[tokio::test]
async fn c9_altitude_above_limit_refused() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(one_point(37.505, 127.445, 200.0, "relative")).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "altitude_above_limit");
    let params = &body["params"];
    assert!(!params["point"].is_null(), "{body}");
    assert!(
        params["agl_m"].as_f64().is_some_and(|m| m > 120.0),
        "{body}"
    );
    assert_eq!(params["limit_m"], 120, "{body}");
    untouched(&up);
}

/// C-9, design B14.
#[tokio::test]
async fn c9_altitude_permit_recorded() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(one_point(37.505, 127.445, 200.0, "relative")).await;
    let mut body = request(&key, 1);
    body["altitude_permit"] = json!({ "number": "KARI-ALT-9" });

    let (status, record) = up.upload(&body).await;

    assert_eq!(status, 200, "{record}");
    let altitude = &record["altitude"];
    assert_eq!(altitude["permit"]["number"], "KARI-ALT-9");
    assert!(altitude["max_agl_m"].as_f64().is_some_and(|m| m > 120.0));
    assert_eq!(altitude["limit_m"], 120);
    assert_eq!(up.uploads.received().len(), 1);
    let audits = up.audits("ops.mission.altitude_override").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["permit"]["number"], "KARI-ALT-9");
    assert_eq!(audits[0]["sysid"], 1);
    assert_eq!(audits[0]["limit_m"], 120);
}

/// C-9, design B15: a mission above home over ground nobody knows, away from home.
#[tokio::test]
async fn c9_terrain_unknown_refuses_never_zero() {
    let up = UploadRig::new(
        safety_support::Vehicle::ardupilot(),
        ground(void_at(37.52, 127.46)),
    )
    .await;
    let key = up.save(one_point(37.52, 127.46, 50.0, "relative")).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "terrain_unknown");
    assert!(!body["params"]["point"].is_null(), "{body}");
    untouched(&up);
}

// ---------------------------------------------------------------------------------------------
// C-1 to C-5: the capture gate (G5-30).

/// The mounts as a test sets them, `primary` holding nothing until then.
struct FakeMounts {
    mounted: Mutex<Result<Vec<Mounted>, MountsUnreadable>>,
}

impl FakeMounts {
    fn new() -> Arc<FakeMounts> {
        Arc::new(FakeMounts {
            mounted: Mutex::new(Ok(Vec::new())),
        })
    }

    fn set(&self, mounted: Result<Vec<Mounted>, MountsUnreadable>) {
        *self.mounted.lock().unwrap() = mounted;
    }
}

impl Mounts for FakeMounts {
    fn mounted(&self, id: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>> {
        assert_eq!(id.get(), S1);
        let mounted = self.mounted.lock().unwrap().clone();
        Box::pin(async move { mounted })
    }
}

/// A companion that answers what a test sets, counting the asks.
struct FakeCompanions {
    answer: Mutex<CapabilityAsk>,
    asks: Mutex<usize>,
}

impl FakeCompanions {
    fn new() -> Arc<FakeCompanions> {
        Arc::new(FakeCompanions {
            answer: Mutex::new(CapabilityAsk::NoCompanion),
            asks: Mutex::new(0),
        })
    }

    fn answer(&self, answer: CapabilityAsk) {
        *self.answer.lock().unwrap() = answer;
    }

    fn asks(&self) -> usize {
        *self.asks.lock().unwrap()
    }
}

impl Companions for FakeCompanions {
    fn ask(&self, id: Sysid, _within: Duration) -> BoxFuture<'_, CapabilityAsk> {
        assert_eq!(id.get(), S1);
        *self.asks.lock().unwrap() += 1;
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move { answer })
    }
}

fn report(words: &[&str]) -> CapabilityAsk {
    CapabilityAsk::Report(Some(words.iter().map(|word| (*word).to_owned()).collect()))
}

const PHOTO: &str = "mission_photo";
const VIDEO: &str = "mission_video";

/// The camera a survey plan names, in millimetres.
fn planned_camera() -> Value {
    json!({
        "label": "Survey 1-inch", "sensor_width_mm": 13.2, "sensor_height_mm": 8.8,
        "focal_length_mm": 8.8, "image_width_px": 5472, "image_height_px": 3648,
    })
}

/// [`planned_camera`] as the catalog keeps it, in metres.
fn catalog_camera() -> CameraSpec {
    CameraSpec {
        sensor_width_m: 0.0132,
        sensor_height_m: 0.0088,
        focal_length_m: 0.0088,
        hfov_rad: None,
        image_width_px: 5472,
        image_height_px: 3648,
        shutter: Shutter::Mechanical,
        min_capture_interval_s: 1.0,
        optical_zoom_max_ratio: 1.0,
        digital_zoom_max_ratio: 1.0,
        video_width_px: 3840,
        video_height_px: 2160,
        video_frame_rate_hz: 30.0,
        f_number: 2.8,
    }
}

fn mounted(station: &str, camera: Option<CameraSpec>) -> Mounted {
    Mounted {
        station: station.to_owned(),
        camera: camera.map(|spec| MountedCamera {
            name: "Vendor Model".to_owned(),
            spec,
        }),
    }
}

/// A survey basis flown with a 20 m distance trigger and the gimbal straight down.
fn basis(camera: Option<&Value>) -> Value {
    json!({
        "survey_id": "s1", "target_gsd_m_per_px": 0.02, "front_overlap": 0.8,
        "side_overlap": 0.7, "gimbal_pitch_deg": -90.0, "trigger_distance_m": 20.0,
        "line_first": 1, "line_last": 2, "line_total": 2, "georeferencing": "rtk_no_gcp",
        "camera": camera,
    })
}

/// A planned survey north-east of [`upload_support::HOME`]: takeoff, the gimbal down, two lines
/// photographed as `photo` says, with video or not, then a return. With `camera`, the survey
/// keeps a basis naming it, so the upload knows the planned camera.
fn survey_plan(photo: &Value, video: bool, camera: Option<&Value>) -> Value {
    let at = |lat: f64, lon: f64| json!({ "lat_deg": lat, "lon_deg": lon });
    let geometry = json!({
        "area": [at(37.501, 127.441), at(37.501, 127.444), at(37.503, 127.444), at(37.503, 127.441)],
        "alt": { "m": 40.0, "frame": "relative" }, "line_spacing_m": 30.0, "angle_deg": 0.0,
    });
    let survey = json!({
        "kind": "survey", "geometry": geometry,
        "capture": { "photo": photo, "video": video },
        "path": { "planned_for": geometry, "waypoints": [
            at(37.5012, 127.4412), at(37.5028, 127.4412), at(37.5028, 127.4438), at(37.5012, 127.4438),
        ]},
        "basis": camera.map(|camera| basis(Some(camera))),
    });
    plan(
        &[
            takeoff(30.0),
            step(
                "gimbal",
                json!({ "kind": "gimbal", "pitch_deg": -90.0, "yaw_deg": 0.0 }),
            ),
            step("survey", json!({ "kind": "intent", "intent": survey })),
        ],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    )
}

fn distance() -> Value {
    json!({ "kind": "distance", "m": 20.0 })
}

fn photo_off() -> Value {
    json!({ "kind": "off" })
}

/// The upload route with the capture gate in place of the rig's fake gate, over a PX4 vehicle
/// whose trigger is set for distance photos (`TRIG_MODE` 4, `TRIG_INTERFACE` 3).
struct CaptureRig {
    up: UploadRig,
    mounts: Arc<FakeMounts>,
    companions: Arc<FakeCompanions>,
    router: Router,
}

impl CaptureRig {
    async fn px4() -> CaptureRig {
        let mut vehicle = Vehicle::px4();
        vehicle.set("TRIG_MODE", int(4), I32);
        vehicle.set("TRIG_INTERFACE", int(3), I32);
        let up = UploadRig::new(vehicle, ground(flat)).await;
        let mounts = FakeMounts::new();
        let companions = FakeCompanions::new();
        let mut api = up.api.clone();
        api.gate = Arc::new(CaptureGate {
            mounts: Arc::clone(&mounts) as Arc<dyn Mounts>,
            companions: Arc::clone(&companions) as Arc<dyn Companions>,
            reader: Arc::clone(&up.rig.vehicle) as Arc<dyn SafetyReader>,
        }) as Arc<dyn UploadGate>;
        let (router, _) = Api::new(ApiContext::new(up.rig.store.clone(), Arc::new(Operator)))
            .nest(PREFIX, routes(api))
            .into_parts();
        CaptureRig {
            up,
            mounts,
            companions,
            router,
        }
    }

    /// Saves `plan` and uploads it as [`request`] does.
    async fn upload(&self, plan: Value) -> (u16, Value) {
        let key = self.up.save(plan).await;
        call_router(&self.router, "POST", UPLOAD, Some(&request(&key, 1))).await
    }

    /// How many times the gate asked the vehicle for `name`.
    fn reads_of(&self, name: &str) -> usize {
        self.up
            .rig
            .lock()
            .reads
            .iter()
            .filter(|read| *read == name)
            .count()
    }

    /// The refusal touched nothing: no safety value, no mission transaction, no upload row.
    async fn refused_untouched(&self) {
        untouched(&self.up);
        assert!(self.up.records().await.is_empty());
    }
}

/// The gate called directly over a fake vehicle that answers parameter reads.
struct GateRig {
    rig: Rig,
    mounts: Arc<FakeMounts>,
    companions: Arc<FakeCompanions>,
    gate: CaptureGate,
}

impl GateRig {
    async fn new(vehicle: Vehicle) -> GateRig {
        let rig = Rig::new(vehicle).await;
        let mounts = FakeMounts::new();
        let companions = FakeCompanions::new();
        let gate = CaptureGate {
            mounts: Arc::clone(&mounts) as Arc<dyn Mounts>,
            companions: Arc::clone(&companions) as Arc<dyn Companions>,
            reader: Arc::clone(&rig.vehicle) as Arc<dyn SafetyReader>,
        };
        GateRig {
            rig,
            mounts,
            companions,
            gate,
        }
    }

    /// PX4 with its trigger set for distance photos, unless a test changes it.
    async fn px4() -> GateRig {
        let mut vehicle = Vehicle::px4();
        vehicle.set("TRIG_MODE", int(4), I32);
        vehicle.set("TRIG_INTERFACE", int(3), I32);
        GateRig::new(vehicle).await
    }

    async fn check(&self, mission: &OrderedMission) -> Result<(), GateRefusal> {
        self.gate.check(sysid(S1), mission).await
    }

    fn trigger_reads(&self) -> Vec<String> {
        self.rig
            .lock()
            .reads
            .iter()
            .filter(|read| read.starts_with("TRIG_"))
            .cloned()
            .collect()
    }
}

/// A mission of these commands, each with its first parameter, as the expansion leaves it.
fn mission(
    firmware: Firmware,
    commands: &[(MavCmd, f32)],
    survey: Option<SurveyBasis>,
) -> OrderedMission {
    let items = commands
        .iter()
        .enumerate()
        .map(|(index, (command, param1))| Expanded {
            item: WireItem {
                frame: MavFrame::MAV_FRAME_MISSION,
                command: *command,
                current: 0,
                autocontinue: 1,
                params: [*param1, 0.0, 0.0, 0.0],
                x: 0,
                y: 0,
                z: 0.0,
            },
            from: StepRef {
                slot: SlotRef::Head,
                index,
            },
            patrol: None,
        })
        .collect();
    OrderedMission {
        firmware,
        lane: None,
        items,
        survey,
    }
}

const DISTANCE_PHOTO: &[(MavCmd, f32)] = &[
    (MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, 20.0),
    (MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, 0.0),
];

fn refusal_body(refusal: &GateRefusal) -> Value {
    json!({ "code": refusal.code, "params": Value::Object(refusal.params.clone()) })
}

/// C-1, design C1. The 0.005 mm case passes the whole upload; a `secondary` station holding the
/// other camera never decides.
#[tokio::test]
async fn c1_survey_camera_mismatch() {
    let exact = catalog_camera();
    let mut focal = catalog_camera();
    focal.focal_length_m += 0.000_02;
    let mut width = catalog_camera();
    width.image_width_px += 1;
    for (case, primary) in [("focal 0.02 mm", focal), ("width 1 px", width)] {
        let cap = CaptureRig::px4().await;
        cap.mounts.set(Ok(vec![
            mounted("secondary", Some(exact.clone())),
            mounted("primary", Some(primary)),
        ]));
        cap.companions.answer(report(&[PHOTO]));

        let (status, body) = cap
            .upload(survey_plan(&distance(), false, Some(&planned_camera())))
            .await;

        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(refusal(&body).0, "survey_camera_mismatch", "{case}: {body}");
        assert_eq!(body["params"]["planned"], "Survey 1-inch", "{case}: {body}");
        assert_eq!(body["params"]["mounted"], "Vendor Model", "{case}: {body}");
        assert_eq!(cap.companions.asks(), 0, "{case}: no capability ask");
        assert_eq!(cap.reads_of("TRIG_MODE"), 0, "{case}");
        cap.refused_untouched().await;
    }

    let mut close = catalog_camera();
    close.focal_length_m += 0.000_005;
    let mut far = catalog_camera();
    far.focal_length_m += 0.001;
    let cap = CaptureRig::px4().await;
    cap.mounts.set(Ok(vec![
        mounted("secondary", Some(far)),
        mounted("primary", Some(close)),
    ]));
    cap.companions.answer(report(&[PHOTO]));

    let (status, record) = cap
        .upload(survey_plan(&distance(), false, Some(&planned_camera())))
        .await;

    assert_eq!(status, 200, "0.005 mm within the tolerance: {record}");
    assert_eq!(cap.up.uploads.received().len(), 1);
}

/// C-2 and C-3, design C2 and C3. `missing` is sorted. A capability that cannot be asked now
/// refuses with its reason, never passing on what an earlier ask saw.
#[tokio::test]
async fn c2_capture_unsupported() {
    let photo_and_video = || survey_plan(&distance(), true, None);
    let unsupported: [(&str, Value, CapabilityAsk, &[&str]); 5] = [
        (
            "photo, empty list",
            survey_plan(&distance(), false, None),
            report(&[]),
            &[PHOTO],
        ),
        (
            "video, photo only",
            survey_plan(&photo_off(), true, None),
            report(&[PHOTO]),
            &[VIDEO],
        ),
        (
            "both, video only",
            photo_and_video(),
            report(&[VIDEO]),
            &[PHOTO],
        ),
        (
            "both, no list",
            photo_and_video(),
            CapabilityAsk::Report(None),
            &[PHOTO, VIDEO],
        ),
        (
            "both, no companion",
            photo_and_video(),
            CapabilityAsk::NoCompanion,
            &[PHOTO, VIDEO],
        ),
    ];
    for (case, plan, answer, missing) in unsupported {
        let cap = CaptureRig::px4().await;
        cap.companions.answer(answer);

        let (status, body) = cap.upload(plan).await;

        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(refusal(&body).0, "capture_unsupported", "{case}: {body}");
        assert_eq!(body["params"]["vehicle_id"], 1, "{case}: {body}");
        assert_eq!(body["params"]["missing"], json!(missing), "{case}: {body}");
        assert_eq!(cap.reads_of("TRIG_MODE"), 0, "{case}");
        cap.refused_untouched().await;
    }

    for (reason, wire) in [
        (UnknownReason::TimedOut, "timed_out"),
        (UnknownReason::Unreachable, "unreachable"),
        (UnknownReason::Unreadable, "unreadable"),
        (UnknownReason::AgentTooOld, "agent_too_old"),
    ] {
        let cap = CaptureRig::px4().await;
        cap.companions.answer(CapabilityAsk::Unknown(reason));

        let (status, body) = cap.upload(photo_and_video()).await;

        assert_eq!(status, 409, "{wire}: {body}");
        assert_eq!(
            refusal(&body).0,
            "capture_capability_unknown",
            "{wire}: {body}"
        );
        assert_eq!(body["params"]["vehicle_id"], 1, "{wire}: {body}");
        assert_eq!(body["params"]["reason"], wire, "{wire}: {body}");
        assert_eq!(cap.reads_of("TRIG_MODE"), 0, "{wire}");
        cap.refused_untouched().await;
    }
}

fn seen(words: Option<&[&str]>, age: Duration) -> Observed {
    let body = match words {
        Some(words) => json!({ "capabilities": words }),
        None => json!({}),
    };
    Observed::Seen {
        report: serde_json::from_value(body).unwrap(),
        at_ms: 1_766_300_000_000,
        age,
    }
}

/// C-2, design C4 and invariant I1: every observation paired with every ask outcome. Words come
/// only from a report that arrived after this ask began.
#[test]
fn c2_stale_report_never_passes() {
    let asked_for = Duration::from_secs(5);
    let fresh = Duration::from_secs(1);
    let stale = Duration::from_secs(6);
    let both = || CapabilityAsk::Report(Some(BTreeSet::from([PHOTO.to_owned(), VIDEO.to_owned()])));
    let unknown = CapabilityAsk::Unknown;
    use UnknownReason::{AgentTooOld, TimedOut, Unreachable, Unreadable};

    let observations: [(&str, Observed); 7] = [
        ("no companion", Observed::NoCompanion),
        ("never", Observed::Never),
        (
            "agent too old",
            Observed::AgentTooOld {
                at_ms: 1_766_300_000_000,
                age: fresh,
            },
        ),
        (
            "unreadable",
            Observed::Unreadable {
                at_ms: 1_766_300_000_000,
                age: fresh,
            },
        ),
        ("seen fresh", seen(Some(&[PHOTO, VIDEO]), fresh)),
        (
            "seen at the ask's start",
            seen(Some(&[PHOTO, VIDEO]), asked_for),
        ),
        ("seen before the ask", seen(Some(&[PHOTO, VIDEO]), stale)),
    ];
    let asks = [
        None,
        Some(Asked::Reached),
        Some(Asked::Unreachable),
        Some(Asked::TimedOut),
        Some(Asked::NotAsked),
    ];
    // Rows follow `observations`, columns follow `asks`.
    let expected: [[CapabilityAsk; 5]; 7] = [
        [
            CapabilityAsk::NoCompanion,
            CapabilityAsk::NoCompanion,
            CapabilityAsk::NoCompanion,
            CapabilityAsk::NoCompanion,
            CapabilityAsk::NoCompanion,
        ],
        [
            unknown(Unreachable),
            unknown(Unreachable),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
        [
            unknown(AgentTooOld),
            unknown(AgentTooOld),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
        [
            unknown(Unreadable),
            unknown(Unreadable),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
        [
            unknown(Unreachable),
            both(),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
        [
            unknown(Unreachable),
            both(),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
        [
            unknown(Unreachable),
            unknown(Unreachable),
            unknown(Unreachable),
            unknown(TimedOut),
            unknown(TimedOut),
        ],
    ];
    for ((name, observed), row) in observations.iter().zip(&expected) {
        for (asked, want) in asks.iter().zip(row) {
            assert_eq!(
                capability_ask(observed, *asked, asked_for),
                *want,
                "{name} with {asked:?}"
            );
        }
    }

    assert_eq!(
        capability_ask(&seen(None, fresh), Some(Asked::Reached), asked_for),
        CapabilityAsk::Report(None),
        "a fresh report without a list"
    );
    assert_eq!(
        capability_ask(&seen(Some(&[]), fresh), Some(Asked::Reached), asked_for),
        CapabilityAsk::Report(Some(BTreeSet::new())),
        "a fresh report with an empty list"
    );
}

/// C-4, design C5. On the route a read fails every try, or the link is down. Called directly
/// with the clock stopped, a read that never answers ends at its own deadline.
#[tokio::test]
async fn c3_capture_trigger_unreadable() {
    let no_answer = [ReadFault::NoResponse; 3];
    let link_lost = [ReadFault::Link(LinkUnavailable::NoRoute); 3];
    let cases: [(&str, &str, [ReadFault; 3]); 3] = [
        ("TRIG_MODE no answer", "TRIG_MODE", no_answer),
        ("TRIG_MODE link lost", "TRIG_MODE", link_lost),
        ("TRIG_INTERFACE no answer", "TRIG_INTERFACE", no_answer),
    ];
    for (case, param, faults) in cases {
        let cap = CaptureRig::px4().await;
        cap.companions.answer(report(&[PHOTO, VIDEO]));
        cap.up.rig.lock().fault_reads(param, faults);

        let (status, body) = cap.upload(survey_plan(&distance(), true, None)).await;

        assert_eq!(status, 409, "{case}: {body}");
        assert_eq!(
            refusal(&body).0,
            "capture_trigger_unreadable",
            "{case}: {body}"
        );
        assert_eq!(body["params"]["param"], param, "{case}: {body}");
        if param == "TRIG_MODE" {
            assert_eq!(cap.reads_of("TRIG_INTERFACE"), 0, "{case}");
        }
        cap.refused_untouched().await;
    }

    let gr = GateRig::px4().await;
    gr.companions.answer(report(&[PHOTO]));
    gr.rig.lock().fault_reads("TRIG_MODE", [ReadFault::Hang]);
    tokio::time::pause();

    // The clock is virtual from here: this bound only turns a read that waits forever into a
    // failure, and no store work runs inside it.
    let checked = tokio::time::timeout(
        Duration::from_secs(3600),
        gr.check(&mission(Firmware::Px4, DISTANCE_PHOTO, None)),
    )
    .await
    .expect("a read that never answers ends at its deadline");

    let body = refusal_body(&checked.expect_err("TRIG_MODE past its deadline"));
    assert_eq!(body["code"], "capture_trigger_unreadable", "{body}");
    assert_eq!(body["params"]["param"], "TRIG_MODE", "{body}");
    let reads = gr.trigger_reads();
    assert!(
        !reads.iter().any(|read| read == "TRIG_INTERFACE"),
        "{reads:?}"
    );
}

/// C-4, design C5b. Each name fails twice, each failure known only after a 3 s try, then
/// answers: 6 s per name, 12 s in all, within each name's own deadline.
#[tokio::test(start_paused = true)]
async fn c3_trigger_names_have_own_deadline() {
    let gr = GateRig::px4().await;
    gr.companions.answer(report(&[PHOTO]));
    {
        let mut vehicle = gr.rig.lock();
        let late = ReadFault::LateNoResponse(Duration::from_secs(3));
        vehicle.fault_reads("TRIG_MODE", [late, late]);
        vehicle.fault_reads("TRIG_INTERFACE", [late, late]);
    }

    let checked = gr
        .check(&mission(Firmware::Px4, DISTANCE_PHOTO, None))
        .await;

    assert_eq!(
        checked,
        Ok(()),
        "{:?}",
        checked.as_ref().map_err(refusal_body)
    );
    assert_eq!(
        gr.trigger_reads(),
        [
            "TRIG_MODE",
            "TRIG_MODE",
            "TRIG_MODE",
            "TRIG_INTERFACE",
            "TRIG_INTERFACE",
            "TRIG_INTERFACE"
        ]
    );
}

/// C-4, design C6 and invariant I2. On the route the values are integers; the vehicle is set
/// right and the next upload reads it again and passes. Called directly, a real `TRIG_MODE`
/// is never configured, and a value that is not finite shows as `null`.
#[tokio::test]
async fn c4_capture_trigger_unconfigured() {
    let cap = CaptureRig::px4().await;
    cap.companions.answer(report(&[PHOTO]));
    cap.up.rig.lock().put("TRIG_MODE", int(2));

    let (status, body) = cap.upload(survey_plan(&distance(), false, None)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "capture_trigger_unconfigured", "{body}");
    assert_eq!(body["params"]["param"], "TRIG_MODE", "{body}");
    assert_eq!(body["params"]["wanted"].as_f64(), Some(4.0), "{body}");
    assert_eq!(body["params"]["current"].as_f64(), Some(2.0), "{body}");
    assert_eq!(
        cap.reads_of("TRIG_INTERFACE"),
        0,
        "not read after TRIG_MODE"
    );
    cap.refused_untouched().await;

    {
        let mut vehicle = cap.up.rig.lock();
        vehicle.put("TRIG_MODE", int(4));
        vehicle.put("TRIG_INTERFACE", int(1));
    }
    let (status, body) = cap.upload(survey_plan(&distance(), false, None)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "capture_trigger_unconfigured", "{body}");
    assert_eq!(body["params"]["param"], "TRIG_INTERFACE", "{body}");
    assert_eq!(body["params"]["wanted"].as_f64(), Some(3.0), "{body}");
    assert_eq!(body["params"]["current"].as_f64(), Some(1.0), "{body}");
    cap.refused_untouched().await;

    cap.up.rig.lock().put("TRIG_INTERFACE", int(3));
    let (status, record) = cap.upload(survey_plan(&distance(), false, None)).await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(cap.reads_of("TRIG_MODE"), 3, "read live on every upload");
    assert_eq!(
        cap.reads_of("TRIG_INTERFACE"),
        2,
        "read live on every upload"
    );
    assert_eq!(cap.up.records().await.len(), 1);

    for (case, value, current) in [
        ("real 2", real(2.0), json!(2.0)),
        ("real 4", real(4.0), json!(4.0)),
        ("NaN", real(f32::NAN), Value::Null),
        ("infinity", real(f32::INFINITY), Value::Null),
    ] {
        let gr = GateRig::px4().await;
        gr.companions.answer(report(&[PHOTO]));
        gr.rig.lock().set("TRIG_MODE", value, REAL);

        let refused = gr
            .check(&mission(Firmware::Px4, DISTANCE_PHOTO, None))
            .await
            .expect_err(case);

        let body = refusal_body(&refused);
        assert_eq!(
            body["code"], "capture_trigger_unconfigured",
            "{case}: {body}"
        );
        assert_eq!(body["params"]["param"], "TRIG_MODE", "{case}: {body}");
        assert_eq!(
            body["params"]["wanted"].as_f64(),
            Some(4.0),
            "{case}: {body}"
        );
        match current.as_f64() {
            Some(current) => {
                assert_eq!(
                    body["params"]["current"].as_f64(),
                    Some(current),
                    "{case}: {body}"
                );
            }
            None => assert!(body["params"]["current"].is_null(), "{case}: {body}"),
        }
        assert_eq!(gr.trigger_reads(), ["TRIG_MODE"], "{case}");
    }
}

/// C-4, design C7: only a PX4 mission with a distance photo reads the trigger.
#[tokio::test]
async fn c3_trigger_read_only_for_px4_distance_photo() {
    let video: &[(MavCmd, f32)] = &[
        (MavCmd::MAV_CMD_VIDEO_START_CAPTURE, 0.0),
        (MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE, 0.0),
    ];
    let timed: &[(MavCmd, f32)] = &[
        (MavCmd::MAV_CMD_IMAGE_START_CAPTURE, 0.0),
        (MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE, 0.0),
    ];
    for (case, vehicle, firmware, commands) in [
        (
            "ArduPilot distance photo",
            Vehicle::ardupilot(),
            Firmware::ArduPilot,
            DISTANCE_PHOTO,
        ),
        ("PX4 video", Vehicle::px4(), Firmware::Px4, video),
        ("PX4 time photo", Vehicle::px4(), Firmware::Px4, timed),
    ] {
        let gr = GateRig::new(vehicle).await;
        gr.companions.answer(report(&[PHOTO, VIDEO]));

        let checked = gr.check(&mission(firmware, commands, None)).await;

        assert_eq!(
            checked,
            Ok(()),
            "{case}: {:?}",
            checked.as_ref().map_err(refusal_body)
        );
        assert!(
            gr.trigger_reads().is_empty(),
            "{case}: {:?}",
            gr.trigger_reads()
        );
    }
}

/// C-5, design C8 and invariant I4: a camera nobody can compare never blocks, and never skips
/// the capability check.
#[tokio::test]
async fn c5_camera_unknown_does_not_block() {
    let mut other = catalog_camera();
    other.focal_length_m *= 2.0;
    let planned = || serde_json::from_value::<SurveyBasis>(basis(Some(&planned_camera()))).unwrap();
    let cases = [
        (
            "no survey",
            None,
            Ok(vec![mounted("primary", Some(other.clone()))]),
        ),
        (
            "survey without a camera",
            Some(serde_json::from_value(basis(None)).unwrap()),
            Ok(vec![mounted("primary", Some(other.clone()))]),
        ),
        ("mounts unreadable", Some(planned()), Err(MountsUnreadable)),
        (
            "primary holds no camera",
            Some(planned()),
            Ok(vec![mounted("primary", None)]),
        ),
        (
            "no primary station",
            Some(planned()),
            Ok(vec![mounted("secondary", Some(other.clone()))]),
        ),
    ];
    for (case, survey, mounts) in cases {
        let gr = GateRig::px4().await;
        gr.mounts.set(mounts);
        gr.companions.answer(report(&[]));

        let refused = gr
            .check(&mission(Firmware::Px4, DISTANCE_PHOTO, survey))
            .await
            .expect_err(case);

        let body = refusal_body(&refused);
        assert_eq!(body["code"], "capture_unsupported", "{case}: {body}");
        assert_eq!(body["params"]["vehicle_id"], 1, "{case}: {body}");
        assert_eq!(body["params"]["missing"], json!([PHOTO]), "{case}: {body}");
        assert_eq!(gr.companions.asks(), 1, "{case}");
    }
}
