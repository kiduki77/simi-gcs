//! G4-23 world capture structure rings (MIS-39): the buildings a site's data names, the rings and
//! facade passes planned around them, their clearance, and the walls in the quality report.

mod building_support;
mod safety_support;
mod upload_support;

use building_support::{FakeBuildings, at, feature, rect, utmk};
use ops_mission::buildings::{
    BuildingSource, BuildingsFrom, FLOOR_HEIGHT_M, HeightBasis, buildings_in,
};
use ops_mission::plan::MissionPlan;
use ops_mission::survey::capture_quality::SurfaceKind;
use ops_mission::survey::profiles::compose;
use ops_mission::survey::world_capture::{
    CapturePass, PassView, PlannedWorldCapture, WorldCaptureRequest,
};
use ops_mission::{Checks, PlanIssue, PlanIssueCode, validate};
use safety_support::Vehicle;
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};
use simi_mavlink::Firmware;
use upload_support::{GROUND_M, UploadRig, flat, ground, request, step, takeoff};

const GSD: f64 = 0.005;
const FRONT: f64 = 0.8;
const VERTICAL: f64 = 0.7;
const STANDOFF: f64 = 10.0;
/// Building A: 30 m east by 20 m north from the origin, 20 m tall.
const A_HEIGHT: f64 = 20.0;

fn site() -> Vec<ops_mission::plan::PlanPoint> {
    rect(-60.0, -60.0, 120.0, 100.0)
}

fn building_a() -> Value {
    json!({
        "footprint": rect(0.0, 0.0, 30.0, 20.0),
        "height": { "m": A_HEIGHT, "basis": { "kind": "measured" } },
        "source": { "kind": "manual" },
    })
}

fn orbit(building: Value, standoff: f64, facades: Value) -> Value {
    let mut orbit = json!({
        "kind": "building_orbit",
        "rings": { "standoff_m": standoff, "vertical_overlap": VERTICAL, "top_pitch_deg": -45.0 },
    });
    orbit["building"] = building;
    orbit["facades"] = facades;
    orbit
}

fn intent(profiles: Value) -> Value {
    let mut intent = intent_without_profiles();
    intent["profiles"] = profiles;
    intent
}

fn intent_without_profiles() -> Value {
    json!({
        "site": site(),
        "altitude": { "kind": "fixed" },
        "camera": {
            "label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
            "focal_length_mm": 12.29, "image_width_px": 5280, "image_height_px": 3956,
        },
        "trigger": { "kind": "distance", "m": 2.0 },
        "exposure": { "shutter_max_s": 0.002, "iso_max": 400 },
        "targets": {
            "gsd_m_per_px": GSD, "front_overlap": FRONT, "side_overlap": 0.7,
            "min_views": 4, "stereo_angle_deg": [5.0, 45.0],
        },
        "ground_checks": [],
    })
}

async fn plan(buildings: &FakeBuildings, intent: Value) -> Result<PlannedWorldCapture, PlanIssue> {
    let world = ground(flat);
    let request = WorldCaptureRequest {
        intent: serde_json::from_value(intent).expect("an intent"),
        home: Some(upload_support::HOME),
    };
    compose(&buildings.world(&world.terrain), request).await
}

fn passes(planned: &PlannedWorldCapture) -> &[CapturePass] {
    &planned.step.path.as_ref().expect("planned").passes
}

fn polygon(outline: &[ops_mission::plan::PlanPoint]) -> ValidPolygon {
    ValidPolygon::from_ring(
        outline
            .iter()
            .map(|p| LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            })
            .collect(),
    )
    .expect("a polygon")
}

#[tokio::test]
async fn building_source_order() {
    let package_building = rect(0.0, 0.0, 30.0, 20.0);
    let vworld_building = rect(60.0, 40.0, 80.0, 60.0);
    let data = FakeBuildings::none_around();
    data.package(
        "pkg-1",
        vec![feature(&package_building, json!({ "height_m": 12.5 }))],
    )
    .vworld(
        "LT_C_BLDGINFO",
        "B1",
        feature(&vworld_building, json!({ "height": "18.0", "grnd_flr": 5 })),
    );

    let found = buildings_in(&site(), &data).await.expect("read");
    assert_eq!(found.source, BuildingsFrom::WorldPackage);
    assert_eq!(found.buildings.len(), 1, "{found:?}");
    assert_eq!(
        found.buildings[0].source,
        BuildingSource::WorldPackage {
            id: "pkg-1".to_owned()
        }
    );
    assert_eq!(found.buildings[0].height.m, 12.5);
    assert!(found.complete);

    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "B1",
        feature(&vworld_building, json!({ "height": "18.0", "grnd_flr": 5 })),
    )
    .vworld(
        "LT_C_SPBD",
        "S1",
        feature(&vworld_building, json!({ "gro_flo_co": "5" })),
    );
    let found = buildings_in(&site(), &data).await.expect("read");
    assert_eq!(found.source, BuildingsFrom::Vworld);
    assert_eq!(
        found.buildings.len(),
        1,
        "one building in both layers is one: {found:?}"
    );
    assert_eq!(
        found.buildings[0].source,
        BuildingSource::Vworld {
            layer: "LT_C_BLDGINFO".to_owned(),
            feature_id: "B1".to_owned(),
            fetched_at: building_support::FETCHED_AT,
        },
        "the measured height wins"
    );
    assert!(found.complete);

    let found = buildings_in(&site(), &FakeBuildings::unknown())
        .await
        .expect("read");
    assert_eq!(found.source, BuildingsFrom::None);
    assert!(found.buildings.is_empty());
    assert!(!found.complete);
}

#[tokio::test]
async fn estimated_height_marked() {
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_SPBD",
        "floors-only",
        feature(&rect(0.0, 0.0, 10.0, 10.0), json!({ "gro_flo_co": "5" })),
    )
    .vworld(
        "LT_C_BLDGINFO",
        "zero-height",
        feature(
            &rect(30.0, 0.0, 40.0, 10.0),
            json!({ "height": "0", "grnd_flr": 3 }),
        ),
    )
    .vworld(
        "LT_C_BLDGINFO",
        "measured",
        feature(
            &rect(60.0, 0.0, 70.0, 10.0),
            json!({ "height": "23.4", "grnd_flr": 7 }),
        ),
    )
    .vworld(
        "LT_C_SPBD",
        "nothing",
        feature(&rect(0.0, 40.0, 10.0, 50.0), json!({ "buld_nm": "창고" })),
    );

    let found = buildings_in(&site(), &data).await.expect("read");

    let by_id = |id: &str| {
        found
            .buildings
            .iter()
            .find(|b| matches!(&b.source, BuildingSource::Vworld { feature_id, .. } if feature_id == id))
            .unwrap_or_else(|| panic!("{id} in {found:?}"))
    };
    let five = by_id("floors-only");
    assert_eq!(
        five.height.basis,
        HeightBasis::EstimatedFromFloors { floors: 5 }
    );
    assert!((five.height.m - 5.0 * FLOOR_HEIGHT_M).abs() < 1e-9);
    let three = by_id("zero-height");
    assert_eq!(
        three.height.basis,
        HeightBasis::EstimatedFromFloors { floors: 3 },
        "height 0 is unknown, never 0 m"
    );
    let measured = by_id("measured");
    assert_eq!(measured.height.basis, HeightBasis::Measured);
    assert_eq!(measured.height.m, 23.4);
    assert_eq!(found.unknown_height.len(), 1, "{found:?}");
    assert!(matches!(
        &found.unknown_height[0].source,
        BuildingSource::Vworld { feature_id, .. } if feature_id == "nothing"
    ));

    let data = FakeBuildings::none_around();
    data.package(
        "pkg",
        vec![feature(&rect(0.0, 0.0, 10.0, 10.0), json!({ "floors": 4 }))],
    );
    let found = buildings_in(&site(), &data).await.expect("read");
    assert_eq!(
        found.buildings[0].height.basis,
        HeightBasis::EstimatedFromFloors { floors: 4 }
    );
}

#[tokio::test]
async fn ring_gsd_meets_target_per_ring() {
    let planned = plan(
        &FakeBuildings::none_around(),
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("planned");
    let quality = &planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality;
    assert!(quality.rings.len() >= 2, "{:?}", quality.rings);
    for ring in &quality.rings {
        let (_, median, max) = ring.gsd_m_per_px.expect("the ring sees its band");
        assert!(median <= GSD, "ring {}: median {median}", ring.ring);
        assert!(max <= GSD, "ring {}: max {max}", ring.ring);
        assert!(ring.front_overlap >= FRONT - 0.01, "{ring:?}");
        assert!(
            ring.vertical_overlap.expect("several rings") >= VERTICAL - 0.01,
            "{ring:?}"
        );
    }

    let rings: Vec<&CapturePass> = passes(&planned)
        .iter()
        .filter(|pass| matches!(pass.view, PassView::Ring { .. }))
        .collect();
    assert_eq!(rings.len(), quality.rings.len());
    let alts: Vec<f64> = rings.iter().map(|ring| ring.alt.m).collect();
    assert!(
        alts.windows(2).all(|pair| pair[0] < pair[1]),
        "rings fly from the lowest up: {alts:?}"
    );
    let ground = f64::from(GROUND_M);
    assert!(alts[0] >= ground + 5.0, "{alts:?}");
    assert!(
        *alts.last().expect("rings") < ground + A_HEIGHT,
        "wall rings stay below the roof: {alts:?}"
    );
    let roof_ring = passes(&planned)
        .iter()
        .find(|pass| matches!(pass.view, PassView::RoofRing { building: 0 }))
        .expect("a roof ring");
    assert!(roof_ring.alt.m > ground + A_HEIGHT);
    assert_eq!(roof_ring.gimbal_pitch_deg, -45.0);

    let target = polygon(&rect(0.0, 0.0, 30.0, 20.0));
    for ring in &rings {
        for line in &ring.lines {
            let nose = line.nose_deg.expect("the nose faces the wall");
            let from = utmk(line.from);
            let to = utmk(line.to);
            let mid = simi_geo::Utmk {
                x: (from.x + to.x) / 2.0,
                y: (from.y + to.y) / 2.0,
            };
            let ahead = simi_geo::Utmk {
                x: mid.x + 2.0 * nose.to_radians().sin(),
                y: mid.y + 2.0 * nose.to_radians().cos(),
            };
            assert!(
                target.boundary_distance(ahead) < target.boundary_distance(mid),
                "the nose turns to the building at {mid:?}"
            );
            assert!(
                target.boundary_distance(from) >= STANDOFF - 0.05,
                "a ring point {} m from the wall",
                target.boundary_distance(from)
            );
        }
    }

    let too_far = plan(
        &FakeBuildings::none_around(),
        intent(json!([orbit(building_a(), 30.0, json!([]))])),
    )
    .await
    .expect_err("refused");
    assert_eq!(too_far.code, PlanIssueCode::ValueOutOfRange);
    assert_eq!(too_far.params["field"], "standoff_m", "{too_far:?}");
}

#[tokio::test]
async fn ring_keeps_standoff_from_neighbour() {
    let too_close = rect(46.0, 0.0, 56.0, 10.0);
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "close",
        feature(&too_close, json!({ "height": "30" })),
    );
    let refused = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::StructureClearanceViolation);
    assert_eq!(refused.params["reason"], "neighbour", "{refused:?}");
    assert_eq!(refused.params["neighbour"]["feature_id"], "close");

    let apart = rect(60.0, 0.0, 70.0, 10.0);
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "apart",
        feature(&apart, json!({ "height": "30" })),
    );
    let planned = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("planned");
    let neighbour = polygon(&apart);
    for pass in passes(&planned) {
        for line in &pass.lines {
            for point in [line.from, line.to] {
                assert!(
                    neighbour.boundary_distance(utmk(point)) >= STANDOFF,
                    "{:?} comes {} m from the neighbour",
                    pass.view,
                    neighbour.boundary_distance(utmk(point))
                );
            }
        }
    }

    let unknown_height = FakeBuildings::none_around();
    unknown_height.vworld("LT_C_SPBD", "no-height", feature(&too_close, json!({})));
    let refused = plan(
        &unknown_height,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.params["reason"], "neighbour_height_unknown");

    let refused = plan(
        &FakeBuildings::unknown(),
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("unknown neighbours are never clear");
    assert_eq!(refused.code, PlanIssueCode::StructureClearanceViolation);
    assert_eq!(refused.params["reason"], "buildings_unknown");
}

#[tokio::test]
async fn data_building_matching_the_target_is_not_a_neighbour() {
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "A",
        feature(&rect(0.5, 0.5, 29.5, 19.5), json!({ "height": "20" })),
    );
    plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("the target itself does not block its own rings");

    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "podium",
        feature(&rect(-30.0, -30.0, 60.0, 50.0), json!({ "height": "15" })),
    );
    let refused = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("a building around the target is a neighbour");
    assert_eq!(refused.code, PlanIssueCode::StructureClearanceViolation);
    assert_eq!(refused.params["reason"], "neighbour", "{refused:?}");
    assert_eq!(refused.params["neighbour"]["feature_id"], "podium");

    let taller = 40.0;
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "A",
        feature(&rect(0.5, 0.5, 29.5, 19.5), json!({ "height": taller })),
    );
    let planned = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("planned");
    let roof = f64::from(GROUND_M) + taller;
    let highest_transit = passes(&planned)
        .iter()
        .filter(|pass| pass.view == PassView::Transit)
        .map(|pass| pass.alt.m)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        highest_transit >= roof + 10.0,
        "transits at {highest_transit} m clear the data's roof at {roof} m, not the request's"
    );
}

#[tokio::test]
async fn package_extent_short_of_the_capture_leaves_the_rest_to_vworld() {
    let package_extent = rect(-5.0, -5.0, 35.0, 25.0);
    let close = rect(46.0, 0.0, 56.0, 10.0);
    let data = FakeBuildings::none_around();
    data.package_within(
        "pkg-a-only",
        &package_extent,
        vec![feature(
            &rect(0.0, 0.0, 30.0, 20.0),
            json!({ "height_m": 20 }),
        )],
    )
    .vworld(
        "LT_C_BLDGINFO",
        "close",
        feature(&close, json!({ "height": "30" })),
    );
    let refused = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("V-World names the neighbour the package does not reach");
    assert_eq!(refused.code, PlanIssueCode::StructureClearanceViolation);
    assert_eq!(refused.params["reason"], "neighbour", "{refused:?}");
    assert_eq!(refused.params["neighbour"]["feature_id"], "close");

    let found = buildings_in(&site(), &data).await.expect("read");
    assert_eq!(found.buildings.len(), 2, "{found:?}");
    assert!(found.complete);

    let data = FakeBuildings::unknown();
    data.package_within(
        "pkg-a-only",
        &package_extent,
        vec![feature(
            &rect(0.0, 0.0, 30.0, 20.0),
            json!({ "height_m": 20 }),
        )],
    );
    let refused = plan(
        &data,
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect_err("nothing names the buildings outside the package");
    assert_eq!(refused.code, PlanIssueCode::StructureClearanceViolation);
    assert_eq!(refused.params["reason"], "buildings_unknown");
    assert!(!buildings_in(&site(), &data).await.expect("read").complete);
}

#[tokio::test]
async fn facade_pass_vertical_overlap() {
    let south_wall = json!([{ "wall": [at(0.0, 0.0), at(30.0, 0.0)], "standoff_m": STANDOFF }]);
    let planned = plan(
        &FakeBuildings::none_around(),
        intent(json!([orbit(building_a(), STANDOFF, south_wall)])),
    )
    .await
    .expect("planned");
    let rows: Vec<&CapturePass> = passes(&planned)
        .iter()
        .filter(|pass| matches!(pass.view, PassView::Facade { .. }))
        .collect();
    assert!(rows.len() >= 2, "{rows:?}");
    let band = STANDOFF * 13.0 / 12.29;
    for pair in rows.windows(2) {
        let step = pair[1].alt.m - pair[0].alt.m;
        assert!(step > 0.0, "rows climb the wall");
        assert!(
            1.0 - step / band >= VERTICAL - 1e-9,
            "rows overlap {} of a photo",
            1.0 - step / band
        );
    }
    let wall_lat = at(0.0, 0.0).lat_deg;
    for (n, row) in rows.iter().enumerate() {
        assert_eq!(row.gimbal_pitch_deg, 0.0, "the gimbal is level");
        let [line] = row.lines.as_slice() else {
            panic!("one line a row: {row:?}");
        };
        assert!(line.from.lat_deg < wall_lat && line.to.lat_deg < wall_lat);
        let nose = line.nose_deg.expect("a heading");
        assert!(
            nose < 1e-6 || nose > 360.0 - 1e-6,
            "the nose faces the south wall, north: {nose}"
        );
        let east = line.to.lon_deg > line.from.lon_deg;
        assert_eq!(east, n % 2 == 0, "rows go back and forth");
    }
    let facade = planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality
        .surfaces
        .iter()
        .find(|s| s.kind == SurfaceKind::Facade)
        .expect("a facade stat")
        .clone();
    assert!(facade.side_overlap >= VERTICAL - 0.01, "{facade:?}");
}

#[tokio::test]
async fn quality_reports_facade_gsd() {
    let b_outline = rect(70.0, 40.0, 90.0, 60.0);
    let data = FakeBuildings::none_around();
    data.vworld(
        "LT_C_BLDGINFO",
        "A",
        feature(&rect(0.0, 0.0, 30.0, 20.0), json!({ "height": "20" })),
    )
    .vworld(
        "LT_C_SPBD",
        "B",
        feature(&b_outline, json!({ "gro_flo_co": 4 })),
    );
    let found = buildings_in(&site(), &data).await.expect("read");
    assert_eq!(found.buildings.len(), 2, "{found:?}");
    let profiles: Vec<Value> = found
        .buildings
        .iter()
        .map(|b| {
            orbit(
                serde_json::to_value(b).expect("a building"),
                STANDOFF,
                json!([]),
            )
        })
        .collect();

    let planned = plan(&data, intent(json!(profiles))).await.expect("planned");

    for building in 0..2 {
        assert!(
            passes(&planned)
                .iter()
                .any(|p| matches!(p.view, PassView::Ring { building: b, .. } if b == building)),
            "building {building} gets rings"
        );
    }
    let quality = &planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality;
    let kinds: Vec<SurfaceKind> = quality.surfaces.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, [SurfaceKind::Roof, SurfaceKind::Facade]);
    let facade = &quality.surfaces[1];
    let (finest, median, _) = facade.gsd_m_per_px.expect("walls seen");
    assert!(finest > 0.0 && median <= GSD, "{facade:?}");
    assert!(facade.min_views >= 1, "{facade:?}");
    assert!(quality.rings.iter().any(|r| r.building == 1));
    assert_eq!(quality.expected_photos as usize, planned.photos.len());
    assert!(quality.gaps.is_empty());
}

#[tokio::test]
async fn rings_fly_after_a_grid_profile() {
    let planned = plan(
        &FakeBuildings::none_around(),
        intent(json!([
            orbit(building_a(), STANDOFF, json!([])),
            { "kind": "nadir", "angle_deg": 0.0 },
        ])),
    )
    .await
    .expect("planned");
    let views: Vec<PassView> = passes(&planned).iter().map(|p| p.view).collect();
    assert_eq!(views[0], PassView::Nadir, "{views:?}");
    assert!(
        views[1..].iter().all(|v| *v != PassView::Nadir),
        "{views:?}"
    );
    let kinds: Vec<SurfaceKind> = planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality
        .surfaces
        .iter()
        .map(|s| s.kind)
        .collect();
    assert_eq!(
        kinds,
        [SurfaceKind::Ground, SurfaceKind::Roof, SurfaceKind::Facade]
    );
}

fn capture_plan(planned: &PlannedWorldCapture) -> MissionPlan {
    serde_json::from_value(capture_plan_json(planned)).expect("a plan")
}

fn capture_plan_json(planned: &PlannedWorldCapture) -> Value {
    json!({
        "version": 1, "name": "rings", "fences": [],
        "safety": { "rtl_alt_m": 40.0 },
        "head": [
            takeoff(40.0),
            step("capture", json!({
                "kind": "intent",
                "intent": { "kind": "world_capture", "intent": planned.step.intent, "path": planned.step.path },
            })),
        ],
        "lanes": [],
        "tail": [step("end", json!({ "kind": "rtl" }))],
    })
}

#[tokio::test]
async fn rings_upload_to_px4_above_home() {
    let planned = plan(
        &FakeBuildings::none_around(),
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("planned");
    let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
    let key = up.save(capture_plan_json(&planned)).await;

    let (status, record) = up.upload(&request(&key, 1)).await;

    assert_eq!(status, 200, "{record}");
    assert_eq!(record["outcome"]["state"], "uploaded", "{record}");
    let lowest_ring = passes(&planned)
        .iter()
        .find(|pass| matches!(pass.view, PassView::Ring { ring: 0, .. }))
        .expect("a ring");
    let above_home = lowest_ring.alt.m - f64::from(GROUND_M);
    let sent = &up.uploads.logical()[0];
    assert!(
        sent.iter().any(|item| item.command as u32 == 16
            && (f64::from(item.z) - above_home).abs() < 0.01
            && item.params[3].is_finite()),
        "the lowest ring flies {above_home} m above home, facing the wall"
    );
}

#[tokio::test]
async fn ring_nose_needs_a_firmware_that_flies_waypoint_yaw() {
    let planned = plan(
        &FakeBuildings::none_around(),
        intent(json!([orbit(building_a(), STANDOFF, json!([]))])),
    )
    .await
    .expect("planned");
    let plan = capture_plan(&planned);

    let mission = ops_mission::expand(&plan, Firmware::Px4, None, upload_support::HOME)
        .expect("PX4 flies the rings");
    let headed = mission
        .items
        .iter()
        .filter(|e| e.item.command as u32 == 16 && e.item.params[3].is_finite())
        .count();
    let ring_lines: usize = passes(&planned)
        .iter()
        .filter(|p| matches!(p.view, PassView::Ring { .. } | PassView::RoofRing { .. }))
        .map(|p| p.lines.len())
        .sum();
    assert!(
        headed >= ring_lines,
        "every ring waypoint names its heading: {headed} of {ring_lines}"
    );

    let issues = validate(
        &plan,
        &Checks {
            firmware: Some(Firmware::ArduPilot),
            ..Checks::default()
        },
    );
    assert!(
        issues
            .iter()
            .any(|issue| issue.code == PlanIssueCode::FirmwareUnsupported
                && issue.params.get("param") == Some(&json!("yaw"))),
        "{issues:?}"
    );
}
