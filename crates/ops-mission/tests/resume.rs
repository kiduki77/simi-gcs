//! G4-12 mission resume, rows R1 to R16 of the design: `POST /vehicles/{sysid}/mission/resume`
//! over the upload's fake vehicle. The vehicle and its neighbours are what the port's view shows,
//! the mission on board is what a test holds there, and the steps are the port's: recorded,
//! scripted, held. What is refused before anything reaches the vehicle, the item judged against
//! the item the operator saw, the slot it shares with the upload, and the audit row.

mod safety_support;
mod upload_support;

use std::sync::Arc;

use axum::http::StatusCode;
use ops_api::{Armed, ArmedBasis, MissionState, Sysid};
use ops_mission::plan::PlanPoint;
use ops_mission::upload::resume::{ResumeStep, ResumeStepFailure, VehicleView};
use safety_support::Vehicle;
use serde_json::{Map, Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, ModeCategory, Profile, WireItem};
use tokio::task::JoinHandle;
use upload_support::{HOME, UploadRig, flat, ground, hop, refusal, request};

const RESUME_AUDIT: &str = "ops.mission.resume";
const VERIFY_AUDIT: &str = "ops.mission.verify";

const METRES_PER_DEGREE: f64 = 111_320.0;

/// Where the simple mission flies, 50 m above home.
const A: PlanPoint = PlanPoint {
    lat_deg: 37.505,
    lon_deg: 127.445,
};
const B: PlanPoint = PlanPoint {
    lat_deg: 37.505,
    lon_deg: 127.45,
};

fn north(from: PlanPoint, m: f64) -> PlanPoint {
    PlanPoint {
        lat_deg: from.lat_deg + m / METRES_PER_DEGREE,
        ..from
    }
}

fn east(from: PlanPoint, m: f64) -> PlanPoint {
    PlanPoint {
        lon_deg: from.lon_deg + m / (METRES_PER_DEGREE * from.lat_deg.to_radians().cos()),
        ..from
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

fn waypoint(at: PlanPoint) -> WireItem {
    nav(MavCmd::MAV_CMD_NAV_WAYPOINT, at, 50.0)
}

fn takeoff() -> WireItem {
    nav(MavCmd::MAV_CMD_NAV_TAKEOFF, HOME, 30.0)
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

fn rtl() -> WireItem {
    command(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, [0.0; 4])
}

/// Takeoff, waypoints [`A`] (seq 1) and [`B`] (seq 2), RTL (seq 3).
fn simple() -> Vec<WireItem> {
    vec![takeoff(), waypoint(A), waypoint(B), rtl()]
}

/// A distance-triggered survey as the planner lays it out: a transit waypoint (1), the first
/// line's start (2) before the trigger (3), the first line's end (4), the second line (5, 6), the
/// trigger off (7), RTL (8). Lines are 2-4 and 5-6.
fn survey() -> Vec<WireItem> {
    let row = |lat: f64, lon: f64| PlanPoint {
        lat_deg: lat,
        lon_deg: lon,
    };
    vec![
        takeoff(),
        waypoint(row(37.501, 127.441)),
        waypoint(row(37.502, 127.441)),
        command(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, [20.0, 0.0, 0.0, 0.0]),
        waypoint(row(37.502, 127.445)),
        waypoint(row(37.5022, 127.445)),
        waypoint(row(37.5022, 127.441)),
        command(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, [0.0; 4]),
        rtl(),
    ]
}

/// [`survey`] photographing every 2 s instead: IMAGE_START_CAPTURE at 3, IMAGE_STOP_CAPTURE at
/// 7. Its section's first point is 2.
fn timed() -> Vec<WireItem> {
    let mut items = survey();
    items[3] = command(MavCmd::MAV_CMD_IMAGE_START_CAPTURE, [0.0, 2.0, 0.0, 0.0]);
    items[7] = command(MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE, [0.0; 4]);
    items
}

async fn px4() -> UploadRig {
    UploadRig::new(Vehicle::px4(), ground(flat)).await
}

/// Uploads [`hop`] and has the vehicle hold `items` in its place, as the upload recorded them.
/// Returns the upload's library key and id.
async fn holding(up: &UploadRig, items: &[WireItem]) -> (String, i64) {
    let key = up.save(hop()).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    let id = record["id"].as_i64().unwrap();
    up.hold_mission(id, items).await;
    (key, id)
}

/// The vehicle's MISSION_CURRENT says `seq` in `state`.
fn at_item(up: &UploadRig, seq: u16, state: MissionState) {
    up.uploads
        .set_view(|view| view.mission = Some((seq, state)));
}

fn from(item: u16) -> Value {
    json!({ "from_item": item })
}

fn confirmed_from(item: u16) -> Value {
    json!({ "from_item": item, "confirm_unverified": true })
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

/// Neighbour 2 flying [`simple`] toward [`B`], 500 m south of home: far from any resume path.
fn far_neighbour() -> VehicleView {
    flying(2, north(HOME, -500.0), 55.0, 2)
}

/// `body` is a refusal with `status` and `code`.
fn refused(status: u16, body: &Value, want: (u16, &str)) {
    assert_eq!((status, refusal(body).0), want, "{body}");
}

fn ok(status: u16, body: &Value) {
    assert_eq!(status, 200, "{body}");
}

fn steps(names: &[&str]) -> Value {
    json!(names)
}

/// Waits until the resume `client` sent reached the port. A resume that answers first fails the
/// test instead of leaving it waiting.
async fn resume_reached(up: &UploadRig, client: &mut JoinHandle<(u16, Value)>) {
    tokio::select! {
        () = up.uploads.resumes_reached(1) => {}
        answered = client => panic!("the resume answered before it reached the vehicle: {answered:?}"),
    }
}

/// R1.
#[tokio::test]
async fn resume_refuses_non_px4() {
    let up = UploadRig::ardupilot().await;
    up.uploads
        .set_view(|view| view.mission = Some((2, MissionState::Paused)));
    let (status, body) = up.resume(&from(2)).await;
    refused(status, &body, (422, "unsupported_firmware"));
    assert_eq!(up.uploads.downloads(), 0, "nothing was read");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    let up = px4().await;
    for (profile, code) in [
        (Profile::Unresolved, "profile_unresolved"),
        (Profile::Unsupported { mav_type: 1 }, "vehicle_unsupported"),
    ] {
        up.uploads.set_view(|view| {
            view.profile = profile;
            view.mission = Some((2, MissionState::Paused));
        });
        let (status, body) = up.resume(&from(2)).await;
        refused(status, &body, (422, code));
    }
    assert_eq!(up.uploads.downloads(), 0, "nothing was read");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");
}

type Edit = fn(&mut VehicleView);

/// R2.
#[tokio::test]
async fn resume_refuses_unless_seen_disarmed() {
    let up = px4().await;
    holding(&up, &simple()).await;
    let cases: [(&str, Edit, &str); 4] = [
        (
            "armed",
            |view| view.armed_fresh = Some(Armed::Armed),
            "resume_vehicle_armed",
        ),
        (
            "armed stale",
            |view| view.armed_fresh = None,
            "resume_state_unknown",
        ),
        (
            "no MISSION_CURRENT",
            |view| view.mission = None,
            "resume_state_unknown",
        ),
        (
            "mission state unknown",
            |view| view.mission = Some((1, MissionState::Unknown)),
            "resume_state_unknown",
        ),
    ];
    for (name, edit, code) in cases {
        up.uploads.set_view(|view| {
            view.armed_fresh = Some(Armed::Disarmed);
            view.mission = Some((1, MissionState::Paused));
            edit(view);
        });
        let (status, body) = up.resume(&from(1)).await;
        assert_eq!((status, refusal(&body).0), (409, code), "{name}: {body}");
    }
    assert_eq!(up.uploads.downloads(), 0, "nothing was read");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");
}

/// R3.
#[tokio::test]
async fn resume_refuses_foreign_mission() {
    let up = px4().await;
    holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);
    up.uploads.edit_onboard(|items| items[2].x += 1_000);

    let (status, body) = up.resume(&from(1)).await;

    refused(status, &body, (409, "resume_mission_differs"));
    assert_eq!(body["params"]["first_seq"], 2, "{body}");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");
    let records = up.records().await;
    assert_eq!(
        records[0]["last_verify"]["result"],
        json!({ "state": "differs", "first_seq": 2 }),
        "{records:?}"
    );
}

/// R4.
#[tokio::test]
async fn resume_without_record_needs_confirm() {
    let up = px4().await;
    up.uploads.set_onboard(simple());
    at_item(&up, 1, MissionState::Paused);

    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_unverified_needs_confirm"));
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    let (status, body) = up.resume(&confirmed_from(1)).await;
    ok(status, &body);
    assert_eq!(body["plan"]["verification"], "unverified", "{body}");
    assert_eq!(body["plan"]["upload_id"], Value::Null, "{body}");
    assert_eq!(up.uploads.resumes(), [1]);
}

/// R5.
#[tokio::test]
async fn resume_refuses_a_plan_the_operator_did_not_see() {
    let up = px4().await;
    holding(&up, &survey()).await;
    at_item(&up, 6, MissionState::Paused);

    let (status, body) = up.resume(&from(6)).await;

    refused(status, &body, (409, "resume_plan_changed"));
    let plan = &body["params"]["plan"];
    assert_eq!(plan["resume_item"], 5, "rewound to the line start: {body}");
    assert_eq!(plan["fc_item"], 6, "{body}");
    assert_eq!(plan["rewound_from"], 6, "{body}");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    let (status, body) = up.resume(&from(5)).await;
    ok(status, &body);
    assert_eq!(up.uploads.resumes(), [5]);
}

/// R6.
#[tokio::test]
async fn resume_rewinds_to_the_line_start() {
    let up = px4().await;
    let (_, id) = holding(&up, &survey()).await;
    let cases = [
        (
            "mid second line",
            6,
            json!({ "resume_item": 5, "fc_item": 6, "rewound_from": 6,
                    "line": 2, "lines_remaining": 1, "total_lines": 2 }),
        ),
        (
            "first line start",
            2,
            json!({ "resume_item": 2, "fc_item": 2, "rewound_from": null,
                    "line": 1, "lines_remaining": 2, "total_lines": 2 }),
        ),
        (
            "transit",
            1,
            json!({ "resume_item": 1, "fc_item": 1, "rewound_from": null,
                    "line": null, "lines_remaining": 2, "total_lines": 2 }),
        ),
    ];
    for (name, fc, want) in cases {
        at_item(&up, fc, MissionState::Paused);
        let item = want["resume_item"].as_u64().unwrap() as u16;
        let (status, body) = up.resume(&from(item)).await;
        assert_eq!(status, 200, "{name}: {body}");
        for (field, value) in want.as_object().unwrap() {
            assert_eq!(&body["plan"][field], value, "{name}: {field} in {body}");
        }
    }

    up.hold_mission(id, &timed()).await;
    at_item(&up, 5, MissionState::Paused);
    let (status, body) = up.resume(&from(2)).await;
    assert_eq!(status, 200, "time trigger: {body}");
    assert_eq!(
        body["plan"]["resume_item"], 2,
        "the section's first point: {body}"
    );
    assert_eq!(body["plan"]["rewound_from"], 5, "{body}");
    assert_eq!(up.uploads.resumes(), [5, 2, 1, 2]);
}

/// R7.
#[tokio::test]
async fn resume_refuses_a_finished_or_unstarted_mission() {
    let up = px4().await;
    let (_, id) = holding(&up, &survey()).await;
    for (name, fc, code) in [
        ("past the last item", 9, "resume_nothing_left"),
        ("only the RTL left", 7, "resume_nothing_left"),
        ("not started", 0, "resume_no_progress"),
    ] {
        at_item(&up, fc, MissionState::Paused);
        let (status, body) = up.resume(&from(fc)).await;
        assert_eq!((status, refusal(&body).0), (409, code), "{name}: {body}");
    }

    let landing = vec![
        takeoff(),
        waypoint(A),
        nav(MavCmd::MAV_CMD_NAV_LAND, B, 0.0),
    ];
    up.hold_mission(id, &landing).await;
    at_item(&up, 2, MissionState::Paused);
    let (status, body) = up.resume(&from(2)).await;
    refused(status, &body, (409, "resume_nothing_left"));
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");
}

/// R16.
#[tokio::test]
async fn resume_refuses_a_completed_mission() {
    let up = px4().await;
    holding(&up, &[takeoff(), waypoint(A), waypoint(B)]).await;
    for state in [MissionState::Complete, MissionState::NoMission] {
        at_item(&up, 2, state);
        let (status, body) = up.resume(&from(2)).await;
        assert_eq!(
            (status, refusal(&body).0),
            (409, "resume_nothing_left"),
            "{state:?}: {body}"
        );
    }
    assert_eq!(up.uploads.downloads(), 0, "nothing was read");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    at_item(&up, 2, MissionState::Paused);
    let (status, body) = up.resume(&from(2)).await;
    ok(status, &body);
    assert_eq!(up.uploads.resumes(), [2]);
}

/// R8.
#[tokio::test]
async fn resume_refuses_a_moved_home() {
    let up = px4().await;
    holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);

    up.uploads
        .set_view(|view| view.position = Some(north(HOME, 10.5)));
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_home_moved"));
    let distance = body["params"]["distance_m"].as_f64().unwrap();
    assert!((distance - 10.5).abs() < 0.1, "{body}");

    up.uploads.set_view(|view| view.position = None);
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_state_unknown"));
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    up.uploads
        .set_view(|view| view.position = Some(north(HOME, 9.5)));
    let (status, body) = up.resume(&from(1)).await;
    ok(status, &body);
    assert_eq!(up.uploads.resumes(), [1]);
}

/// R9.
#[tokio::test]
async fn resume_path_conflict_with_a_flying_neighbour() {
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    up.copy_upload(id, 2).await;
    at_item(&up, 1, MissionState::Paused);

    // 20 m beside the climb at home, 5 m above its top (50 m above home).
    up.uploads
        .set_others(vec![flying(2, east(HOME, 20.0), 55.0, 2)]);
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_path_conflict"));
    assert_eq!(body["params"]["sysid"], 2, "{body}");
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    up.uploads.set_others(vec![far_neighbour()]);
    let (status, body) = up.resume(&from(1)).await;
    ok(status, &body);
    assert_eq!(up.uploads.resumes(), [1]);
}

/// R10.
#[tokio::test]
async fn resume_neighbour_unknown_blocks() {
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    up.copy_upload(id, 2).await;
    at_item(&up, 1, MissionState::Paused);

    let unrecorded = VehicleView {
        sysid: Sysid::new(3).unwrap(),
        ..far_neighbour()
    };
    let edited = |edit: fn(&mut VehicleView)| {
        let mut view = far_neighbour();
        edit(&mut view);
        view
    };
    let untrusted = VehicleView {
        trusted: false,
        ..far_neighbour()
    };
    let cases = [
        ("no record", unrecorded, 3, "record"),
        (
            "position stale",
            edited(|view| view.position = None),
            2,
            "position",
        ),
        (
            "guided",
            edited(|view| view.mode = Some(ModeCategory::Guided)),
            2,
            "mode",
        ),
        ("identity untrusted", untrusted, 2, "identity"),
        ("home unknown", edited(|view| view.home = None), 2, "home"),
        (
            "home 12 m from the record's",
            edited(|view| view.home = Some(north(HOME, 12.0))),
            2,
            "home",
        ),
    ];
    for (name, neighbour, sysid, why) in cases {
        up.uploads.set_others(vec![neighbour]);
        let (status, body) = up.resume(&from(1)).await;
        assert_eq!(
            (status, refusal(&body).0),
            (409, "resume_neighbour_unknown"),
            "{name}: {body}"
        );
        assert_eq!(
            body["params"],
            json!({ "sysid": sysid, "why": why }),
            "{name}"
        );
    }
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    let landed = VehicleView {
        armed_fresh: None,
        armed_last: Some(Armed::Disarmed),
        mode: None,
        mission: None,
        position: None,
        alt_above_home_m: None,
        ..far_neighbour()
    };
    let never_armed = VehicleView {
        armed_last: None,
        ..landed.clone()
    };
    for (name, neighbour) in [("last disarmed", landed), ("never seen armed", never_armed)] {
        up.uploads.set_others(vec![neighbour]);
        let (status, body) = up.resume(&from(1)).await;
        assert_eq!(status, 200, "{name} is not counted: {body}");
    }
    assert_eq!(up.uploads.resumes(), [1, 1]);
}

/// R11.
#[tokio::test]
async fn resume_cannot_judge_the_path() {
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    up.copy_upload(id, 2).await;
    at_item(&up, 1, MissionState::Paused);
    up.uploads.set_others(vec![far_neighbour()]);

    let mut nowhere = simple();
    nowhere[1].x = 0;
    nowhere[1].y = 0;
    up.hold_mission(id, &nowhere).await;
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_path_unknown"));

    let mut abroad = simple();
    abroad[1].y = e7(135.0);
    up.hold_mission(id, &abroad).await;
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_path_unknown"));

    up.hold_mission(id, &simple()).await;
    let mut neighbour_abroad = far_neighbour();
    neighbour_abroad.position = Some(PlanPoint {
        lat_deg: 37.5,
        lon_deg: 135.0,
    });
    up.uploads.set_others(vec![neighbour_abroad]);
    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "resume_path_unknown"));
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");

    up.uploads.set_others(Vec::new());
    up.hold_mission(id, &nowhere).await;
    let (status, body) = up.resume(&from(1)).await;
    ok(status, &body);
    assert_eq!(
        up.uploads.resumes(),
        [1],
        "no neighbour counted, nothing to judge"
    );

    // No record: the own path has no height above sea level.
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    up.copy_upload(id, 2).await;
    up.execute("DELETE FROM mission_uploads WHERE sysid = 1")
        .await;
    at_item(&up, 1, MissionState::Paused);
    up.uploads.set_others(vec![far_neighbour()]);
    let (status, body) = up.resume(&confirmed_from(1)).await;
    refused(status, &body, (409, "resume_path_unknown"));
    assert!(up.uploads.resumes().is_empty(), "nothing was sent");
}

/// R12.
#[tokio::test]
async fn resume_shares_the_upload_slot() {
    let up = Arc::new(px4().await);
    let (key, _) = holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);
    up.uploads.hold_resumes();
    let mut client = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.resume(&from(1)).await }
    });
    resume_reached(&up, &mut client).await;
    let (downloads, sends) = (up.uploads.downloads(), up.uploads.logical().len());

    let (status, body) = up.resume(&from(1)).await;
    refused(status, &body, (409, "mission_busy"));
    let (status, body) = up.upload(&request(&key, 1)).await;
    refused(status, &body, (409, "mission_busy"));
    let (status, body) = up.verify().await;
    refused(status, &body, (409, "mission_busy"));
    let (status, body) = up.clear().await;
    refused(status, &body, (409, "mission_busy"));

    assert_eq!(up.uploads.downloads(), downloads, "no read");
    assert_eq!(up.uploads.logical().len(), sends, "no upload");
    assert_eq!(up.uploads.resumes(), [1], "no second resume");
    assert_eq!(up.uploads.clears(), 0, "no clear");

    up.uploads.release_resumes();
    let (status, body) = client.await.unwrap();
    ok(status, &body);
}

/// R13.
#[tokio::test]
async fn resume_runs_to_end_after_client_leaves() {
    let up = Arc::new(px4().await);
    holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);
    up.uploads.hold_resumes();
    let mut client = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.resume(&from(1)).await }
    });
    resume_reached(&up, &mut client).await;
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());

    up.uploads.release_resumes();
    let audits = loop {
        let audits = up.audits(RESUME_AUDIT).await;
        if !audits.is_empty() {
            break audits;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["outcome"], "resumed", "{audits:?}");
    assert_eq!(up.uploads.resumes(), [1], "the steps ran once");
}

/// R14.
#[tokio::test]
async fn resume_success_is_audited() {
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);

    let (status, body) = up.resume(&from(1)).await;

    ok(status, &body);
    let all = steps(&["set_current", "set_mode", "arm", "mission_start"]);
    assert_eq!(body["steps"], all, "{body}");
    assert_eq!(body["plan"]["resume_item"], 1, "{body}");
    assert_eq!(body["plan"]["fc_item"], 1, "{body}");
    assert_eq!(body["plan"]["verification"], "match", "{body}");
    assert_eq!(body["plan"]["upload_id"], id, "{body}");
    assert_eq!(up.uploads.resumes(), [1], "the judged item, once");
    assert_eq!(
        up.audits(RESUME_AUDIT).await,
        [json!({
            "sysid": 1,
            "upload_id": id,
            "resume_item": 1,
            "verification": "match",
            "steps": all,
            "outcome": "resumed",
        })]
    );
    assert_eq!(
        up.audits(VERIFY_AUDIT).await.len(),
        1,
        "the verify's own row"
    );
}

/// R15.
#[tokio::test]
async fn resume_step_failure_names_the_step() {
    let up = px4().await;
    let (_, id) = holding(&up, &simple()).await;
    at_item(&up, 1, MissionState::Paused);
    let failure = |code: &'static str, params: Value| {
        let Value::Object(params) = params else {
            unreachable!("params are an object")
        };
        Err(ResumeStepFailure {
            step: ResumeStep::Arm,
            sent: vec![ResumeStep::SetCurrent, ResumeStep::SetMode],
            code,
            status: StatusCode::CONFLICT,
            params,
        })
    };
    up.uploads.answer_resumes([
        failure("vehicle_rejected", json!({ "result": "denied" })),
        failure("resume_taken_over", json!({ "mode": "POSCTL" })),
    ]);
    let sent = steps(&["set_current", "set_mode"]);

    for (code, extra) in [
        ("vehicle_rejected", ("result", json!("denied"))),
        ("resume_taken_over", ("mode", json!("POSCTL"))),
    ] {
        let (status, body) = up.resume(&from(1)).await;
        refused(status, &body, (409, code));
        let mut want = Map::new();
        want.insert(extra.0.to_owned(), extra.1);
        want.insert("step".to_owned(), json!("arm"));
        want.insert("sent".to_owned(), sent.clone());
        assert_eq!(body["params"], Value::Object(want), "{code}");
    }
    let failed = |code: &str| {
        json!({
            "sysid": 1,
            "upload_id": id,
            "resume_item": 1,
            "verification": "match",
            "steps": sent,
            "outcome": "failed",
            "step": "arm",
            "code": code,
        })
    };
    assert_eq!(
        up.audits(RESUME_AUDIT).await,
        [failed("vehicle_rejected"), failed("resume_taken_over")]
    );
}
