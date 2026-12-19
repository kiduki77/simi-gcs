//! G4-10 mission verify after a mission clear (G4-11): the cleared row is compared as an empty
//! mission, ArduPilot keeping only its own home at seq 0.

mod safety_support;
mod upload_support;

use serde_json::{Value, json};
use upload_support::{GROUND_M, HOME, UploadRig, flat, ground, hop, request};

use crate::safety_support::Vehicle;

async fn cleared(up: &UploadRig) -> Value {
    let key = up.save(hop()).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    let (status, body) = up.clear().await;
    assert_eq!(status, 204, "{body}");
    record
}

async fn verdict(up: &UploadRig) -> Value {
    let (status, body) = up.verify().await;
    assert_eq!(status, 200, "{body}");
    body
}

#[tokio::test]
async fn verify_after_a_clear_expects_ardupilot_home_only() {
    let up = UploadRig::ardupilot().await;
    let record = cleared(&up).await;
    let mut full = up.uploads.onboard();
    full[0].x = (HOME.lat_deg * 1e7).round() as i32;
    full[0].y = (HOME.lon_deg * 1e7).round() as i32;
    full[0].z = GROUND_M;

    up.uploads.set_onboard(full[..1].to_vec());
    let body = verdict(&up).await;
    assert_eq!(body["result"], json!({ "state": "match" }), "{body}");
    assert_eq!(body["upload"]["id"], record["id"], "{body}");
    assert!(body["upload"]["cleared_at_ms"].is_i64(), "{body}");
    assert_eq!(body["recorded"], true, "{body}");

    up.uploads.set_onboard(full.clone());
    let body = verdict(&up).await;
    assert_eq!(
        body["result"],
        json!({ "state": "differs", "first_seq": 1 }),
        "the cleared mission is still on board: {body}"
    );

    let key = up.save(hop()).await;
    let (status, again) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{again}");
    up.uploads.edit_onboard(|items| items[0] = full[0]);
    let body = verdict(&up).await;
    assert_eq!(body["result"], json!({ "state": "match" }), "{body}");
    assert_eq!(
        body["upload"]["id"], again["id"],
        "an upload after the clear: {body}"
    );
}

#[tokio::test]
async fn verify_after_a_clear_expects_nothing_on_px4() {
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    cleared(&up).await;
    let full = up.uploads.onboard();

    up.uploads.set_onboard(Vec::new());
    let body = verdict(&up).await;
    assert_eq!(body["result"], json!({ "state": "match" }), "{body}");

    up.uploads.set_onboard(full);
    let body = verdict(&up).await;
    assert_eq!(
        body["result"],
        json!({ "state": "differs", "first_seq": 0 }),
        "{body}"
    );
}
