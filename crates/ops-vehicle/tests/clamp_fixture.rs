//! `parity/fixtures/geo/fence_clamp.json`: 300 goto clamp cases run through the old GCS
//! (`GeofenceMonitor.clamp_destination`), compared with `ops_vehicle::fence::clamp`.
//!
//! Cases where the A-6 decisions (2026-12-08, and the retreat and fresh-position rules of
//! 2026-12-09) replace the old behaviour are listed in [`EXCLUDED`] with the decision's outcome;
//! every other case must match the old outcome, fence and point.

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
    /// the fence and sent the target unchanged. Now the move must retreat from that boundary
    /// (`TowardBreach` otherwise), and once it is back in the clear interior the rest of the path
    /// is judged as any other: a target in the band near another part of the boundary is pulled
    /// back to where the path enters that band (`Clamped`).
    SkippedFence,
    /// Decision 2. The straight path enters a fence's band and leaves it again; the old code
    /// pulled the target back to the entry and sent it. Now the path is refused as crossing.
    CrossingCut,
    /// Decision 2026-12-09. No position was known; the old code judged the target alone. With a
    /// fence that applies, the move is now refused for want of a fresh position.
    NoPosition,
}

use Exclusion::{CrossingCut, NoPosition, SkippedFence};

/// What the decision answers instead.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Now {
    Blocked(FenceBlock),
    Clamped,
    NoFreshPosition,
}

use Now::{Blocked, Clamped, NoFreshPosition};

/// Every excluded case, with the reason and the decision's answer.
const EXCLUDED: &[(&str, Exclusion, Now)] = &[
    ("outside-029", CrossingCut, Blocked(PathCrosses)),
    ("outside-034", CrossingCut, Blocked(PathCrosses)),
    ("outside-038", CrossingCut, Blocked(PathCrosses)),
    ("outside-045", CrossingCut, Blocked(PathCrosses)),
    ("outside-047", CrossingCut, Blocked(PathCrosses)),
    ("already_outside-002", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-003", SkippedFence, Clamped),
    ("already_outside-005", SkippedFence, Clamped),
    ("already_outside-006", SkippedFence, Clamped),
    ("already_outside-008", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-010", SkippedFence, Clamped),
    ("already_outside-011", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-012", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-013", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-014", SkippedFence, Clamped),
    ("already_outside-016", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-017", SkippedFence, Clamped),
    ("already_outside-018", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-019", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-020", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-021", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-023", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-024", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-025", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-026", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-027", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-028", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-030", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-031", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-032", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-034", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-035", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-036", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-037", SkippedFence, Blocked(TowardBreach)),
    ("already_outside-038", SkippedFence, Blocked(TowardBreach)),
    ("multi_shape-005", CrossingCut, Blocked(PathCrosses)),
    ("multi_shape-007", CrossingCut, Blocked(PathCrosses)),
    ("multi_shape-008", CrossingCut, Blocked(PathCrosses)),
    ("multi_shape-010", CrossingCut, Blocked(PathCrosses)),
    ("no_position-001", NoPosition, NoFreshPosition),
    ("no_position-002", NoPosition, NoFreshPosition),
    ("no_position-003", NoPosition, NoFreshPosition),
    ("no_position-004", NoPosition, NoFreshPosition),
    ("no_position-005", NoPosition, NoFreshPosition),
    ("no_position-006", NoPosition, NoFreshPosition),
    ("no_position-007", NoPosition, NoFreshPosition),
    ("no_position-008", NoPosition, NoFreshPosition),
    ("no_position-009", NoPosition, NoFreshPosition),
    ("no_position-010", NoPosition, NoFreshPosition),
    ("no_position-011", NoPosition, NoFreshPosition),
    ("no_position-012", NoPosition, NoFreshPosition),
    ("no_position-013", NoPosition, NoFreshPosition),
    ("no_position-014", NoPosition, NoFreshPosition),
    ("no_position-015", NoPosition, NoFreshPosition),
    ("no_position-016", NoPosition, NoFreshPosition),
    ("no_position-017", NoPosition, NoFreshPosition),
    ("no_position-018", NoPosition, NoFreshPosition),
    ("no_position-019", NoPosition, NoFreshPosition),
    ("no_position-020", NoPosition, NoFreshPosition),
    ("no_position-021", NoPosition, NoFreshPosition),
    ("no_position-022", NoPosition, NoFreshPosition),
    ("no_position-023", NoPosition, NoFreshPosition),
    ("no_position-024", NoPosition, NoFreshPosition),
    ("no_position-025", NoPosition, NoFreshPosition),
    ("no_position-026", NoPosition, NoFreshPosition),
    ("no_position-027", NoPosition, NoFreshPosition),
    ("no_position-028", NoPosition, NoFreshPosition),
    ("no_position-029", NoPosition, NoFreshPosition),
    ("no_position-030", NoPosition, NoFreshPosition),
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
        ClampResult::NoFreshPosition => ("no_fresh_position".to_owned(), None, None, None),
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
    let excluded: BTreeMap<&str, (Exclusion, Now)> = EXCLUDED
        .iter()
        .map(|(id, why, now)| (*id, (*why, *now)))
        .collect();
    assert_eq!(excluded.len(), EXCLUDED.len(), "an id is listed twice");

    let mut mismatches = Vec::new();
    let mut compared = 0;
    for case in &fixture.cases {
        let (outcome, point, fence, why) = run(case);
        if let Some((exclusion, now)) = excluded.get(case.id.as_str()) {
            match exclusion {
                Exclusion::SkippedFence => {
                    assert_eq!(case.result.outcome, "unchanged", "{}", case.id);
                }
                Exclusion::CrossingCut => {
                    assert_eq!(case.result.outcome, "clamped", "{}", case.id);
                }
                Exclusion::NoPosition => {
                    assert!(case.from.is_none(), "{}", case.id);
                }
            }
            let expected = match now {
                Now::Blocked(block) => ("geofence_blocked", Some(*block)),
                Now::Clamped => ("clamped", None),
                Now::NoFreshPosition => ("no_fresh_position", None),
            };
            assert_eq!(
                (outcome.as_str(), why),
                expected,
                "{}: {exclusion:?}",
                case.id
            );
            // The reason holds by the geometry alone, not only by the new answer.
            let set = fence_set(case);
            let fence_named = |name: &str| set.get(&FenceName::new(name).unwrap()).unwrap().clone();
            match exclusion {
                Exclusion::SkippedFence => {
                    let judging = fence_named(fence.as_deref().unwrap());
                    let from = plane(case.from.expect("a skipped fence needs a position"));
                    assert!(
                        judging.in_band(from, Margin::Destination),
                        "{}: the vehicle starts in the band",
                        case.id
                    );
                    if *now == Now::Clamped {
                        let to = plane(case.to);
                        let applied = point.unwrap();
                        let depth = judging.legal_depth(plane(LatLon {
                            lat: applied.lat_deg,
                            lon: applied.lon_deg,
                        }));
                        assert!(
                            (depth - Margin::Destination.metres()).abs() < 1e-3,
                            "{}: pulled back to the band, depth {depth}",
                            case.id
                        );
                        let band = judging.band_spans(from, to, Margin::Destination);
                        assert!(
                            band.intervals().len() >= 2 && judging.in_band(to, Margin::Destination),
                            "{}: back in the clear interior, then into the band again: {band:?}",
                            case.id
                        );
                    }
                }
                Exclusion::NoPosition => {
                    assert!(!set.is_empty(), "{}: a fence applies", case.id);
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
