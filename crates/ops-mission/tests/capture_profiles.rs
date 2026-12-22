//! G4-33 world capture profile combinations (MIS-47) over the synthetic sites of
//! `parity/fixtures/world_capture/profiles_*.json`. Each site case carries the old GCS
//! `build_survey_plan_inputs` numbers for its camera, which the combined grid passes must keep.

mod building_support;
mod safety_support;
mod upload_support;

use building_support::FakeBuildings;
use ops_mission::PlanIssueCode;
use ops_mission::plan::{AltitudeFrame, MissionPlan, PhotoTrigger, PlanPoint};
use ops_mission::survey::capture_quality::{CaptureQuality, SurfaceKind, SurfaceStat};
use ops_mission::survey::profiles::{ProfileTag, compose};
use ops_mission::survey::world_capture::{
    CapturePass, PassView, PlannedWorldCapture, WorldCaptureRequest,
};
use ops_mission::{PlanIssue, validate};
use serde::Deserialize;
use serde_json::{Value, json};
use simi_geo::{LonLat, to_utmk};
use simi_mavlink::Firmware;
use upload_support::{HOME, ground, step, takeoff};

const METRES: f64 = 0.001;
const ANGLE: f64 = 20.0;

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Debug, Clone, Deserialize)]
struct Case {
    camera: Value,
    targets: Targets,
    site: Vec<PlanPoint>,
    ground: Ground,
    buildings: Vec<FixtureBuilding>,
    old: Old,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct Targets {
    gsd_m_per_px: f64,
    front_overlap: f64,
    side_overlap: f64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Ground {
    Level {
        amsl_m: f64,
    },
    FallsNorth {
        amsl_m: f64,
        from_lat_deg: f64,
        drop_m_per_deg: f64,
    },
}

impl Ground {
    fn height(self) -> impl Fn(f64, f64) -> f32 {
        move |lat, _| match self {
            Ground::Level { amsl_m } => amsl_m as f32,
            Ground::FallsNorth {
                amsl_m,
                from_lat_deg,
                drop_m_per_deg,
            } => (amsl_m - ((lat - from_lat_deg) * drop_m_per_deg).max(0.0)) as f32,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct FixtureBuilding {
    footprint: Vec<PlanPoint>,
    height_m: f64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct Old {
    nadir: OldPass,
    oblique: OldPass,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct OldPass {
    gimbal_pitch_deg: f64,
    altitude_m: f64,
    line_spacing_m: f64,
    trigger_distance_m: f64,
}

fn cases(site: &str) -> Vec<Case> {
    let path = format!(
        "{}/../../parity/fixtures/world_capture/profiles_{site}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let fixture: Fixture = serde_json::from_str(&text).expect("a fixture");
    assert_eq!(fixture.cases.len(), 4, "{path}");
    fixture.cases
}

fn nadir() -> Value {
    json!({ "kind": "nadir", "angle_deg": ANGLE })
}

fn cross() -> Value {
    json!({ "kind": "cross_grid", "angle_deg": ANGLE })
}

fn five_dir(pitch_deg: f64) -> Value {
    json!({
        "kind": "five_dir_oblique", "grid": { "angle_deg": ANGLE }, "pitch_deg": pitch_deg,
        "headings": [0.0, 90.0, 180.0, 270.0],
    })
}

fn orbit(building: &FixtureBuilding) -> Value {
    json!({
        "kind": "building_orbit",
        "building": {
            "footprint": building.footprint,
            "height": { "m": building.height_m, "basis": { "kind": "measured" } },
            "source": { "kind": "manual" },
        },
        "rings": { "standoff_m": 10.0, "vertical_overlap": 0.7, "top_pitch_deg": -45.0 },
        "facades": [],
    })
}

fn terrain_follow() -> Value {
    json!({ "kind": "terrain_follow", "clearance_ratio": 0.2, "max_spacing_m": 30.0 })
}

fn intent(case: &Case, profiles: Vec<Value>, altitude: Value) -> Value {
    let mut intent = json!({
        "site": case.site,
        "camera": case.camera,
        "trigger": { "kind": "distance", "m": 2.0 },
        "exposure": { "shutter_max_s": 0.002, "iso_max": 400 },
        "targets": {
            "gsd_m_per_px": case.targets.gsd_m_per_px,
            "front_overlap": case.targets.front_overlap,
            "side_overlap": case.targets.side_overlap,
            "min_views": 4, "stereo_angle_deg": [5.0, 45.0],
        },
        "ground_checks": [],
    });
    intent["profiles"] = Value::Array(profiles);
    intent["altitude"] = altitude;
    intent
}

/// Plans `intent` over the case's ground with the altitude limit `limit_m` (`None`: unreadable).
async fn plan_with_limit(
    case: &Case,
    intent: Value,
    limit_m: Option<u32>,
) -> Result<PlannedWorldCapture, PlanIssue> {
    let world = ground(case.ground.height());
    let request = WorldCaptureRequest {
        intent: serde_json::from_value(intent).expect("an intent"),
        home: Some(HOME),
    };
    let buildings = FakeBuildings::none_around();
    compose(&buildings.world_limited(&world.terrain, limit_m), request).await
}

async fn plan(case: &Case, intent: Value) -> PlannedWorldCapture {
    plan_with_limit(case, intent, Some(1000))
        .await
        .unwrap_or_else(|issue| panic!("planned: {issue:?}"))
}

fn passes(planned: &PlannedWorldCapture) -> &[CapturePass] {
    &planned.step.path.as_ref().expect("planned").passes
}

fn quality(planned: &PlannedWorldCapture) -> &CaptureQuality {
    &planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .manifest
        .quality
}

fn surface(quality: &CaptureQuality, kind: SurfaceKind) -> &SurfaceStat {
    quality
        .surfaces
        .iter()
        .find(|s| s.kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?} surface: {quality:?}"))
}

fn segment_profiles(planned: &PlannedWorldCapture) -> Vec<(ProfileTag, u32)> {
    planned
        .step
        .path
        .as_ref()
        .expect("planned")
        .segments
        .iter()
        .map(|s| (s.profile, s.passes))
        .collect()
}

fn close(what: &str, got: f64, want: f64) {
    assert!(
        (got - want).abs() <= METRES,
        "{what}: {got} is not the old {want}"
    );
}

/// Degrees clockwise from north of a line, folded to 0..180.
fn line_axis(pass: &CapturePass) -> f64 {
    let line = &pass.lines[0];
    let [a, b] = [line.from, line.to].map(|p| {
        to_utmk(LonLat {
            lon: p.lon_deg,
            lat: p.lat_deg,
        })
    });
    (b.x - a.x).atan2(b.y - a.y).to_degrees().rem_euclid(180.0)
}

fn photo_distance(pass: &CapturePass) -> f64 {
    match pass.photo {
        PhotoTrigger::Distance { m } => m,
        other => panic!("a distance trigger: {other:?}"),
    }
}

/// Nadir, cross grid and the five-direction oblique at the same angle all fly the same nadir
/// grid. It flies once, under the profile that comes first, and its photos count once.
#[tokio::test]
async fn compose_dedups_shared_points() {
    let case = &cases("open")[0];
    let pitch = case.old.oblique.gimbal_pitch_deg;
    let combined = plan(
        case,
        intent(
            case,
            vec![five_dir(pitch), cross(), nadir()],
            json!({ "kind": "fixed" }),
        ),
    )
    .await;

    assert_eq!(
        segment_profiles(&combined),
        [
            (ProfileTag::Nadir, 1),
            (ProfileTag::CrossGrid, 1),
            (ProfileTag::FiveDirOblique, 4),
        ],
        "the shared nadir grid flies once, in flight order nadir, cross, oblique"
    );
    let all = passes(&combined);
    assert_eq!(
        all.iter()
            .filter(|p| p.view == PassView::Nadir && line_axis(p) == line_axis(&all[0]))
            .count(),
        1,
        "one nadir grid at the shared angle"
    );

    let alone = |profile: Value| {
        let case = case.clone();
        async move {
            plan(
                &case,
                intent(&case, vec![profile], json!({ "kind": "fixed" })),
            )
            .await
            .photos
            .len()
        }
    };
    let nadir_photos = alone(nadir()).await;
    let separate = nadir_photos + alone(cross()).await + alone(five_dir(pitch)).await;
    assert_eq!(
        combined.photos.len(),
        separate - 2 * nadir_photos,
        "the cross grid's and the oblique's copies of the nadir grid are merged away"
    );
    assert_eq!(
        quality(&combined).expected_photos as usize,
        combined.photos.len()
    );
    let merged: u32 = combined
        .step
        .path
        .as_ref()
        .expect("planned")
        .segments
        .iter()
        .map(|s| s.merged_photos)
        .sum();
    assert_eq!(merged as usize, 2 * nadir_photos);
}

/// The cross grid flies the nadir grid twice, the second across the first, and each keeps the old
/// GCS's nadir altitude, line spacing and photo distance.
#[tokio::test]
async fn cross_grid_headings_orthogonal() {
    for case in cases("open") {
        let planned = plan(
            &case,
            intent(&case, vec![cross()], json!({ "kind": "fixed" })),
        )
        .await;
        let all = passes(&planned);
        assert_eq!(all.len(), 2, "{:?}", case.camera);
        for pass in all {
            assert_eq!(pass.view, PassView::Nadir);
            assert_eq!(pass.gimbal_pitch_deg, case.old.nadir.gimbal_pitch_deg);
            close("altitude", pass.alt.m, case.old.nadir.altitude_m);
            close(
                "line spacing",
                pass.line_spacing_m,
                case.old.nadir.line_spacing_m,
            );
            close(
                "photo distance",
                photo_distance(pass),
                case.old.nadir.trigger_distance_m,
            );
        }
        let turn = (line_axis(&all[1]) - line_axis(&all[0])).rem_euclid(180.0);
        assert!(
            (turn - 90.0).abs() < 1e-6,
            "the second grid crosses the first: {turn}"
        );
        close("first grid axis", line_axis(&all[0]), ANGLE);
    }
}

/// Combined with building rings, the five-direction profile still flies its nadir grid and four
/// obliques, each at the old GCS's numbers, and the rings follow.
#[tokio::test]
async fn five_dir_has_four_obliques_and_nadir() {
    for case in cases("buildings") {
        let pitch = case.old.oblique.gimbal_pitch_deg;
        let profiles = vec![orbit(&case.buildings[0]), five_dir(pitch)];
        let planned = plan(&case, intent(&case, profiles, json!({ "kind": "fixed" }))).await;
        let segments = segment_profiles(&planned);
        assert_eq!(segments[0], (ProfileTag::FiveDirOblique, 5), "{segments:?}");
        assert_eq!(segments[1].0, ProfileTag::BuildingOrbit, "{segments:?}");
        let all = passes(&planned);
        assert_eq!(all[0].view, PassView::Nadir);
        close("nadir altitude", all[0].alt.m, case.old.nadir.altitude_m);
        let mut headings = Vec::new();
        for pass in &all[1..5] {
            let PassView::Oblique { heading_deg } = pass.view else {
                panic!("an oblique: {:?}", pass.view);
            };
            headings.push(heading_deg);
            assert_eq!(pass.gimbal_pitch_deg, pitch);
            close("oblique altitude", pass.alt.m, case.old.oblique.altitude_m);
            close(
                "oblique line spacing",
                pass.line_spacing_m,
                case.old.oblique.line_spacing_m,
            );
            close(
                "oblique photo distance",
                photo_distance(pass),
                case.old.oblique.trigger_distance_m,
            );
        }
        assert_eq!(headings, [0.0, 90.0, 180.0, 270.0]);
        assert!(
            all[5..]
                .iter()
                .any(|p| matches!(p.view, PassView::Ring { .. })),
            "the rings fly after the grids"
        );
    }
}

/// Following the terrain reaches every profile: each grid pass of every profile flies above the
/// ground under it, the rings above sea level from the ground around the building, and nothing
/// above home.
#[tokio::test]
async fn terrain_follow_applies_to_every_profile() {
    let slope = &cases("slope")[0];
    let pitch = slope.old.oblique.gimbal_pitch_deg;
    let profiles = vec![nadir(), cross(), five_dir(pitch)];
    let followed = plan(slope, intent(slope, profiles.clone(), terrain_follow())).await;
    assert!(followed.home.is_none());
    for pass in passes(&followed) {
        assert_eq!(pass.alt.frame, AltitudeFrame::Terrain, "{:?}", pass.view);
    }
    let ground = surface(quality(&followed), SurfaceKind::Ground);
    assert!(
        quality(&followed).gaps.is_empty(),
        "the low north is seen as well as the high south: {:?}",
        quality(&followed).gaps
    );
    assert!(ground.min_views >= 4, "{ground:?}");

    let fixed = plan(slope, intent(slope, profiles, json!({ "kind": "fixed" }))).await;
    for pass in passes(&fixed) {
        assert_eq!(pass.alt.frame, AltitudeFrame::Relative, "{:?}", pass.view);
    }

    let site = &cases("buildings")[0];
    let profiles = vec![nadir(), five_dir(pitch), orbit(&site.buildings[0])];
    let followed = plan(site, intent(site, profiles, terrain_follow())).await;
    let frames: Vec<(PassView, AltitudeFrame)> = passes(&followed)
        .iter()
        .map(|p| (p.view, p.alt.frame))
        .collect();
    for (view, frame) in &frames {
        let want = match view {
            PassView::Nadir | PassView::Oblique { .. } => AltitudeFrame::Terrain,
            _ => AltitudeFrame::Amsl,
        };
        assert_eq!(*frame, want, "{view:?} in {frames:?}");
    }
}

/// With a battery, the passes are split into sorties that each fit the battery above its reserve
/// and the item limit, in flight order, every line flown once. Each sortie is a step of its own.
#[tokio::test]
async fn sortie_split_respects_battery() {
    let case = &cases("open")[0];
    let pitch = case.old.oblique.gimbal_pitch_deg;
    let base = intent(
        case,
        vec![nadir(), five_dir(pitch)],
        json!({ "kind": "fixed" }),
    );
    let whole = plan(case, base.clone()).await;
    let whole_path = whole.step.path.as_ref().expect("planned");
    assert_eq!(whole_path.sorties.len(), 1, "no battery, one sortie");

    let mut split = base.clone();
    split["battery"] = json!({
        "flight_time_s": 900.0, "cruise_speed_mps": 10.0,
        "reserve": { "min_percent": 30, "action": "rtl" },
    });
    let planned = plan(case, split).await;
    let path = planned.step.path.as_ref().expect("planned");
    assert!(path.sorties.len() > 1, "{:?}", path.sorties);
    let usable = 900.0 * 0.7;
    let mut next = 0;
    for sortie in &path.sorties {
        let estimated = sortie.estimated_s.expect("estimated against the battery");
        assert!(estimated <= usable, "{estimated} s over {usable} s");
        assert!(sortie.items as usize <= validate::MAX_MISSION_ITEMS);
        assert_eq!(sortie.first_pass, next, "sorties follow one another");
        assert!(sortie.passes > 0);
        next += sortie.passes;
    }
    assert_eq!(next as usize, path.passes.len());

    let lines = |passes: &[CapturePass]| -> Vec<(PassView, PlanPoint, PlanPoint)> {
        passes
            .iter()
            .flat_map(|p| p.lines.iter().map(move |l| (p.view, l.from, l.to)))
            .collect()
    };
    assert_eq!(
        lines(&path.passes),
        lines(&whole_path.passes),
        "every line flies once, in the same order"
    );

    let mut flown = Vec::new();
    for k in 0..path.sorties.len() {
        let mut step = planned.step.clone();
        step.sortie = u32::try_from(k).expect("a sortie index");
        flown.extend(lines(step.current_passes().expect("a planned sortie")));
    }
    assert_eq!(
        flown,
        lines(&path.passes),
        "the sortie steps fly the whole capture"
    );

    let mut short = base;
    short["battery"] = json!({
        "flight_time_s": 60.0, "cruise_speed_mps": 10.0,
        "reserve": { "min_percent": 30, "action": "rtl" },
    });
    let refused = plan_with_limit(case, short, Some(1000))
        .await
        .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::SortieOverBattery);
}

/// The report counts the photos of every profile together, and names on each surface which
/// profiles saw it: the rings see the walls and the ground, the obliques the walls too.
#[tokio::test]
async fn quality_counts_union_of_profiles() {
    let case = &cases("buildings")[0];
    let pitch = case.old.oblique.gimbal_pitch_deg;
    let building = orbit(&case.buildings[0]);
    let fixed = || json!({ "kind": "fixed" });
    let combined = plan(
        case,
        intent(
            case,
            vec![nadir(), five_dir(pitch), building.clone()],
            fixed(),
        ),
    )
    .await;
    let grid_alone = plan(case, intent(case, vec![nadir()], fixed())).await;
    let rings_alone = plan(case, intent(case, vec![building], fixed())).await;

    let q = quality(&combined);
    let ground = surface(q, SurfaceKind::Ground);
    let profiles_of = |s: &SurfaceStat| -> Vec<ProfileTag> {
        s.profiles
            .iter()
            .filter(|p| p.views > 0)
            .map(|p| p.profile)
            .collect()
    };
    assert_eq!(
        profiles_of(ground),
        [
            ProfileTag::Nadir,
            ProfileTag::FiveDirOblique,
            ProfileTag::BuildingOrbit
        ],
        "{ground:?}"
    );
    let facade = surface(q, SurfaceKind::Facade);
    assert!(
        profiles_of(facade).contains(&ProfileTag::FiveDirOblique)
            && profiles_of(facade).contains(&ProfileTag::BuildingOrbit),
        "{facade:?}"
    );

    let grid_ground = surface(quality(&grid_alone), SurfaceKind::Ground);
    assert!(
        ground.min_views >= grid_ground.min_views,
        "{ground:?} vs {grid_ground:?}"
    );
    let nadir_views = |s: &SurfaceStat| {
        s.profiles
            .iter()
            .find(|p| p.profile == ProfileTag::Nadir)
            .map(|p| p.views)
    };
    assert_eq!(
        nadir_views(ground),
        nadir_views(grid_ground),
        "the nadir grid's views are the same alone and combined"
    );
    let ring_facade = surface(quality(&rings_alone), SurfaceKind::Facade);
    assert!(
        facade.min_views >= ring_facade.min_views,
        "{facade:?} vs {ring_facade:?}"
    );
    let total = |s: &SurfaceStat| s.profiles.iter().map(|p| p.views).sum::<u64>();
    assert!(
        total(facade) > total(ring_facade),
        "the obliques add wall views"
    );
    assert_eq!(
        q.expected_photos as usize,
        combined.photos.len(),
        "each photo counted once"
    );
    assert_eq!(
        combined
            .step
            .path
            .as_ref()
            .expect("planned")
            .manifest
            .profiles,
        [
            ProfileTag::Nadir,
            ProfileTag::FiveDirOblique,
            ProfileTag::BuildingOrbit
        ],
        "the manifest names the profiles flown"
    );
}

/// The profiles keep the target GSD at whatever altitude it needs. Above the limit the plan
/// names the profile and the height, and raising the limit to 400 m passes a 300 m capture.
#[tokio::test]
async fn no_fixed_altitude_cap_in_profiles() {
    let case = &cases("open")[3];
    assert!(
        (300.0..400.0).contains(&case.old.nadir.altitude_m),
        "the fixture's P1 case flies about 320 m: {}",
        case.old.nadir.altitude_m
    );
    let capture = intent(case, vec![nadir()], json!({ "kind": "fixed" }));

    let raised = plan_with_limit(case, capture.clone(), Some(400))
        .await
        .expect("planned");
    assert!(raised.issues.is_empty(), "{:?}", raised.issues);
    close(
        "altitude",
        passes(&raised)[0].alt.m,
        case.old.nadir.altitude_m,
    );

    let default = plan_with_limit(case, capture.clone(), Some(150))
        .await
        .expect("planned, the upload takes an approval number");
    assert_eq!(default.issues.len(), 1, "{:?}", default.issues);
    let issue = &default.issues[0];
    assert_eq!(issue.code, PlanIssueCode::AboveAltitudeLimit);
    assert_eq!(issue.params["profile"], "nadir");
    assert_eq!(issue.params["limit_m"], 150);
    let agl = issue.params["agl_m"].as_f64().expect("a height");
    assert!(
        (agl - case.old.nadir.altitude_m).abs() < 1.0,
        "level ground at home's height: {agl}"
    );
    close(
        "altitude",
        passes(&default)[0].alt.m,
        case.old.nadir.altitude_m,
    );

    let unknown = plan_with_limit(case, capture, None).await.expect("planned");
    assert_eq!(
        unknown.issues.iter().map(|i| i.code).collect::<Vec<_>>(),
        [PlanIssueCode::AltitudeLimitUnknown],
        "an unread limit is never a pass"
    );
}

/// A quality guided revisit flies only a reshoot G4-34 approved, and nothing is approved yet.
#[tokio::test]
async fn revisit_needs_an_approved_reshoot() {
    let case = &cases("open")[0];
    let revisit = json!({
        "kind": "quality_guided_revisit", "request": "0b6f1c2e-3a4d-4e5f-8a9b-0c1d2e3f4a5b",
    });
    let refused = plan_with_limit(
        case,
        intent(case, vec![nadir(), revisit], json!({ "kind": "fixed" })),
        Some(1000),
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::ReshootNotApproved);
    assert_eq!(
        refused.params["request"],
        "0b6f1c2e-3a4d-4e5f-8a9b-0c1d2e3f4a5b"
    );
}

#[tokio::test]
async fn no_profile_is_refused() {
    let case = &cases("open")[0];
    let refused = plan_with_limit(
        case,
        intent(case, vec![], json!({ "kind": "fixed" })),
        Some(1000),
    )
    .await
    .expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::CaptureProfilesUnsupported);
}

/// A building's rings fly in one sortie that never splits, so its item count decides whether a
/// tall building can be captured at all. The count is the one the vehicle receives: a ring's
/// lines join end to end and keep one gimbal heading, so each adds about one waypoint.
#[tokio::test]
async fn sortie_items_are_the_items_the_sortie_expands_to() {
    let mut case = cases("buildings")[0].clone();
    case.targets.gsd_m_per_px = 0.005;
    let mut building = case.buildings[0].clone();
    building.height_m = 60.0;
    let planned = plan(
        &case,
        intent(&case, vec![orbit(&building)], json!({ "kind": "fixed" })),
    )
    .await;
    let path = planned.step.path.as_ref().expect("planned");
    assert_eq!(path.sorties.len(), 1, "no battery, one sortie");

    let plan: MissionPlan = serde_json::from_value(json!({
        "version": 1, "name": "rings", "fences": [],
        "safety": { "rtl_alt_m": 80.0 },
        "head": [
            takeoff(80.0),
            step("capture", json!({
                "kind": "intent",
                "intent": { "kind": "world_capture", "intent": planned.step.intent, "path": path },
            })),
        ],
        "lanes": [],
        "tail": [step("end", json!({ "kind": "rtl" }))],
    }))
    .expect("a plan");
    let mission = ops_mission::expand(&plan, Firmware::Px4, None, HOME).expect("the rings expand");
    assert_eq!(
        path.sorties[0].items as usize,
        mission.items.len(),
        "takeoff, the rings and the return"
    );
}
