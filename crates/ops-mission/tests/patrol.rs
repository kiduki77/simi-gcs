//! G4-24 patrol routes (spec MIS-40): laps written out for PX4, a `DO_JUMP` loop on ArduPilot
//! when the lane passes the item cap, the loop's battery rule, and the map from the items the
//! vehicle is sent to each point and lap.

mod safety_support;
mod upload_support;

use ops_mission::patrol::{PatrolLap, patrol_map};
use ops_mission::plan::PlanPoint;
use ops_mission::{Checks, MissionPlan, PlanIssue, PlanIssueCode, expand, validate};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_mavlink::{Firmware, FirmwareVersion, MissionCodec, Profile};
use upload_support::{HOME, UploadRig, request, step, takeoff};

const LAUNCH: PlanPoint = HOME;
const MAX_ITEMS: usize = 750;

fn point(id: &str, n: usize) -> Value {
    json!({
        "id": id,
        "position": { "lat_deg": LAUNCH.lat_deg + 0.0005, "lon_deg": LAUNCH.lon_deg + 0.0001 * n as f64 },
        "alt": { "m": 40.0, "frame": "relative" },
        "dwell_s": 0.0,
        "actions": [],
    })
}

fn points(count: usize) -> Vec<Value> {
    (0..count).map(|n| point(&format!("p{n}"), n)).collect()
}

fn patrol(points: &[Value], repeat: &Value) -> Value {
    step(
        "patrol",
        json!({ "kind": "intent", "intent": {
            "kind": "patrol", "points": points, "repeat": repeat, "speed_mps": null,
        } }),
    )
}

fn times(laps: u16) -> Value {
    json!({ "kind": "times", "laps": laps })
}

fn until_stopped() -> Value {
    json!({ "kind": "until_stopped" })
}

fn plan_json(patrol: &Value, safety: &Value) -> Value {
    json!({
        "version": 1, "name": "patrol", "fences": [], "safety": safety,
        "head": [takeoff(30.0), patrol], "lanes": [],
        "tail": [step("end", json!({ "kind": "rtl" }))],
    })
}

fn plan(patrol: &Value, safety: &Value) -> MissionPlan {
    serde_json::from_value(plan_json(patrol, safety)).expect("a v1 plan")
}

fn battery() -> Value {
    json!({ "battery": { "min_percent": 25, "action": "rtl" } })
}

fn check(plan: &MissionPlan, firmware: Option<Firmware>) -> Vec<PlanIssue> {
    validate(
        plan,
        &Checks {
            firmware,
            launch: Some(LAUNCH),
            fences: None,
        },
    )
}

fn codes(issues: &[PlanIssue]) -> Vec<PlanIssueCode> {
    issues.iter().map(|issue| issue.code).collect()
}

/// Each waypoint's point id and lap, in flight order.
fn visits(plan: &MissionPlan, firmware: Firmware) -> Vec<(String, PatrolLap)> {
    expand(plan, firmware, None, LAUNCH)
        .expect("the plan expands")
        .items
        .iter()
        .filter(|expanded| expanded.item.command == MavCmd::MAV_CMD_NAV_WAYPOINT)
        .filter_map(|expanded| expanded.patrol.as_ref())
        .map(|tag| (tag.point.as_str().to_owned(), tag.lap))
        .collect()
}

fn commands(plan: &MissionPlan, firmware: Firmware) -> Vec<MavCmd> {
    expand(plan, firmware, None, LAUNCH)
        .expect("the plan expands")
        .items
        .iter()
        .map(|expanded| expanded.item.command)
        .collect()
}

fn lap(n: u16) -> PatrolLap {
    PatrolLap::Lap { n }
}

#[test]
fn times_unrolled_for_px4() {
    let three_laps = plan(&patrol(&points(3), &times(3)), &json!({}));
    let commands = commands(&three_laps, Firmware::Px4);
    assert!(
        !commands.contains(&MavCmd::MAV_CMD_DO_JUMP),
        "PX4 takes no DO_JUMP: {commands:?}"
    );
    let mut wanted = Vec::new();
    for n in 1..=3 {
        for id in ["p0", "p1", "p2"] {
            wanted.push((id.to_owned(), lap(n)));
        }
    }
    assert_eq!(visits(&three_laps, Firmware::Px4), wanted);

    // 250 points three times is 750 waypoints, with the takeoff and the return over the cap.
    let long = plan(&patrol(&points(250), &times(3)), &json!({}));
    let issues = check(&long, Some(Firmware::Px4));
    let too_many: Vec<&PlanIssue> = issues
        .iter()
        .filter(|issue| issue.code == PlanIssueCode::TooManyItems)
        .collect();
    assert_eq!(too_many.len(), 1, "{issues:?}");
    assert_eq!(too_many[0].params["count"], json!(752), "{issues:?}");
    assert_eq!(too_many[0].params["max"], json!(MAX_ITEMS));
    assert!(expand(&long, Firmware::Px4, None, LAUNCH).is_err());
}

#[test]
fn long_patrol_uses_jump_on_ardupilot() {
    // Within the cap, ArduPilot gets the laps written out too.
    let short = plan(&patrol(&points(3), &times(2)), &json!({}));
    assert!(!commands(&short, Firmware::ArduPilot).contains(&MavCmd::MAV_CMD_DO_JUMP));

    let long = plan(&patrol(&points(250), &times(3)), &json!({}));
    assert_eq!(codes(&check(&long, Some(Firmware::ArduPilot))), []);
    let ordered = expand(&long, Firmware::ArduPilot, None, LAUNCH).expect("the plan expands");
    let items = &ordered.items;
    assert_eq!(
        items.len(),
        1 + 250 + 1 + 1,
        "takeoff, one lap, the jump, the return"
    );
    let jump = &items[251].item;
    assert_eq!(jump.command, MavCmd::MAV_CMD_DO_JUMP);
    assert_eq!(
        jump.params[0], 1.0,
        "back to the first point, after the takeoff"
    );
    assert_eq!(jump.params[1], 2.0, "two more laps");
    assert_eq!(
        items[252].item.command,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
    );
    assert!(
        items[1..251]
            .iter()
            .all(|item| item.patrol.as_ref().map(|tag| tag.lap) == Some(PatrolLap::EveryLap)),
        "the looped lap is flown every lap"
    );

    // Until stopped is a loop for ever, whatever the length.
    let endless = plan(&patrol(&points(3), &until_stopped()), &battery());
    let items = expand(&endless, Firmware::ArduPilot, None, LAUNCH)
        .expect("the plan expands")
        .items;
    let jump = items
        .iter()
        .find(|expanded| expanded.item.command == MavCmd::MAV_CMD_DO_JUMP)
        .expect("a loop");
    assert_eq!(jump.item.params[0], 1.0);
    assert_eq!(jump.item.params[1], -1.0, "repeats until stopped");
}

#[test]
fn loop_needs_battery_action() {
    let without = plan(&patrol(&points(3), &until_stopped()), &json!({}));
    assert_eq!(
        codes(&check(&without, None)),
        [PlanIssueCode::PatrolLoopNeedsBatteryAction]
    );
    assert!(expand(&without, Firmware::ArduPilot, None, LAUNCH).is_err());

    let with = plan(&patrol(&points(3), &until_stopped()), &battery());
    assert_eq!(codes(&check(&with, Some(Firmware::ArduPilot))), []);

    let px4 = check(&with, Some(Firmware::Px4));
    assert_eq!(
        codes(&px4),
        [PlanIssueCode::PatrolLoopFirmwareUnsupported],
        "{px4:?}"
    );
    assert_eq!(px4[0].params["firmware"], json!("px4"));

    // A counted patrol ends by itself.
    let counted = plan(&patrol(&points(3), &times(2)), &json!({}));
    assert_eq!(codes(&check(&counted, None)), []);
}

#[test]
fn duplicate_patrol_point_id_refused() {
    let twice = plan(
        &patrol(
            &[point("gate", 0), point("roof", 1), point("gate", 2)],
            &times(2),
        ),
        &json!({}),
    );
    let issues = check(&twice, None);
    assert_eq!(
        codes(&issues),
        [PlanIssueCode::DuplicatePatrolPointId],
        "{issues:?}"
    );
    assert_eq!(issues[0].params["id"], json!("gate"));

    let mut empty = plan_json(&patrol(&[point("", 0)], &times(1)), &json!({}));
    assert!(serde_json::from_value::<MissionPlan>(empty.take()).is_err());
}

#[test]
fn huge_lap_count_is_refused_without_building_it() {
    // 2000 points 999 times is two million waypoints; the check counts them without writing
    // them out.
    let huge = plan(&patrol(&points(2000), &times(999)), &json!({}));
    let issues = check(&huge, Some(Firmware::Px4));
    let too_many = issues
        .iter()
        .find(|issue| issue.code == PlanIssueCode::TooManyItems)
        .expect("too many items");
    assert_eq!(too_many.params["count"], json!(2 + 2000 * 999));
}

fn acting(actions: Value) -> MissionPlan {
    let mut acting = point("tower", 0);
    acting["dwell_s"] = json!(5.0);
    acting["actions"] = actions;
    plan(&patrol(&[acting], &times(1)), &json!({}))
}

/// The point's commands after the takeoff: waypoint, actions, dwell.
fn point_commands(plan: &MissionPlan, firmware: Firmware) -> Vec<MavCmd> {
    let items = expand(plan, firmware, None, LAUNCH)
        .expect("the plan expands")
        .items;
    let of_point: Vec<_> = items
        .iter()
        .filter(|expanded| expanded.patrol.as_ref().map(|tag| tag.point.as_str()) == Some("tower"))
        .collect();
    assert_eq!(
        of_point.len(),
        items.len() - 2,
        "all but the takeoff and return: {items:?}"
    );
    let dwell = of_point.last().unwrap();
    assert_eq!(dwell.item.params[0], 5.0, "the dwell");
    of_point
        .iter()
        .map(|expanded| expanded.item.command)
        .collect()
}

#[test]
fn point_actions_and_dwell_follow_the_waypoint() {
    let yaw = acting(json!([{ "kind": "yaw", "deg": 90.0 }]));
    assert_eq!(
        point_commands(&yaw, Firmware::ArduPilot),
        [
            MavCmd::MAV_CMD_NAV_WAYPOINT,
            MavCmd::MAV_CMD_CONDITION_YAW,
            MavCmd::MAV_CMD_NAV_LOITER_TIME,
        ]
    );

    let filmed = acting(json!([
        { "kind": "gimbal", "pitch_deg": -45.0, "yaw_deg": 0.0 },
        { "kind": "video_start" },
        { "kind": "video_stop" },
    ]));
    #[expect(deprecated, reason = "DO_MOUNT_CONTROL is what PX4 SITL verified")]
    let mount = MavCmd::MAV_CMD_DO_MOUNT_CONTROL;
    assert_eq!(
        point_commands(&filmed, Firmware::Px4),
        [
            MavCmd::MAV_CMD_NAV_WAYPOINT,
            mount,
            MavCmd::MAV_CMD_VIDEO_START_CAPTURE,
            MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE,
            MavCmd::MAV_CMD_NAV_LOITER_TIME,
        ]
    );

    // A one-photo command is in neither firmware's verified set yet, so the check refuses it.
    let photo = acting(json!([{ "kind": "photo" }]));
    for firmware in [Firmware::ArduPilot, Firmware::Px4] {
        let issues = check(&photo, Some(firmware));
        assert!(
            issues
                .iter()
                .any(|issue| issue.code == PlanIssueCode::FirmwareUnsupported
                    && issue.params["command"] == json!(2000)),
            "{firmware:?}: {issues:?}"
        );
    }
}

/// The map numbers items as each firmware's codec does: ArduPilot's wire starts with home.
#[test]
fn patrol_map_follows_each_codec() {
    let two_laps = plan(&patrol(&points(3), &times(2)), &json!({}));
    for (firmware, profile, version) in [
        (
            Firmware::ArduPilot,
            Profile::Resolved {
                firmware: Firmware::ArduPilot,
            },
            None,
        ),
        (
            Firmware::Px4,
            Profile::Resolved {
                firmware: Firmware::Px4,
            },
            Some(FirmwareVersion {
                major: 1,
                minor: 18,
                patch: 0,
            }),
        ),
    ] {
        let ordered = expand(&two_laps, firmware, None, LAUNCH).expect("the plan expands");
        let wire = MissionCodec::for_vehicle(profile, version)
            .and_then(|codec| codec.encode(&ordered.wire_items()))
            .expect("the codec takes it");
        let map = patrol_map(&ordered.items, firmware);
        assert_eq!(map.entries.len(), 6, "{firmware:?}");
        for entry in &map.entries {
            let id = entry.point_id.as_str();
            let n: usize = id[1..].parse().unwrap();
            let item = &wire[entry.seq as usize];
            assert_eq!(
                item.command,
                MavCmd::MAV_CMD_NAV_WAYPOINT,
                "{firmware:?} {entry:?}"
            );
            assert_eq!(
                item.y,
                ((LAUNCH.lon_deg + 0.0001 * n as f64) * 1e7).round() as i32,
                "{firmware:?} {entry:?}"
            );
        }
        let laps: Vec<PatrolLap> = map.entries.iter().map(|entry| entry.lap).collect();
        assert_eq!(laps, [lap(1), lap(1), lap(1), lap(2), lap(2), lap(2)]);
    }
}

/// The upload record carries the map against the wire it records, after terrain following and
/// the codec.
#[tokio::test]
async fn patrol_map_matches_wire_seq() {
    let up = UploadRig::ardupilot().await;
    let mut body = plan_json(
        &patrol(&points(3), &times(2)),
        &json!({ "rtl_alt_m": 40.0 }),
    );
    body["name"] = json!("two laps");
    let key = up.save(body).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    let wire = record["wire"].as_array().expect("the wire");
    let entries = record["patrol_map"]["entries"]
        .as_array()
        .expect("the patrol map");
    let mut seen = Vec::new();
    for entry in entries {
        let seq = entry["seq"].as_u64().unwrap() as usize;
        let item = &wire[seq];
        assert_eq!(item["seq"], entry["seq"], "{record}");
        assert_eq!(item["command"], json!(16), "a waypoint: {item}");
        let id = entry["point_id"].as_str().unwrap();
        let n: f64 = id[1..].parse().unwrap();
        assert_eq!(
            item["y"],
            json!(((LAUNCH.lon_deg + 0.0001 * n) * 1e7).round() as i64),
            "{entry} names the point at {item}"
        );
        seen.push((id.to_owned(), entry["lap"]["n"].as_u64().unwrap()));
    }
    assert_eq!(
        seen,
        [
            ("p0", 1),
            ("p1", 1),
            ("p2", 1),
            ("p0", 2),
            ("p1", 2),
            ("p2", 2)
        ]
        .map(|(id, lap)| (id.to_owned(), lap))
    );
    let listed = up.records().await;
    assert_eq!(
        listed[0]["patrol_map"], record["patrol_map"],
        "the list reads it back"
    );
}
