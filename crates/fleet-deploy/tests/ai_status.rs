//! The vehicle AI status rules against the old GCS (`parity/fixtures/fleet/ai_status.json`): each
//! vehicle's status, group and detail, the fleet counts per group, and the 10-minute drop rate.

use fleet_deploy::ai_status::{
    RuntimeHistory, StatusInputs, Thresholds, derive, drop_pct_10m, summarize,
};
use serde::Deserialize;
use serde_json::Value;
use simi_wire::ai::WorkloadRuntime;

const FIXTURE: &str = include_str!("../../../parity/fixtures/fleet/ai_status.json");

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Verdict {
        label: String,
        now: i64,
        thresholds: Thresholds,
        inputs: Box<StatusInputs>,
        status: Value,
        group: Value,
        detail: Value,
    },
    Summary {
        label: String,
        now: i64,
        thresholds: Thresholds,
        vehicles: Vec<StatusInputs>,
        fleet: Value,
    },
    Drop {
        label: String,
        now: i64,
        points: Vec<Point>,
        runtime: Option<Box<WorkloadRuntime>>,
        drop_pct_10m: Option<f64>,
    },
}

#[derive(Deserialize)]
struct Point {
    at: i64,
    runtime: WorkloadRuntime,
}

fn cases() -> Vec<Case> {
    #[derive(Deserialize)]
    struct Fixture {
        cases: Vec<Case>,
    }
    serde_json::from_str::<Fixture>(FIXTURE)
        .expect("the fixture reads")
        .cases
}

/// JSON equality where numbers compare by value, so Python's `640` equals `640.0`.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

#[test]
fn fleet_ai_summary_matches_python() {
    let mut checked = 0;
    for case in cases() {
        let Case::Summary {
            label,
            now,
            thresholds,
            vehicles,
            fleet,
        } = case
        else {
            continue;
        };
        let counts = summarize(
            vehicles
                .iter()
                .map(|inputs| derive(inputs, &thresholds, now).status),
        );
        let counts = serde_json::to_value(counts).unwrap();
        assert!(same(&counts, &fleet), "{label}: {counts} != {fleet}");
        checked += 1;
    }
    assert_eq!(checked, 30);
}

#[test]
fn vehicle_ai_status_matches_python() {
    let mut checked = 0;
    for case in cases() {
        let Case::Verdict {
            label,
            now,
            thresholds,
            inputs,
            status,
            group,
            detail,
        } = case
        else {
            continue;
        };
        let verdict = derive(&inputs, &thresholds, now);
        assert_eq!(
            serde_json::to_value(verdict.status).unwrap(),
            status,
            "{label}"
        );
        assert_eq!(
            serde_json::to_value(verdict.status.group()).unwrap(),
            group,
            "{label}"
        );
        let ours = serde_json::to_value(&verdict.detail).unwrap();
        assert!(same(&ours, &detail), "{label}: {ours} != {detail}");
        checked += 1;
    }
    assert_eq!(checked, 373);
}

#[test]
fn drop_rate_matches_python() {
    let mut checked = 0;
    for case in cases() {
        let Case::Drop {
            label,
            now,
            points,
            runtime,
            drop_pct_10m: expected,
        } = case
        else {
            continue;
        };
        let mut history = RuntimeHistory::default();
        for point in &points {
            history.add(point.at, Some(&point.runtime));
        }
        let ours = drop_pct_10m(runtime.as_deref(), &history, now);
        match (ours, expected) {
            (Some(ours), Some(expected)) => {
                assert!(
                    (ours - expected).abs() <= 1e-9,
                    "{label}: {ours} != {expected}"
                );
            }
            _ => assert_eq!(ours, expected, "{label}"),
        }
        checked += 1;
    }
    assert_eq!(checked, 120);
}
