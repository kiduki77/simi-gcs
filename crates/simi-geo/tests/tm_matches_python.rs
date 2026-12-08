//! `parity/fixtures/geo/tm_pairs.json`: 2000 points the old GCS projected with pyproj (PROJ
//! `tmerc`), compared within the fixture's tolerance (1 mm, 1e-8 degree).

use serde::Deserialize;
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};

#[derive(Deserialize)]
struct Fixture {
    tolerance: Tolerance,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Tolerance {
    metric_m: f64,
    degree: f64,
}

#[derive(Deserialize)]
struct Case {
    #[serde(rename = "fn")]
    function: String,
    lon: f64,
    lat: f64,
    x: f64,
    y: f64,
}

#[test]
fn tm_matches_python() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/geo/tm_pairs.json"
    );
    let fixture: Fixture = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(fixture.tolerance.metric_m, 0.001);
    assert_eq!(fixture.cases.len(), 2000);
    let (mut forward, mut inverse) = (0, 0);
    let (mut worst_m, mut worst_deg) = (0.0f64, 0.0f64);
    for case in &fixture.cases {
        match case.function.as_str() {
            "to_metric" => {
                forward += 1;
                let got = to_utmk(LonLat {
                    lon: case.lon,
                    lat: case.lat,
                });
                let off = (got.x - case.x).hypot(got.y - case.y);
                worst_m = worst_m.max(off);
                assert!(
                    off <= fixture.tolerance.metric_m,
                    "to_metric({}, {}) off by {off} m",
                    case.lon,
                    case.lat
                );
            }
            "from_metric" => {
                inverse += 1;
                let got = from_utmk(Utmk {
                    x: case.x,
                    y: case.y,
                });
                let off = (got.lon - case.lon).abs().max((got.lat - case.lat).abs());
                worst_deg = worst_deg.max(off);
                assert!(
                    off <= fixture.tolerance.degree,
                    "from_metric({}, {}) off by {off} deg",
                    case.x,
                    case.y
                );
            }
            other => panic!("unknown fn {other}"),
        }
    }
    assert_eq!((forward, inverse), (1000, 1000));
    println!("worst {worst_m:e} m, {worst_deg:e} deg");
}
