//! The sortie review computations against the old Python backend's own outputs (spec REC-09,
//! REC-10). The fixtures come from `parity/fixtures/dump/sortie_review.py`.

use ops_records::clearance::{self, BoxMargin, Fix, ProfileFailure};
use ops_records::inefficiency::{
    self, PlanRoute, PlanStep, RouteCheck, SegmentKind, StepKind, TrackPoint,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../parity/fixtures/records/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn opt(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn close(case: &str, what: &str, actual: f64, expected: f64, tolerance: f64) {
    let scale = expected.abs().max(1.0);
    assert!(
        (actual - expected).abs() <= tolerance * scale,
        "{case} {what}: {actual} is not {expected}"
    );
}

fn close_opt(case: &str, what: &str, actual: Option<f64>, expected: Option<f64>, tolerance: f64) {
    match (actual, expected) {
        (Some(a), Some(e)) => close(case, what, a, e, tolerance),
        (None, None) => {}
        _ => panic!("{case} {what}: {actual:?} is not {expected:?}"),
    }
}

#[test]
fn terrain_clearance_matches_python() {
    let fixture = fixture("terrain_clearance.json");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 100);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let fixes: Vec<Fix> = case["fixes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fix| Fix {
                at_ms: fix["at_ms"].as_i64().unwrap(),
                lat: opt(&fix["lat"]),
                lon: opt(&fix["lon"]),
                alt_rel_m: opt(&fix["alt_rel_m"]),
            })
            .collect();
        let ground: Vec<Option<f64>> = case["fixes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fix| opt(&fix["ground_m"]))
            .collect();
        let arm = fixes
            .iter()
            .zip(&ground)
            .find(|(fix, _)| fix.lat.is_some() && fix.lon.is_some())
            .and_then(|(_, ground)| *ground);
        let resolution = case["resolution_m"].as_f64();
        let expected = &case["expected"];

        let profile = clearance::profile(&fixes, &ground, arm, resolution);
        match (&profile, expected["profile"]["error"].as_str()) {
            (Err(ProfileFailure::TrackNoPosition), Some("track_no_position")) => {}
            (Err(ProfileFailure::ArmElevationUnknown), Some("terrain_arm_elevation_unknown")) => {}
            (Ok(profile), None) => {
                let want = &expected["profile"];
                close(
                    name,
                    "arm",
                    profile.arm_elevation_m,
                    want["arm_elevation_m"].as_f64().unwrap(),
                    1e-9,
                );
                let samples = want["samples"].as_array().unwrap();
                assert_eq!(profile.samples.len(), samples.len(), "{name}");
                for (i, (got, want)) in profile.samples.iter().zip(samples).enumerate() {
                    assert_eq!(
                        got.at_ms as f64,
                        want["at_ms"].as_f64().unwrap(),
                        "{name} sample {i}"
                    );
                    close_opt(name, "ground", got.ground_m, opt(&want["ground_m"]), 1e-9);
                    close_opt(
                        name,
                        "clearance",
                        got.clearance_m,
                        opt(&want["clearance_m"]),
                        1e-9,
                    );
                    assert_eq!(
                        got.airborne,
                        want["airborne"].as_bool().unwrap(),
                        "{name} sample {i}"
                    );
                }
                close(
                    name,
                    "covered_ratio",
                    profile.covered_ratio,
                    want["covered_ratio"].as_f64().unwrap(),
                    1e-12,
                );
                let spans = want["uncovered_spans"].as_array().unwrap();
                assert_eq!(profile.uncovered_spans.len(), spans.len(), "{name}");
                for (got, want) in profile.uncovered_spans.iter().zip(spans) {
                    assert_eq!(
                        got.from_ms as f64,
                        want["from_ms"].as_f64().unwrap(),
                        "{name}"
                    );
                    assert_eq!(got.to_ms as f64, want["to_ms"].as_f64().unwrap(), "{name}");
                    close(
                        name,
                        "span seconds",
                        got.seconds,
                        want["seconds"].as_f64().unwrap(),
                        1e-12,
                    );
                }
                close_opt(
                    name,
                    "min_clearance",
                    profile.min_clearance_m,
                    opt(&want["min_clearance_m"]),
                    1e-9,
                );
                close(
                    name,
                    "uncertainty",
                    profile.clearance_uncertainty_m,
                    want["clearance_uncertainty_m"].as_f64().unwrap(),
                    1e-12,
                );
            }
            (got, want) => panic!("{name}: {got:?} where Python said {want:?}"),
        }

        for (field, margin) in [
            ("profile_bbox", BoxMargin::None),
            ("grid_bbox", BoxMargin::Grid),
        ] {
            let want = &expected[field];
            match (clearance::track_box(&fixes, margin), want["error"].as_str()) {
                (None, Some("track_no_position")) => {}
                (Some(got), None) => {
                    close(
                        name,
                        "west",
                        got.west,
                        want["west"].as_f64().unwrap(),
                        1e-12,
                    );
                    close(
                        name,
                        "south",
                        got.south,
                        want["south"].as_f64().unwrap(),
                        1e-12,
                    );
                    close(
                        name,
                        "east",
                        got.east,
                        want["east"].as_f64().unwrap(),
                        1e-12,
                    );
                    close(
                        name,
                        "north",
                        got.north,
                        want["north"].as_f64().unwrap(),
                        1e-12,
                    );
                }
                (got, want) => panic!("{name} {field}: {got:?} where Python said {want:?}"),
            }
        }
    }
}

fn step(value: &Value) -> PlanStep {
    let kind = value["kind"].as_str().unwrap_or("");
    PlanStep {
        kind: if kind == "do_jump" {
            StepKind::DoJump
        } else if kind.starts_with("loiter") {
            StepKind::Loiter
        } else if kind == "rtl" {
            StepKind::Rtl
        } else {
            StepKind::Other
        },
        position: value["position"]["lat"]
            .as_f64()
            .zip(value["position"]["lon"].as_f64()),
        hold_s: value["hold_s"].as_f64(),
    }
}

#[test]
fn inefficiency_matches_python() {
    let fixture = fixture("inefficiency.json");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 100);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let points: Vec<TrackPoint> = case["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| TrackPoint {
                at_ms: p["at_ms"].as_i64().unwrap(),
                lat: opt(&p["lat"]),
                lon: opt(&p["lon"]),
                alt_rel_m: opt(&p["alt_rel_m"]),
                ground_speed_m_s: opt(&p["ground_speed_m_s"]),
                armed: p["armed"].as_bool(),
                mode: p["mode"].as_str().map(str::to_owned),
            })
            .collect();
        let steps: Option<Vec<PlanStep>> = match &case["plan"] {
            Value::Null => None,
            plan => Some(
                plan["payload"]["steps"]
                    .as_array()
                    .map(|steps| steps.iter().map(step).collect())
                    .unwrap_or_default(),
            ),
        };
        let route = match &steps {
            None => PlanRoute::NoPlan,
            Some(steps) => PlanRoute::Steps(steps),
        };
        let got = inefficiency::analyze(&points, route);
        let want = &case["expected"];

        let check = match got.route_check {
            RouteCheck::Checked => "checked",
            RouteCheck::NoPlan => "no_plan",
            RouteCheck::PlanUnusable => "plan_unusable",
            RouteCheck::PlanUnavailable => "plan_unavailable",
        };
        assert_eq!(check, want["route_check"], "{name}");
        assert_eq!(
            got.sample_count as u64,
            want["sample_count"].as_u64().unwrap(),
            "{name}"
        );
        close(
            name,
            "airborne_s",
            got.airborne_s,
            want["airborne_s"].as_f64().unwrap(),
            1e-9,
        );
        close(
            name,
            "flown",
            got.flown_distance_m,
            want["flown_distance_m"].as_f64().unwrap(),
            1e-6,
        );
        close_opt(
            name,
            "planned",
            got.planned_distance_m,
            opt(&want["planned_distance_m"]),
            1e-6,
        );

        let segments = want["segments"].as_array().unwrap();
        assert_eq!(
            got.segments.len(),
            segments.len(),
            "{name}: {:?}",
            got.segments
        );
        for (i, (got, want)) in got.segments.iter().zip(segments).enumerate() {
            let kind = match got.kind {
                SegmentKind::Hover => "hover",
                SegmentKind::Backtrack => "backtrack",
                SegmentKind::OffRoute => "off_route",
                SegmentKind::AltitudeChurn => "altitude_churn",
            };
            assert_eq!(kind, want["kind"], "{name} segment {i}");
            close(
                name,
                "started",
                got.started_at_ms,
                want["started_at_ms"].as_f64().unwrap(),
                1e-12,
            );
            close(
                name,
                "ended",
                got.ended_at_ms,
                want["ended_at_ms"].as_f64().unwrap(),
                1e-12,
            );
            close(
                name,
                "duration",
                got.duration_s,
                want["duration_s"].as_f64().unwrap(),
                1e-9,
            );
            close(
                name,
                "distance",
                got.distance_m,
                want["distance_m"].as_f64().unwrap(),
                1e-6,
            );
            close_opt(
                name,
                "measure",
                got.measure_m,
                opt(&want["measure_m"]),
                1e-6,
            );
            assert_eq!(
                got.planned_hold,
                want["planned_hold"].as_bool(),
                "{name} segment {i}"
            );
        }
    }
}
