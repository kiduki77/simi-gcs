//! `parity/fixtures/survey/`: area surveys, split surveys and leg separation run through the old
//! GCS (`MissionService.plan`, `plan_shares`, `photo_coverage`, `leg_separation` and the old
//! screen's `buildLegPaths`), compared with `ops_mission::survey` and `ops_mission::separation`.

use ops_mission::plan::{MissionPlan, PlanPoint};
use ops_mission::separation::{SeparationMinimum, separation};
use ops_mission::survey::{
    AreaSurvey, PlannedSurvey, SplitShape, SurveyLines, plan_area_survey, split_survey,
};
use ops_mission::{PlanIssue, PlanIssueCode};
use serde::Deserialize;
use serde_json::Value;

const DEG: f64 = 1e-8;
const METRES: f64 = 1e-3;

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../../parity/fixtures/survey/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut file: Value = serde_json::from_str(&text).expect("fixture is JSON");
    assert_eq!(file["tolerance"]["degrees"], DEG);
    serde_json::from_value(file["cases"].take()).expect("cases is a list")
}

fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("not a number: {value}"))
}

fn point_of(value: &Value) -> PlanPoint {
    PlanPoint::deserialize(value).expect("point")
}

fn assert_point(case: &str, what: &str, got: PlanPoint, want: &Value) {
    let want = point_of(want);
    assert!(
        (got.lat_deg - want.lat_deg).abs() <= DEG && (got.lon_deg - want.lon_deg).abs() <= DEG,
        "{case} {what}: got {got:?}, old {want:?}"
    );
}

/// The Simi codes an old error code may become. The old `invalid_input` covered values, the area
/// and a grid count alike.
fn codes_for(old: &str) -> &'static [PlanIssueCode] {
    match old {
        "invalid_input" => &[
            PlanIssueCode::ValueOutOfRange,
            PlanIssueCode::SurveyAreaInvalid,
            PlanIssueCode::ShareGridInvalid,
        ],
        "mission_too_large" => &[PlanIssueCode::SurveyTooLarge],
        "zero_coverage" => &[PlanIssueCode::SurveyZeroCoverage],
        "profile_altitude_out_of_range" => &[PlanIssueCode::SurveyAltitudeOutOfRange],
        "share_too_thin" => &[PlanIssueCode::ShareTooThin],
        "share_disjoint" => &[PlanIssueCode::ShareDisjoint],
        other => panic!("unmapped old code {other}"),
    }
}

fn assert_rejected(case: &str, got: &PlanIssue, old: &Value) {
    let code = old["code"].as_str().expect("code");
    assert!(
        codes_for(code).contains(&got.code),
        "{case}: old refused with {code} ({}), Simi with {:?} {:?}",
        old["detail"],
        got.code,
        got.params
    );
}

/// The planned lines against one old planned result (an area case or one split share).
fn assert_lines(case: &str, lines: &SurveyLines, old: &Value) {
    assert_eq!(lines.alt.m, num(&old["alt_m"]), "{case} altitude");
    assert!(
        (lines.line_spacing_m - num(&old["line_spacing_m"])).abs() <= 1e-9,
        "{case} spacing"
    );
    assert_eq!(
        lines.photo_distance_m,
        old["photo_distance_m"].as_f64(),
        "{case} photo distance"
    );
    let waypoints = lines.waypoints();
    let want = old["waypoints"].as_array().expect("waypoints");
    assert_eq!(waypoints.len(), want.len(), "{case} waypoint count");
    for (i, (got, want)) in waypoints.iter().zip(want).enumerate() {
        assert_point(case, &format!("waypoint {i}"), *got, want);
    }
    let items = waypoints.len()
        + if lines.photo_distance_m.is_some() {
            2
        } else {
            0
        };
    assert_eq!(
        items as u64,
        old["item_count"].as_u64().unwrap(),
        "{case} items"
    );
    assert_eq!(
        lines.photos.len() as u64,
        old["photo_count"].as_u64().unwrap(),
        "{case} photo count"
    );
    let stride = old["photo_stride"].as_u64().unwrap() as usize;
    let sampled: Vec<PlanPoint> = lines.photos.iter().copied().step_by(stride).collect();
    let want = old["photos"].as_array().expect("photos");
    assert_eq!(sampled.len(), want.len(), "{case} sampled photos");
    for (i, (got, want)) in sampled.iter().zip(want).enumerate() {
        assert_point(case, &format!("photo {}", i * stride), *got, want);
    }
}

fn assert_basis(case: &str, planned: &PlannedSurvey, old: &Value) {
    let got = planned.intent.basis.as_ref();
    if old.is_null() {
        assert!(got.is_none(), "{case}: old planned no basis");
        return;
    }
    let got = serde_json::to_value(got.expect("basis")).unwrap();
    for key in [
        "survey_id",
        "line_first",
        "line_last",
        "line_total",
        "georeferencing",
        "camera",
    ] {
        assert_eq!(got[key], old[key], "{case} basis {key}");
    }
    for key in [
        "target_gsd_m_per_px",
        "front_overlap",
        "side_overlap",
        "gimbal_pitch_deg",
        "trigger_distance_m",
    ] {
        assert!(
            (num(&got[key]) - num(&old[key])).abs() <= 1e-9,
            "{case} basis {key}"
        );
    }
}

#[test]
fn area_survey_matches_python() {
    let cases = fixture("area.json");
    assert_eq!(cases.len(), 400);
    let mut planned_cases = 0;
    for (n, case) in cases.iter().enumerate() {
        let name = format!("area case {n} ({})", case["category"]);
        let request = AreaSurvey::deserialize(&case["input"]).expect("the input parses");
        let old = &case["result"];
        match (plan_area_survey(&request), old["outcome"].as_str()) {
            (Ok(planned), Some("planned")) => {
                planned_cases += 1;
                assert_lines(&name, &planned.lines, old);
                assert_basis(&name, &planned, &old["basis"]);
                assert_eq!(
                    planned.intent.path.as_ref().map(|p| p.waypoints.clone()),
                    Some(planned.lines.waypoints()),
                    "{name}: the intent flies the lines"
                );
                assert!(
                    planned.intent.current_path().is_some(),
                    "{name}: the path is current"
                );
            }
            (Err(issue), Some("rejected")) => assert_rejected(&name, &issue, old),
            (got, _) => panic!("{name}: Simi {got:?}, old {old}"),
        }
    }
    assert!(planned_cases > 300, "{planned_cases} planned cases");
}

/// A ring's vertices, collinear ones dropped, counterclockwise from the lowest vertex. GEOS and
/// Simi may start the ring elsewhere or keep a point on a straight edge.
fn canonical(ring: &[PlanPoint]) -> Vec<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = ring.iter().map(|p| (p.lon_deg, p.lat_deg)).collect();
    let cross = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };
    loop {
        let n = pts.len();
        let drop = (0..n).find(|&i| {
            let (a, b, c) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let len = ((c.0 - a.0).powi(2) + (c.1 - a.1).powi(2)).sqrt();
            cross(a, b, c).abs() <= DEG * len
        });
        match drop {
            Some(i) if n > 3 => {
                pts.remove(i);
            }
            _ => break,
        }
    }
    let signed: f64 = (0..pts.len())
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum();
    if signed < 0.0 {
        pts.reverse();
    }
    let start = (0..pts.len())
        .min_by(|&i, &j| {
            (pts[i].1, pts[i].0)
                .partial_cmp(&(pts[j].1, pts[j].0))
                .unwrap()
        })
        .unwrap();
    pts.rotate_left(start);
    pts
}

#[test]
fn split_survey_matches_python() {
    let cases = fixture("split.json");
    assert_eq!(cases.len(), 100);
    for (n, case) in cases.iter().enumerate() {
        let name = format!("split case {n} ({})", case["category"]);
        let mut input = case["input"].clone();
        let split = input.as_object_mut().unwrap().remove("split").unwrap();
        let request = AreaSurvey::deserialize(&input).expect("the input parses");
        let shape = SplitShape::deserialize(&split["shape"]).unwrap();
        let count = split["count"].as_u64().unwrap() as u32;
        let old = &case["result"];
        match (
            split_survey(&request, count, shape),
            old["outcome"].as_str(),
        ) {
            (Ok(shares), Some("planned")) => {
                let want = old["shares"].as_array().unwrap();
                assert_eq!(shares.len(), want.len(), "{name} share count");
                for (share, want) in shares.iter().zip(want) {
                    let name = format!("{name} share {}", share.index);
                    assert_eq!(share.index as u64, want["index"].as_u64().unwrap());
                    let area = num(&want["area_m2"]);
                    assert!(
                        (share.area_m2 - area).abs() <= 1e-6 * area.max(1.0),
                        "{name} area {} old {area}",
                        share.area_m2
                    );
                    let old_ring: Vec<PlanPoint> = want["polygon"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(point_of)
                        .collect();
                    let (got, old_ring) = (canonical(&share.area), canonical(&old_ring));
                    assert_eq!(
                        got.len(),
                        old_ring.len(),
                        "{name} ring {got:?} old {old_ring:?}"
                    );
                    for (g, w) in got.iter().zip(&old_ring) {
                        assert!(
                            (g.0 - w.0).abs() <= DEG && (g.1 - w.1).abs() <= DEG,
                            "{name} ring vertex {g:?} old {w:?}"
                        );
                    }
                    assert_lines(&name, &share.lines, want);
                    assert!(share.intent.basis.is_none(), "{name}: a piece has no basis");
                }
            }
            (Err(issue), Some("rejected")) => assert_rejected(&name, &issue, old),
            (got, _) => panic!("{name}: Simi {got:?}, old {old}"),
        }
    }
}

#[test]
fn separation_matches_python() {
    let cases = fixture("separation.json");
    assert_eq!(cases.len(), 120);
    let mut conflicts = 0;
    for (n, case) in cases.iter().enumerate() {
        let name = format!("separation case {n} ({})", case["category"]);
        let plan = MissionPlan::deserialize(&case["plan"]).expect("the plan parses");
        let minimum = SeparationMinimum {
            horizontal_m: num(&case["horizontal_minimum_m"]),
            vertical_m: num(&case["vertical_minimum_m"]),
        };
        let report = separation(std::slice::from_ref(&plan), minimum)
            .unwrap_or_else(|issues| panic!("{name}: {issues:?}"));
        let want = case["approaches"].as_array().unwrap();
        assert_eq!(report.approaches.len(), want.len(), "{name} pairs");
        for (got, want) in report.approaches.iter().zip(want) {
            for (leg, old) in [(&got.a, &want["a"]), (&got.b, &want["b"])] {
                assert_eq!(leg.plan, 0);
                assert_eq!(leg.lane.as_deref(), old["id"].as_str(), "{name} leg id");
                assert_eq!(leg.name, old["name"].as_str().unwrap(), "{name} leg name");
            }
            assert!(
                (got.horizontal_m - num(&want["horizontal_m"])).abs() <= METRES,
                "{name} horizontal {} old {}",
                got.horizontal_m,
                want["horizontal_m"]
            );
            assert!(
                (got.vertical_m - num(&want["vertical_m"])).abs() <= METRES,
                "{name} vertical"
            );
            assert_eq!(
                got.conflict,
                want["conflict"].as_bool().unwrap(),
                "{name} conflict"
            );
            assert_point(&name, "closest point", got.at, &want["at"]);
            conflicts += usize::from(got.conflict);
        }
    }
    assert!(conflicts > 20, "{conflicts} conflicts");
}
