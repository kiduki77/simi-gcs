//! `parity/fixtures/survey/oblique_footprint.json`: the old GCS `altitude_for_gsd` and
//! `oblique_footprint`, compared with the ones world capture plans its oblique passes with.

use ops_mission::plan::SurveyCamera;
use ops_mission::survey::world_capture::{altitude_for_gsd, oblique_footprint};
use serde_json::Value;

const METRES: f64 = 1e-3;

fn num(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("not a number: {value}"))
}

#[test]
fn oblique_footprint_matches_old_gcs() {
    let path = format!(
        "{}/../../parity/fixtures/survey/oblique_footprint.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let file: Value = serde_json::from_str(&text).expect("fixture is JSON");
    assert_eq!(file["tolerance"]["metres"], METRES);
    let cases = file["cases"].as_array().expect("cases is a list");
    assert_eq!(cases.len(), 300);
    for (n, case) in cases.iter().enumerate() {
        let camera: SurveyCamera =
            serde_json::from_value(case["camera"].clone()).expect("a camera");
        let nadir = altitude_for_gsd(&camera, num(&case["gsd_m_per_px"]));
        let want_nadir = num(&case["nadir_altitude_m"]);
        assert!(
            (nadir - want_nadir).abs() <= METRES,
            "case {n}: nadir {nadir} vs {want_nadir}"
        );
        let got = oblique_footprint(&camera, want_nadir, num(&case["gimbal_pitch_deg"]));
        for (what, got, want) in [
            ("altitude_m", got.altitude_m, &case["altitude_m"]),
            ("across_m", got.across_m, &case["across_m"]),
            ("along_m", got.along_m, &case["along_m"]),
            ("ahead_m", got.ahead_m, &case["ahead_m"]),
        ] {
            let want = num(want);
            assert!(
                (got - want).abs() <= METRES,
                "case {n} {what}: {got} vs old {want}"
            );
        }
    }
}
