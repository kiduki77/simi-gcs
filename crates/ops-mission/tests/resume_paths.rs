//! G4-12 mission resume, implementer-owned: the resume's own path against a flying neighbour when
//! MISSION_CURRENT stands on an item with no position of its own.

mod safety_support;
mod upload_support;

use ops_api::{Armed, ArmedBasis, MissionState, Sysid};
use ops_mission::plan::PlanPoint;
use ops_mission::upload::resume::VehicleView;
use safety_support::Vehicle;
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, ModeCategory, Profile, WireItem};
use upload_support::{HOME, UploadRig, flat, ground, hop, refusal, request};

const METRES_PER_DEGREE: f64 = 111_320.0;

const A: PlanPoint = PlanPoint {
    lat_deg: 37.505,
    lon_deg: 127.445,
};
const B: PlanPoint = PlanPoint {
    lat_deg: 37.505,
    lon_deg: 127.45,
};

fn east(from: PlanPoint, m: f64) -> PlanPoint {
    let metres_per_degree = METRES_PER_DEGREE * from.lat_deg.to_radians().cos();
    PlanPoint {
        lat_deg: from.lat_deg,
        lon_deg: from.lon_deg + m / metres_per_degree,
    }
}

fn e7(deg: f64) -> i32 {
    (deg * 1e7).round() as i32
}

fn nav(command: MavCmd, at: PlanPoint, alt_m: f32) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
        command,
        current: 0,
        autocontinue: 1,
        params: [0.0, 0.0, 0.0, f32::NAN],
        x: e7(at.lat_deg),
        y: e7(at.lon_deg),
        z: alt_m,
    }
}

fn command(command: MavCmd, params: [f32; 4]) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_MISSION,
        command,
        current: 0,
        autocontinue: 1,
        params,
        x: 0,
        y: 0,
        z: 0.0,
    }
}

/// Takeoff, waypoint [`A`] (seq 1), a speed change (seq 2), waypoint [`B`] 50 m above home
/// (seq 3), RTL (seq 4).
fn with_speed_change() -> Vec<WireItem> {
    vec![
        nav(MavCmd::MAV_CMD_NAV_TAKEOFF, HOME, 30.0),
        nav(MavCmd::MAV_CMD_NAV_WAYPOINT, A, 50.0),
        command(MavCmd::MAV_CMD_DO_CHANGE_SPEED, [1.0, 5.0, -1.0, 0.0]),
        nav(MavCmd::MAV_CMD_NAV_WAYPOINT, B, 50.0),
        command(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, [0.0; 4]),
    ]
}

/// A PX4 neighbour flying its mission at `seq`, `alt_m` above home, from [`HOME`].
fn flying(id: u8, at: PlanPoint, alt_m: f64, seq: u16) -> VehicleView {
    VehicleView {
        sysid: Sysid::new(id).unwrap(),
        profile: Profile::Resolved {
            firmware: Firmware::Px4,
        },
        trusted: true,
        armed_fresh: Some(Armed::Armed),
        armed_last: Some(Armed::Armed),
        armed_basis: Some(ArmedBasis::Telemetry),
        mode: Some(ModeCategory::AutoMission),
        mission: Some((seq, MissionState::Active)),
        position: Some(at),
        alt_above_home_m: Some(alt_m),
        home: Some(HOME),
    }
}

fn from(item: u16) -> Value {
    json!({ "from_item": item })
}

/// Paused on the speed change, the vehicle climbs at home to [`B`]'s 50 m before it flies there.
/// A neighbour returning home 20 m beside that climb and 5 m above its top conflicts; the same
/// neighbour 100 m above the top does not.
#[tokio::test]
async fn resume_from_a_command_item_climbs_to_the_next_waypoint() {
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(hop()).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    let id = record["id"].as_i64().unwrap();
    up.hold_mission(id, &with_speed_change()).await;
    up.copy_upload(id, 2).await;
    up.uploads
        .set_view(|view| view.mission = Some((2, MissionState::Paused)));

    up.uploads
        .set_others(vec![flying(2, east(HOME, 20.0), 55.0, 4)]);
    let (status, body) = up.resume(&from(2)).await;
    assert_eq!(
        (status, refusal(&body).0),
        (409, "resume_path_conflict"),
        "{body}"
    );
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    up.uploads
        .set_others(vec![flying(2, east(HOME, 20.0), 150.0, 4)]);
    let (status, body) = up.resume(&from(2)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(up.uploads.resumes(), [2]);
}
