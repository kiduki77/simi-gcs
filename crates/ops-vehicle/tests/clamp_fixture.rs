//! `parity/fixtures/geo/fence_clamp.json`: 300 goto clamp cases run through the old GCS
//! (`GeofenceMonitor.clamp_destination`), compared with `ops_vehicle::fence::clamp`.
//!
//! Cases where the 2026-12-08 A-6 decisions replace the old behaviour are listed in [`EXCLUDED`]
//! with the decision's outcome; every other case must match the old outcome, fence and point.

use std::collections::{BTreeMap, BTreeSet};

use ops_api::FenceBlock::{self, PathCrosses, TowardBreach};
use ops_api::{FenceKind, FenceName, Position, Sysid};
use ops_vehicle::FenceCheck;
use ops_vehicle::fence::{AppliesTo, ClampResult, Fence, FenceSet, Fences, Margin, clamp};
use serde::Deserialize;
use simi_geo::{LonLat, Utmk, ValidPolygon, to_utmk};

#[derive(Deserialize)]
struct Fixture {
    tolerance: Tolerance,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Tolerance {
    point_degree: f64,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    vehicle_id: u8,
    fences_loaded: bool,
    fences: Vec<FixtureFence>,
    from: Option<LatLon>,
    to: LatLon,
    result: Outcome,
}

#[derive(Deserialize)]
struct FixtureFence {
    name: String,
    kind: String,
    vertices: Vec<LatLon>,
    vehicle_ids: Option<Vec<u8>>,
}

#[derive(Deserialize, Clone, Copy)]
struct LatLon {
    lat: f64,
    lon: f64,
}

#[derive(Deserialize)]
struct Outcome {
    outcome: String,
    point: Option<LatLon>,
    fence: Option<String>,
}

/// Why a case leaves the comparison, and what the A-6 decision answers instead.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Exclusion {
    /// Decision 2. The vehicle starts in the fence's 5 m band or beyond it; the old code skipped
    /// the fence and sent the target unchanged. Now the move must lead away from that boundary.
    SkippedFence,
    /// Decision 2. The straight path enters a fence's band and leaves it again; the old code
    /// pulled the target back to the entry and sent it. Now the path is refused as crossing.
    CrossingCut,
}

use Exclusion::{CrossingCut, SkippedFence};

/// Every excluded case, with the reason and why the decision now refuses the move.
const EXCLUDED: &[(&str, Exclusion, FenceBlock)] = &[
    ("outside-029", CrossingCut, PathCrosses),
    ("outside-034", CrossingCut, PathCrosses),
    ("outside-038", CrossingCut, PathCrosses),
    ("outside-045", CrossingCut, PathCrosses),
    ("outside-047", CrossingCut, PathCrosses),
    ("already_outside-002", SkippedFence, TowardBreach),
    ("already_outside-003", SkippedFence, TowardBreach),
    ("already_outside-005", SkippedFence, TowardBreach),
    ("already_outside-008", SkippedFence, TowardBreach),
    ("already_outside-010", SkippedFence, TowardBreach),
    ("already_outside-011", SkippedFence, TowardBreach),
    ("already_outside-012", SkippedFence, TowardBreach),
    ("already_outside-013", SkippedFence, TowardBreach),
    ("already_outside-014", SkippedFence, TowardBreach),
    ("already_outside-016", SkippedFence, TowardBreach),
    ("already_outside-017", SkippedFence, TowardBreach),
    ("already_outside-018", SkippedFence, TowardBreach),
    ("already_outside-019", SkippedFence, TowardBreach),
    ("already_outside-020", SkippedFence, TowardBreach),
    ("already_outside-021", SkippedFence, TowardBreach),
    ("already_outside-023", SkippedFence, TowardBreach),
    ("already_outside-024", SkippedFence, TowardBreach),
    ("already_outside-025", SkippedFence, TowardBreach),
    ("already_outside-026", SkippedFence, TowardBreach),
    ("already_outside-027", SkippedFence, TowardBreach),
    ("already_outside-028", SkippedFence, TowardBreach),
    ("already_outside-030", SkippedFence, TowardBreach),
    ("already_outside-031", SkippedFence, TowardBreach),
    ("already_outside-032", SkippedFence, TowardBreach),
    ("already_outside-034", SkippedFence, TowardBreach),
    ("already_outside-035", SkippedFence, TowardBreach),
    ("already_outside-036", SkippedFence, TowardBreach),
    ("already_outside-037", SkippedFence, TowardBreach),
    ("already_outside-038", SkippedFence, TowardBreach),
    ("multi_shape-005", CrossingCut, PathCrosses),
    ("multi_shape-007", CrossingCut, PathCrosses),
    ("multi_shape-008", CrossingCut, PathCrosses),
    ("multi_shape-010", CrossingCut, PathCrosses),
];

fn polygon(vertices: &[LatLon]) -> ValidPolygon {
    ValidPolygon::from_ring(
        vertices
            .iter()
            .map(|p| LonLat {
                lon: p.lon,
                lat: p.lat,
            })
            .collect(),
    )
    .expect("the old GCS accepted every fixture fence")
}

fn fence_set(case: &Case) -> FenceSet {
    FenceSet::new(case.fences.iter().map(|f| {
        let kind = match f.kind.as_str() {
            "keep_in" => FenceKind::KeepIn,
            "keep_out" => FenceKind::KeepOut,
            other => panic!("kind {other}"),
        };
        let applies_to = match &f.vehicle_ids {
            None => AppliesTo::All,
            // The old GCS took sysids up to 255; 251 to 255 are ground stations here and never
            // a vehicle, so they drop out of the list (vehicle_filter-013 lists 251).
            Some(ids) => AppliesTo::only(
                ids.iter()
                    .filter_map(|&id| Sysid::new(id))
                    .collect::<BTreeSet<_>>(),
            )
            .expect("non-empty"),
        };
        Fence::new(
            FenceName::new(&f.name).unwrap(),
            kind,
            polygon(&f.vertices),
            applies_to,
            1,
            "fixture".to_owned(),
            0,
        )
    }))
}

fn plane(p: LatLon) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon,
        lat: p.lat,
    })
}

fn position(p: LatLon) -> Position {
    Position {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

/// The new answer in the fixture's words.
fn run(case: &Case) -> (String, Option<Position>, Option<String>, Option<FenceBlock>) {
    if !case.fences_loaded {
        assert!(Fences::NotLoaded.moves().is_none());
        return ("geofence_unknown".to_owned(), None, None, None);
    }
    let set = fence_set(case);
    let sysid = Sysid::new(case.vehicle_id).unwrap();
    let to = position(case.to);
    match clamp(sysid, case.from.map(position), to, &set) {
        ClampResult::Unchanged => ("unchanged".to_owned(), Some(to), None, None),
        ClampResult::Clamped { applied, fence } => (
            "clamped".to_owned(),
            Some(applied),
            Some(fence.as_str().to_owned()),
            None,
        ),
        ClampResult::Blocked(refusal) => (
            "geofence_blocked".to_owned(),
            None,
            Some(refusal.fence.as_str().to_owned()),
            Some(refusal.why),
        ),
    }
}

#[test]
fn clamp_matches_python() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/geo/fence_clamp.json"
    );
    let fixture: Fixture = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(fixture.cases.len(), 300);
    let tolerance = fixture.tolerance.point_degree;
    let excluded: BTreeMap<&str, (Exclusion, FenceBlock)> = EXCLUDED
        .iter()
        .map(|(id, why, block)| (*id, (*why, *block)))
        .collect();
    assert_eq!(excluded.len(), EXCLUDED.len(), "an id is listed twice");

    let mut mismatches = Vec::new();
    let mut compared = 0;
    for case in &fixture.cases {
        let (outcome, point, fence, why) = run(case);
        if let Some((exclusion, block)) = excluded.get(case.id.as_str()) {
            let old_expected = match exclusion {
                Exclusion::SkippedFence => "unchanged",
                Exclusion::CrossingCut => "clamped",
            };
            assert_eq!(
                case.result.outcome, old_expected,
                "{}: {exclusion:?}",
                case.id
            );
            assert_eq!(
                (outcome.as_str(), why),
                ("geofence_blocked", Some(*block)),
                "{}: {exclusion:?}",
                case.id
            );
            // The reason holds by the geometry alone, not only by the new answer.
            let set = fence_set(case);
            let fence_named = |name: &str| set.get(&FenceName::new(name).unwrap()).unwrap().clone();
            match exclusion {
                Exclusion::SkippedFence => {
                    let refusing = fence_named(fence.as_deref().unwrap());
                    let from = plane(case.from.expect("a skipped fence needs a position"));
                    assert!(
                        refusing.in_band(from, Margin::Destination),
                        "{}: the vehicle starts in the band",
                        case.id
                    );
                }
                Exclusion::CrossingCut => {
                    let cutting = fence_named(case.result.fence.as_deref().unwrap());
                    assert!(
                        !cutting.in_band(plane(case.to), Margin::Destination),
                        "{}: the target itself is clear of the fence the old code cut at",
                        case.id
                    );
                }
            }
            continue;
        }
        compared += 1;
        let same_point = match (point, case.result.point) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                (a.lat_deg - b.lat).abs() <= tolerance && (a.lon_deg - b.lon).abs() <= tolerance
            }
            _ => false,
        };
        if outcome != case.result.outcome || fence != case.result.fence || !same_point {
            mismatches.push(format!(
                "{}: old {} {:?} {:?}, new {} {:?} {:?} {:?}",
                case.id,
                case.result.outcome,
                case.result.fence,
                case.result.point.map(|p| (p.lat, p.lon)),
                outcome,
                fence,
                point.map(|p| (p.lat_deg, p.lon_deg)),
                why
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {compared} compared cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    assert_eq!(compared + EXCLUDED.len(), 300);
}
