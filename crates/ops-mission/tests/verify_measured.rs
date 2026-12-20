//! G4-10 mission verify: the rewrites `mission_verify.py` measured on ArduPilot SITL, through the
//! route, the way V5 covers the ones the design started with.

mod safety_support;
mod upload_support;

use serde_json::json;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use upload_support::{GROUND_M, HOME, UploadRig, plan, request, step, takeoff, waypoint};

#[tokio::test]
async fn verify_tolerates_the_ardupilot_land_yaw() {
    let up = UploadRig::ardupilot().await;
    let mission = plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
        ],
        "land",
        &json!({ "rtl_alt_m": 40.0 }),
    );
    let key = up.save(mission).await;
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{body}");
    let mut items = up.uploads.onboard();
    let land = items.len() - 1;
    assert_eq!(items[land].command, MavCmd::MAV_CMD_NAV_LAND);
    assert_eq!(items[land].params[3], 0.0);
    items[land].params[3] = 1.0;
    up.uploads.set_onboard(items);

    let (status, body) = up.verify().await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"], json!({ "state": "match" }), "{body}");
}

#[tokio::test]
async fn verify_tolerates_measured_ardupilot_rewrites() {
    let up = UploadRig::ardupilot().await;
    let mission = plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
            step(
                "to_alt",
                json!({ "kind": "loiter_to_alt", "at": { "lat_deg": 37.505, "lon_deg": 127.45 },
                        "alt": { "m": 60.0, "frame": "relative" }, "heading_required": true }),
            ),
            step(
                "roi",
                json!({ "kind": "set_roi", "at": { "lat_deg": 37.506, "lon_deg": 127.447 },
                        "alt": { "m": 0.0, "frame": "relative" } }),
            ),
            waypoint("w1", 37.506, 127.45, 50.0, "relative"),
            step("no_roi", json!({ "kind": "clear_roi" })),
        ],
        "rtl",
        &json!({ "rtl_alt_m": 40.0 }),
    );
    let key = up.save(mission).await;
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{body}");

    let mut items = up.uploads.onboard();
    items[0].x = (HOME.lat_deg * 1e7).round() as i32;
    items[0].y = (HOME.lon_deg * 1e7).round() as i32;
    items[0].z = GROUND_M;
    let mut rewrites = 0;
    for item in &mut items {
        #[expect(deprecated, reason = "the planner sends DO_SET_ROI")]
        let roi = item.command == MavCmd::MAV_CMD_DO_SET_ROI;
        if roi {
            assert_eq!(item.frame, MavFrame::MAV_FRAME_MISSION);
            item.frame = MavFrame::MAV_FRAME_GLOBAL;
            rewrites += 1;
        }
        if item.command == MavCmd::MAV_CMD_NAV_LOITER_TO_ALT {
            assert_eq!(item.params[0], 1.0, "heading required");
            item.params[0] = 0.0;
            rewrites += 1;
        }
    }
    assert_eq!(rewrites, 3, "{items:?}");
    up.uploads.set_onboard(items);

    let (status, body) = up.verify().await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"], json!({ "state": "match" }), "{body}");
}
