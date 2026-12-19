//! Spec appendix C-6 to C-9 on the mission upload route (G4-09): airspace, terrain and home,
//! the safety push and its read-back, and the altitude limit, each before anything reaches the
//! vehicle. The route runs over `ops-mission`'s fake vehicle and terrain world; C-1 to C-5 come
//! with the gate of G5-30.

#[path = "../../../crates/ops-mission/tests/safety_support/mod.rs"]
mod safety_support;
#[path = "../../../crates/ops-mission/tests/upload_support/mod.rs"]
mod upload_support;

use ops_mission::upload::HomeFault;
use safety_support::{WriteFault, int};
use serde_json::{Value, json};
use simi_mavlink::ParamValue;
use upload_support::{
    HomeAnswer, UploadRig, advisory_over_hop, ground, hill, hop, plan, prohibited_over_hop,
    refusal, request, takeoff, void_at, waypoint,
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
