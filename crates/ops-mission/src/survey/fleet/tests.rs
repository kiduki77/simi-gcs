use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::Value;

use super::*;

const FIXTURE: &str = include_str!("../../../../../parity/fixtures/survey/fleet_run.json");

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    request: FleetSurveyRequest,
    terrain: Option<Window>,
    expect: Value,
}

#[derive(Deserialize)]
struct Window {
    west: f64,
    north: f64,
    step_lon: f64,
    step_lat: f64,
    rows: usize,
    cols: usize,
    heights: Vec<f64>,
    source: String,
    surface_kind: String,
    resolution_m: f64,
}

impl Window {
    fn terrain(self) -> SurveyTerrain {
        SurveyTerrain {
            west: self.west,
            north: self.north,
            step_lon: self.step_lon,
            step_lat: self.step_lat,
            rows: self.rows,
            cols: self.cols,
            heights: self.heights,
            source: self.source,
            surface_kind: self.surface_kind,
            resolution_m: self.resolution_m,
        }
    }
}

fn idle() -> Control {
    Control::new(Arc::new(AtomicBool::new(false)), |_, _, _| {})
}

/// What a request comes to, in the fixture's shape: the old route reported a plan without
/// terrain as `terrain: null`.
fn outcome(request: FleetSurveyRequest, terrain: Option<&SurveyTerrain>) -> Value {
    let result = check_input(request).and_then(|checked| {
        let ground = terrain.ok_or(FleetTerrainGap::NoData);
        plan(&checked, ground, &idle()).expect("not cancelled")
    });
    match result {
        Ok(plan) => {
            let mut plan = serde_json::to_value(plan).expect("plans serialize");
            let terrain = plan["terrain"].as_object_mut().expect("terrain");
            if terrain["kind"] == "not_checked" {
                plan["terrain"] = Value::Null;
            } else {
                terrain.remove("kind");
            }
            serde_json::json!({ "status": "done", "plan": plan })
        }
        Err(rejection) => serde_json::json!({
            "status": "rejected",
            "rejection": serde_json::to_value(rejection).expect("rejections serialize"),
        }),
    }
}

fn tolerance(key: &str) -> f64 {
    match key {
        "lat_deg" | "lon_deg" | "clash_lat" | "clash_lon" | "short_lat" | "short_lon" => 1e-8,
        "gsd_m_per_px" => 1e-12,
        // Rounded to whole seconds by the old route.
        "worst_gap_s" | "best_gap_s" => 1.0,
        // One unit of the old rounding to 0.1, where the last digit can round either way.
        _ => 0.1 + 1e-9,
    }
}

fn compare(path: &str, key: &str, expected: &Value, actual: &Value, out: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for (k, ev) in e {
                match a.get(k) {
                    Some(av) => compare(&format!("{path}.{k}"), k, ev, av, out),
                    None => out.push(format!("{path}.{k}: missing")),
                }
            }
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                out.push(format!("{path}: {} items, expected {}", a.len(), e.len()));
                return;
            }
            for (i, (ev, av)) in e.iter().zip(a).enumerate() {
                compare(&format!("{path}[{i}]"), key, ev, av, out);
            }
        }
        (Value::Number(e), Value::Number(a)) => {
            let (ef, af) = (
                e.as_f64().unwrap_or(f64::NAN),
                a.as_f64().unwrap_or(f64::NAN),
            );
            let exact = e.is_u64() && a.is_u64() && tolerance(key) > 0.5 && key != "worst_gap_s";
            let off = (ef - af).abs();
            if (exact && off != 0.0) || off > tolerance(key) {
                out.push(format!("{path}: {af}, expected {ef}"));
            }
        }
        (e, a) if e == a => {}
        (e, a) => out.push(format!("{path}: {a}, expected {e}")),
    }
}

#[test]
fn fleet_run_matches_python() {
    use rayon::prelude::*;
    let fixture: Fixture = serde_json::from_str(FIXTURE).expect("fixture parses");
    // Two cases at a time on a pool of their own: side by side the run takes half as long, and the
    // timing tests running beside it in the same build still get their cores.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .expect("a pool starts");
    let failed: Vec<String> = pool.install(|| {
        fixture
            .cases
            .into_par_iter()
            .filter_map(|case| {
                let terrain = case.terrain.map(Window::terrain);
                let actual = outcome(case.request, terrain.as_ref());
                let mut diffs = Vec::new();
                compare("", "", &case.expect, &actual, &mut diffs);
                diffs.truncate(6);
                (!diffs.is_empty()).then(|| format!("{}:\n  {}", case.name, diffs.join("\n  ")))
            })
            .collect()
    });
    assert!(
        failed.is_empty(),
        "{} cases differ:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
    PlanPoint { lat_deg, lon_deg }
}

/// A square about 300 m a side near Daejeon, one vehicle 60 m south of it.
pub(crate) fn small_request() -> FleetSurveyRequest {
    let (lat, lon) = (36.35, 127.38);
    let (dlat, dlon) = (300.0 / 111_000.0, 300.0 / 89_600.0);
    FleetSurveyRequest {
        area: vec![
            point(lat, lon),
            point(lat, lon + dlon),
            point(lat + dlat, lon + dlon),
            point(lat + dlat, lon),
        ],
        vehicles: vec![FleetVehicle {
            name: "alpha".into(),
            home: point(lat - 60.0 / 111_000.0, lon + dlon / 2.0),
        }],
        camera: SurveyCamera {
            label: "Mavic 3E".into(),
            sensor_width_mm: 17.3,
            sensor_height_mm: 13.0,
            focal_length_mm: 12.29,
            image_width_px: 5280,
            image_height_px: 3956,
        },
        overlap: Overlap {
            front: 0.75,
            side: 0.65,
        },
        target_gsd_m_per_px: 0.02,
        min_alt_m: 20.0,
        max_alt_m: 120.0,
        gimbal_pitch_deg: -90.0,
        cruise_speed_ms: 10.0,
        objective: FleetObjective::Fastest,
        purpose: FleetPurpose::Ortho,
        pattern: FleetPattern::Parallel,
        battery_minutes: None,
        avoid_zones: Vec::new(),
    }
}

#[test]
fn input_refusals_need_no_terrain() {
    let mut far = small_request();
    far.vehicles[0].home = point(36.45, 127.38);
    let refused = check_input(far).err().expect("refused");
    assert_eq!(refused.code, FleetRejectionCode::SurveyHomeTooFar);
    let mut zone = small_request();
    zone.avoid_zones = vec![vec![
        point(36.35, 127.38),
        point(36.351, 127.381),
        point(36.351, 127.38),
        point(36.35, 127.381),
    ]];
    assert_eq!(
        check_input(zone).err().expect("refused").code,
        FleetRejectionCode::SurveyZoneInvalid
    );
    let mut fast = small_request();
    fast.cruise_speed_ms = 20.0;
    let refused = check_input(fast).err().expect("refused");
    assert_eq!(refused.code, FleetRejectionCode::SurveyRequestInvalid);
    assert_eq!(refused.params["field"], "cruise_speed_ms");
}

#[test]
fn unchecked_terrain_is_reported_as_unchecked() {
    let checked = check_input(small_request()).expect("valid");
    let plan = plan(&checked, Err(FleetTerrainGap::NoData), &idle())
        .expect("not cancelled")
        .expect("planned");
    assert_eq!(
        plan.terrain,
        FleetTerrainCheck::NotChecked {
            reason: FleetTerrainGap::NoData
        }
    );
    assert!(plan.checks.coverage.seen_once_pct >= 99.9);
}
