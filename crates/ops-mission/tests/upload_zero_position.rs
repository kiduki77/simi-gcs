//! issue-122 rows U1 and U2. A plan waypoint at latitude and longitude 0 reaches the vehicle as a
//! nav item at 0,0: ArduPilot holds its position there, PX4 would fly to 0°N 0°E. The PX4 upload
//! is refused before any vehicle write; the ArduPilot one is judged as a stay.

mod safety_support;
mod upload_support;

use safety_support::Vehicle;
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use upload_support::{UploadRig, flat, ground, plan, refusal, request, takeoff, waypoint};

/// Takeoff, a hop north-east of home, then a waypoint at 0,0 and a return. One logical item each,
/// so the zero waypoint is logical item 2.
fn through_zero() -> Value {
    plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
            waypoint("zero", 0.0, 0.0, 50.0, "relative"),
        ],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    )
}

const ZERO_AT: u64 = 2;

/// U1. The airspace is left unchecked and acknowledged, so an upload that got as far as the
/// airspace decision would write an override audit row.
#[tokio::test]
async fn px4_upload_of_a_zero_position_is_refused() {
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(through_zero()).await;

    let (status, body) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 422, "{body}");
    let (code, params) = refusal(&body);
    assert_eq!(code, "codec_zero_position", "{body}");
    assert_eq!(params["at"], ZERO_AT, "{body}");
    assert!(up.uploads.received().is_empty(), "the vehicle got no item");
    assert!(up.param_sets().is_empty(), "no safety value written");
    assert!(
        up.audits("ops.mission.airspace_override").await.is_empty(),
        "no airspace decision was taken"
    );
    assert!(up.records().await.is_empty(), "no upload row");
}

/// U2. Home in a kept region with no zone, the airspace checked and not acknowledged.
#[tokio::test]
async fn ardupilot_upload_of_a_zero_position_is_judged_as_a_stay() {
    let up = UploadRig::ardupilot().await;
    up.keep_airspace(&[]).await;
    let key = up.save(through_zero()).await;
    let mut body = request(&key, 1);
    body["airspace_unverified_ack"] = json!(false);

    let (status, record) = up.upload(&body).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    let logical = up.uploads.logical();
    let zero = &logical[0][ZERO_AT as usize];
    assert_eq!(zero.command, MavCmd::MAV_CMD_NAV_WAYPOINT);
    assert_eq!(
        (zero.x, zero.y),
        (0, 0),
        "logical item {ZERO_AT} is the zero waypoint"
    );
    let received = up.uploads.received();
    assert_eq!(received.len(), 1);
    let sent = &received[0][ZERO_AT as usize + 1];
    assert_eq!(
        sent.command,
        MavCmd::MAV_CMD_NAV_WAYPOINT,
        "after ArduPilot's home"
    );
    assert_eq!((sent.x, sent.y), (0, 0), "sent unchanged");
    let airspace = &record["airspace"];
    assert_eq!(airspace["zones"], json!([]), "{record}");
    assert_eq!(
        airspace["unverified"],
        json!([]),
        "neither an unknown command nor any other gap: {record}"
    );
}
