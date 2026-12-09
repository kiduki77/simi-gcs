//! `parity/fixtures/corridor/`: corridor surveys run through the old GCS (`MissionService.plan`
//! with the `corridor_survey` template, `photo_coverage`), compared with
//! `ops_mission::survey::plan_corridor_survey`.

use ops_mission::PlanIssueCode;
use ops_mission::plan::PlanPoint;
use ops_mission::survey::{CorridorSurvey, plan_corridor_survey};
use serde::Deserialize;
use serde_json::Value;

const DEG: f64 = 1e-8;

fn cases() -> Vec<Value> {
    let path = format!(
        "{}/../../parity/fixtures/corridor/corridor.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut file: Value = serde_json::from_str(&text).expect("fixture is JSON");
    assert_eq!(file["tolerance"]["degrees"], DEG);
    serde_json::from_value(file["cases"].take()).expect("cases is a list")
}

fn close(got: PlanPoint, want: &Value) -> bool {
    let want = PlanPoint::deserialize(want).expect("point");
    (got.lat_deg - want.lat_deg).abs() <= DEG && (got.lon_deg - want.lon_deg).abs() <= DEG
}

/// The Simi codes an old error code may become. The old `invalid_input` covered values and the
/// centreline alike.
fn codes_for(old: &str) -> &'static [PlanIssueCode] {
    match old {
        "invalid_input" => &[
            PlanIssueCode::ValueOutOfRange,
            PlanIssueCode::CorridorCenterlineInvalid,
        ],
        "mission_too_large" => &[PlanIssueCode::TooManyItems],
        "corridor_geometry_unsupported" => &[PlanIssueCode::CorridorOffsetCollapsed],
        "profile_altitude_out_of_range" => &[PlanIssueCode::SurveyAltitudeOutOfRange],
        other => panic!("unmapped old code {other}"),
    }
}

/// One case against the old result: `Ok(true)` when both planned and agree, `Ok(false)` when both
/// refused with matching codes.
fn check(case: &Value) -> Result<bool, String> {
    let request: CorridorSurvey =
        serde_json::from_value(case["input"].clone()).expect("a corridor request");
    let old = &case["result"];
    let result = plan_corridor_survey(&request);
    if old["outcome"] == "rejected" {
        let code = old["code"].as_str().expect("code");
        return match result {
            Ok(_) => Err(format!(
                "old refused with {code} ({}), Simi planned",
                old["detail"]
            )),
            Err(issue) if codes_for(code).contains(&issue.code) => Ok(false),
            Err(issue) => Err(format!(
                "old refused with {code} ({}), Simi with {:?} {:?}",
                old["detail"], issue.code, issue.params
            )),
        };
    }
    let got = result.map_err(|issue| {
        format!(
            "old planned, Simi refused with {:?} {:?}",
            issue.code, issue.params
        )
    })?;
    let lines = &got.lines;
    let ensure = |ok: bool, what: String| if ok { Ok(()) } else { Err(what) };
    ensure(
        lines.alt.m == old["alt_m"].as_f64().unwrap(),
        "altitude".into(),
    )?;
    ensure(
        (lines.line_spacing_m - old["line_spacing_m"].as_f64().unwrap()).abs() <= 1e-9,
        "spacing".into(),
    )?;
    ensure(
        lines.photo_distance_m == old["photo_distance_m"].as_f64(),
        "photo distance".into(),
    )?;
    ensure(
        u64::from(lines.line_total) == old["pass_count"].as_u64().unwrap(),
        format!("passes {} vs {}", lines.line_total, old["pass_count"]),
    )?;
    let waypoints = lines.waypoints();
    let want = old["waypoints"].as_array().expect("waypoints");
    ensure(
        waypoints.len() == want.len(),
        format!("waypoint count {} vs {}", waypoints.len(), want.len()),
    )?;
    for (i, (got, want)) in waypoints.iter().zip(want).enumerate() {
        ensure(
            close(*got, want),
            format!("waypoint {i}: got {got:?}, old {want}"),
        )?;
    }
    let items = waypoints.len()
        + if lines.photo_distance_m.is_some() {
            2
        } else {
            0
        };
    ensure(
        items as u64 == old["item_count"].as_u64().unwrap(),
        "items".into(),
    )?;
    ensure(
        lines.photos.len() as u64 == old["photo_count"].as_u64().unwrap(),
        format!(
            "photo count {} vs {}",
            lines.photos.len(),
            old["photo_count"]
        ),
    )?;
    let stride = old["photo_stride"].as_u64().unwrap() as usize;
    let sampled: Vec<PlanPoint> = lines.photos.iter().copied().step_by(stride).collect();
    let want = old["photos"].as_array().expect("photos");
    ensure(sampled.len() == want.len(), "sampled photos".into())?;
    for (i, (got, want)) in sampled.iter().zip(want).enumerate() {
        ensure(
            close(*got, want),
            format!("photo {}: got {got:?}, old {want}", i * stride),
        )?;
    }
    ensure(
        got.intent.current_path().is_some(),
        "path is current".into(),
    )?;
    Ok(true)
}

#[test]
fn corridor_matches_python() {
    let cases = cases();
    assert!(cases.len() >= 300, "{} cases", cases.len());
    let mut planned = 0;
    let mut failures = Vec::new();
    for (n, case) in cases.iter().enumerate() {
        let name = format!("case {n} ({})", case["category"].as_str().unwrap());
        match check(case) {
            Ok(true) => planned += 1,
            Ok(false) => {}
            Err(why) => failures.push(format!("{name}: {why}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} cases differ:
{}",
        failures.len(),
        failures.join(
            "
"
        )
    );
    assert!(planned >= 250, "{planned} planned cases");
}
