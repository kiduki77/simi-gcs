//! issue-109 rows the implementer owns: a rehearsal carries the zones near a stretch to a rally
//! point, and an upload whose safety read fails reports that before any airspace refusal.

mod rehearsal_support;
mod safety_support;
mod upload_support;

use ops_api::{MissionError, Onboard};
use ops_mission::safety::RallyFault;
use rehearsal_support::{RehearsalRig, body};
use serde_json::{Value, json};
use upload_support::{UploadRig, plan, refusal, request, takeoff, waypoint, zone};

const W0: (f64, f64) = (37.505, 127.445);
const RALLY: (f64, f64) = (37.52, 127.47);

fn prohibited(id: &str, at: (f64, f64)) -> (&'static str, ops_mission::vworld::client::Feature) {
    let labels = json!({ "prh_lbl_1": id, "prh_lbl_2": "UNL", "prh_lbl_3": "GND" });
    (
        "LT_C_AISPRHC",
        zone(id, at.1 - 0.001, at.0 - 0.001, 0.002, &labels),
    )
}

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

#[tokio::test]
async fn a_safety_read_error_comes_before_an_airspace_refusal() {
    let up = UploadRig::ardupilot().await;
    up.rig.lock().rally_download_fault = Some(RallyFault::Transfer(MissionError::NoResponse {
        onboard: Onboard::Untouched,
    }));
    up.keep_airspace(&[prohibited("over-w0", W0)]).await;
    let key = up.save(out_and_back(&[])).await;

    let mut checked = request(&key, 1);
    checked["airspace_unverified_ack"] = json!(false);
    let (status, body) = up.upload(&checked).await;

    assert_eq!(
        refusal(&body).0,
        "safety_rally_unreadable",
        "{status} {body}"
    );
    assert!(up.param_sets().is_empty(), "no safety value written");
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
}

#[tokio::test(start_paused = true)]
async fn a_rehearsal_sends_the_zones_near_a_rally_stretch() {
    let rr = RehearsalRig::ardupilot().await;
    let middle = ((W0.0 + RALLY.0) / 2.0, (W0.1 + RALLY.1) / 2.0);
    rr.up.keep_airspace(&[prohibited("to-rally", middle)]).await;
    let key = rr.up.save(out_and_back(&[RALLY])).await;

    rr.studio.hold_starts();
    let (status, view) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 202, "{view}");
    assert_eq!(view["airspace_coverage"], "verified", "{view}");
    rr.studio.starts_reached(1).await;

    let sent = rr.studio.starts().remove(0);
    let zones: Vec<&str> = sent["airspace_zones"]
        .as_array()
        .expect("zones")
        .iter()
        .filter_map(|zone| zone["id"].as_str())
        .collect();
    assert_eq!(zones, ["to-rally"], "{sent}");
}
