//! G4-37: every straight return judged against every fence that can turn on (F1 to F16), the
//! judged fence pinned from prepare through the read-back (R1, R2), and the start check comparing
//! the onboard fence and rally points with the record (V1 to V5, V7).
//!
//! Geometry is laid out in metres east and north of home on the equirectangular projection at
//! home, over flat ground, so every distance a row names is exact to the centimetre.

mod safety_support;
mod safety_world;

use std::collections::BTreeSet;
use std::f64::consts::PI;
use std::time::Duration;

use ops_api::{FenceName, MissionError, Onboard, OnboardItem, UnverifiedCause, UnverifiedKind};
use ops_mission::PlanIssue;
use ops_mission::plan::{
    FenceAction, MissionItem, PlanPoint, RallyPoint, ReserveAction, SafetyProfile, SlotRef,
};
use ops_mission::safety::fence_rtl::{judge_return_fences, read_shapes};
use ops_mission::safety::{
    AckWarning, FenceSet, FenceShape, RallyFault, Reuse, SafetyPlan, SafetyWarning, VERIFY_DEADLINE,
};
use ops_mission::terrain_follow::{Followed, HomeSource};
use safety_support::*;
use safety_world::{
    World, flown, items as mission_items, plan as world_plan, step, vehicle_home, world,
};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MISSION_ITEM_INT_DATA, MavCmd, MavFrame, MavMissionType,
};
use simi_mavlink::{FenceKind, FencePolygon, Firmware, Vertex};
use simi_store::StoreError;

// ---------------------------------------------------------------------------------------------
// Geometry.

const HOME: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};
const HOME_AMSL_M: f64 = 100.0;
const M_PER_DEG_LAT: f64 = 6_371_008.8 * PI / 180.0;

fn m_per_deg_lon() -> f64 {
    M_PER_DEG_LAT * HOME.lat_deg.to_radians().cos()
}

/// The point `east_m` east and `north_m` north of home.
fn at(east_m: f64, north_m: f64) -> PlanPoint {
    PlanPoint {
        lat_deg: HOME.lat_deg + north_m / M_PER_DEG_LAT,
        lon_deg: HOME.lon_deg + east_m / m_per_deg_lon(),
    }
}

fn vertex(east_m: f64, north_m: f64) -> Vertex {
    let p = at(east_m, north_m);
    Vertex {
        lat_e7: (p.lat_deg * 1e7).round() as i32,
        lon_e7: (p.lon_deg * 1e7).round() as i32,
    }
}

fn polygon(kind: FenceKind, corners: &[(f64, f64)]) -> FenceShape {
    FenceShape::Polygon(FencePolygon {
        kind,
        vertices: corners.iter().map(|&(e, n)| vertex(e, n)).collect(),
    })
}

/// The rectangle from `(west, south)` to `(east, north)`, in metres from home.
fn rect(kind: FenceKind, west: f64, south: f64, east: f64, north: f64) -> FenceShape {
    polygon(
        kind,
        &[(west, south), (east, south), (east, north), (west, north)],
    )
}

/// A keep-in around everything the tests fly.
fn big_keep_in() -> FenceShape {
    rect(FenceKind::Inclusion, -900.0, -900.0, 900.0, 900.0)
}

fn rally_at(east_m: f64, north_m: f64) -> RallyPoint {
    let p = at(east_m, north_m);
    rally(p.lat_deg, p.lon_deg, 30.0)
}

/// Fence items as a download reads them, in order.
fn wire(items: &[(MavCmd, f32, Vertex)]) -> Vec<MISSION_ITEM_INT_DATA> {
    items
        .iter()
        .enumerate()
        .map(|(seq, &(command, param1, at))| MISSION_ITEM_INT_DATA {
            seq: seq as u16,
            command,
            frame: MavFrame::MAV_FRAME_GLOBAL,
            param1,
            x: at.lat_e7,
            y: at.lon_e7,
            mission_type: MavMissionType::MAV_MISSION_TYPE_FENCE,
            autocontinue: 1,
            ..MISSION_ITEM_INT_DATA::DEFAULT
        })
        .collect()
}

/// A downloaded fence item set, read as the assembly reads it.
fn downloaded(items: &[(MavCmd, f32, Vertex)], n: u8) -> FenceSet {
    FenceSet {
        shapes: read_shapes(&wire(items)),
        hash: hash(n),
    }
}

// ---------------------------------------------------------------------------------------------
// Vehicles and plans.

/// ArduCopter 4.6.3 with the fence on: `FENCE_TYPE` `bits`, breach action RTL, a 1 km circle, a
/// floor out of reach, and inclusions intersected.
fn ardupilot_fence(bits: i64) -> Vehicle {
    let mut vehicle = Vehicle::ardupilot();
    vehicle.put("FENCE_ENABLE", int(1));
    vehicle.put("FENCE_TYPE", int(bits));
    vehicle.put("FENCE_ACTION", int(1));
    vehicle.set("FENCE_RADIUS", real(1000.0), REAL);
    vehicle.set("FENCE_ALT_MIN", real(-10.0), REAL);
    vehicle.set("FENCE_OPTIONS", int(0), I16);
    vehicle.set("FENCE_MARGIN", real(2.0), REAL);
    vehicle
}

/// The same on ArduCopter 4.5.7.
fn ardupilot_45_fence(bits: i64) -> Vehicle {
    let mut vehicle = ardupilot_fence(bits);
    vehicle.version = Some(version(4, 5, 7));
    vehicle
}

/// PX4 1.18 with `GF_ACTION` Hold and the two distance limits (0 is off).
fn px4_fence(hor_m: f32, ver_m: f32) -> Vehicle {
    let mut vehicle = Vehicle::px4();
    vehicle.set("GF_MAX_HOR_DIST", real(hor_m), REAL);
    vehicle.set("GF_MAX_VER_DIST", real(ver_m), REAL);
    vehicle
}

/// An onboard fence stage with breach action RTL.
fn staged() -> SafetyProfile {
    SafetyProfile {
        fence_action: Some(FenceAction::Rtl),
        ..empty()
    }
}

fn area() -> FenceName {
    fence("area")
}

fn flat() -> World {
    world(120, |_| HOME_AMSL_M as f32)
}

struct Mission {
    items: Vec<MissionItem>,
    followed: Followed,
}

fn waypoint_at(id: &str, east_m: f64, north_m: f64) -> Value {
    let p = at(east_m, north_m);
    step(
        id,
        json!({ "kind": "waypoint", "at": { "lat_deg": p.lat_deg, "lon_deg": p.lon_deg },
                "alt": { "m": 30.0, "frame": "relative" }, "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// A takeoff from home (head step 0), `head` after it, then a return to launch (tail step 0).
async fn fly_steps(world: &World, firmware: Firmware, head: Vec<Value>) -> Mission {
    let mut steps = vec![step(
        "takeoff",
        json!({ "kind": "takeoff", "alt": { "m": 30.0, "frame": "relative" } }),
    )];
    steps.extend(head);
    let followed = flown(
        world,
        &world_plan(&steps, "rtl"),
        firmware,
        HOME,
        HOME_AMSL_M,
    )
    .await;
    Mission {
        items: mission_items(&steps, "rtl"),
        followed,
    }
}

/// A takeoff from home, waypoints 30 m up at `points` (head steps 1, 2, ...), a return to launch.
async fn fly(world: &World, firmware: Firmware, points: &[(f64, f64)]) -> Mission {
    let head = points
        .iter()
        .enumerate()
        .map(|(i, &(e, n))| waypoint_at(&format!("w{i}"), e, n))
        .collect();
    fly_steps(world, firmware, head).await
}

/// Prepares `profile` with the mission and judges its returns against the fences.
async fn prepare_and_judge(
    rig: &Rig,
    profile: &SafetyProfile,
    fences: &[FenceName],
    mission: &Mission,
) -> (SafetyPlan, Result<(), Vec<PlanIssue>>) {
    let mut plan = rig
        .prepare_for(profile, rtl(10), Some(&mission.items), fences)
        .await
        .unwrap_or_else(|error| panic!("prepared: {error:?}"));
    let judged = judge_return_fences(&mission.followed, &mut plan);
    (plan, judged)
}

fn not_judged(plan: &SafetyPlan) -> bool {
    plan.warnings.contains(&SafetyWarning::RtlFenceNotJudged)
}

/// One `rtl_leaves_fence` issue: the step that starts the return, its target, the fence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Leaves {
    slot: Option<SlotRef>,
    index: Option<usize>,
    target: String,
    fence: String,
}

fn head_step(index: usize, target: &str, fence_: &str) -> Leaves {
    Leaves {
        slot: Some(SlotRef::Head),
        index: Some(index),
        target: target.to_owned(),
        fence: fence_.to_owned(),
    }
}

/// Every issue as [`Leaves`], each checked to be an `rtl_leaves_fence` error with a point.
fn leaves(issues: &[PlanIssue]) -> Vec<Leaves> {
    assert!(!issues.is_empty(), "an Err carries its issues");
    issues
        .iter()
        .map(|issue| {
            assert_eq!(
                serde_json::to_value(issue.code).unwrap(),
                json!("rtl_leaves_fence"),
                "{issue:?}"
            );
            let point = &issue.params["point"];
            assert!(
                point["lat_deg"].is_number() && point["lon_deg"].is_number(),
                "a point: {issue:?}"
            );
            let text = |key: &str| {
                issue.params[key]
                    .as_str()
                    .unwrap_or_else(|| panic!("{key} in {issue:?}"))
                    .to_owned()
            };
            Leaves {
                slot: issue.slot.clone(),
                index: issue.step_index,
                target: text("target"),
                fence: text("fence"),
            }
        })
        .collect()
}

fn set(found: Vec<Leaves>) -> BTreeSet<Leaves> {
    let count = found.len();
    let set: BTreeSet<Leaves> = found.into_iter().collect();
    assert_eq!(set.len(), count, "one issue per step, target and fence");
    set
}

fn fences_named(found: &[Leaves]) -> BTreeSet<&str> {
    found.iter().map(|leaves| leaves.fence.as_str()).collect()
}

fn targets_named(found: &[Leaves]) -> BTreeSet<&str> {
    found.iter().map(|leaves| leaves.target.as_str()).collect()
}

// ---------------------------------------------------------------------------------------------
// F1 to F16: the judgment.

/// F1.
#[tokio::test]
async fn rtl_line_leaving_keep_in_found() {
    let world = flat();
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    // A strip up from home and a block north of it: every leg flies inside, the straight
    // returns from the far legs cut the corner south-east of the block.
    rig.lock().registry.insert(
        area(),
        vec![polygon(
            FenceKind::Inclusion,
            &[
                (-30.0, -30.0),
                (30.0, -30.0),
                (30.0, 70.0),
                (430.0, 70.0),
                (430.0, 430.0),
                (-30.0, 430.0),
            ],
        )],
    );
    let mission = fly(
        &world,
        Firmware::ArduPilot,
        &[(0.0, 400.0), (400.0, 400.0), (400.0, 100.0), (0.0, 100.0)],
    )
    .await;
    let (_, judged) = prepare_and_judge(&rig, &staged(), &[area()], &mission).await;
    let found = set(leaves(
        &judged.expect_err("the returns from the far legs leave the keep-in"),
    ));
    assert_eq!(
        found,
        BTreeSet::from([
            head_step(2, "home", "area"),
            head_step(3, "home", "area"),
            head_step(4, "home", "area"),
        ])
    );
}

/// F2.
#[tokio::test]
async fn rtl_line_crossing_keep_out_found() {
    let world = flat();
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    // Astride the line from home to the rally point, north-east of home.
    rig.lock().onboard = Some(fence_set(
        vec![rect(FenceKind::Exclusion, 130.0, 130.0, 170.0, 170.0)],
        1,
    ));
    rig.lock().rally = vec![rally_at(300.0, 300.0)];
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = leaves(&judged.expect_err("the keep-out cuts the returns to the rally point"));
    assert_eq!(fences_named(&found), BTreeSet::from(["area"]));
    assert!(
        found
            .iter()
            .any(|leaves| leaves.slot.is_some() && leaves.target == "rally[0]"),
        "a return from the path to the rally point: {found:?}"
    );
    assert!(
        found
            .iter()
            .any(|leaves| leaves.slot.is_none() && leaves.index.is_none()),
        "the rally point's line home: {found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|leaves| leaves.slot.is_some() && leaves.target == "home"),
        "the returns home stay clear: {found:?}"
    );
}

/// F3.
#[tokio::test]
async fn swept_returns_catch_fence_between_starts() {
    let world = flat();
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    // One metre wide, 98 m from the return from the first waypoint and 141 m from the return
    // from the second: only returns from inside the leg between them meet it.
    rig.lock().onboard = Some(fence_set(
        vec![rect(FenceKind::Exclusion, 99.5, 299.5, 100.5, 300.5)],
        1,
    ));
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 400.0), (400.0, 400.0)]).await;
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = set(leaves(&judged.expect_err("the swept triangle meets it")));
    assert_eq!(found, BTreeSet::from([head_step(2, "home", "area")]));
}

/// F4.
#[tokio::test]
async fn circle_fence_radius_judged() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(100.0, 0.0)]).await;
    let circle = || {
        let mut vehicle = ardupilot_fence(0b010);
        vehicle.put("FENCE_RADIUS", real(300.0));
        vehicle
    };

    let rig = Rig::new(circle()).await;
    rig.lock().rally = vec![rally_at(0.0, 298.0)];
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = leaves(&judged.expect_err("298 m is inside the 3 m margin of 300 m"));
    assert_eq!(fences_named(&found), BTreeSet::from(["circle"]));
    assert!(targets_named(&found).contains("rally[0]"), "{found:?}");

    let rig = Rig::new(circle()).await;
    rig.lock().rally = vec![rally_at(0.0, 296.0)];
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged, Ok(()), "296 m keeps the margin");
}

/// F5.
#[tokio::test]
async fn px4_max_distance_judged() {
    let world = flat();
    let mission = fly(&world, Firmware::Px4, &[(100.0, 0.0)]).await;

    let rig = Rig::new(px4_fence(300.0, 0.0)).await;
    rig.lock().rally = vec![rally_at(0.0, 298.0)];
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = leaves(&judged.expect_err("298 m is inside the 3 m margin of 300 m"));
    assert_eq!(fences_named(&found), BTreeSet::from(["max_distance"]));
    assert!(targets_named(&found).contains("rally[0]"), "{found:?}");

    let rig = Rig::new(px4_fence(300.0, 0.0)).await;
    rig.lock().rally = vec![rally_at(0.0, 296.0)];
    let (_, judged) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged, Ok(()), "296 m keeps the margin");
}

/// F6.
#[tokio::test]
async fn fence_floor_against_final_altitude() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 100.0)]).await;
    // A landing battery reserve lets a hovering return through (G4-22 M1).
    let profile = with_battery(25, ReserveAction::Land);
    let floor = |vehicle: &mut Vehicle, alt_min_m: f32, final_cm: i64, rally_: bool| {
        vehicle.put("FENCE_ALT_MIN", real(alt_min_m));
        vehicle.put("RTL_ALT_FINAL", int(final_cm));
        if rally_ {
            vehicle.rally = vec![rally_at(200.0, 0.0)];
        }
    };
    let floor_targets = |found: &[Leaves]| -> BTreeSet<String> {
        found
            .iter()
            .filter(|leaves| leaves.fence == "floor")
            .map(|leaves| leaves.target.clone())
            .collect()
    };

    // (a) 4.6 hovers at RTL_ALT_FINAL with the floor on: 5 m breaches a 10 m floor at every
    // target, 15 m clears it.
    let rig = Rig::new(ardupilot_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 500, true);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    let found = leaves(&judged_.expect_err("a 5 m hover under a 10 m floor"));
    assert_eq!(
        floor_targets(&found),
        BTreeSet::from(["home".to_owned(), "rally[0]".to_owned()]),
        "{found:?}"
    );
    let rig = Rig::new(ardupilot_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 1500, true);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    assert_eq!(judged_, Ok(()), "a 15 m hover clears a 10 m floor");

    // (b) 4.6 turns the floor off while it lands.
    let rig = Rig::new(ardupilot_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 0, true);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    assert_eq!(judged_, Ok(()), "4.6 lands through its own floor");

    // (c) 4.5 never turns it off: landing at home breaches a floor above home.
    let rig = Rig::new(ardupilot_45_fence(0b1000)).await;
    floor(&mut rig.lock(), 1.0, 0, false);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    let found = leaves(&judged_.expect_err("4.5 lands through a 1 m floor"));
    assert_eq!(
        floor_targets(&found),
        BTreeSet::from(["home".to_owned()]),
        "{found:?}"
    );
    let rig = Rig::new(ardupilot_45_fence(0b1000)).await;
    floor(&mut rig.lock(), -10.0, 0, false);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    assert_eq!(judged_, Ok(()), "a floor below home is never reached");

    // (d) 4.5 landing at a rally point: the ground there is not known.
    let rig = Rig::new(ardupilot_45_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 0, true);
    let (plan, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    assert!(
        not_judged(&plan),
        "a 4.5 landing off home keeps the warning"
    );

    // (e) 4.5 hovering at 15 m: the battery failsafe lands it through the floor at home; at a
    // rally point that landing is not judged.
    let rig = Rig::new(ardupilot_45_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 1500, false);
    let (_, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    let found = leaves(&judged_.expect_err("the landing under the hover breaches the floor"));
    assert_eq!(
        floor_targets(&found),
        BTreeSet::from(["home".to_owned()]),
        "{found:?}"
    );
    let rig = Rig::new(ardupilot_45_fence(0b1000)).await;
    floor(&mut rig.lock(), 10.0, 1500, true);
    let (plan, judged_) = prepare_and_judge(&rig, &profile, &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    assert!(
        not_judged(&plan),
        "a 4.5 landing off home under a hover keeps the warning"
    );
}

/// F7.
#[tokio::test]
async fn floor_frame_other_than_home_keeps_warning() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 100.0)]).await;
    let floor = |frame: i64| {
        let mut vehicle = Vehicle::ardupilot_47();
        vehicle.put("FENCE_ENABLE", int(1));
        vehicle.put("FENCE_TYPE", int(0b1000));
        vehicle.set("FENCE_ALT_MIN", real(10.0), REAL);
        vehicle.set("FENCE_ALT_MIN_TP", int(frame), I8);
        vehicle.set("FENCE_OPTIONS", int(0), I16);
        vehicle
    };
    for frame in [0, 2, 3] {
        let rig = Rig::new(floor(frame)).await;
        let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
        assert_eq!(judged_, Ok(()), "FENCE_ALT_MIN_TP {frame}");
        assert!(
            not_judged(&plan),
            "FENCE_ALT_MIN_TP {frame} keeps the warning"
        );
    }
    let rig = Rig::new(floor(1)).await;
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(
        judged_,
        Ok(()),
        "a 15 m return clears a 10 m floor above home"
    );
    assert!(!not_judged(&plan), "above home is judged");
}

/// F8.
#[tokio::test]
async fn px4_max_vertical_against_return_altitude() {
    let world = flat();
    let mission = fly(&world, Firmware::Px4, &[(100.0, 0.0)]).await;
    let rig = Rig::new(px4_fence(0.0, 100.0)).await;
    // RTL_RETURN_ALT 90 above each destination: 90 m home, 98 m toward a rally point 8 m up.
    let mut rally_ = rally_at(0.0, 200.0);
    rally_.alt_m = 8.0;
    rig.lock().rally = vec![rally_];
    let (_, judged_) = prepare_and_judge(&rig, &with_rtl_alt(90.0), &[], &mission).await;
    let found = leaves(&judged_.expect_err("98 m is inside the 3 m margin of 100 m"));
    assert_eq!(fences_named(&found), BTreeSet::from(["max_height"]));
    assert_eq!(targets_named(&found), BTreeSet::from(["rally[0]"]));
}

/// F9.
#[tokio::test]
async fn rtl_inside_fences_drops_warning() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0), (300.0, 300.0)]).await;
    let modelled = || {
        let mut vehicle = ardupilot_fence(0b1110);
        vehicle.put("FENCE_ALT_MIN", real(5.0));
        vehicle.onboard = Some(fence_set(vec![big_keep_in()], 1));
        vehicle.rally = vec![rally_at(200.0, 200.0)];
        vehicle
    };
    let rig = Rig::new(modelled()).await;
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    assert!(!not_judged(&plan), "every return judged inside");
    rig.push_plan(plan, &[])
        .await
        .expect("no acknowledgement is needed");

    let rig = Rig::new(modelled()).await;
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    rig.push_plan(plan, &[AckWarning::RtlFenceNotJudged])
        .await
        .expect("an acknowledgement the judgment made needless is no error");

    let mission = fly(&world, Firmware::Px4, &[(0.0, 300.0), (300.0, 300.0)]).await;
    let rig = Rig::new(px4_fence(1000.0, 200.0)).await;
    rig.lock().onboard = Some(fence_set(vec![big_keep_in()], 1));
    rig.lock().rally = vec![rally_at(200.0, 200.0)];
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    assert!(!not_judged(&plan), "every return judged inside");
    rig.push_plan(plan, &[])
        .await
        .expect("no acknowledgement is needed");
}

/// F10.
#[tokio::test]
async fn unreadable_vehicle_fence_keeps_warning() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;
    let return_point = [
        (
            MavCmd::MAV_CMD_NAV_FENCE_RETURN_POINT,
            0.0,
            vertex(10.0, 10.0),
        ),
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            3.0,
            vertex(-900.0, -900.0),
        ),
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            3.0,
            vertex(900.0, -900.0),
        ),
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            3.0,
            vertex(0.0, 900.0),
        ),
    ];
    // A run that says four vertices and holds three.
    let corrupt_run = [
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            4.0,
            vertex(-900.0, -900.0),
        ),
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            4.0,
            vertex(900.0, -900.0),
        ),
        (
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            4.0,
            vertex(0.0, 900.0),
        ),
    ];
    assert!(read_shapes(&wire(&return_point)).is_err(), "a return point");
    assert!(read_shapes(&wire(&corrupt_run)).is_err(), "a corrupt run");
    // 1 200 edges, more than the area may hold, around everything flown.
    let many_edges: Vec<(f64, f64)> = (0..1200)
        .map(|k| {
            let angle = f64::from(k) * 2.0 * PI / 1200.0;
            (2000.0 * angle.cos(), 2000.0 * angle.sin())
        })
        .collect();

    type Setup = Box<dyn Fn(&mut Vehicle)>;
    let cases: Vec<(&str, Setup, HomeSource)> = vec![
        (
            "download failed",
            Box::new(|v| {
                v.fence_download_fault = Some(MissionError::NoResponse {
                    onboard: Onboard::Untouched,
                });
            }),
            vehicle_home(HOME_AMSL_M),
        ),
        (
            "an ArduPilot return point",
            Box::new(move |v| v.onboard = Some(downloaded(&return_point, 2))),
            vehicle_home(HOME_AMSL_M),
        ),
        (
            "a corrupt run",
            Box::new(move |v| v.onboard = Some(downloaded(&corrupt_run, 3))),
            vehicle_home(HOME_AMSL_M),
        ),
        (
            "an unknown breach action",
            Box::new(|v| v.put("FENCE_ACTION", int(6))),
            vehicle_home(HOME_AMSL_M),
        ),
        (
            "home assumed at the takeoff",
            Box::new(|_| {}),
            HomeSource::PlannedTakeoff,
        ),
        (
            "an area of too many edges",
            Box::new(move |v| {
                v.onboard = Some(fence_set(
                    vec![polygon(FenceKind::Inclusion, &many_edges)],
                    4,
                ));
            }),
            vehicle_home(HOME_AMSL_M),
        ),
    ];
    for (case, setup, source) in cases {
        let rig = Rig::new(ardupilot_fence(0b100)).await;
        rig.lock().onboard = Some(fence_set(vec![big_keep_in()], 1));
        setup(&mut rig.lock());
        let mut followed = mission.followed.clone();
        followed.home.source = source;
        let mut plan = rig
            .prepare_for(&empty(), rtl(10), Some(&mission.items), &[])
            .await
            .unwrap_or_else(|error| panic!("{case}: prepared: {error:?}"));
        assert_eq!(
            judge_return_fences(&followed, &mut plan),
            Ok(()),
            "{case}: no issue"
        );
        assert!(not_judged(&plan), "{case}: the warning stays");
        let error = rig
            .push_plan(plan, &[])
            .await
            .err()
            .unwrap_or_else(|| panic!("{case}: the warning needs an acknowledgement"));
        assert_eq!(code(&error), "warning_ack_required", "{case}");
        assert_eq!(error.status().as_u16(), 422, "{case}");
        assert_eq!(
            params(&error)["warnings"],
            json!(["rtl_fence_not_judged"]),
            "{case}"
        );
    }
}

/// F11.
#[tokio::test]
async fn inclusion_combination_follows_firmware() {
    let world = flat();
    // The return from home to the rally point leaves the first inclusion only inside the
    // second: inside their union, outside their intersection.
    let inclusions = || {
        fence_set(
            vec![
                rect(FenceKind::Inclusion, -50.0, -50.0, 250.0, 250.0),
                rect(FenceKind::Inclusion, 150.0, 100.0, 450.0, 300.0),
            ],
            1,
        )
    };
    let union_ = |mut vehicle: Vehicle| {
        vehicle.put("FENCE_OPTIONS", int(0b10));
        vehicle
    };
    let ardupilot = fly(&world, Firmware::ArduPilot, &[(0.0, 200.0)]).await;
    let px4 = fly(&world, Firmware::Px4, &[(0.0, 200.0)]).await;
    let cases: [(&str, Vehicle, &Mission, bool); 4] = [
        (
            "4.6, FENCE_OPTIONS bit1",
            union_(ardupilot_fence(0b100)),
            &ardupilot,
            true,
        ),
        ("4.6, bit1 off", ardupilot_fence(0b100), &ardupilot, false),
        (
            "4.5, bit1 is Plane-only",
            union_(ardupilot_45_fence(0b100)),
            &ardupilot,
            false,
        ),
        ("PX4 ANDs every polygon", px4_fence(0.0, 0.0), &px4, false),
    ];
    for (case, vehicle, mission, passes) in cases {
        let rig = Rig::new(vehicle).await;
        rig.lock().onboard = Some(inclusions());
        rig.lock().rally = vec![rally_at(400.0, 200.0)];
        let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], mission).await;
        if passes {
            assert_eq!(judged_, Ok(()), "{case}");
        } else {
            let found = leaves(&judged_.err().unwrap_or_else(|| panic!("{case}: refused")));
            assert_eq!(fences_named(&found), BTreeSet::from(["area"]), "{case}");
        }
    }
}

/// F12.
#[tokio::test]
async fn fence_margin_is_three_metres() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 100.0)]).await;
    // The rally point due east of home; the keep-out's north edge `gap_m` south of the line
    // between them, the closest any return comes.
    for (gap_m, found) in [(2.9, true), (3.1, false)] {
        let rig = Rig::new(ardupilot_fence(0b100)).await;
        rig.lock().onboard = Some(fence_set(
            vec![rect(FenceKind::Exclusion, 100.0, -60.0, 200.0, -gap_m)],
            1,
        ));
        rig.lock().rally = vec![rally_at(300.0, 0.0)];
        let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
        if found {
            let issues = leaves(&judged_.expect_err("2.9 m is inside the margin"));
            assert_eq!(fences_named(&issues), BTreeSet::from(["area"]));
        } else {
            assert_eq!(judged_, Ok(()), "3.1 m keeps the margin");
        }
    }
}

/// F13.
#[tokio::test]
async fn stage_judges_the_planned_fence() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;
    let across_path = || rect(FenceKind::Exclusion, -20.0, 100.0, 20.0, 120.0);

    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().registry.insert(area(), vec![big_keep_in()]);
    rig.lock().onboard = Some(fence_set(vec![across_path()], 1));
    let (_, judged_) = prepare_and_judge(&rig, &staged(), &[area()], &mission).await;
    assert_eq!(
        judged_,
        Ok(()),
        "the fence the vehicle holds now is replaced"
    );
    assert_eq!(rig.lock().fence_downloads, 0, "prepare downloads no fence");

    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock()
        .registry
        .insert(area(), vec![big_keep_in(), across_path()]);
    let (_, judged_) = prepare_and_judge(&rig, &staged(), &[area()], &mission).await;
    let found = leaves(&judged_.expect_err("the planned keep-out crosses the path"));
    assert_eq!(fences_named(&found), BTreeSet::from(["area"]));
    assert_eq!(rig.lock().fence_downloads, 0, "prepare downloads no fence");
}

/// F14.
#[tokio::test]
async fn onboard_circles_judged() {
    let world = flat();

    let mission = fly(&world, Firmware::Px4, &[(100.0, 0.0)]).await;
    let around_home = [(
        MavCmd::MAV_CMD_NAV_FENCE_CIRCLE_INCLUSION,
        500.0,
        vertex(0.0, 0.0),
    )];
    for (north_m, passes) in [(400.0, true), (498.0, false)] {
        let rig = Rig::new(px4_fence(0.0, 0.0)).await;
        rig.lock().onboard = Some(downloaded(&around_home, 1));
        rig.lock().rally = vec![rally_at(0.0, north_m)];
        let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
        if passes {
            assert_eq!(judged_, Ok(()), "rally {north_m} m inside a 500 m circle");
        } else {
            let found = leaves(&judged_.expect_err("498 m is inside the margin of 500 m"));
            assert_eq!(fences_named(&found), BTreeSet::from(["area"]));
            assert!(targets_named(&found).contains("rally[0]"), "{found:?}");
        }
    }

    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;
    // A 50 m keep-out circle on the path, then one whose centre is 54 m east of it.
    for (east_m, passes) in [(0.0, false), (54.0, true)] {
        let rig = Rig::new(ardupilot_fence(0b100)).await;
        rig.lock().onboard = Some(downloaded(
            &[(
                MavCmd::MAV_CMD_NAV_FENCE_CIRCLE_EXCLUSION,
                50.0,
                vertex(east_m, 150.0),
            )],
            1,
        ));
        let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
        if passes {
            assert_eq!(judged_, Ok(()), "4 m clear keeps the margin");
        } else {
            let found = leaves(&judged_.expect_err("the circle sits across the return"));
            assert_eq!(fences_named(&found), BTreeSet::from(["area"]));
        }
    }
}

/// F15.
#[tokio::test]
async fn unknown_path_keeps_warning() {
    let world = flat();
    let fenced = || {
        let mut vehicle = ardupilot_fence(0b100);
        vehicle.onboard = Some(fence_set(vec![big_keep_in()], 1));
        vehicle
    };

    // A command the flight model does not know, where the second waypoint was.
    let mut mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0), (300.0, 300.0)]).await;
    let second = mission
        .followed
        .items
        .iter()
        .position(|expanded| expanded.from.slot == SlotRef::Head && expanded.from.index == 2)
        .expect("the second waypoint");
    mission.followed.items[second].item.command = MavCmd::MAV_CMD_NAV_SPLINE_WAYPOINT;
    let rig = Rig::new(fenced()).await;
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()), "an unknown command");
    assert!(not_judged(&plan), "an unknown command keeps the warning");

    // A loiter circling 20 m around its position.
    let p = at(0.0, 300.0);
    let loiter = step(
        "loiter",
        json!({ "kind": "loiter_turns", "at": { "lat_deg": p.lat_deg, "lon_deg": p.lon_deg },
                "alt": { "m": 30.0, "frame": "relative" }, "turns": 2.0, "radius_m": 20.0 }),
    );
    let mission = fly_steps(
        &world,
        Firmware::ArduPilot,
        vec![waypoint_at("w0", 0.0, 200.0), loiter],
    )
    .await;
    let rig = Rig::new(fenced()).await;
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()), "a loiter with a radius");
    assert!(
        not_judged(&plan),
        "a loiter with a radius keeps the warning"
    );
}

/// F16.
#[tokio::test]
async fn flown_leg_outside_fence_found() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0), (300.0, 300.0)]).await;
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    // Across the leg between the two waypoints, clear of every other return.
    rig.lock().onboard = Some(fence_set(
        vec![rect(FenceKind::Exclusion, 140.0, 290.0, 160.0, 310.0)],
        1,
    ));
    rig.lock().rally = vec![rally_at(300.0, 0.0)];
    let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = set(leaves(
        &judged_.expect_err("the leg itself crosses the keep-out"),
    ));
    assert_eq!(
        found,
        BTreeSet::from([
            head_step(2, "home", "area"),
            head_step(2, "rally[0]", "area"),
        ])
    );

    let mission = fly(&world, Firmware::Px4, &[(0.0, 400.0)]).await;
    let rig = Rig::new(px4_fence(300.0, 0.0)).await;
    let (_, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    let found = set(leaves(
        &judged_.expect_err("the leg ends 400 m out, past 300 m"),
    ));
    assert!(
        found.contains(&head_step(1, "home", "max_distance")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .all(|leaves| leaves.fence == "max_distance" && leaves.target == "home"),
        "{found:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// R1, R2: the judged fence is the recorded fence.

/// R1.
#[tokio::test]
async fn fence_changed_before_readback_fails_push() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;
    let judged_inside = |judged_: Result<(), Vec<PlanIssue>>| {
        assert_eq!(judged_, Ok(()), "every return inside");
    };

    // (a) No stage: another tool uploads a fence while the push writes.
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().onboard = Some(fence_set(vec![big_keep_in()], 1));
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    judged_inside(judged_);
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.onboard = Some(fence_set(
            vec![
                big_keep_in(),
                rect(FenceKind::Exclusion, -20.0, 100.0, 20.0, 120.0),
            ],
            2,
        ));
    });
    let error = rig
        .push_plan(plan, &[])
        .await
        .err()
        .expect("the fence read back is not the one judged");
    assert_eq!(code(&error), "safety_fence_failed");
    assert_eq!(params(&error)["cause"], json!("not_verified"));
    assert!(rig.record().await.is_none(), "nothing is verified");

    // (a) The read-back download finds the mission slot taken.
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().onboard = Some(fence_set(vec![big_keep_in()], 1));
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    judged_inside(judged_);
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.fence_download_fault = Some(MissionError::Busy);
    });
    let error = rig
        .push_plan(plan, &[])
        .await
        .err()
        .expect("the fence cannot be read back");
    assert_eq!(code(&error), "mission_busy");
    assert!(rig.record().await.is_none(), "nothing is verified");

    // (b) Stage: the registry fence is edited after it was judged.
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().registry.insert(area(), vec![big_keep_in()]);
    let (plan, judged_) = prepare_and_judge(&rig, &staged(), &[area()], &mission).await;
    judged_inside(judged_);
    let judged_hash = rig.lock().planned_set(&[area()]).hash;
    rig.lock().registry.insert(
        area(),
        vec![
            big_keep_in(),
            rect(FenceKind::Exclusion, -20.0, 100.0, 20.0, 120.0),
        ],
    );
    let error = rig
        .push_plan(plan, &[])
        .await
        .err()
        .expect("the vehicle holds the edited fence, not the judged one");
    assert_eq!(code(&error), "safety_fence_failed");
    assert_eq!(params(&error)["cause"], json!("not_verified"));
    assert!(rig.record().await.is_none(), "nothing is verified");
    assert_eq!(rig.lock().fence_uploads.len(), 1);
    assert_ne!(rig.lock().onboard_set().hash, judged_hash);
}

fn recorded_hash(applied: &Value) -> &str {
    applied["fence_sha256"]
        .as_str()
        .unwrap_or_else(|| panic!("fence_sha256 in {applied}"))
}

/// R2.
#[tokio::test]
async fn applied_records_onboard_fence_hash() {
    let world = flat();
    let mission = fly(&world, Firmware::ArduPilot, &[(0.0, 300.0)]).await;

    // A stage: the planned fence, judged and uploaded.
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().registry.insert(area(), vec![big_keep_in()]);
    let (plan, judged_) = prepare_and_judge(&rig, &staged(), &[area()], &mission).await;
    assert_eq!(judged_, Ok(()));
    let pushed = rig.push_plan(plan, &[]).await.expect("lands");
    let held = rig.lock().onboard_set().hash;
    assert_eq!(held, rig.lock().planned_set(&[area()]).hash);
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    assert_eq!(recorded_hash(&applied), held.as_str());
    let (.., record) = rig.record().await.expect("recorded");
    assert_eq!(recorded_hash(&record), held.as_str());

    // No stage: what the read-back downloaded.
    let rig = Rig::new(ardupilot_fence(0b100)).await;
    rig.lock().onboard = Some(fence_set(vec![big_keep_in()], 1));
    let (plan, judged_) = prepare_and_judge(&rig, &empty(), &[], &mission).await;
    assert_eq!(judged_, Ok(()));
    rig.push_plan(plan, &[]).await.expect("lands");
    let (.., record) = rig.record().await.expect("recorded");
    assert_eq!(recorded_hash(&record), hash(1).as_str());

    // A safety-only push, on both firmware.
    for vehicle in [Vehicle::ardupilot(), Vehicle::px4()] {
        let rig = Rig::new(vehicle).await;
        rig.lock().onboard = Some(fence_set(
            vec![rect(FenceKind::Exclusion, 500.0, 500.0, 520.0, 520.0)],
            4,
        ));
        rig.push(&with_rtl_alt(40.0), rtl(10)).await.expect("lands");
        let (.., record) = rig.record().await.expect("recorded");
        assert_eq!(recorded_hash(&record), hash(4).as_str());
    }
}

// ---------------------------------------------------------------------------------------------
// V1 to V5, V7: the start check downloads the onboard fence and rally points.

/// A safety-only push over an onboard fence and one rally point, with the counters cleared.
async fn pushed(vehicle: Vehicle) -> Rig {
    let rig = Rig::new(vehicle).await;
    rig.lock().onboard = Some(fence_set(
        vec![rect(FenceKind::Exclusion, 500.0, 500.0, 520.0, 520.0)],
        1,
    ));
    rig.lock().rally = vec![rally_at(200.0, 200.0)];
    rig.push(&with_rtl_alt(40.0), rtl(10))
        .await
        .expect("the push lands");
    rig.forget_sends();
    let mut vehicle = rig.lock();
    vehicle.fence_downloads = 0;
    vehicle.rally_downloads = 0;
    drop(vehicle);
    rig
}

fn vehicles() -> [fn() -> Vehicle; 2] {
    [Vehicle::ardupilot, Vehicle::px4]
}

/// V1.
#[tokio::test]
async fn start_check_compares_onboard_fence() {
    for build in vehicles() {
        let rig = pushed(build()).await;
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
        // Another tool's fence upload, no parameter changed.
        rig.lock().onboard = Some(fence_set(
            vec![rect(FenceKind::Exclusion, 0.0, 100.0, 50.0, 150.0)],
            2,
        ));
        let refused = rig.verify(Reuse::Fresh).await;
        assert_eq!(
            refused,
            Err(UnverifiedCause::OnboardDiffers {
                item: OnboardItem::Fence
            })
        );
        assert_eq!(refused.unwrap_err().kind(), UnverifiedKind::Differs);
    }
}

/// V2.
#[tokio::test]
async fn start_check_compares_rally_points() {
    for build in vehicles() {
        let rig = pushed(build()).await;
        rig.lock().rally = vec![rally_at(200.0, 210.0)];
        let refused = rig.verify(Reuse::Fresh).await;
        assert_eq!(
            refused,
            Err(UnverifiedCause::OnboardDiffers {
                item: OnboardItem::Rally
            })
        );
        assert_eq!(refused.unwrap_err().kind(), UnverifiedKind::Differs);
    }
}

/// V3.
#[tokio::test]
async fn start_check_unreadable_onboard_is_temporary() {
    let no_response = MissionError::NoResponse {
        onboard: Onboard::Untouched,
    };
    for fault in [no_response, MissionError::Busy] {
        let rig = pushed(Vehicle::ardupilot()).await;
        rig.lock().fence_download_fault = Some(fault);
        let refused = rig.verify(Reuse::Fresh).await;
        assert_eq!(
            refused,
            Err(UnverifiedCause::OnboardUnreadable {
                item: OnboardItem::Fence
            }),
            "{fault:?}"
        );
        let kind = refused.unwrap_err().kind();
        assert_eq!(kind, UnverifiedKind::Unreadable);
        assert!(!kind.permanent(), "asking again may pass");

        let rig = pushed(Vehicle::ardupilot()).await;
        rig.lock().rally_download_fault = Some(RallyFault::Transfer(fault));
        assert_eq!(
            rig.verify(Reuse::Fresh).await,
            Err(UnverifiedCause::OnboardUnreadable {
                item: OnboardItem::Rally
            }),
            "{fault:?}"
        );
    }
}

/// V4.
#[tokio::test]
async fn record_without_fence_hash_is_never_pushed() {
    let rig = pushed(Vehicle::ardupilot()).await;
    let (.., mut record) = rig.record().await.expect("recorded");
    assert_eq!(recorded_hash(&record), hash(1).as_str());
    record.as_object_mut().unwrap().remove("fence_sha256");
    let json = record.to_string();
    rig.store
        .write(simi_store::Durability::Critical, move |conn| {
            conn.execute(
                "UPDATE mission_safety_verified SET applied_json = ?1 WHERE sysid = ?2",
                (json, i64::from(S1)),
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::NeverPushed)
    );
}

/// V5.
#[tokio::test]
async fn start_check_passes_unchanged_onboard() {
    for build in vehicles() {
        let rig = pushed(build()).await;
        assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
        assert_eq!(
            rig.lock().fence_downloads,
            1,
            "the check downloads the fence"
        );
        assert_eq!(rig.lock().rally_downloads, 1, "and the rally points");
        assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
        assert_eq!(
            rig.lock().fence_downloads,
            1,
            "a reused pass downloads nothing"
        );
        assert_eq!(
            rig.lock().rally_downloads,
            1,
            "a reused pass downloads nothing"
        );
    }
}

/// V7.
#[tokio::test(start_paused = true)]
async fn start_check_downloads_overlap_reads() {
    assert_eq!(VERIFY_DEADLINE, Duration::from_secs(13));
    let rig = pushed(Vehicle::ardupilot()).await;
    // Reads then downloads, or downloads then reads, never finish: only overlapping passes.
    rig.vehicle.require_overlap();
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
    assert_eq!(rig.lock().fence_downloads, 1);
    assert_eq!(rig.lock().rally_downloads, 1);
}
