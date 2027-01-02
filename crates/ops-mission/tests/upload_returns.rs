//! issue-109 rows U1 to U6. The mission upload judges the plan's return to launch against the
//! airspace to every rally point the vehicle will hold once the push lands, not only home, and
//! refuses before any write when such a stretch crosses a blocking zone.
//!
//! The plan takes off at home, flies to `w0` north-east of it and returns. The rally point lies
//! further north-east, so a zone on the stretch from `w0` to it is far from every stretch to or
//! from home.

mod safety_support;
mod upload_support;

use ops_mission::vworld::client::Feature;
use safety_support::{Vehicle, rally};
use serde_json::{Value, json};
use upload_support::{UploadRig, flat, ground, plan, refusal, request, takeoff, waypoint, zone};

const W0: (f64, f64) = (37.505, 127.445);
/// North-east of `w0`, inside the kept region.
const RALLY: (f64, f64) = (37.52, 127.47);
/// South-east of `w0`, inside the kept region.
const OTHER_RALLY: (f64, f64) = (37.49, 127.47);

/// A zone of `layer` 0.002 degrees across, on the middle of the stretch from `w0` to `to`.
fn on_return(
    layer: &'static str,
    id: &str,
    to: (f64, f64),
    properties: &Value,
) -> (&'static str, Feature) {
    let (lat, lon) = ((W0.0 + to.0) / 2.0, (W0.1 + to.1) / 2.0);
    (layer, zone(id, lon - 0.001, lat - 0.001, 0.002, properties))
}

/// A prohibited zone, from the ground up, on the stretch from `w0` to `to`.
fn prohibited_to(to: (f64, f64)) -> (&'static str, Feature) {
    let labels = json!({ "prh_lbl_1": "RK P99", "prh_lbl_2": "UNL", "prh_lbl_3": "GND" });
    on_return("LT_C_AISPRHC", "p-return", to, &labels)
}

/// An alert zone, which only advises, on the stretch from `w0` to `to`.
fn advisory_to(to: (f64, f64)) -> (&'static str, Feature) {
    on_return("LT_C_AISALTC", "alert-return", to, &json!({}))
}

/// Takeoff, `w0`, return, with `rally` as the plan's rally points.
fn out_and_back(rally: &[(f64, f64)]) -> Value {
    let rally: Vec<Value> = rally
        .iter()
        .map(|&(lat, lon)| json!({ "at": { "lat_deg": lat, "lon_deg": lon }, "alt_m": 40.0 }))
        .collect();
    plan(
        &[takeoff(30.0), waypoint("w0", W0.0, W0.1, 50.0, "relative")],
        "rtl",
        &json!({ "rtl_alt_m": 40.0, "rally": rally }),
    )
}

/// The upload with the airspace checked: unverified coverage is not acknowledged.
fn checked(key: &str) -> Value {
    let mut body = request(key, 1);
    body["airspace_unverified_ack"] = json!(false);
    body
}

fn permitted(key: &str) -> Value {
    let mut body = checked(key);
    body["airspace_permit"] = json!({ "number": "KARI-2026-109" });
    body
}

/// Nothing written to the vehicle and nothing sent.
fn untouched(up: &UploadRig) {
    assert!(up.param_sets().is_empty(), "no safety value written");
    assert!(
        up.rig.lock().rally_uploads.is_empty(),
        "no rally point uploaded"
    );
    assert!(
        up.uploads.logical().is_empty(),
        "no mission transaction began"
    );
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
}

/// The upload was refused for the zone on the stretch to rally point 0.
fn refused_for_the_return(status: u16, body: &Value) {
    assert_eq!(status, 409, "{body}");
    let (code, params) = refusal(body);
    assert_eq!(code, "airspace_prohibited", "{body}");
    let zones = params["zones"].as_array().expect("zones");
    assert_eq!(zones.len(), 1, "{body}");
    assert_eq!(zones[0]["feature_id"], "p-return", "{body}");
    assert_eq!(
        zones[0]["return_to"],
        json!({ "kind": "rally", "index": 0 }),
        "{body}"
    );
}

/// U1.
#[tokio::test]
async fn a_return_to_a_planned_rally_point_needs_a_permit() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[prohibited_to(RALLY)]).await;
    let key = up.save(out_and_back(&[RALLY])).await;

    let (status, body) = up.upload(&checked(&key)).await;

    refused_for_the_return(status, &body);
    untouched(&up);
    assert!(up.records().await.is_empty());
    assert!(up.audits("ops.mission.airspace_override").await.is_empty());
}

/// U2.
#[tokio::test]
async fn a_permitted_return_is_recorded_with_its_target() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[prohibited_to(RALLY)]).await;
    let key = up.save(out_and_back(&[RALLY])).await;

    let (status, record) = up.upload(&permitted(&key)).await;

    assert_eq!(status, 200, "{record}");
    let zones = record["airspace"]["zones"].as_array().expect("zones");
    assert_eq!(zones.len(), 1, "{record}");
    assert_eq!(zones[0]["feature_id"], "p-return");
    assert_eq!(
        zones[0]["return_to"],
        json!({ "kind": "rally", "index": 0 })
    );
    assert_eq!(record["airspace"]["permit"]["number"], "KARI-2026-109");
    let kept = up.records().await;
    assert_eq!(
        kept[0]["airspace"]["zones"][0]["return_to"],
        json!({ "kind": "rally", "index": 0 }),
        "the stored record keeps the target"
    );
    let audits = up.audits("ops.mission.airspace_override").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["sysid"], 1, "{}", audits[0]);
    assert_eq!(audits[0]["permit"]["number"], "KARI-2026-109");
}

/// U3.
#[tokio::test]
async fn a_rally_point_kept_on_the_vehicle_is_judged() {
    let up = UploadRig::ardupilot().await;
    up.rig.lock().rally = vec![rally(RALLY.0, RALLY.1, 40.0)];
    up.keep_airspace(&[prohibited_to(RALLY)]).await;
    let key = up.save(out_and_back(&[])).await;

    let (status, body) = up.upload(&checked(&key)).await;

    refused_for_the_return(status, &body);
    untouched(&up);
}

/// U4. The planned rally point's stretch meets an alert zone, which is recorded; the vehicle's
/// own rally point's stretch meets a prohibited zone, which is not judged because the push
/// replaces that point.
#[tokio::test]
async fn planned_rally_points_replace_the_vehicles() {
    let up = UploadRig::ardupilot().await;
    up.rig.lock().rally = vec![rally(RALLY.0, RALLY.1, 40.0)];
    up.keep_airspace(&[prohibited_to(RALLY), advisory_to(OTHER_RALLY)])
        .await;
    let key = up.save(out_and_back(&[OTHER_RALLY])).await;

    let (status, record) = up.upload(&checked(&key)).await;

    assert_eq!(status, 200, "{record}");
    let zones = record["airspace"]["zones"].as_array().expect("zones");
    let found: Vec<(&Value, &Value)> = zones
        .iter()
        .map(|zone| (&zone["feature_id"], &zone["return_to"]))
        .collect();
    assert_eq!(
        found,
        [(
            &json!("alert-return"),
            &json!({ "kind": "rally", "index": 0 })
        )],
        "{record}"
    );
    assert!(record["airspace"]["permit"].is_null(), "{record}");
    assert_eq!(up.uploads.received().len(), 1);
}

/// U5.
#[tokio::test]
async fn a_px4_return_to_a_rally_point_needs_a_permit() {
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    up.keep_airspace(&[prohibited_to(RALLY)]).await;
    let key = up.save(out_and_back(&[RALLY])).await;

    let (status, body) = up.upload(&checked(&key)).await;

    refused_for_the_return(status, &body);
    untouched(&up);
}

/// U6.
#[tokio::test]
async fn an_airspace_refusal_releases_the_vehicle_turn() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[prohibited_to(RALLY)]).await;
    let key = up.save(out_and_back(&[RALLY])).await;

    let (status, body) = up.upload(&checked(&key)).await;
    refused_for_the_return(status, &body);

    let (status, record) = up.upload(&permitted(&key)).await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    assert_eq!(up.uploads.received().len(), 1);
}
