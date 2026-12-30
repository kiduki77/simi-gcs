//! issue-109 rows R1 to R15: a return to launch is judged to every place it may go, home, every
//! rally point and every PX4 mission landing, and a flight after a return leaves each of them.
//!
//! The missions fly from home `H` on the takeoff to `A` and back, low in [`REGION`]. Targets lie
//! to the north, so a zone on a stretch to a target is far from every stretch to or from home.

use serde_json::json;
use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_store::Store;
use tempfile::TempDir;

use super::*;
use crate::plan::SlotRef;
use crate::safety::ReturnTarget;
use crate::safety::rtl::MAX_RETURN_LINES;
use crate::vworld::client::Feature;

const DAY_MS: i64 = 86_400_000;
const NOW: i64 = 1_765_000_000_000;
const MAX_AGE_DAYS: u32 = 28;
const PROHIBITED: &str = "LT_C_AISPRHC";

/// About 4.4 km by 3.3 km near Seoul.
const REGION: Bbox = Bbox {
    west: 127.0,
    south: 37.0,
    east: 127.05,
    north: 37.03,
};

const H: (f64, f64) = (127.005, 37.005);
const A: (f64, f64) = (127.010, 37.005);

struct Kept {
    _dir: TempDir,
    spatial: SpatialStore,
}

/// [`REGION`] kept with every airspace layer complete and fetched a day ago, and `zones` in the
/// prohibited layer.
async fn kept(zones: &[Feature]) -> Kept {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
        .await
        .unwrap();
    let spatial = SpatialStore::new(store);
    let region = spatial
        .create_region("현장".into(), REGION, "admin".into(), NOW - DAY_MS)
        .await
        .unwrap()
        .id;
    for layer in
        layers_of(LayerKind::AirspaceBlocking).chain(layers_of(LayerKind::AirspaceAdvisory))
    {
        let mine: Vec<Feature> = if layer.id == PROHIBITED {
            zones.to_vec()
        } else {
            Vec::new()
        };
        let fetch = LayerFetch {
            fetched_at: NOW - DAY_MS,
            source_updated_at: None,
            feature_count: mine.len() as u64,
            status: FetchStatus::Complete,
        };
        assert!(
            spatial
                .replace_layer(region, layer.id, fetch, mine)
                .await
                .unwrap()
        );
    }
    Kept { _dir: dir, spatial }
}

impl Kept {
    async fn judge(
        &self,
        start: Option<PlanPoint>,
        items: &[Expanded],
        returns: ReturnTo<'_>,
    ) -> AirspaceVerdict {
        let path = ExpandedPath {
            start,
            items,
            returns,
        };
        judge(&path, &self.spatial, MAX_AGE_DAYS, Some(NOW))
            .await
            .unwrap()
    }
}

/// A prohibited zone over the box from (`west`, `south`) to (`east`, `north`).
fn zone(id: &str, west: f64, south: f64, east: f64, north: f64) -> Feature {
    Feature {
        feature_id: id.into(),
        geometry: json!({
            "type": "MultiPolygon",
            "coordinates": [[[[west, south], [east, south], [east, north], [west, north], [west, south]]]],
        })
        .to_string(),
        properties: json!({ "prh_lbl_1": id, "prh_lbl_2": "UNL", "prh_lbl_3": "GND" }).to_string(),
        bbox: Bbox {
            west,
            south,
            east,
            north,
        },
    }
}

/// A zone `half` degrees out on every side of `at`.
fn zone_about(id: &str, at: (f64, f64), half: f64) -> Feature {
    zone(id, at.0 - half, at.1 - half, at.0 + half, at.1 + half)
}

fn midpoint(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

fn point(at: (f64, f64)) -> PlanPoint {
    PlanPoint {
        lon_deg: at.0,
        lat_deg: at.1,
    }
}

fn item(index: usize, command: MavCmd, at: (f64, f64), params: [f32; 4]) -> Expanded {
    Expanded {
        item: WireItem {
            frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            command,
            current: 0,
            autocontinue: 1,
            params,
            x: (at.1 * 1e7).round() as i32,
            y: (at.0 * 1e7).round() as i32,
            z: 50.0,
        },
        from: StepRef {
            slot: SlotRef::Head,
            index,
        },
        patrol: None,
    }
}

fn takeoff(index: usize, at: (f64, f64)) -> Expanded {
    item(index, MavCmd::MAV_CMD_NAV_TAKEOFF, at, [0.0; 4])
}

fn waypoint(index: usize, at: (f64, f64)) -> Expanded {
    item(index, MavCmd::MAV_CMD_NAV_WAYPOINT, at, [0.0; 4])
}

fn rtl(index: usize) -> Expanded {
    item(
        index,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
        (0.0, 0.0),
        [0.0; 4],
    )
}

fn jump(index: usize, target: usize) -> Expanded {
    item(
        index,
        MavCmd::MAV_CMD_DO_JUMP,
        (0.0, 0.0),
        [target as f32, 1.0, 0.0, 0.0],
    )
}

/// `[TAKEOFF at H, WP1 at A, RTL]`.
fn out_and_back() -> Vec<Expanded> {
    vec![takeoff(0, H), waypoint(1, A), rtl(2)]
}

fn rally(index: usize) -> TargetKind {
    TargetKind::Rally { index }
}

fn target(kind: TargetKind, at: PlanPoint) -> ReturnTarget {
    ReturnTarget {
        kind,
        at,
        return_alt_m: 30.0,
        landing: None,
    }
}

/// Home at `H`, as an upload reads it, then `others`.
fn targets(others: &[(TargetKind, (f64, f64))]) -> ReturnTargets {
    let mut candidates = vec![target(TargetKind::Home, point(H))];
    candidates.extend(others.iter().map(|&(kind, at)| target(kind, point(at))));
    ReturnTargets { candidates }
}

fn home_only() -> ReturnTargets {
    targets(&[])
}

/// `items` flown from `H` with `read`.
fn from_home<'a>(items: &'a [Expanded], read: &'a ReturnTargets) -> ExpandedPath<'a> {
    ExpandedPath {
        start: Some(point(H)),
        items,
        returns: ReturnTo::Read(read),
    }
}

fn hit<'v>(verdict: &'v AirspaceVerdict, id: &str) -> &'v ZoneHit {
    verdict
        .hits
        .iter()
        .find(|hit| hit.feature_id == id)
        .unwrap_or_else(|| panic!("no hit on {id}: {verdict:?}"))
}

fn ids(verdict: &AirspaceVerdict) -> Vec<&str> {
    verdict
        .hits
        .iter()
        .map(|hit| hit.feature_id.as_str())
        .collect()
}

fn reasons(verdict: &AirspaceVerdict) -> Vec<UnverifiedReason> {
    match &verdict.coverage {
        Coverage::Unverified { reasons } => reasons.clone(),
        Coverage::Verified { .. } => Vec::new(),
    }
}

fn verified(verdict: &AirspaceVerdict) {
    assert!(
        matches!(verdict.coverage, Coverage::Verified { .. }),
        "{verdict:?}"
    );
}

/// R1.
#[tokio::test]
async fn return_to_a_rally_point_is_judged() {
    let r0 = (127.020, 37.025);
    let kept = kept(&[zone_about("to-r0", midpoint(A, r0), 0.001)]).await;
    let items = out_and_back();
    let read = targets(&[(rally(0), r0)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    let found = hit(&verdict, "to-r0");
    assert_eq!(found.point_index, Some(1), "{verdict:?}");
    assert_eq!(found.step, Some(items[1].from.clone()));
    assert_eq!(found.return_to, Some(rally(0)));
    let shown = serde_json::to_value(found).unwrap();
    assert_eq!(shown["return_to"], json!({ "kind": "rally", "index": 0 }));
    verified(&verdict);
}

/// R2.
#[tokio::test]
async fn a_rally_point_inside_a_zone_is_a_hit() {
    let r0 = (127.020, 37.025);
    let kept = kept(&[zone_about("around-r0", r0, 0.001)]).await;
    let items = out_and_back();
    let read = targets(&[(rally(0), r0)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    assert_eq!(ids(&verdict), ["around-r0"], "{verdict:?}");
    let found = &verdict.hits[0];
    assert_eq!(found.point_index, Some(1), "the stretch's start");
    assert_eq!(found.step, Some(items[1].from.clone()));
    assert_eq!(found.return_to, Some(rally(0)));
}

/// R3.
#[tokio::test]
async fn every_return_target_is_judged() {
    let (r0, r1) = ((127.020, 37.025), (127.045, 37.025));
    let kept = kept(&[zone_about("to-r1", midpoint(A, r1), 0.001)]).await;
    let items = out_and_back();
    let read = targets(&[(rally(0), r0), (rally(1), r1)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    let found = hit(&verdict, "to-r1");
    assert_eq!(found.point_index, Some(1), "{verdict:?}");
    assert_eq!(found.return_to, Some(rally(1)));
}

/// R4.
#[tokio::test]
async fn a_px4_mission_landing_target_is_judged() {
    let landing = (127.040, 37.020);
    let kind = TargetKind::MissionLanding { step: 2 };
    let kept = kept(&[zone_about("to-landing", midpoint(A, landing), 0.001)]).await;
    let items = out_and_back();
    let read = targets(&[(kind, landing)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    let found = hit(&verdict, "to-landing");
    assert_eq!(found.point_index, Some(1), "{verdict:?}");
    assert_eq!(found.return_to, Some(kind));
    let shown = serde_json::to_value(found).unwrap();
    assert_eq!(
        shown["return_to"],
        json!({ "kind": "mission_landing", "step": 2 })
    );
}

/// R5. `[TAKEOFF, WP A, DO_JUMP to 4, WP B, RTL]`: both A and B fly to the return.
#[tokio::test]
async fn every_place_before_a_return_goes_to_every_target() {
    let (b, r0) = ((127.030, 37.005), (127.020, 37.025));
    let kept = kept(&[
        zone_about("b-to-r0", midpoint(b, r0), 0.001),
        // Across both stretches to the rally point, 330 m short of it.
        zone("both-to-r0", 127.017, 37.021, 127.023, 37.022),
    ])
    .await;
    let items = vec![
        takeoff(0, H),
        waypoint(1, A),
        jump(2, 4),
        waypoint(3, b),
        rtl(4),
    ];
    let read = targets(&[(rally(0), r0)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    let second = hit(&verdict, "b-to-r0");
    assert_eq!(second.point_index, Some(3), "{verdict:?}");
    assert_eq!(second.step, Some(items[3].from.clone()));
    assert_eq!(second.return_to, Some(rally(0)));
    let both = hit(&verdict, "both-to-r0");
    assert_eq!(both.point_index, Some(1), "the earlier place: {verdict:?}");
    assert_eq!(both.return_to, Some(rally(0)));
}

/// R6. `[TAKEOFF, WP1, RTL, TAKEOFF, WP2]`: after the return the vehicle may stand at the rally
/// point, climb there and fly to WP2.
#[tokio::test]
async fn a_flight_after_a_return_leaves_every_target() {
    let (c, r0) = ((127.040, 37.005), (127.040, 37.025));
    let kept = kept(&[zone_about("r0-to-c", midpoint(r0, c), 0.001)]).await;
    let items = vec![
        takeoff(0, H),
        waypoint(1, A),
        rtl(2),
        takeoff(3, H),
        waypoint(4, c),
    ];
    let read = targets(&[(rally(0), r0)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    let found = hit(&verdict, "r0-to-c");
    assert_eq!(found.step, None, "{verdict:?}");
    assert_eq!(found.point_index, None);
    assert_eq!(found.return_to, Some(rally(0)));
    let shown = serde_json::to_value(found).unwrap();
    assert!(shown["step"].is_null(), "{shown}");
    assert!(shown["point_index"].is_null(), "{shown}");
}

/// R7. A zone on the way out and back to home.
#[tokio::test]
async fn no_rally_point_read_returns_home_only() {
    let kept = kept(&[zone_about("home-line", midpoint(H, A), 0.0005)]).await;
    let items = out_and_back();
    let read = home_only();

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    assert_eq!(ids(&verdict), ["home-line"], "{verdict:?}");
    assert_eq!(verdict.hits[0].return_to, None);
    verified(&verdict);
}

/// R8.
#[tokio::test]
async fn unread_targets_leave_a_return_unverified() {
    let kept = kept(&[zone_about("home-line", midpoint(H, A), 0.0005)]).await;
    let items = out_and_back();

    let verdict = kept.judge(Some(point(H)), &items, ReturnTo::Unread).await;

    assert_eq!(ids(&verdict), ["home-line"], "{verdict:?}");
    assert_eq!(verdict.hits[0].return_to, None);
    assert!(
        reasons(&verdict).contains(&UnverifiedReason::ReturnUnknown),
        "{verdict:?}"
    );
    let shown = serde_json::to_value(UnverifiedReason::ReturnUnknown).unwrap();
    assert_eq!(shown, json!({ "reason": "return_unknown" }));
}

/// R9.
#[tokio::test]
async fn unread_targets_without_a_return_add_nothing() {
    let kept = kept(&[]).await;
    let items = vec![
        takeoff(0, H),
        waypoint(1, A),
        waypoint(2, (127.015, 37.005)),
    ];

    let verdict = kept.judge(Some(point(H)), &items, ReturnTo::Unread).await;

    assert!(verdict.hits.is_empty(), "{verdict:?}");
    verified(&verdict);
}

/// R10.
#[tokio::test]
async fn a_target_outside_kept_data_is_unverified() {
    let kept = kept(&[]).await;
    let items = out_and_back();
    let read = targets(&[(rally(0), (127.060, 37.015))]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    assert!(
        reasons(&verdict).contains(&UnverifiedReason::NoData),
        "{verdict:?}"
    );
}

/// R11.
#[tokio::test]
async fn a_target_without_a_position_is_unverified() {
    let r1 = (127.020, 37.025);
    let kept = kept(&[zone_about("to-r1", midpoint(A, r1), 0.001)]).await;
    let items = out_and_back();
    let mut read = targets(&[(rally(1), r1)]);
    read.candidates.push(target(
        rally(0),
        PlanPoint {
            lon_deg: 127.02,
            lat_deg: f64::NAN,
        },
    ));
    read.candidates.push(target(
        TargetKind::MissionLanding { step: 1 },
        PlanPoint {
            lon_deg: f64::INFINITY,
            lat_deg: 37.02,
        },
    ));
    let alone = home_only();

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    assert!(
        reasons(&verdict).contains(&UnverifiedReason::ReturnUnknown),
        "{verdict:?}"
    );
    assert_eq!(
        hit(&verdict, "to-r1").return_to,
        Some(rally(1)),
        "a placed target is still judged"
    );
    let route = Route::of(&from_home(&items, &read));
    assert_eq!(
        route.stops.len(),
        Route::of(&from_home(&items, &alone)).stops.len() + 1,
        "only the placed target is a stop"
    );
    assert!(
        route
            .stops
            .iter()
            .all(|stop| stop.at.lon.is_finite() && stop.at.lat.is_finite()),
        "no stop without a position"
    );
    let bbox = route.bbox().expect("a box");
    assert!(
        [bbox.west, bbox.south, bbox.east, bbox.north]
            .iter()
            .all(|edge| edge.is_finite()),
        "{bbox:?}"
    );
}

/// R12.
#[tokio::test]
async fn home_comes_from_the_start_only() {
    let (elsewhere, r0) = ((127.030, 37.025), (127.020, 37.025));
    let kept = kept(&[
        zone_about("to-elsewhere", midpoint(A, elsewhere), 0.001),
        zone_about("to-r0", midpoint(A, r0), 0.001),
    ])
    .await;
    let items = out_and_back();

    let moved = ReturnTargets {
        candidates: vec![target(TargetKind::Home, point(elsewhere))],
    };
    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&moved))
        .await;
    assert!(
        verdict.hits.is_empty(),
        "the read home is not a target: {verdict:?}"
    );
    verified(&verdict);

    let unplaced = ReturnTargets {
        candidates: vec![target(
            TargetKind::Home,
            PlanPoint {
                lon_deg: f64::NAN,
                lat_deg: f64::NAN,
            },
        )],
    };
    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&unplaced))
        .await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
    verified(&verdict);

    let mut no_start = targets(&[(rally(0), r0)]);
    no_start.candidates[0].at = PlanPoint {
        lon_deg: f64::NAN,
        lat_deg: f64::NAN,
    };
    let verdict = kept.judge(None, &items, ReturnTo::Read(&no_start)).await;
    assert_eq!(ids(&verdict), ["to-r0"], "{verdict:?}");
    assert_eq!(verdict.hits[0].return_to, Some(rally(0)));
    assert!(
        reasons(&verdict).contains(&UnverifiedReason::HomeUnknown),
        "{verdict:?}"
    );
}

/// R13. One rally point lies outside the kept region, so a judge that took it would lose the
/// coverage too.
#[tokio::test]
async fn targets_are_judged_only_when_the_path_returns() {
    let r0 = (127.020, 37.025);
    let kept = kept(&[zone_about("to-r0", midpoint(A, r0), 0.001)]).await;
    let items = vec![
        takeoff(0, H),
        waypoint(1, A),
        waypoint(2, (127.015, 37.005)),
    ];
    let read = targets(&[(rally(0), r0), (rally(1), (127.060, 37.015))]);
    let alone = home_only();

    let (with, without) = (
        Route::of(&from_home(&items, &read)),
        Route::of(&from_home(&items, &alone)),
    );
    assert_eq!(with.stops.len(), without.stops.len());
    assert_eq!(with.legs, without.legs);
    assert_eq!(
        path_bbox(&from_home(&items, &read)),
        path_bbox(&from_home(&items, &alone))
    );

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
    verified(&verdict);
}

/// R14. `[TAKEOFF, WP1, RTL, TAKEOFF, RTL]`: the first return may land at rally 0, the takeoff
/// climbs there, and the second return may fly on to rally 1. The row's WP2 is left out: a
/// placed waypoint between the two returns would make the second one leave WP2, not rally 0.
#[tokio::test]
async fn a_return_after_a_return_goes_from_every_target_to_every_target() {
    let (r0, r1) = ((127.035, 37.025), (127.045, 37.025));
    let kept = kept(&[zone_about("r0-to-r1", midpoint(r0, r1), 0.0005)]).await;
    let items = vec![takeoff(0, H), waypoint(1, A), rtl(2), takeoff(3, H), rtl(4)];
    let read = targets(&[(rally(0), r0), (rally(1), r1)]);

    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&read))
        .await;

    assert_eq!(ids(&verdict), ["r0-to-r1"], "{verdict:?}");
    let found = &verdict.hits[0];
    assert_eq!(found.step, None);
    assert_eq!(found.point_index, None);
    assert_eq!(found.return_to, Some(rally(1)));
}

/// R15. `count` rally points spread around one place north of the mission.
fn many_rally_points(count: usize) -> ReturnTargets {
    let others: Vec<(TargetKind, (f64, f64))> = (0..count)
        .map(|index| {
            let at = (
                127.020 + (index / 100) as f64 * 1e-5,
                37.024 + (index % 100) as f64 * 1e-5,
            );
            (rally(index), at)
        })
        .collect();
    targets(&others)
}

/// R15. One stretch reaches the return, so the stretches to the targets are as many as the
/// targets.
#[tokio::test]
async fn too_many_return_stretches_leave_the_return_unverified() {
    let r0 = (127.020, 37.024);
    let kept = kept(&[
        zone_about("home-line", midpoint(H, A), 0.0005),
        zone_about("to-r0", midpoint(A, r0), 0.001),
    ])
    .await;
    let items = out_and_back();
    let alone = home_only();

    let over = many_rally_points(MAX_RETURN_LINES + 1);
    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&over))
        .await;
    assert_eq!(ids(&verdict), ["home-line"], "{:?}", verdict.hits);
    assert!(
        reasons(&verdict).contains(&UnverifiedReason::ReturnUnknown),
        "{:?}",
        verdict.coverage
    );
    let (route, without) = (
        Route::of(&from_home(&items, &over)),
        Route::of(&from_home(&items, &alone)),
    );
    assert_eq!(route.stops.len(), without.stops.len(), "no target stop");
    assert_eq!(route.legs, without.legs, "no target stretch");

    let at_limit = many_rally_points(MAX_RETURN_LINES);
    let verdict = kept
        .judge(Some(point(H)), &items, ReturnTo::Read(&at_limit))
        .await;
    assert!(
        !reasons(&verdict).contains(&UnverifiedReason::ReturnUnknown),
        "{:?}",
        verdict.coverage
    );
    assert_eq!(
        hit(&verdict, "to-r0").return_to,
        Some(rally(0)),
        "at the limit every target is judged"
    );
}
