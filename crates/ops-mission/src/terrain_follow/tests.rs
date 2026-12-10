use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use simi_mavlink::Firmware;

use super::*;
use crate::expand::expand;
use crate::terrain::tests::{Behaviour, Fake, tile_bytes};
use crate::terrain::{RETRY_AFTER, TerrainConfig, glo30_tile_name};

/// About 930 m north-south between posts.
const PPD: u32 = 120;
const HEIGHT: f64 = 50.0;
const LAUNCH: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};
const VOID: f32 = -32768.0;

/// 100 m ground with a 400 m north-south ridge along 127.5E, about 2 km wide.
fn ridge(p: LonLat) -> f32 {
    (100.0 + 400.0 * (-((p.lon - 127.5) / 0.02).powi(2)).exp()) as f32
}

fn terrain(dir: &Path, height: impl Fn(LonLat) -> f32) -> Terrain {
    let path = dir.join(format!("{}.tif", glo30_tile_name(37, 127)));
    std::fs::write(path, tile_bytes(37, 127, PPD, height)).unwrap();
    Terrain::new(
        TerrainConfig {
            dir: dir.to_owned(),
            posts_per_degree: PPD,
            memory_budget_bytes: 1 << 20,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        Fake::new(false, Behaviour::Fail),
    )
}

fn alt(m: f64, frame: &str) -> Value {
    json!({ "m": m, "frame": frame })
}

fn at(lat: f64, lon: f64) -> Value {
    json!({ "lat_deg": lat, "lon_deg": lon })
}

fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

fn waypoint(id: &str, lat: f64, lon: f64, frame: &str) -> Value {
    waypoint_at(id, lat, lon, HEIGHT, frame)
}

fn waypoint_at(id: &str, lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": at(lat, lon), "alt": alt(m, frame),
                "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// Back and forth over the ridge, three lines.
fn survey(frame: &str) -> Value {
    let area = json!([
        at(37.48, 127.46),
        at(37.48, 127.54),
        at(37.51, 127.54),
        at(37.51, 127.46)
    ]);
    let geometry =
        json!({ "area": area, "alt": alt(HEIGHT, frame), "line_spacing_m": 500, "angle_deg": 90 });
    let waypoints = json!([
        at(37.49, 127.46),
        at(37.49, 127.54),
        at(37.495, 127.54),
        at(37.495, 127.46),
        at(37.5, 127.46),
        at(37.5, 127.54),
    ]);
    step(
        "survey",
        json!({ "kind": "intent", "intent": {
            "kind": "survey", "geometry": geometry,
            "capture": { "photo": { "kind": "off" }, "video": false },
            "path": { "planned_for": geometry, "waypoints": waypoints }, "basis": null,
        }}),
    )
}

fn plan(frame: &str, head: Vec<Value>) -> MissionPlan {
    plan_from(HEIGHT, frame, head)
}

fn plan_from(m: f64, frame: &str, head: Vec<Value>) -> MissionPlan {
    let mut steps = vec![step(
        "takeoff",
        json!({ "kind": "takeoff", "alt": alt(m, frame) }),
    )];
    steps.extend(head);
    serde_json::from_value(json!({
        "version": 1, "name": "ridge", "fences": [], "safety": {},
        "head": steps, "lanes": [], "tail": [step("end", json!({ "kind": "rtl" }))],
    }))
    .expect("a v1 plan")
}

fn items(plan: &MissionPlan, firmware: Firmware) -> Vec<Expanded> {
    expand(plan, firmware, None, LAUNCH)
        .expect("the plan checks")
        .items
}

async fn planned_home(terrain: &Terrain, above_ground_m: f64) -> HomeGround {
    home_ground(terrain, LAUNCH, above_ground_m, HomeSource::PlannedTakeoff)
        .await
        .unwrap()
}

/// What the vehicle receives, with NaN parameters comparable.
fn wire(followed: &Followed) -> Vec<(u16, u8, i32, i32, u32, [u32; 4])> {
    followed
        .items
        .iter()
        .map(|expanded| {
            let item = expanded.item;
            (
                item.command as u16,
                item.frame as u8,
                item.x,
                item.y,
                item.z.to_bits(),
                item.params.map(f32::to_bits),
            )
        })
        .collect()
}

fn codes(issues: &[PlanIssue]) -> Vec<PlanIssueCode> {
    issues.iter().map(|issue| issue.code).collect()
}

#[tokio::test]
async fn follow_never_dips_below_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let plan = plan(
        "terrain",
        vec![survey("terrain"), waypoint("far", 37.5, 127.56, "terrain")],
    );
    let home = planned_home(&terrain, 0.0).await;
    let followed = follow(
        &items(&plan, Firmware::ArduPilot),
        &home,
        &terrain,
        &FollowConfig::default(),
    )
    .await
    .unwrap();
    assert!(!followed.added.is_empty(), "the ridge needs added points");
    assert!(followed.items.iter().all(|expanded| !matches!(
        expanded.item.frame,
        MavFrame::MAV_FRAME_GLOBAL | MavFrame::MAV_FRAME_GLOBAL_TERRAIN_ALT
    )));

    let flown: Vec<(LonLat, f64)> = followed
        .items
        .iter()
        .filter(|expanded| moves_vehicle(expanded.item.command))
        .map(|expanded| {
            (
                item_lonlat(&expanded.item),
                home.amsl_m() + f64::from(expanded.item.z),
            )
        })
        .collect();
    let points: Vec<LonLat> = flown.iter().map(|(p, _)| *p).collect();
    let profile = terrain.path(&points, 30.0).await.unwrap();
    let keep = HEIGHT * (1.0 - DEFAULT_CLEARANCE_RATIO);
    for (n, leg) in profile.legs.iter().enumerate() {
        if points[n] == points[n + 1] {
            continue;
        }
        let Elevation::Known {
            amsl_m: ceiling, ..
        } = leg.ceiling
        else {
            panic!("leg {n} ceiling unknown");
        };
        let low = flown[n].1.min(flown[n + 1].1);
        assert!(
            low >= ceiling + keep - 0.01,
            "leg {n} at {low} m over a {ceiling} m ceiling"
        );
    }
    for leg in followed.legs.iter().filter(|leg| leg.follows_terrain) {
        assert!(leg.clearance_m.unwrap() >= keep - 0.01, "{leg:?}");
    }

    // Every survey waypoint the plan drew is the same height above the ground under it.
    let survey_points: Vec<(LonLat, f64)> = followed
        .items
        .iter()
        .enumerate()
        .filter(|(n, expanded)| {
            !followed.added.contains(n)
                && expanded.from.index == 1
                && expanded.item.command == MavCmd::MAV_CMD_NAV_WAYPOINT
        })
        .map(|(_, expanded)| {
            (
                item_lonlat(&expanded.item),
                home.amsl_m() + f64::from(expanded.item.z),
            )
        })
        .collect();
    assert_eq!(survey_points.len(), 6);
    let at: Vec<LonLat> = survey_points.iter().map(|(p, _)| *p).collect();
    let ground = terrain.elevations(&at).await.unwrap();
    for ((_, amsl), ground) in survey_points.iter().zip(ground) {
        let Elevation::Known { amsl_m, .. } = ground else {
            panic!("survey ground unknown")
        };
        assert!(
            (amsl - amsl_m - HEIGHT).abs() < 0.01,
            "{amsl} over {amsl_m}"
        );
    }
}

/// No data in a band 127.49E to 127.51E, 100 m elsewhere.
fn void_band(p: LonLat) -> f32 {
    if (127.49..=127.51).contains(&p.lon) {
        VOID
    } else {
        100.0
    }
}

#[tokio::test]
async fn unknown_sample_refuses_never_zero() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), void_band);
    let home = planned_home(&terrain, 0.0).await;
    let config = FollowConfig::default();

    let across = plan("terrain", vec![waypoint("far", 37.5, 127.56, "terrain")]);
    let refused = follow(
        &items(&across, Firmware::ArduPilot),
        &home,
        &terrain,
        &config,
    )
    .await
    .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainUnknown]);
    assert_eq!(refused[0].params["reason"], "void");

    let inside = plan("terrain", vec![waypoint("void", 37.5, 127.5, "terrain")]);
    let refused = follow(
        &items(&inside, Firmware::ArduPilot),
        &home,
        &terrain,
        &config,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .iter()
            .all(|issue| issue.code == PlanIssueCode::TerrainUnknown)
    );
    assert!(
        refused
            .iter()
            .any(|issue| issue.step_index == Some(1) && issue.params["point"]["lon_deg"] == 127.5),
        "the waypoint in the void is named: {refused:?}"
    );
}

/// A mission with any altitude above sea level or above the ground is judged against the ground,
/// so every stretch over unknown ground refuses it (appendix C-7), not only terrain-following
/// ones.
#[tokio::test]
async fn unknown_ceiling_refuses_any_mission_that_names_the_ground() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), void_band);
    let home = planned_home(&terrain, 0.0).await;
    let config = FollowConfig::default();

    let amsl = plan_from(
        300.0,
        "amsl",
        vec![waypoint_at("far", 37.5, 127.56, 300.0, "amsl")],
    );
    let refused = follow(&items(&amsl, Firmware::ArduPilot), &home, &terrain, &config)
        .await
        .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainUnknown]);
    assert_eq!(refused[0].params["reason"], "void");

    let mixed = plan("relative", vec![waypoint("far", 37.5, 127.56, "terrain")]);
    let refused = follow(
        &items(&mixed, Firmware::ArduPilot),
        &home,
        &terrain,
        &config,
    )
    .await
    .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainUnknown]);
    assert_eq!(
        refused[0].step_index,
        Some(0),
        "named at the stretch's start"
    );
}

/// Only a mission entirely above home claims nothing about the ground: its unknown ceiling is
/// reported as unknown clearance.
#[tokio::test]
async fn an_all_relative_mission_leaves_unknown_clearance_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), void_band);
    let home = planned_home(&terrain, 0.0).await;
    let relative = plan("relative", vec![waypoint("far", 37.5, 127.56, "relative")]);
    let followed = follow(
        &items(&relative, Firmware::ArduPilot),
        &home,
        &terrain,
        &FollowConfig::default(),
    )
    .await
    .unwrap();
    assert!(followed.added.is_empty());
    assert_eq!(followed.legs[0].clearance_m, None);
    assert_eq!(followed.home, home, "the result names the home it used");
}

/// Two items at one place are a climb or descent in place: the ground right there still bounds
/// the lower one.
#[tokio::test]
async fn a_descent_in_place_into_the_ground_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), |_| 100.0);
    let home = planned_home(&terrain, 0.0).await;
    let config = FollowConfig::default();
    let down = |m: f64| {
        plan_from(
            300.0,
            "amsl",
            vec![
                waypoint_at("high", 37.5, 127.45, 300.0, "amsl"),
                waypoint_at("low", 37.5, 127.45, m, "amsl"),
            ],
        )
    };
    let refused = follow(
        &items(&down(50.0), Firmware::ArduPilot),
        &home,
        &terrain,
        &config,
    )
    .await
    .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainClearance]);
    assert!((refused[0].params["clearance_m"].as_f64().unwrap() + 50.0).abs() < 0.01);

    follow(
        &items(&down(150.0), Firmware::ArduPilot),
        &home,
        &terrain,
        &config,
    )
    .await
    .expect("50 m above the ground in place is clear");
}

#[tokio::test]
async fn sea_level_altitudes_stay_finite_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), |_| 100.0);
    let huge = plan_from(
        300.0,
        "amsl",
        vec![waypoint_at("far", 37.5, 127.45, 1e39, "amsl")],
    );
    let refused = expand(&huge, Firmware::ArduPilot, None, LAUNCH).unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::ValueOutOfRange]);

    // Items built by hand skip the plan check; follow still never sends a non-finite altitude.
    let plan = plan_from(
        300.0,
        "amsl",
        vec![waypoint_at("far", 37.5, 127.45, 300.0, "amsl")],
    );
    let mut items = items(&plan, Firmware::ArduPilot);
    items[1].item.z = f32::INFINITY;
    let home = planned_home(&terrain, 0.0).await;
    let refused = follow(&items, &home, &terrain, &FollowConfig::default())
        .await
        .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::ValueOutOfRange]);
    assert_eq!(refused[0].step_index, Some(1));
}

#[tokio::test]
async fn a_home_off_the_map_or_not_a_number_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), |_| 100.0);
    for (position, above_ground_m) in [
        (LAUNCH, f64::NAN),
        (LAUNCH, f64::INFINITY),
        (LAUNCH, 1e6),
        (
            PlanPoint {
                lat_deg: 91.0,
                lon_deg: 127.44,
            },
            0.0,
        ),
        (
            PlanPoint {
                lat_deg: 37.5,
                lon_deg: f64::MAX,
            },
            0.0,
        ),
        (
            PlanPoint {
                lat_deg: f64::NAN,
                lon_deg: 127.44,
            },
            0.0,
        ),
    ] {
        let refused = home_ground(
            &terrain,
            position,
            above_ground_m,
            HomeSource::PlannedTakeoff,
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused.code,
            PlanIssueCode::ValueOutOfRange,
            "{position:?} {above_ground_m}"
        );
    }

    let plan = plan("terrain", vec![survey("terrain")]);
    for position in [
        PlanPoint {
            lat_deg: 37.5,
            lon_deg: f64::MAX,
        },
        PlanPoint {
            lat_deg: -100.0,
            lon_deg: 127.44,
        },
    ] {
        let preview = preview(
            &terrain,
            FollowPreviewRequest {
                plan: plan.clone(),
                lane_id: None,
                home: Some(PreviewHome {
                    position,
                    above_ground_m: 0.0,
                }),
            },
        )
        .await;
        let FollowPreview::Rejected { issues } = preview else {
            panic!("rejected: {preview:?}");
        };
        assert_eq!(codes(&issues), [PlanIssueCode::ValueOutOfRange]);
    }
}

#[tokio::test]
async fn a_relative_leg_into_the_ridge_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let home = planned_home(&terrain, 0.0).await;
    let relative = plan("relative", vec![waypoint("far", 37.5, 127.56, "relative")]);
    let refused = follow(
        &items(&relative, Firmware::ArduPilot),
        &home,
        &terrain,
        &FollowConfig::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainClearance]);
    assert!(refused[0].params["clearance_m"].as_f64().unwrap() < -300.0);
}

#[tokio::test]
async fn vehicle_amsl_offset_does_not_move_items() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let plan = plan("terrain", vec![survey("terrain")]);
    let items = items(&plan, Firmware::ArduPilot);
    let planned = planned_home(&terrain, 0.0).await;
    let reported = HomeGround {
        source: HomeSource::VehicleHome {
            at: Stamp::now(),
            reported_amsl_m: planned.ground_amsl_m + 30.0,
        },
        ..planned.clone()
    };
    let config = FollowConfig::default();
    let from_plan = follow(&items, &planned, &terrain, &config).await.unwrap();
    let from_vehicle = follow(&items, &reported, &terrain, &config).await.unwrap();
    assert_eq!(wire(&from_plan), wire(&from_vehicle));
    assert!(from_plan.warnings.is_empty());
    assert_eq!(
        codes(&from_vehicle.warnings),
        [PlanIssueCode::HomeAmslDisagrees]
    );
    assert_eq!(from_vehicle.warnings[0].severity, IssueSeverity::Warning);
}

#[tokio::test]
async fn home_above_ground_lowers_relative() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let plan = plan("terrain", vec![survey("terrain")]);
    let items = items(&plan, Firmware::ArduPilot);
    let config = FollowConfig::default();
    let ground = follow(
        &items,
        &planned_home(&terrain, 0.0).await,
        &terrain,
        &config,
    )
    .await
    .unwrap();
    let roof = follow(
        &items,
        &planned_home(&terrain, 12.0).await,
        &terrain,
        &config,
    )
    .await
    .unwrap();
    assert_eq!(ground.items.len(), roof.items.len());
    for (low, high) in ground.items.iter().zip(&roof.items) {
        assert_eq!((low.item.x, low.item.y), (high.item.x, high.item.y));
        if target_of(&low.item).is_some() {
            assert!(
                (low.item.z - high.item.z - 12.0).abs() < 1e-3,
                "{} vs {}",
                low.item.z,
                high.item.z
            );
        }
    }
}

#[tokio::test]
async fn same_items_for_px4_and_ardupilot() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let plan = plan(
        "terrain",
        vec![
            survey("terrain"),
            step(
                "far",
                json!({ "kind": "waypoint", "at": at(37.5, 127.56), "alt": alt(300.0, "amsl"),
                        "hold_s": 0, "accept_radius_m": 0 }),
            ),
        ],
    );
    let home = planned_home(&terrain, 0.0).await;
    let config = FollowConfig::default();
    let ardupilot = follow(&items(&plan, Firmware::ArduPilot), &home, &terrain, &config)
        .await
        .unwrap();
    let px4 = follow(&items(&plan, Firmware::Px4), &home, &terrain, &config)
        .await
        .unwrap();
    assert_eq!(wire(&ardupilot), wire(&px4));
}

#[tokio::test]
async fn a_preview_without_home_takes_off_from_the_first_position() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let plan = plan("terrain", vec![survey("terrain")]);
    let FollowPreview::Followed {
        home, items, legs, ..
    } = preview(
        &terrain,
        FollowPreviewRequest {
            plan,
            lane_id: None,
            home: None,
        },
    )
    .await
    else {
        panic!("followed");
    };
    assert_eq!(
        (home.position.lat_deg, home.position.lon_deg),
        (37.49, 127.46)
    );
    assert_eq!(home.above_ground_m, 0.0);
    let takeoff = &items[0];
    assert_eq!(takeoff.command, MavCmd::MAV_CMD_NAV_TAKEOFF as u32);
    assert!((takeoff.above_home_m.unwrap() - HEIGHT).abs() < 1e-3);
    assert!(items.iter().any(|item| item.added));
    assert!(!legs.is_empty());
    for leg in &legs {
        assert!(leg.from < leg.to && items[leg.to].at.is_some(), "{leg:?}");
        assert!(leg.clearance_m.unwrap() >= HEIGHT * (1.0 - DEFAULT_CLEARANCE_RATIO) - 0.01);
    }
}

#[tokio::test]
async fn a_jump_is_judged_on_its_way_back() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), ridge);
    let home = planned_home(&terrain, 0.0).await;
    let config = FollowConfig::default();
    let jump = step(
        "again",
        json!({ "kind": "jump", "target": "a", "repeat": 2 }),
    );

    let flat = plan(
        "terrain",
        vec![
            waypoint("a", 37.5, 127.4, "terrain"),
            waypoint("b", 37.51, 127.41, "terrain"),
            jump.clone(),
        ],
    );
    let followed = follow(&items(&flat, Firmware::ArduPilot), &home, &terrain, &config)
        .await
        .unwrap();
    let to = followed
        .items
        .iter()
        .find(|expanded| expanded.item.command == MavCmd::MAV_CMD_DO_JUMP)
        .map(|expanded| expanded.item.params[0] as usize)
        .unwrap();
    let toward_a = followed
        .items
        .iter()
        .position(|expanded| expanded.from.index == 1)
        .unwrap();
    assert_eq!(to, toward_a, "the jump starts the climb toward its target");

    let over = plan(
        "terrain",
        vec![
            waypoint("a", 37.5, 127.45, "terrain"),
            waypoint("b", 37.5, 127.56, "terrain"),
            jump,
        ],
    );
    let refused = follow(&items(&over, Firmware::ArduPilot), &home, &terrain, &config)
        .await
        .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainClearance]);
    assert_eq!(refused[0].step_index, Some(3), "named at the jump");
}

/// 100 m ground with a round 400 m hill at 37.53N 127.53E, about 3 km across.
fn hill(p: LonLat) -> f32 {
    let d2 = ((p.lon - 127.53) / 0.015).powi(2) + ((p.lat - 37.53) / 0.015).powi(2);
    (100.0 + 400.0 * (-d2).exp()) as f32
}

#[tokio::test]
async fn a_jump_to_the_takeoff_is_judged_on_to_the_first_waypoint() {
    let dir = tempfile::tempdir().unwrap();
    let terrain = terrain(dir.path(), hill);
    let home = planned_home(&terrain, 0.0).await;
    // East below the hill, north-west over it, then a jump to the takeoff. Airborne, ArduCopter
    // climbs on the spot and flies on to the first waypoint, back over the hill. Back to the
    // takeoff passes west of it.
    let lap = plan(
        "terrain",
        vec![
            waypoint("east", 37.5, 127.56, "terrain"),
            waypoint("north", 37.56, 127.5, "terrain"),
            step(
                "again",
                json!({ "kind": "jump", "target": "takeoff", "repeat": 2 }),
            ),
        ],
    );
    let refused = follow(
        &items(&lap, Firmware::ArduPilot),
        &home,
        &terrain,
        &FollowConfig::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(codes(&refused), [PlanIssueCode::TerrainClearance]);
    assert_eq!(refused[0].step_index, Some(3), "named at the jump");
}
