//! G4-22 section 2.7: `RtlBelowTerrain`, the straight returns from every point of the flown path
//! toward every return target, judged against GLO-30-laid-out tiles built here.

mod safety_support;

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ops_mission::plan::{PlanPoint, SlotRef};
use ops_mission::safety::rtl::judge_returns;
use ops_mission::safety::{
    EffectiveSafety, Px4Cone, ReturnModel, ReturnTarget, ReturnTargets, TargetKind,
};
use ops_mission::terrain::{
    Download, Glo30Remote, RETRY_AFTER, Terrain, TerrainConfig, glo30_tile_name,
};
use ops_mission::terrain_follow::{FollowConfig, Followed, HomeSource, follow, home_ground};
use ops_mission::{MissionPlan, PlanIssue, PlanIssueCode, expand};
use safety_support::*;
use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::BoxFuture;
use simi_mavlink::Firmware;
use tempfile::TempDir;
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;

const HOME: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};
const GROUND_M: f32 = 100.0;
const VOID: f32 = -32768.0;

/// A GLO-30-laid-out tile at `ppd` posts a degree.
fn tile_bytes(lat: i16, lon: i16, ppd: u32, height: &dyn Fn(LonLat) -> f32) -> Vec<u8> {
    let step = 1.0 / f64::from(ppd);
    let mut values = Vec::with_capacity((ppd * ppd) as usize);
    for row in 0..ppd {
        for col in 0..ppd {
            values.push(height(LonLat {
                lon: f64::from(lon) + f64::from(col) * step,
                lat: f64::from(lat) + 1.0 - f64::from(row) * step,
            }));
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(ppd, ppd)
        .unwrap();
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[step, step, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, f64::from(lon), f64::from(lat) + 1.0, 0.0][..],
    )
    .unwrap();
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    tags.write_tag(Tag::GdalNodata, "-32768").unwrap();
    image.rows_per_strip(3).unwrap();
    image.write_data(&values).unwrap();
    bytes.into_inner()
}

/// No online fallback: the tile on disk is all there is.
struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(&'a self, _: &'a str, _: &'a Path) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

struct World {
    terrain: Terrain,
    _dir: TempDir,
}

fn world(ppd: u32, height: impl Fn(LonLat) -> f32) -> World {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.tif", glo30_tile_name(37, 127)));
    std::fs::write(path, tile_bytes(37, 127, ppd, &height)).unwrap();
    let terrain = Terrain::new(
        TerrainConfig {
            dir: dir.path().to_owned(),
            posts_per_degree: ppd,
            memory_budget_bytes: 64 << 20,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        Arc::new(Offline),
    );
    World { terrain, _dir: dir }
}

/// `GROUND_M` with a round hill `top_m` above it at `(lat, lon)`, `sigma_deg` wide.
fn hill(lat: f64, lon: f64, top_m: f64, sigma_deg: f64) -> impl Fn(LonLat) -> f32 {
    move |p: LonLat| {
        let d = ((p.lat - lat) / sigma_deg).powi(2) + ((p.lon - lon) / sigma_deg).powi(2);
        (f64::from(GROUND_M) + top_m * (-d).exp()) as f32
    }
}

fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

fn waypoint(id: &str, lat: f64, lon: f64, m: f64) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": m, "frame": "relative" }, "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// Takeoff from home, the waypoints, then `end` (`rtl` or `land`).
fn plan(waypoints: &[(f64, f64, f64)], end: &str) -> MissionPlan {
    let mut head = vec![step(
        "takeoff",
        json!({ "kind": "takeoff", "alt": { "m": 30.0, "frame": "relative" } }),
    )];
    for (i, (lat, lon, m)) in waypoints.iter().enumerate() {
        head.push(waypoint(&format!("w{i}"), *lat, *lon, *m));
    }
    serde_json::from_value(json!({
        "version": 1, "name": "returns", "fences": [], "safety": {},
        "head": head, "lanes": [], "tail": [step("end", json!({ "kind": end }))],
    }))
    .expect("a v1 plan")
}

async fn followed(
    world: &World,
    plan: &MissionPlan,
    firmware: Firmware,
    source: HomeSource,
) -> Followed {
    let items = expand(plan, firmware, None, HOME)
        .expect("the plan checks")
        .items;
    let home = home_ground(&world.terrain, HOME, 0.0, source)
        .await
        .expect("home has ground");
    follow(&items, &home, &world.terrain, &FollowConfig::default())
        .await
        .expect("the outbound path clears the ground")
}

fn vehicle_home() -> HomeSource {
    HomeSource::VehicleHome {
        at: ops_api::Stamp::now(),
        reported_amsl_m: f64::from(GROUND_M),
    }
}

fn ardupilot(
    rtl_alt_m: f64,
    cone_slope: Option<f64>,
    rally: &[(f64, f64, f64)],
) -> EffectiveSafety {
    let model = ReturnModel::ArduPilot {
        rtl_alt_m,
        cone_slope,
        fence_alt_max_m: None,
        climb_min_m: 0.0,
    };
    effective(model, rtl_alt_m, rally)
}

fn effective(
    returns: ReturnModel,
    return_alt_m: f64,
    rally_: &[(f64, f64, f64)],
) -> EffectiveSafety {
    let rally_points: Vec<_> = rally_
        .iter()
        .map(|(lat, lon, alt)| rally(*lat, *lon, *alt))
        .collect();
    let mut candidates = vec![ReturnTarget {
        kind: TargetKind::Home,
        at: HOME,
        return_alt_m,
        landing: None,
    }];
    for (index, point_) in rally_points.iter().enumerate() {
        candidates.push(ReturnTarget {
            kind: TargetKind::Rally { index },
            at: point_.at,
            return_alt_m,
            landing: None,
        });
    }
    EffectiveSafety {
        returns,
        rally: rally_points,
        targets: ReturnTargets { candidates },
    }
}

fn below(issues: &[PlanIssue]) -> Vec<&PlanIssue> {
    issues
        .iter()
        .filter(|issue| issue.code == PlanIssueCode::RtlBelowTerrain)
        .collect()
}

fn targets_named(issues: &[PlanIssue]) -> Vec<String> {
    below(issues)
        .iter()
        .map(|issue| {
            issue.params["target"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

async fn judged(
    world: &World,
    followed: &Followed,
    effective: &EffectiveSafety,
) -> Result<Vec<PlanIssue>, Vec<PlanIssue>> {
    judge_returns(followed, effective, &world.terrain).await
}

/// North, east, then south to the hill's latitude, east of a hill at 127.50E: the outbound path
/// never nears the hill, the straight return from the last points crosses it.
const AROUND: [(f64, f64, f64); 3] = [
    (37.56, 127.44, 50.0),
    (37.56, 127.60, 50.0),
    (37.5, 127.60, 50.0),
];

/// L1.
#[tokio::test]
async fn rtl_below_ridge_found() {
    let world = world(120, hill(37.5, 127.5, 400.0, 0.02));
    let followed = followed(
        &world,
        &plan(&AROUND, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &[]))
        .await
        .expect_err("refused");
    let found = below(&errors);
    assert!(!found.is_empty(), "{errors:?}");
    assert_eq!(found[0].params["target"], json!("home"));
    assert!(found[0].params.get("point").is_some());
    assert!(found[0].params["clearance_m"].as_f64().unwrap() < 10.0);
    assert!(found[0].params.get("return_alt_m").is_some());

    let high = judged(&world, &followed, &ardupilot(500.0, None, &[])).await;
    assert!(high.is_ok(), "a return high enough passes: {high:?}");
}

/// L2.
#[tokio::test]
async fn rtl_to_rally_below_ridge_found() {
    let world = world(120, hill(37.62, 127.52, 400.0, 0.02));
    let path = [
        (37.56, 127.44, 50.0),
        (37.56, 127.60, 50.0),
        (37.5, 127.60, 50.0),
    ];
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(
        &world,
        &followed,
        &ardupilot(40.0, None, &[(37.68, 127.60, 40.0), (37.40, 127.44, 40.0)]),
    )
    .await
    .expect_err("refused");
    let targets = targets_named(&errors);
    assert!(targets.contains(&"rally[0]".to_owned()), "{targets:?}");
    assert!(!targets.contains(&"home".to_owned()), "{targets:?}");
    assert!(!targets.contains(&"rally[1]".to_owned()), "{targets:?}");
}

/// L3.
#[tokio::test]
async fn rally_to_home_leg_judged() {
    let world = world(120, hill(37.5, 127.37, 400.0, 0.02));
    let path = [(37.62, 127.44, 50.0), (37.62, 127.60, 50.0)];
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let result = judged(
        &world,
        &followed,
        &ardupilot(40.0, None, &[(37.5, 127.30, 40.0)]),
    )
    .await;
    let errors = result.expect_err("the leg from the rally point home crosses the hill");
    assert!(!below(&errors).is_empty(), "{errors:?}");
    assert!(
        judged(&world, &followed, &ardupilot(40.0, None, &[]))
            .await
            .is_ok()
    );
}

/// L4.
#[tokio::test]
async fn rtl_check_uses_vehicle_value_when_unset() {
    let world = world(120, hill(37.5, 127.5, 400.0, 0.02));
    let followed = followed(
        &world,
        &plan(&AROUND, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;

    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT", int(15000));
    let plan_ = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert!(matches!(
        plan_.effective.returns,
        ReturnModel::ArduPilot { rtl_alt_m, .. } if (rtl_alt_m - 150.0).abs() < 1e-9
    ));
    assert!(
        judged(&world, &followed, &plan_.effective).await.is_err(),
        "150 m is under the hill"
    );
    drop(plan_);

    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT", int(50000));
    let plan_ = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert!(
        judged(&world, &followed, &plan_.effective).await.is_ok(),
        "500 m clears it"
    );

    let rig = Rig::px4().await;
    rig.lock().put("RTL_RETURN_ALT", real(120.0));
    let plan_ = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert!(matches!(
        plan_.effective.returns,
        ReturnModel::Px4 { return_alt_m, .. } if (return_alt_m - 120.0).abs() < 1e-6
    ));
}

/// L5.
#[tokio::test]
async fn rtl_terrain_unknown_never_zero() {
    // A void band across the return line, west of the path.
    let world = world(120, |p: LonLat| {
        if (127.49..127.51).contains(&p.lon) && p.lat < 37.53 {
            VOID
        } else {
            GROUND_M
        }
    });
    let followed = followed(
        &world,
        &plan(&AROUND, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &[]))
        .await
        .expect_err("refused");
    let unknown: Vec<_> = errors
        .iter()
        .filter(|issue| issue.code == PlanIssueCode::TerrainUnknown)
        .collect();
    assert!(!unknown.is_empty(), "{errors:?}");
    assert!(unknown[0].params.get("reason").is_some());
    assert!(unknown[0].params.get("point").is_some());
}

/// L6.
#[tokio::test]
async fn rtl_cone_lowers_return_near_home() {
    // 1.7 km tall, 1.5 km east of home, judged from 3 km out: the cone returns at 0.5 x 3 km.
    let world = world(1200, hill(37.5, 127.457, 1700.0, 0.004));
    let path = [
        (37.53, 127.44, 50.0),
        (37.53, 127.474, 50.0),
        (37.5, 127.474, 50.0),
    ];
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    assert!(
        judged(&world, &followed, &ardupilot(2000.0, None, &[]))
            .await
            .is_ok(),
        "without the cone the return clears the hill"
    );
    let errors = judged(&world, &followed, &ardupilot(2000.0, Some(0.5), &[]))
        .await
        .expect_err("the cone lowers the return into the hill");
    assert!(!below(&errors).is_empty(), "{errors:?}");
}

/// L7.
#[tokio::test]
async fn return_never_descends_below_point_altitude() {
    let world = world(120, hill(37.5, 127.5, 300.0, 0.02));
    let high = [
        (37.56, 127.44, 400.0),
        (37.56, 127.60, 400.0),
        (37.5, 127.60, 400.0),
    ];
    let followed_high = followed(
        &world,
        &plan(&high, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    assert!(
        judged(&world, &followed_high, &ardupilot(40.0, None, &[]))
            .await
            .is_ok(),
        "the vehicle keeps its 400 m on the way back"
    );
    let low = [
        (37.56, 127.44, 200.0),
        (37.56, 127.60, 200.0),
        (37.5, 127.60, 200.0),
    ];
    let followed_low = followed(
        &world,
        &plan(&low, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    assert!(
        judged(&world, &followed_low, &ardupilot(40.0, None, &[]))
            .await
            .is_err()
    );
}

/// L8.
#[tokio::test]
async fn rtl_fan_finds_peak_between_waypoints() {
    // The peak lies on the return from the middle of A-B, on neither A's nor B's return.
    let world = world(120, hill(37.55, 127.49, 400.0, 0.015));
    let path = [(37.6, 127.44, 50.0), (37.6, 127.64, 50.0)];
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &[]))
        .await
        .expect_err("found");
    assert!(!below(&errors).is_empty(), "{errors:?}");
}

/// L9.
#[tokio::test]
async fn rtl_item_return_leg_judged() {
    let world = world(120, hill(37.5, 127.5, 400.0, 0.02));
    let followed = followed(
        &world,
        &plan(&AROUND, "rtl"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &[]))
        .await
        .expect_err("refused");
    assert!(
        below(&errors)
            .iter()
            .any(|issue| issue.slot == Some(SlotRef::Tail) && issue.step_index == Some(0)),
        "the return leg's error sits on the RTL step: {errors:?}"
    );
}

/// L10.
#[tokio::test]
async fn px4_rtl_type_adds_landing_targets() {
    let world = world(120, hill(37.62, 127.52, 400.0, 0.02));
    let path = [
        (37.56, 127.44, 50.0),
        (37.56, 127.60, 50.0),
        (37.5, 127.60, 50.0),
    ];
    let followed = followed(&world, &plan(&path, "land"), Firmware::Px4, vehicle_home()).await;
    let model = ReturnModel::Px4 {
        return_alt_m: 40.0,
        cone: None,
        rtl_type: 1,
    };
    let mut with_landing = effective(model, 40.0, &[]);
    with_landing.targets.candidates.push(ReturnTarget {
        kind: TargetKind::MissionLanding { step: 4 },
        at: point(37.68, 127.60),
        return_alt_m: 40.0,
        landing: None,
    });
    assert!(
        judged(&world, &followed, &effective(model, 40.0, &[]))
            .await
            .is_ok()
    );
    let errors = judged(&world, &followed, &with_landing)
        .await
        .expect_err("the landing target is judged");
    assert!(!below(&errors).is_empty(), "{errors:?}");
}

/// L11 (amendment A12): PX4 1.18 `computeReturnAltitude`. With the default `RTL_MIN_DIST` the
/// return from a start more than 10 m from home flies `RTL_RETURN_ALT` whole and clears the ridge;
/// with `RTL_MIN_DIST` 2000 m the cone lowers it into the ridge.
#[tokio::test]
async fn px4_cone_follows_firmware_formula() {
    // A ridge 100 m over the ground 1.06 km east of home, and a path that goes north, east and
    // back south 1.77 km east of home, so only the straight return crosses the ridge.
    let world = world(1200, hill(37.5, 127.452, 100.0, 0.002));
    let path = [
        (37.51, 127.44, 50.0),
        (37.51, 127.46, 50.0),
        (37.5, 127.46, 50.0),
    ];
    let followed = followed(&world, &plan(&path, "land"), Firmware::Px4, vehicle_home()).await;
    let model = |min_dist_m| ReturnModel::Px4 {
        return_alt_m: 200.0,
        cone: Some(Px4Cone {
            half_angle_deg: 89.0,
            min_dist_m,
            acc_rad_m: 10.0,
        }),
        rtl_type: 0,
    };
    assert!(
        judged(&world, &followed, &effective(model(10.0), 200.0, &[]))
            .await
            .is_ok(),
        "beyond RTL_MIN_DIST the return flies RTL_RETURN_ALT whole"
    );
    let errors = judged(&world, &followed, &effective(model(2000.0), 200.0, &[]))
        .await
        .expect_err("within RTL_MIN_DIST the cone lowers the return into the ridge");
    assert!(
        targets_named(&errors).contains(&"home".to_owned()),
        "{errors:?}"
    );
}

/// L12.
#[tokio::test]
async fn rtl_check_budget_enforced() {
    let world = world(1200, |_| GROUND_M);
    // A long zigzag at the terrain's resolution, toward home and ten rally points.
    let mut path = Vec::new();
    for leg in 0..8 {
        let lat = 37.52 + 0.05 * f64::from(leg);
        let (from, to) = if leg % 2 == 0 {
            (127.44, 127.94)
        } else {
            (127.94, 127.44)
        };
        path.push((lat, from, 50.0));
        path.push((lat, to, 50.0));
    }
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let rally_: Vec<(f64, f64, f64)> = (0..10)
        .map(|i| (37.1 + 0.08 * f64::from(i), 127.05, 40.0))
        .collect();
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &rally_))
        .await
        .expect_err("over budget");
    let too_large: Vec<_> = errors
        .iter()
        .filter(|issue| issue.params.get("lines").is_some() && issue.params.get("cells").is_some())
        .collect();
    assert_eq!(too_large.len(), 1, "{errors:?}");
}

/// L13.
#[tokio::test]
async fn rtl_check_empty_path_passes() {
    let world = world(120, hill(37.5, 127.5, 400.0, 0.02));
    let followed = followed(
        &world,
        &plan(&[], "rtl"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    assert_eq!(
        judged(&world, &followed, &ardupilot(40.0, None, &[])).await,
        Ok(Vec::new())
    );
}

/// L14.
#[tokio::test]
async fn rtl_check_judges_every_target() {
    // rally[0] sits next to the path; rally[1] is far, behind a hill. Both are judged.
    let world = world(120, hill(37.62, 127.52, 400.0, 0.02));
    let path = [
        (37.56, 127.44, 50.0),
        (37.56, 127.60, 50.0),
        (37.5, 127.60, 50.0),
    ];
    let followed = followed(
        &world,
        &plan(&path, "land"),
        Firmware::ArduPilot,
        vehicle_home(),
    )
    .await;
    let errors = judged(
        &world,
        &followed,
        &ardupilot(40.0, None, &[(37.5, 127.61, 40.0), (37.68, 127.60, 40.0)]),
    )
    .await
    .expect_err("refused");
    assert!(
        targets_named(&errors)
            .iter()
            .filter(|t| *t == "rally[1]")
            .count()
            > 0,
        "{errors:?}"
    );
}

/// R8. A home the plan assumed from its takeoff is not the vehicle's home.
#[tokio::test]
async fn rtl_check_never_assumes_takeoff_start() {
    let world = world(120, |_| GROUND_M);
    let followed = followed(
        &world,
        &plan(&AROUND, "land"),
        Firmware::ArduPilot,
        HomeSource::PlannedTakeoff,
    )
    .await;
    let errors = judged(&world, &followed, &ardupilot(40.0, None, &[]))
        .await
        .expect_err("refused without the vehicle's home");
    assert!(
        errors
            .iter()
            .any(|issue| issue.code == PlanIssueCode::HomeUnknown),
        "{errors:?}"
    );
}
