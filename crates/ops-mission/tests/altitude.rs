//! G4-36 rows M1 to M15: the mission altitude limit (spec appendix C-9, plan decision 27). Every
//! point, leg sample and straight return of the flown path is judged by its height above the
//! ground at the highest altitude the vehicle may fly there; unknown ground refuses, never reads
//! as 0 m; a mission above the limit passes only with an approval number, which the audit keeps.
//!
//! Worlds are GLO-30-laid-out tiles at 120 posts a degree (one post about 930 m north-south), so
//! every place named at a multiple of 0.05 degrees is a post.

mod safety_support;
mod safety_world;

use axum::http::StatusCode;
use ops_api::{AglLimit, Permit};
use ops_mission::altitude::{AltitudePolicy, AltitudeRefusal, AltitudeVerdict};
use ops_mission::plan::{AltitudeFrame, PlanAltitude, PlanPoint};
use ops_mission::safety::{
    EffectiveSafety, Px4Cone, ReturnModel, ReturnTarget, ReturnTargets, TargetKind,
};
use ops_mission::terrain_follow::{FollowConfig, Followed, HomeSource, follow, home_ground};
use ops_mission::{MissionPlan, PlanIssue, expand};
use safety_support::{I16, REAL, Rig, empty, int, operator, rally, real, rtl};
use safety_world::{World, flown, items, plan, step, vehicle_home, world};
use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::DomainError;
use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;

const PPD: u32 = 120;
const POST_DEG: f64 = 1.0 / PPD as f64;
const HOME: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.5,
};
const GROUND_M: f32 = 100.0;
const VOID: f32 = -32768.0;
const SYSID: u8 = 7;

fn policy(limit_m: u32) -> AltitudePolicy {
    AltitudePolicy {
        limit: AglLimit::new(limit_m).unwrap(),
    }
}

fn flat(_: LonLat) -> f32 {
    GROUND_M
}

/// `GROUND_M` everywhere but the posts inside the box, which are `low_m`.
fn with_low(lat: (f64, f64), lon: (f64, f64), low_m: f32) -> impl Fn(LonLat) -> f32 {
    let inside = |value: f64, (low, high): (f64, f64)| value > low - 1e-6 && value < high + 1e-6;
    move |p: LonLat| {
        if inside(p.lat, lat) && inside(p.lon, lon) {
            low_m
        } else {
            GROUND_M
        }
    }
}

/// The 3 by 3 posts around `(lat, lon)` at `low_m`.
fn block(lat: f64, lon: f64, low_m: f32) -> impl Fn(LonLat) -> f32 {
    with_low(
        (lat - POST_DEG, lat + POST_DEG),
        (lon - POST_DEG, lon + POST_DEG),
        low_m,
    )
}

fn takeoff(m: f64) -> Value {
    step(
        "takeoff",
        json!({ "kind": "takeoff", "alt": { "m": m, "frame": "relative" } }),
    )
}

fn waypoint(id: &str, lat: f64, lon: f64, m: f64) -> Value {
    waypoint_in(id, lat, lon, m, "relative")
}

fn waypoint_in(id: &str, lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": m, "frame": frame }, "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// The path `head` then a landing flies for ArduPilot from `HOME`, standing on `GROUND_M`.
async fn ardupilot_path(world: &World, head: &[Value]) -> Followed {
    flown(
        world,
        &plan(head, "land"),
        Firmware::ArduPilot,
        HOME,
        f64::from(GROUND_M),
    )
    .await
}

fn ardupilot(rtl_alt_m: f64) -> ReturnModel {
    ReturnModel::ArduPilot {
        rtl_alt_m,
        cone_slope: None,
        fence_alt_max_m: None,
        climb_min_m: 0.0,
    }
}

/// Returns home and to each rally point, all `return_alt_m` above home.
fn returns(model: ReturnModel, return_alt_m: f64, rallies: &[(f64, f64)]) -> EffectiveSafety {
    let rally: Vec<_> = rallies
        .iter()
        .map(|&(lat, lon)| rally(lat, lon, return_alt_m))
        .collect();
    let mut candidates = vec![ReturnTarget {
        kind: TargetKind::Home,
        at: HOME,
        return_alt_m,
        landing: None,
    }];
    for (index, point) in rally.iter().enumerate() {
        candidates.push(ReturnTarget {
            kind: TargetKind::Rally { index },
            at: point.at,
            return_alt_m,
            landing: None,
        });
    }
    EffectiveSafety {
        returns: model,
        rally,
        targets: ReturnTargets { candidates },
    }
}

async fn judged(
    world: &World,
    followed: &Followed,
    effective: &EffectiveSafety,
    limit_m: u32,
) -> Result<AltitudeVerdict, AltitudeRefusal> {
    policy(limit_m)
        .judge(followed, effective, &world.terrain)
        .await
}

fn code(issue: &PlanIssue) -> String {
    serde_json::to_value(issue).unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn above(issues: &[PlanIssue]) -> Vec<&PlanIssue> {
    issues
        .iter()
        .filter(|issue| code(issue) == "above_altitude_limit")
        .collect()
}

/// The issues of the flown path itself, not of a return.
fn on_path(issues: &[PlanIssue]) -> Vec<&PlanIssue> {
    above(issues)
        .into_iter()
        .filter(|issue| !issue.params.contains_key("target"))
        .collect()
}

fn toward<'a>(issues: &'a [PlanIssue], target: &str) -> Vec<&'a PlanIssue> {
    above(issues)
        .into_iter()
        .filter(|issue| issue.params.get("target") == Some(&json!(target)))
        .collect()
}

fn agl(issue: &PlanIssue) -> f64 {
    issue.params["agl_m"].as_f64().expect("agl_m")
}

fn lat_lon(point: &Value) -> (f64, f64) {
    (
        point["lat_deg"].as_f64().expect("lat_deg"),
        point["lon_deg"].as_f64().expect("lon_deg"),
    )
}

fn issue_at(issue: &PlanIssue) -> (f64, f64) {
    lat_lon(&issue.params["point"])
}

/// Within `posts` post spacings of `at`, both ways.
fn near(at: (f64, f64), lat: f64, lon: f64, posts: f64) -> bool {
    (at.0 - lat).abs() <= posts * POST_DEG + 1e-9 && (at.1 - lon).abs() <= posts * POST_DEG + 1e-9
}

/// The status, code and params a refusal answers with.
fn answered(refusal: &AltitudeRefusal) -> (StatusCode, &'static str, Value) {
    (
        refusal.status(),
        refusal.code(),
        Value::Object(refusal.params()),
    )
}

fn permit() -> Permit {
    Permit::new("2026-0142", Some("관제 협의 완료")).unwrap()
}

async fn audit_store() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    (dir, store)
}

/// Writes the record's audit in one transaction, then reads every row: actor, kind, params.
async fn audited(
    store: &Store,
    record: ops_mission::altitude::AltitudeRecord,
) -> Vec<(String, String, Value)> {
    store
        .write(Durability::Normal, move |tx| {
            record.audit(tx).map_err(StoreError::from)
        })
        .await
        .unwrap();
    store
        .read(|conn| {
            let mut statement =
                conn.prepare("SELECT actor, kind, params_json FROM audit_events ORDER BY id")?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
        .into_iter()
        .map(|(actor, kind, params)| (actor, kind, serde_json::from_str(&params).unwrap()))
        .collect()
}

/// Takeoff to 30 m, then one waypoint `m` above home over flat ground, then a landing there.
async fn one_waypoint(world: &World, m: f64) -> Followed {
    ardupilot_path(world, &[takeoff(30.0), waypoint("w0", 37.45, 127.45, m)]).await
}

/// M1.
#[tokio::test]
async fn altitude_above_limit_needs_permit() {
    let world = world(PPD, flat);
    let followed = one_waypoint(&world, 160.0).await;
    let verdict = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .expect("the ground is known");

    let path = on_path(&verdict.issues);
    let at_waypoint = path
        .iter()
        .find(|issue| issue.step_index == Some(1))
        .unwrap_or_else(|| panic!("the waypoint step is above the limit: {verdict:?}"));
    assert_eq!(
        serde_json::to_value(at_waypoint).unwrap()["severity"],
        "error"
    );
    assert!((agl(at_waypoint) - 160.0).abs() < 1e-6, "{at_waypoint:?}");
    assert_eq!(at_waypoint.params["limit_m"], 150);
    assert!(
        near(issue_at(at_waypoint), 37.45, 127.45, 0.01),
        "{at_waypoint:?}"
    );

    let refusal = policy(150)
        .decide(&verdict, None, &operator(), SYSID)
        .expect_err("above the limit without a permit");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "altitude_above_limit");
    assert!(
        (params["agl_m"].as_f64().unwrap() - 160.0).abs() < 1e-6,
        "the highest: {params}"
    );
    assert_eq!(params["limit_m"], 150);
    let _ = lat_lon(&params["point"]);

    let permit = permit();
    let record = policy(150)
        .decide(&verdict, Some(&permit), &operator(), SYSID)
        .expect("a permit passes it");
    assert_eq!(record.permit, Some(permit));
}

/// M2.
#[tokio::test]
async fn raised_limit_passes_without_permit() {
    let world = world(PPD, flat);
    let followed = one_waypoint(&world, 300.0).await;
    let verdict = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 400)
        .await
        .expect("the ground is known");
    assert!(above(&verdict.issues).is_empty(), "{verdict:?}");

    let record = policy(400)
        .decide(&verdict, None, &operator(), SYSID)
        .expect("under the raised limit");
    assert_eq!(record.permit, None);
    let json = record.to_json();
    assert!(
        (json["max_agl_m"].as_f64().unwrap() - 300.0).abs() < 1e-6,
        "{json}"
    );
    assert_eq!(json["limit_m"], 400);
    let (_dir, store) = audit_store().await;
    assert!(
        audited(&store, record).await.is_empty(),
        "nothing to audit without a permit"
    );
}

/// M3.
#[tokio::test]
async fn altitude_permit_audited() {
    let world = world(PPD, flat);
    let effective = returns(ardupilot(30.0), 30.0, &[]);

    let followed = one_waypoint(&world, 160.0).await;
    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    let record = policy(150)
        .decide(&verdict, Some(&permit()), &operator(), SYSID)
        .expect("a permit passes it");
    let (_dir, store) = audit_store().await;
    let rows = audited(&store, record).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (actor, kind, params) = &rows[0];
    assert_eq!(actor, "user:operator");
    assert_eq!(kind, "ops.mission.altitude_override");
    assert_eq!(params["sysid"], SYSID);
    assert_eq!(params["permit"]["number"], "2026-0142");
    assert_eq!(params["permit"]["note"], "관제 협의 완료");
    assert!(
        (params["max_agl_m"].as_f64().unwrap() - 160.0).abs() < 1e-6,
        "{params}"
    );
    assert_eq!(params["limit_m"], 150);

    let followed = one_waypoint(&world, 140.0).await;
    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    let record = policy(150)
        .decide(&verdict, Some(&permit()), &operator(), SYSID)
        .unwrap();
    assert_eq!(
        record.permit, None,
        "a permit nothing needed is not recorded"
    );
    let (_dir, store) = audit_store().await;
    assert!(audited(&store, record).await.is_empty());
}

/// M4. Read as 0 m, the void would put the waypoints 240 m above the ground.
#[tokio::test]
async fn altitude_terrain_unknown_refuses_never_zero() {
    let void = world_with_void((37.40, 127.40));
    let head = [
        takeoff(30.0),
        waypoint("w0", 37.45, 127.40, 140.0),
        waypoint("w1", 37.35, 127.40, 140.0),
    ];
    let followed = ardupilot_path(&void, &head).await;
    let refusal = judged(&void, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .expect_err("unknown ground under a leg refuses");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "void", "{params}");
    assert!(
        near(lat_lon(&params["point"]), 37.40, 127.40, 1.0),
        "the void post: {params}"
    );
    assert!(params.get("agl_m").is_none(), "no height made up: {params}");
}

/// A flat world with one void post.
fn world_with_void(at: (f64, f64)) -> World {
    world(PPD, with_low((at.0, at.0), (at.1, at.1), VOID))
}

/// M5. One post wide valleys, 100 m deeper than the ground, across a north-south leg and across
/// an east-west leg. Each leg's waypoints are 120 m above the ground; over the valley post the
/// leg is 220 m above it.
#[tokio::test]
async fn leg_sample_over_valley_refused() {
    let trench = world(PPD, with_low((37.35, 37.35), (127.35, 127.45), 0.0));
    let head = [
        takeoff(30.0),
        waypoint("w0", 37.45, 127.40, 120.0),
        waypoint("w1", 37.25, 127.40, 120.0),
    ];
    let followed = ardupilot_path(&trench, &head).await;
    let verdict = judged(
        &trench,
        &followed,
        &returns(ardupilot(30.0), 30.0, &[]),
        150,
    )
    .await
    .unwrap();
    let found: Vec<_> = on_path(&verdict.issues)
        .into_iter()
        .filter(|issue| near(issue_at(issue), 37.35, 127.40, 1.0))
        .collect();
    assert!(!found.is_empty(), "north-south: {verdict:?}");
    assert!(
        found
            .iter()
            .all(|issue| agl(issue) > 150.0 && agl(issue) <= 220.0 + 1e-6),
        "{found:?}"
    );

    let trench = world(PPD, with_low((37.35, 37.45), (127.30, 127.30), 0.0));
    let head = [
        takeoff(30.0),
        waypoint("w0", 37.40, 127.40, 120.0),
        waypoint("w1", 37.40, 127.20, 120.0),
    ];
    let followed = ardupilot_path(&trench, &head).await;
    let verdict = judged(
        &trench,
        &followed,
        &returns(ardupilot(30.0), 30.0, &[]),
        150,
    )
    .await
    .unwrap();
    let found: Vec<_> = on_path(&verdict.issues)
        .into_iter()
        .filter(|issue| near(issue_at(issue), 37.40, 127.30, 1.0))
        .collect();
    assert!(!found.is_empty(), "east-west: {verdict:?}");
    assert!(
        found
            .iter()
            .all(|issue| agl(issue) > 150.0 && agl(issue) <= 220.0 + 1e-6),
        "{found:?}"
    );

    let refusal = policy(150)
        .decide(&verdict, None, &operator(), SYSID)
        .expect_err("refused at the valley");
    assert_eq!(answered(&refusal).1, "altitude_above_limit");
}

/// M6.
#[tokio::test]
async fn altitude_at_limit_passes() {
    let world = world(PPD, flat);
    let effective = returns(ardupilot(30.0), 30.0, &[]);

    let followed = one_waypoint(&world, 150.0).await;
    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    assert!(above(&verdict.issues).is_empty(), "{verdict:?}");
    let record = policy(150)
        .decide(&verdict, None, &operator(), SYSID)
        .expect("at the limit passes");
    assert_eq!(record.permit, None);

    let followed = one_waypoint(&world, 150.01).await;
    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    assert!(!on_path(&verdict.issues).is_empty(), "{verdict:?}");
    let refusal = policy(150)
        .decide(&verdict, None, &operator(), SYSID)
        .expect_err("just above the limit");
    let (_, code, params) = answered(&refusal);
    assert_eq!(code, "altitude_above_limit");
    assert!(params["agl_m"].as_f64().unwrap() > 150.0, "{params}");
}

/// M7. The jump flies back from `b` to `a` straight over a valley the laps never cross; a takeoff
/// climbs at home.
#[tokio::test]
async fn jump_and_takeoff_stretches_judged() {
    let world = world(PPD, with_low((37.40, 37.40), (127.34, 127.36), 0.0));
    let head = [
        takeoff(30.0),
        waypoint("a", 37.40, 127.30, 120.0),
        waypoint("m", 37.30, 127.35, 120.0),
        waypoint("b", 37.40, 127.40, 120.0),
        step(
            "back",
            json!({ "kind": "jump", "target": "a", "repeat": 1 }),
        ),
    ];
    let followed = ardupilot_path(&world, &head).await;
    let verdict = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .unwrap();
    let crossing: Vec<_> = on_path(&verdict.issues)
        .into_iter()
        .filter(|issue| near(issue_at(issue), 37.40, 127.35, 2.0))
        .collect();
    assert!(!crossing.is_empty(), "the jump stretch: {verdict:?}");
    assert!(crossing.iter().all(|issue| agl(issue) > 150.0));

    let flat_world = world_flat();
    let followed = ardupilot_path(
        &flat_world,
        &[takeoff(160.0), waypoint("w0", 37.45, 127.45, 100.0)],
    )
    .await;
    let verdict = judged(
        &flat_world,
        &followed,
        &returns(ardupilot(30.0), 30.0, &[]),
        150,
    )
    .await
    .unwrap();
    let climb = on_path(&verdict.issues)
        .into_iter()
        .find(|issue| issue.step_index == Some(0))
        .unwrap_or_else(|| panic!("the takeoff climb: {verdict:?}"));
    assert!((agl(climb) - 160.0).abs() < 1e-6, "{climb:?}");
    assert!(near(issue_at(climb), HOME.lat_deg, HOME.lon_deg, 0.01));
}

fn world_flat() -> World {
    world(PPD, flat)
}

/// M8. The path stays 120 m above flat ground; only a straight return crosses the valley.
#[tokio::test]
async fn return_line_over_valley_refused() {
    let head = [
        takeoff(30.0),
        waypoint("w0", 37.40, 127.30, 120.0),
        waypoint("w1", 37.30, 127.30, 120.0),
    ];

    let home_valley = world(PPD, block(37.40, 127.40, 0.0));
    let followed = ardupilot_path(&home_valley, &head).await;
    let verdict = judged(
        &home_valley,
        &followed,
        &returns(ardupilot(30.0), 30.0, &[]),
        150,
    )
    .await
    .unwrap();
    assert!(on_path(&verdict.issues).is_empty(), "{verdict:?}");
    let home = toward(&verdict.issues, "home");
    assert!(!home.is_empty(), "{verdict:?}");
    assert!(home.iter().all(|issue| agl(issue) > 150.0), "{home:?}");
    assert_eq!(home[0].params["limit_m"], 150);
    let _ = issue_at(home[0]);

    let rally_valley = world(PPD, block(37.25, 127.35, 0.0));
    let followed = ardupilot_path(&rally_valley, &head).await;
    let verdict = judged(
        &rally_valley,
        &followed,
        &returns(ardupilot(30.0), 30.0, &[(37.20, 127.40)]),
        150,
    )
    .await
    .unwrap();
    assert!(on_path(&verdict.issues).is_empty(), "{verdict:?}");
    assert!(toward(&verdict.issues, "home").is_empty(), "{verdict:?}");
    let rally = toward(&verdict.issues, "rally[0]");
    assert!(!rally.is_empty(), "{verdict:?}");
    assert!(rally.iter().all(|issue| agl(issue) > 150.0), "{rally:?}");
}

/// M9. ArduCopter climbs at least `RTL_CLIMB_MIN` above where the return starts, even above
/// `RTL_ALT`: centimetres up to 4.6, metres as `RTL_CLIMB_MIN_M` on 4.7, never below 0.
#[tokio::test]
async fn rtl_climb_min_raises_return_altitude() {
    let world = world_flat();
    let followed = ardupilot_path(
        &world,
        &[
            takeoff(30.0),
            waypoint("w0", 37.45, 127.45, 140.0),
            waypoint("w1", 37.40, 127.40, 140.0),
        ],
    )
    .await;

    let copter_46 = |climb_min_cm: i64| async move {
        let rig = Rig::ardupilot().await;
        rig.lock().put("RTL_ALT", int(3000));
        rig.lock().set("RTL_CLIMB_MIN", int(climb_min_cm), I16);
        rig
    };
    let copter_47 = |climb_min_m: f32| async move {
        let rig = Rig::ardupilot_47().await;
        rig.lock().put("RTL_ALT_M", real(30.0));
        rig.lock().set("RTL_CLIMB_MIN_M", real(climb_min_m), REAL);
        rig
    };
    for (release, rig, climb_m, refused) in [
        ("4.6, 2000 cm", copter_46(2000).await, 20.0, true),
        ("4.7, 20 m", copter_47(20.0).await, 20.0, true),
        ("4.6, 0 cm", copter_46(0).await, 0.0, false),
        ("4.6, -500 cm", copter_46(-500).await, 0.0, false),
    ] {
        let plan_ = rig
            .prepare(&empty(), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: {error:?}"));
        let ReturnModel::ArduPilot {
            rtl_alt_m,
            climb_min_m,
            ..
        } = plan_.effective.returns
        else {
            panic!("{release}: an ArduPilot model");
        };
        assert!((rtl_alt_m - 30.0).abs() < 1e-6, "{release}: {rtl_alt_m}");
        assert!(
            (climb_min_m - climb_m).abs() < 1e-6,
            "{release}: {climb_min_m}"
        );
        let verdict = judged(&world, &followed, &plan_.effective, 150)
            .await
            .unwrap();
        let decided = policy(150).decide(&verdict, None, &operator(), SYSID);
        if refused {
            let refusal = decided.expect_err(release);
            let (_, code, params) = answered(&refusal);
            assert_eq!(code, "altitude_above_limit", "{release}");
            assert!(
                (params["agl_m"].as_f64().unwrap() - 160.0).abs() < 1e-3,
                "{release}: returns 160 m above the ground: {params}"
            );
            assert!(!toward(&verdict.issues, "home").is_empty(), "{release}");
        } else {
            assert!(decided.is_ok(), "{release}: {verdict:?}");
        }
    }
}

/// M10.
#[tokio::test]
async fn return_line_terrain_unknown_refuses() {
    let world = world(PPD, block(37.40, 127.40, VOID));
    let followed = ardupilot_path(
        &world,
        &[
            takeoff(30.0),
            waypoint("w0", 37.40, 127.30, 120.0),
            waypoint("w1", 37.30, 127.30, 120.0),
        ],
    )
    .await;
    let refusal = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .expect_err("unknown ground under a return refuses");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "void", "{params}");
    assert_eq!(params["target"], "home", "{params}");
    let _ = lat_lon(&params["point"]);
}

/// M11. A loiter 120 m above a plateau circles out over a cliff edge, 220 m above the ground
/// below it. Worlds at 1200 posts a degree.
#[tokio::test]
async fn loiter_circle_judged() {
    const EDGE_LAT: f64 = 37.38;
    let world = world(1200, |p: LonLat| {
        if p.lat < EDGE_LAT - 1e-6 {
            0.0
        } else {
            GROUND_M
        }
    });
    let head = [
        takeoff(30.0),
        step(
            "circle",
            json!({ "kind": "loiter_turns", "at": { "lat_deg": 37.381, "lon_deg": 127.40 },
                    "alt": { "m": 120.0, "frame": "relative" }, "turns": 1, "radius_m": 250 }),
        ),
    ];
    let mut followed = ardupilot_path(&world, &head).await;
    let effective = returns(ardupilot(30.0), 30.0, &[]);
    let over_cliff = |verdict: &AltitudeVerdict| {
        above(&verdict.issues)
            .into_iter()
            .any(|issue| issue_at(issue).0 < EDGE_LAT && agl(issue) > 150.0)
    };

    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    assert!(over_cliff(&verdict), "the circle is judged: {verdict:?}");

    let circle = followed
        .items
        .iter()
        .position(|expanded| expanded.item.command == MavCmd::MAV_CMD_NAV_LOITER_TURNS)
        .expect("the loiter");
    followed.items[circle].item.params[2] = 0.0;
    let refusal = judged(&world, &followed, &effective, 150)
        .await
        .expect_err("a circle of unknown radius refuses");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "loiter_radius_unknown", "{params}");
}

/// issue-122 A2. ArduCopter keeps a loiter's radius in whole metres, so a circle under 1 m flies
/// the radius the vehicle last kept, which no parameter shows.
#[tokio::test]
async fn a_sub_metre_circle_has_no_known_radius() {
    let world = world(PPD, flat);
    let head = [
        takeoff(30.0),
        step(
            "circle",
            json!({ "kind": "loiter_turns", "at": { "lat_deg": 37.55, "lon_deg": 127.55 },
                    "alt": { "m": 60.0, "frame": "relative" }, "turns": 1, "radius_m": 250 }),
        ),
    ];
    let mut followed = ardupilot_path(&world, &head).await;
    let effective = returns(ardupilot(30.0), 30.0, &[]);
    assert!(
        judged(&world, &followed, &effective, 150).await.is_ok(),
        "a 250 m circle 60 m above flat ground is judged"
    );
    let circle = followed
        .items
        .iter()
        .position(|expanded| expanded.item.command == MavCmd::MAV_CMD_NAV_LOITER_TURNS)
        .expect("the loiter");
    for radius_m in [0.5, -0.5] {
        followed.items[circle].item.params[2] = radius_m;
        let refusal = judged(&world, &followed, &effective, 150)
            .await
            .expect_err("a circle under 1 m has no radius of its own");
        let (status, code, params) = answered(&refusal);
        assert_eq!(status, StatusCode::CONFLICT, "{radius_m} m");
        assert_eq!(code, "terrain_unknown", "{radius_m} m");
        assert_eq!(
            params["reason"], "loiter_radius_unknown",
            "{radius_m} m: {params}"
        );
    }
}

/// The path of `waypoints` 100 m above home, as expanded, never read against the ground. A path
/// this long is past what terrain following reads in one call.
async fn long_path(world: &World, waypoints: usize) -> Followed {
    let mut head = vec![takeoff(30.0)];
    for i in 0..waypoints {
        let lat = if i % 2 == 0 { 37.05 } else { 37.95 };
        let lon = 127.05 + 0.9 * i as f64 / (waypoints - 1) as f64;
        head.push(waypoint(&format!("w{i}"), lat, lon, 100.0));
    }
    let plan: MissionPlan = plan(&head, "land");
    let items = expand(&plan, Firmware::ArduPilot, None, HOME)
        .expect("the plan checks")
        .items;
    let home = home_ground(&world.terrain, HOME, 0.0, vehicle_home(f64::from(GROUND_M)))
        .await
        .expect("home has ground");
    Followed {
        home,
        items,
        added: Vec::new(),
        legs: Vec::new(),
        warnings: Vec::new(),
    }
}

/// M12. 220 legs of about 100 km give some 30 000 samples at the terrain's spacing; 80 legs give
/// some 11 000, each returning to home and two rally points.
#[tokio::test]
async fn oversized_altitude_check_refuses() {
    let world = world_flat();

    let followed = long_path(&world, 221).await;
    let refusal = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .expect_err("too many samples refuses, never passes");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "altitude_check_too_large", "{params}");
    assert!(params["samples"].as_u64().unwrap() > 20_000, "{params}");
    assert_eq!(params["max_samples"], 20_000, "{params}");

    let followed = long_path(&world, 81).await;
    let effective = returns(ardupilot(30.0), 30.0, &[(37.10, 127.90), (37.90, 127.10)]);
    let refusal = judged(&world, &followed, &effective, 150)
        .await
        .expect_err("too many return lines refuses, never passes");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "altitude_check_too_large", "{params}");
    assert!(params["lines"].as_u64().unwrap() > 20_000, "{params}");
    assert_eq!(params["max_lines"], 20_000, "{params}");
}

/// M13. PX4 `RTL_TYPE` 1 returns to the mission's landing at the landing's own altitude plus
/// `RTL_RETURN_ALT`: 230 + 60 = 290 m above sea level, 190 m above the 100 m ground. The clearance
/// check's lower bound, home's 100 + 60, would pass it.
#[tokio::test]
async fn px4_landing_return_uses_landing_altitude() {
    let world = world_flat();
    let head = [
        takeoff(30.0),
        waypoint("w0", 37.45, 127.45, 100.0),
        waypoint_in("l", 37.40, 127.40, 230.0, "amsl"),
    ];
    let mission = items(&head, "land");
    let followed = flown(
        &world,
        &plan(&head, "land"),
        Firmware::Px4,
        HOME,
        f64::from(GROUND_M),
    )
    .await;
    let rig = Rig::px4().await;
    rig.lock().put("RTL_TYPE", int(1));
    rig.lock().put("RTL_RETURN_ALT", real(60.0));
    rig.lock().put("RTL_CONE_ANG", int(0));
    let plan_ = rig
        .prepare_for(&empty(), rtl(10), Some(&mission), &[])
        .await
        .expect("prepared");
    let landing = plan_
        .effective
        .targets
        .candidates
        .iter()
        .find_map(|target| match target.kind {
            TargetKind::MissionLanding { step } => Some(format!("landing[{step}]")),
            _ => None,
        })
        .expect("RTL_TYPE 1 adds the landing");

    let verdict = judged(&world, &followed, &plan_.effective, 150)
        .await
        .unwrap();
    assert!(on_path(&verdict.issues).is_empty(), "{verdict:?}");
    assert!(toward(&verdict.issues, "home").is_empty(), "{verdict:?}");
    let found = toward(&verdict.issues, &landing);
    assert!(!found.is_empty(), "{verdict:?}");
    let highest = found.iter().map(|issue| agl(issue)).fold(0.0, f64::max);
    assert!((highest - 190.0).abs() < 0.5, "{found:?}");

    // A landing above the terrain at a void post: its altitude is unknown.
    let void = world_with_void((37.30, 127.30));
    let followed = flown(
        &void,
        &plan(
            &[takeoff(30.0), waypoint("w0", 37.45, 127.45, 100.0)],
            "land",
        ),
        Firmware::Px4,
        HOME,
        f64::from(GROUND_M),
    )
    .await;
    let mut effective = returns(
        ReturnModel::Px4 {
            return_alt_m: 60.0,
            cone: None,
            rtl_type: 1,
        },
        60.0,
        &[],
    );
    effective.targets.candidates.push(ReturnTarget {
        kind: TargetKind::MissionLanding { step: 3 },
        at: PlanPoint {
            lat_deg: 37.30,
            lon_deg: 127.30,
        },
        return_alt_m: 60.0,
        landing: Some(PlanAltitude {
            m: 20.0,
            frame: AltitudeFrame::Terrain,
        }),
    });
    let refusal = judged(&void, &followed, &effective, 150)
        .await
        .expect_err("the landing's ground is unknown");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["target"], "landing[3]", "{params}");
}

/// M14. PX4 starts the return 170 m above sea level, above `D + R` = 160 m, and descends along the
/// line (G4-22 L11f). The line is judged at the start's 170 m: 155 m above the 15 m valley next to
/// the start, where 160 m would be 145 m.
#[tokio::test]
async fn px4_descending_return_judged_at_start() {
    let world = world(PPD, block(37.40, 127.35, 15.0));
    let followed = flown(
        &world,
        &plan(
            &[
                takeoff(70.0),
                waypoint("w0", 37.50, 127.20, 70.0),
                waypoint("w1", 37.30, 127.20, 70.0),
            ],
            "land",
        ),
        Firmware::Px4,
        HOME,
        f64::from(GROUND_M),
    )
    .await;
    let effective = returns(
        ReturnModel::Px4 {
            return_alt_m: 60.0,
            cone: Some(Px4Cone {
                half_angle_deg: 45.0,
                min_dist_m: 10.0,
                acc_rad_m: 200.0,
            }),
            rtl_type: 0,
        },
        60.0,
        &[],
    );
    let verdict = judged(&world, &followed, &effective, 150).await.unwrap();
    assert!(on_path(&verdict.issues).is_empty(), "{verdict:?}");
    let home = toward(&verdict.issues, "home");
    let highest = home.iter().map(|issue| agl(issue)).fold(0.0, f64::max);
    assert!(
        (highest - 155.0).abs() < 0.5,
        "judged at the start's altitude: {home:?}"
    );
    let refusal = policy(150)
        .decide(&verdict, None, &operator(), SYSID)
        .expect_err("above the limit over the valley");
    assert_eq!(answered(&refusal).1, "altitude_above_limit");
}

/// M15. A home planned from the takeoff point is not the vehicle's, so no height above home is a
/// height above the ground yet.
#[tokio::test]
async fn planned_home_refuses() {
    let world = world_flat();
    let plan = plan(
        &[takeoff(30.0), waypoint("w0", 37.45, 127.45, 100.0)],
        "land",
    );
    let items = expand(&plan, Firmware::ArduPilot, None, HOME)
        .expect("the plan checks")
        .items;
    let home = home_ground(&world.terrain, HOME, 0.0, HomeSource::PlannedTakeoff)
        .await
        .expect("home has ground");
    let followed = follow(&items, &home, &world.terrain, &FollowConfig::default())
        .await
        .expect("the path is followed");
    let refusal = judged(&world, &followed, &returns(ardupilot(30.0), 30.0, &[]), 150)
        .await
        .expect_err("a planned home refuses");
    let (status, code, params) = answered(&refusal);
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code, "terrain_unknown");
    assert_eq!(params["reason"], "planned_takeoff", "{params}");
    assert_eq!(
        lat_lon(&params["point"]),
        (HOME.lat_deg, HOME.lon_deg),
        "{params}"
    );
    assert!(params.get("agl_m").is_none(), "{params}");
}
