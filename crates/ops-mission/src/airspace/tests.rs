use serde_json::{Value, json};
use simi_http::Role;
use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_store::{Durability, Store};
use tempfile::TempDir;

use super::*;
use crate::plan::SlotRef;
use crate::vworld::client::Feature;

const DAY_MS: i64 = 86_400_000;
const NOW: i64 = 1_765_000_000_000;
const MAX_AGE_DAYS: u32 = 28;
const SYSID: u8 = 7;

/// Returns go home only.
static NO_TARGETS: ReturnTargets = ReturnTargets {
    candidates: Vec::new(),
};

/// About 4.4 km by 3.3 km near Seoul.
const REGION: Bbox = Bbox {
    west: 127.0,
    south: 37.0,
    east: 127.05,
    north: 37.03,
};

const PROHIBITED: &str = "LT_C_AISPRHC";
const RESTRICTED: &str = "LT_C_AISRESC";
const ALERT: &str = "LT_C_AISALTC";

struct Kept {
    _dir: TempDir,
    store: Store,
    spatial: SpatialStore,
}

async fn kept() -> Kept {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
        .await
        .unwrap();
    let spatial = SpatialStore::new(store.clone());
    Kept {
        _dir: dir,
        store,
        spatial,
    }
}

fn fetch(fetched_at: i64, status: FetchStatus, feature_count: u64) -> LayerFetch {
    LayerFetch {
        fetched_at,
        source_updated_at: None,
        feature_count,
        status,
    }
}

impl Kept {
    async fn region(&self, bbox: Bbox) -> i64 {
        self.spatial
            .create_region("현장".into(), bbox, "admin".into(), NOW - DAY_MS)
            .await
            .unwrap()
            .id
    }

    /// Keeps `layer` in `region` as fetched at `at` with `status`, holding `features`.
    async fn keep(
        &self,
        region: i64,
        layer: &'static str,
        at: i64,
        status: FetchStatus,
        features: Vec<Feature>,
    ) {
        let count = features.len() as u64;
        assert!(
            self.spatial
                .replace_layer(region, layer, fetch(at, status, count), features)
                .await
                .unwrap()
        );
    }

    /// Every blocking layer complete and fetched a day ago, with `features` by layer.
    async fn checked_region(&self, features: &[(&'static str, Feature)]) -> i64 {
        let region = self.region(REGION).await;
        for layer in
            layers_of(LayerKind::AirspaceBlocking).chain(layers_of(LayerKind::AirspaceAdvisory))
        {
            let mine = features
                .iter()
                .filter(|(id, _)| *id == layer.id)
                .map(|(_, f)| f.clone())
                .collect();
            self.keep(region, layer.id, NOW - DAY_MS, FetchStatus::Complete, mine)
                .await;
        }
        region
    }

    /// Judges `items` flown from a home at the first one's position.
    async fn judge(&self, items: &[Expanded], now: Option<i64>) -> AirspaceVerdict {
        let first = item_lonlat(&items[0].item);
        let home = PlanPoint {
            lon_deg: first.lon,
            lat_deg: first.lat,
        };
        self.judge_path(Some(home), items, now).await
    }

    async fn judge_path(
        &self,
        start: Option<PlanPoint>,
        items: &[Expanded],
        now: Option<i64>,
    ) -> AirspaceVerdict {
        let path = ExpandedPath {
            start,
            items,
            returns: ReturnTo::Read(&NO_TARGETS),
        };
        judge(&path, &self.spatial, MAX_AGE_DAYS, now)
            .await
            .unwrap()
    }
}

/// A square zone from (`west`, `south`) with sides `side` degrees long.
fn zone(id: &str, west: f64, south: f64, side: f64, properties: &Value) -> Feature {
    let (east, north) = (west + side, south + side);
    Feature {
        feature_id: id.into(),
        geometry: json!({
            "type": "MultiPolygon",
            "coordinates": [[[[west, south], [east, south], [east, north], [west, north], [west, south]]]],
        })
        .to_string(),
        properties: properties.to_string(),
        bbox: Bbox {
            west,
            south,
            east,
            north,
        },
    }
}

fn p73a() -> Feature {
    zone(
        "p73a",
        127.02,
        37.01,
        0.01,
        &json!({ "prh_lbl_1": "RK P73A", "prh_lbl_2": "UNL", "prh_lbl_3": "GND" }),
    )
}

fn r75() -> Feature {
    zone(
        "r75",
        127.035,
        37.012,
        0.005,
        &json!({ "res_lbl_1": "R75", "res_lbl_2": "10 000 AMSL", "res_lbl_3": "SFC" }),
    )
}

fn waypoint(index: usize, lon: f64, lat: f64) -> Expanded {
    item(index, MavCmd::MAV_CMD_NAV_WAYPOINT, lon, lat, [0.0; 4])
}

fn item(index: usize, command: MavCmd, lon: f64, lat: f64, params: [f32; 4]) -> Expanded {
    Expanded {
        item: WireItem {
            frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            command,
            current: 0,
            autocontinue: 1,
            params,
            x: (lat * 1e7).round() as i32,
            y: (lon * 1e7).round() as i32,
            z: 50.0,
        },
        from: StepRef {
            slot: SlotRef::Head,
            index,
        },
        patrol: None,
    }
}

/// Clear of every zone of the tests, inside [`REGION`].
fn clear_path() -> Vec<Expanded> {
    vec![waypoint(0, 127.005, 37.005), waypoint(1, 127.01, 37.005)]
}

fn operator() -> Actor {
    Actor::User {
        id: 12,
        username: "kim".into(),
        role: Role::Operator,
    }
}

fn verified_at(verdict: &AirspaceVerdict) -> i64 {
    match verdict.coverage {
        Coverage::Verified { oldest_fetch } => oldest_fetch,
        ref other => panic!("not verified: {other:?}"),
    }
}

fn unverified_reasons(verdict: &AirspaceVerdict) -> Vec<UnverifiedReason> {
    match &verdict.coverage {
        Coverage::Unverified { reasons } => reasons.clone(),
        other => panic!("verified: {other:?}"),
    }
}

fn hits_at(verdict: &AirspaceVerdict) -> Vec<(&'static str, Option<usize>)> {
    verdict
        .hits
        .iter()
        .map(|hit| (hit.layer, hit.point_index))
        .collect()
}

#[tokio::test]
async fn prohibited_point_and_crossing_leg_found() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a()), (RESTRICTED, r75())])
        .await;
    let items = vec![
        waypoint(0, 127.005, 37.005),
        // Inside RK P73A.
        waypoint(1, 127.025, 37.015),
        // From here to the next crosses R75 with neither end inside.
        waypoint(2, 127.033, 37.014),
        waypoint(3, 127.045, 37.014),
    ];
    let verdict = kept.judge(&items, Some(NOW)).await;

    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
    let found: Vec<(&str, Option<&str>, Option<usize>)> = verdict
        .hits
        .iter()
        .map(|hit| (hit.layer, hit.zone_name.as_deref(), hit.point_index))
        .collect();
    assert_eq!(
        found,
        [
            (PROHIBITED, Some("RK P73A"), Some(1)),
            (RESTRICTED, Some("R75"), Some(2)),
        ]
    );
    let p73a = &verdict.hits[0];
    assert_eq!(p73a.kind, LayerKind::AirspaceBlocking);
    assert_eq!(p73a.step, Some(items[1].from.clone()));
    assert_eq!(
        p73a.limits,
        VerticalLimits {
            lower: VerticalBound::Ground,
            upper: VerticalBound::Unlimited
        }
    );
    assert_eq!(
        verdict.hits[1].limits.upper,
        VerticalBound::Amsl {
            m: 10_000.0 * 0.3048
        }
    );

    let issues = verdict.issues();
    assert!(
        issues
            .iter()
            .all(|issue| issue.code == PlanIssueCode::AirspaceProhibited
                && issue.severity == crate::validate::IssueSeverity::Error)
    );
    assert_eq!(issues.len(), 2);
    assert_eq!(
        decide(&verdict, None, true, &operator(), SYSID),
        Err(AirspaceRefusal::Prohibited {
            zones: verdict.hits.clone()
        }),
        "an acknowledgement never passes a blocking zone"
    );
}

#[tokio::test]
async fn a_jump_back_across_a_zone_is_found() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // Down the west side, east along the south, then a jump back to the first point flies
    // diagonally through RK P73A.
    let items = vec![
        waypoint(0, 127.015, 37.025),
        waypoint(1, 127.015, 37.005),
        waypoint(2, 127.035, 37.005),
        item(3, MavCmd::MAV_CMD_DO_JUMP, 0.0, 0.0, [0.0, 2.0, 0.0, 0.0]),
    ];
    let verdict = kept.judge(&items, Some(NOW)).await;
    let found: Vec<(&str, Option<usize>)> = verdict
        .hits
        .iter()
        .map(|hit| (hit.layer, hit.point_index))
        .collect();
    assert_eq!(found, [(PROHIBITED, Some(2))]);
}

#[tokio::test]
async fn advisory_does_not_block() {
    let kept = kept().await;
    let alert = zone("alert", 127.0, 37.0, 0.02, &json!({ "name": "경계구역" }));
    kept.checked_region(&[(ALERT, alert)]).await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;

    assert_eq!(verdict.hits.len(), 1);
    assert_eq!(verdict.hits[0].kind, LayerKind::AirspaceAdvisory);
    assert_eq!(
        verdict.hits[0].limits.lower,
        VerticalBound::Unknown { label: None },
        "a layer whose limit property is unknown shows no limit"
    );
    let issues = verdict.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, PlanIssueCode::AirspaceAdvisory);
    assert_eq!(issues[0].severity, crate::validate::IssueSeverity::Warning);

    let record = decide(&verdict, None, false, &operator(), SYSID).unwrap();
    assert_eq!(record.zones, verdict.hits, "advisory zones are recorded");
    assert_eq!(record.permit, None);
    assert_eq!(record.data_fetched_at, Some(NOW - DAY_MS));
    assert!(!record.overrides(), "nothing to audit");
}

#[tokio::test]
async fn missing_layer_is_unverified_never_clear() {
    let kept = kept().await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::NoData],
        "no region"
    );

    let region = kept.region(REGION).await;
    let blocking: Vec<&VworldLayer> = layers_of(LayerKind::AirspaceBlocking).collect();
    for layer in &blocking[..blocking.len() - 1] {
        kept.keep(
            region,
            layer.id,
            NOW - DAY_MS,
            FetchStatus::Complete,
            Vec::new(),
        )
        .await;
    }
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert!(verdict.hits.is_empty());
    let missing = UnverifiedReason::MissingLayer {
        layer: blocking[blocking.len() - 1].id,
    };
    assert_eq!(unverified_reasons(&verdict), std::slice::from_ref(&missing));
    assert_eq!(
        decide(&verdict, None, false, &operator(), SYSID),
        Err(AirspaceRefusal::Unverified {
            reasons: vec![missing]
        }),
        "no features found is not clear"
    );
    let issues = verdict.issues();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, PlanIssueCode::AirspaceUnverified);
    assert_eq!(issues[0].params["reason"], "missing_layer");

    let last = blocking[blocking.len() - 1].id;
    kept.keep(
        region,
        last,
        NOW - DAY_MS,
        FetchStatus::Complete,
        Vec::new(),
    )
    .await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert_eq!(verified_at(&verdict), NOW - DAY_MS, "every layer kept");

    let leaving = vec![waypoint(0, 127.04, 37.02), waypoint(1, 127.06, 37.02)];
    let verdict = kept.judge(&leaving, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::NoData],
        "a stretch that leaves the region"
    );
}

#[tokio::test]
async fn two_regions_cover_a_path_between_them() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    let east = kept
        .region(Bbox {
            west: 127.05,
            south: 37.0,
            east: 127.1,
            north: 37.03,
        })
        .await;
    for layer in layers_of(LayerKind::AirspaceBlocking) {
        kept.keep(
            east,
            layer.id,
            NOW - 2 * DAY_MS,
            FetchStatus::Complete,
            Vec::new(),
        )
        .await;
    }
    let across = vec![waypoint(0, 127.04, 37.02), waypoint(1, 127.06, 37.02)];
    let verdict = kept.judge(&across, Some(NOW)).await;
    assert_eq!(verified_at(&verdict), NOW - 2 * DAY_MS, "the older fetch");
}

#[tokio::test]
async fn stale_layer_is_unverified() {
    let kept = kept().await;
    let region = kept.checked_region(&[]).await;
    let stale_at = NOW - (i64::from(MAX_AGE_DAYS) + 1) * DAY_MS;
    kept.keep(
        region,
        PROHIBITED,
        stale_at,
        FetchStatus::Complete,
        Vec::new(),
    )
    .await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::Stale {
            layer: PROHIBITED,
            fetched_at: stale_at
        }]
    );
}

#[tokio::test]
async fn partial_or_untrusted_clock_is_unverified() {
    let kept = kept().await;
    let region = kept.checked_region(&[]).await;
    kept.keep(
        region,
        RESTRICTED,
        NOW - DAY_MS,
        FetchStatus::Partial,
        Vec::new(),
    )
    .await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::Partial { layer: RESTRICTED }]
    );

    kept.keep(
        region,
        RESTRICTED,
        NOW - DAY_MS,
        FetchStatus::Complete,
        Vec::new(),
    )
    .await;
    let verdict = kept.judge(&clear_path(), None).await;
    let every_layer: Vec<UnverifiedReason> = layers_of(LayerKind::AirspaceBlocking)
        .map(|layer| UnverifiedReason::ClockUntrusted {
            layer: layer.id,
            fetched_at: NOW - DAY_MS,
        })
        .collect();
    assert_eq!(
        unverified_reasons(&verdict),
        every_layer,
        "an unreadable clock, reported for every layer"
    );
    let verdict = kept.judge(&clear_path(), Some(NOW - 30 * DAY_MS)).await;
    assert!(
        unverified_reasons(&verdict)
            .iter()
            .all(|reason| matches!(reason, UnverifiedReason::ClockUntrusted { .. })),
        "a clock that reads before the fetch"
    );
}

#[tokio::test]
async fn unreadable_blocking_zone_is_unverified() {
    let kept = kept().await;
    let mut broken = p73a();
    broken.geometry =
        json!({ "type": "Polygon", "coordinates": [[[127.0, 37.0], [127.1, 37.0]]] }).to_string();
    broken.bbox = REGION;
    kept.checked_region(&[(PROHIBITED, broken)]).await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::UnreadableZone {
            layer: PROHIBITED.into(),
            feature_id: "p73a".into()
        }]
    );
}

#[tokio::test]
async fn permit_and_ack_pass_with_record() {
    let kept = kept().await;
    let region = kept.checked_region(&[(PROHIBITED, p73a())]).await;
    kept.keep(
        region,
        RESTRICTED,
        NOW - DAY_MS,
        FetchStatus::Partial,
        Vec::new(),
    )
    .await;
    let through = vec![waypoint(0, 127.015, 37.015), waypoint(1, 127.035, 37.015)];
    let verdict = kept.judge(&through, Some(NOW)).await;
    let permit = Permit::new("서울청-2026-0142", Some("관제탑 협의")).unwrap();

    assert!(matches!(
        decide(&verdict, None, true, &operator(), SYSID),
        Err(AirspaceRefusal::Prohibited { .. })
    ));
    assert_eq!(
        decide(&verdict, Some(&permit), false, &operator(), SYSID),
        Err(AirspaceRefusal::Unverified {
            reasons: vec![UnverifiedReason::Partial { layer: RESTRICTED }]
        }),
        "a permit never stands in for the acknowledgement"
    );
    let record = decide(&verdict, Some(&permit), true, &operator(), SYSID).unwrap();
    assert_eq!(record.permit, Some(permit));
    assert_eq!(
        record.unverified,
        [UnverifiedReason::Partial { layer: RESTRICTED }]
    );
    assert_eq!(record.data_fetched_at, None);
    assert_eq!(record.zones, verdict.hits);
    assert!(record.overrides());
    let json = record.to_json();
    assert_eq!(json["permit"]["number"], "서울청-2026-0142");
    assert_eq!(json["unverified"][0]["reason"], "partial");
    assert_eq!(json["zones"][0]["zone_name"], "RK P73A");
}

#[tokio::test]
async fn operator_permit_accepted_and_audited() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let through = vec![waypoint(0, 127.015, 37.015), waypoint(1, 127.035, 37.015)];
    let verdict = kept.judge(&through, Some(NOW)).await;
    let permit = Permit::new("2026-0142", None).unwrap();

    let record = decide(&verdict, Some(&permit), false, &operator(), SYSID)
        .expect("an operator's permit passes, admin not required");
    kept.store
        .write(Durability::Normal, move |tx| {
            record.audit(tx).map_err(simi_store::StoreError::from)
        })
        .await
        .unwrap();

    let rows: Vec<(String, String, String, String)> = kept
        .store
        .read(|conn| {
            let mut statement = conn
                .prepare("SELECT actor, kind, target, params_json FROM audit_events ORDER BY id")?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok::<_, simi_store::StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let (actor, kind, target, params) = &rows[0];
    assert_eq!(actor, "user:kim");
    assert_eq!(kind, AIRSPACE_OVERRIDE.name());
    assert_eq!(target, "/api/ops/v1/vehicles/7/mission");
    let params: Value = serde_json::from_str(params).unwrap();
    assert_eq!(params["sysid"], SYSID);
    assert_eq!(params["permit"]["number"], "2026-0142");
    assert_eq!(params["zones"][0]["feature_id"], "p73a");
}

#[tokio::test]
async fn clear_checked_path_writes_no_audit() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let verdict = kept.judge(&clear_path(), Some(NOW)).await;
    assert!(verdict.hits.is_empty());
    let permit = Permit::new("unused", None).unwrap();
    let record = decide(&verdict, Some(&permit), true, &operator(), SYSID).unwrap();
    assert_eq!(
        record.permit, None,
        "a permit nothing needed is not recorded"
    );
    assert!(!record.overrides());
}

#[test]
fn altitude_labels_parse_or_stay_unknown() {
    let ft = |v: f64| v * 0.3048;
    let cases = [
        ("UNL", VerticalBound::Unlimited),
        ("GND", VerticalBound::Ground),
        (" sfc ", VerticalBound::Ground),
        ("10 000 AMSL", VerticalBound::Amsl { m: ft(10_000.0) }),
        ("10,000 FT MSL", VerticalBound::Amsl { m: ft(10_000.0) }),
        ("500FT AGL", VerticalBound::Agl { m: ft(500.0) }),
        ("150 M AGL", VerticalBound::Agl { m: 150.0 }),
        ("FL 095", VerticalBound::FlightLevel { level: 95 }),
        ("FL150", VerticalBound::FlightLevel { level: 150 }),
    ];
    for (label, bound) in cases {
        assert_eq!(parse_bound(label), bound, "{label}");
    }
    for label in [
        "",
        "3000 FT",
        "1 00 AMSL",
        "10000 000 AMSL",
        "FL",
        "FL 1000",
        "NOTAM",
        "500 AGL AMSL",
    ] {
        assert_eq!(
            parse_bound(label),
            VerticalBound::Unknown {
                label: Some(label.to_owned())
            },
            "{label:?}"
        );
    }
}

const HOME: PlanPoint = PlanPoint {
    lon_deg: 127.015,
    lat_deg: 37.005,
};

/// North, east, then home: the return diagonal crosses RK P73A with neither end inside.
fn returning_path() -> Vec<Expanded> {
    vec![
        waypoint(0, 127.015, 37.025),
        waypoint(1, 127.035, 37.025),
        item(2, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, 0.0, 0.0, [0.0; 4]),
    ]
}

#[tokio::test]
async fn rtl_leg_through_zone_is_found() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let verdict = kept
        .judge_path(Some(HOME), &returning_path(), Some(NOW))
        .await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(1))], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
    assert!(matches!(
        decide(&verdict, None, true, &operator(), SYSID),
        Err(AirspaceRefusal::Prohibited { .. })
    ));
}

#[tokio::test]
async fn rtl_without_home_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let verdict = kept.judge_path(None, &returning_path(), Some(NOW)).await;
    assert!(verdict.hits.is_empty());
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown],
        "the way back is unchecked, never clear"
    );
    assert!(matches!(
        decide(&verdict, None, false, &operator(), SYSID),
        Err(AirspaceRefusal::Unverified { .. })
    ));
}

fn loiter_turns(index: usize, lon: f64, lat: f64, radius_m: f32) -> Expanded {
    item(
        index,
        MavCmd::MAV_CMD_NAV_LOITER_TURNS,
        lon,
        lat,
        [2.0, 0.0, radius_m, 0.0],
    )
}

#[tokio::test]
async fn loiter_disc_through_zone_is_found() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // The centre is about 445 m west of RK P73A.
    let near = |radius_m| {
        vec![
            waypoint(0, 127.010, 37.015),
            loiter_turns(1, 127.015, 37.015, radius_m),
        ]
    };
    let verdict = kept.judge(&near(1000.0), Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(1))], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);

    let verdict = kept.judge(&near(-1000.0), Some(NOW)).await;
    assert_eq!(
        hits_at(&verdict),
        [(PROHIBITED, Some(1))],
        "a negative radius circles the other way"
    );

    let verdict = kept.judge(&near(400.0), Some(NOW)).await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);

    // From about 44 m west of RK P73A out to a 300 m circle 1.3 km further west: the stretch
    // widens only toward the circle.
    let away = vec![
        waypoint(0, 127.0195, 37.015),
        loiter_turns(1, 127.005, 37.015, 300.0),
    ];
    let verdict = kept.judge(&away, Some(NOW)).await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
}

/// issue-122 L1. A circle of radius 0 flies whatever radius the vehicle last kept, which no
/// parameter shows.
#[tokio::test]
async fn a_radius_zero_circle_is_never_verified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    let items = vec![
        waypoint(0, 127.01, 37.015),
        loiter_turns(1, 127.015, 37.015, 100.0),
        loiter_turns(2, 127.01, 37.01, 0.0),
    ];
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::LoiterRadiusUnknown { point_index: 2 }]
    );
    assert!(matches!(
        decide(&verdict, None, false, &operator(), SYSID),
        Err(AirspaceRefusal::Unverified { .. })
    ));
}

/// issue-122 L2. ArduCopter keeps a loiter's radius in whole metres, so under 1 m it has none of
/// its own, whichever way it turns.
#[tokio::test]
async fn a_sub_metre_circle_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    for radius_m in [0.6, -0.5] {
        let items = vec![
            waypoint(0, 127.01, 37.015),
            loiter_turns(1, 127.015, 37.015, radius_m),
        ];
        let verdict = kept.judge(&items, Some(NOW)).await;
        assert!(verdict.hits.is_empty(), "{radius_m} m: {verdict:?}");
        assert_eq!(
            unverified_reasons(&verdict),
            [UnverifiedReason::LoiterRadiusUnknown { point_index: 1 }],
            "{radius_m} m"
        );
    }
}

/// issue-122 L3. Its centre inside RK P73A, with no other loiter in the mission.
#[tokio::test]
async fn a_radius_zero_circle_still_reports_its_hit() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let west = PlanPoint {
        lon_deg: 127.005,
        lat_deg: 37.015,
    };
    let items = vec![loiter_turns(0, 127.025, 37.015, 0.0)];
    let verdict = kept.judge_path(Some(west), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(0))], "{verdict:?}");
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::LoiterRadiusUnknown { point_index: 0 }]
    );
    assert!(
        matches!(
            decide(&verdict, None, true, &operator(), SYSID),
            Err(AirspaceRefusal::Prohibited { .. })
        ),
        "an acknowledgement does not pass a prohibited zone"
    );
}

/// issue-122 L5. The radius a QGC import leaves at 0 in each loiter that has one.
#[tokio::test]
async fn every_loiter_without_its_own_radius_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    for (command, params) in [
        (MavCmd::MAV_CMD_NAV_LOITER_TIME, [30.0, 0.0, 0.0, 0.0]),
        (MavCmd::MAV_CMD_NAV_LOITER_UNLIM, [0.0; 4]),
        (MavCmd::MAV_CMD_NAV_LOITER_TO_ALT, [0.0; 4]),
    ] {
        let items = vec![
            waypoint(0, 127.01, 37.015),
            item(1, command, 127.015, 37.015, params),
        ];
        let verdict = kept.judge(&items, Some(NOW)).await;
        assert_eq!(
            unverified_reasons(&verdict),
            [UnverifiedReason::LoiterRadiusUnknown { point_index: 1 }],
            "{command:?}"
        );
    }
}

#[tokio::test]
async fn loiter_disc_leaving_the_region_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    // 300 m inside the west edge, circling at 500 m.
    let items = vec![loiter_turns(0, 127.0034, 37.015, 500.0)];
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert_eq!(unverified_reasons(&verdict), [UnverifiedReason::NoData]);
}

#[tokio::test]
async fn passing_within_the_buffer_meets_the_zone() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // Along the zone's west edge at 127.02, about 3 m and then 10 m outside it.
    let lon_3m = 127.02 - 3.0 / 88_800.0;
    let lon_10m = 127.02 - 10.0 / 88_800.0;
    let beside = |lon| vec![waypoint(0, lon, 37.005), waypoint(1, lon, 37.025)];
    let verdict = kept.judge(&beside(lon_3m), Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(0))]);
    let verdict = kept.judge(&beside(lon_10m), Some(NOW)).await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
}

#[tokio::test]
async fn near_the_region_edge_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    // About 2 m inside the region's north edge.
    let lat = REGION.north - 2.0 / 111_000.0;
    let items = vec![waypoint(0, 127.01, lat), waypoint(1, 127.02, lat)];
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert_eq!(unverified_reasons(&verdict), [UnverifiedReason::NoData]);
}

#[tokio::test]
async fn every_cause_of_unverified_is_reported() {
    let kept = kept().await;
    let mut broken = p73a();
    broken.geometry = json!({ "type": "Point", "coordinates": [127.0, 37.0] }).to_string();
    broken.bbox = REGION;
    let region = kept.checked_region(&[(PROHIBITED, broken)]).await;
    kept.keep(
        region,
        RESTRICTED,
        NOW - DAY_MS,
        FetchStatus::Partial,
        Vec::new(),
    )
    .await;
    let mut items = returning_path();
    items.insert(2, loiter_turns(2, 127.04, 37.025, 0.0));
    let verdict = kept.judge_path(None, &items, Some(NOW)).await;
    let reasons = unverified_reasons(&verdict);
    assert_eq!(
        reasons,
        [
            UnverifiedReason::LoiterRadiusUnknown { point_index: 2 },
            UnverifiedReason::HomeUnknown,
            UnverifiedReason::UnreadableZone {
                layer: PROHIBITED.into(),
                feature_id: "p73a".into()
            },
            UnverifiedReason::Partial { layer: RESTRICTED },
        ]
    );
    let issues = verdict.issues();
    assert_eq!(issues.len(), 4, "one issue per cause");
    let Err(refusal) = decide(&verdict, None, false, &operator(), SYSID) else {
        panic!("unacknowledged");
    };
    assert_eq!(refusal.params()["reasons"].as_array().unwrap().len(), 4);
    let record = decide(&verdict, None, true, &operator(), SYSID).unwrap();
    assert_eq!(record.unverified, reasons);
}

#[tokio::test]
async fn jump_to_takeoff_flies_last_to_first() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let home = PlanPoint {
        lon_deg: 127.025,
        lat_deg: 37.002,
    };
    // Airborne, ArduCopter skips the climb at the launch point and flies from the last waypoint
    // straight to the first, through RK P73A. Every other stretch passes it by.
    let items = vec![
        item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 127.025, 37.002, [0.0; 4]),
        waypoint(1, 127.005, 37.015),
        waypoint(2, 127.025, 37.027),
        waypoint(3, 127.045, 37.015),
        item(4, MavCmd::MAV_CMD_DO_JUMP, 0.0, 0.0, [0.0, 2.0, 0.0, 0.0]),
        item(5, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, 0.0, 0.0, [0.0; 4]),
    ];
    let verdict = kept.judge_path(Some(home), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(3))], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
}

#[tokio::test]
async fn leaving_an_unknown_home_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    let verdict = kept.judge_path(None, &clear_path(), Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown],
        "the way out to the first point is unchecked"
    );

    let mut unplaced = clear_path();
    unplaced.insert(0, item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 0.0, 0.0, [0.0; 4]));
    let verdict = kept.judge_path(None, &unplaced, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown]
    );

    let mut placed = clear_path();
    placed.insert(
        0,
        item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 127.005, 37.004, [0.0; 4]),
    );
    let verdict = kept.judge_path(None, &placed, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown],
        "ArduCopter climbs where it stands, not at the takeoff point"
    );

    // Issue #116: a setting first, then a takeoff and a loiter. The copter flies to the loiter
    // from wherever it stands.
    let takeoff = PlanPoint {
        lon_deg: 127.005,
        lat_deg: 37.004,
    };
    let items = vec![
        item(
            0,
            MavCmd::MAV_CMD_DO_CHANGE_SPEED,
            0.0,
            0.0,
            [1.0, 5.0, -1.0, 0.0],
        ),
        item(
            1,
            MavCmd::MAV_CMD_NAV_TAKEOFF,
            takeoff.lon_deg,
            takeoff.lat_deg,
            [0.0; 4],
        ),
        item(
            2,
            MavCmd::MAV_CMD_NAV_LOITER_TIME,
            127.01,
            37.005,
            [10.0, 0.0, 20.0, 0.0],
        ),
    ];
    let verdict = kept.judge_path(None, &items, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown]
    );
    let verdict = kept.judge_path(Some(takeoff), &items, Some(NOW)).await;
    assert_eq!(
        verified_at(&verdict),
        NOW - DAY_MS,
        "a plan check passes its planned launch as the start"
    );
}

#[tokio::test]
#[expect(deprecated, reason = "DO_SET_ROI is what expand sends")]
async fn unknown_command_with_a_position_is_unverified() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let mut items = clear_path();
    items.push(item(
        2,
        MavCmd::MAV_CMD_NAV_SPLINE_WAYPOINT,
        127.025,
        37.015,
        [0.0; 4],
    ));
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::UnknownCommand {
            point_index: 2,
            command: MavCmd::MAV_CMD_NAV_SPLINE_WAYPOINT as u32,
        }],
        "a command this check does not know may fly anywhere"
    );

    let mut items = clear_path();
    items.push(item(
        2,
        MavCmd::MAV_CMD_DO_SET_ROI,
        127.025,
        37.015,
        [3.0, 0.0, 0.0, 0.0],
    ));
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert!(
        verdict.hits.is_empty(),
        "a region of interest is looked at, not flown to"
    );
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
}

#[tokio::test]
async fn jump_to_rtl_flies_home_from_before_the_jump() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // Around RK P73A anticlockwise, but the jump to the return flies from A straight home,
    // diagonally through it.
    let items = vec![
        item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 127.015, 37.005, [0.0; 4]),
        waypoint(1, 127.035, 37.005),
        waypoint(2, 127.035, 37.025),
        item(3, MavCmd::MAV_CMD_DO_JUMP, 0.0, 0.0, [5.0, 1.0, 0.0, 0.0]),
        waypoint(4, 127.015, 37.025),
        item(5, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, 0.0, 0.0, [0.0; 4]),
    ];
    let verdict = kept.judge_path(Some(HOME), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(2))], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
}

#[tokio::test]
async fn chained_jumps_follow_the_chain() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // The jump at 7 goes to the jump at 2, which goes on to Y: E to Y crosses RK P73A.
    let items = vec![
        item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 127.015, 37.005, [0.0; 4]),
        waypoint(1, 127.035, 37.005),
        item(2, MavCmd::MAV_CMD_DO_JUMP, 0.0, 0.0, [4.0, 2.0, 0.0, 0.0]),
        waypoint(3, 127.04, 37.004),
        waypoint(4, 127.035, 37.025),
        waypoint(5, 127.015, 37.025),
        waypoint(6, 127.016, 37.006),
        item(7, MavCmd::MAV_CMD_DO_JUMP, 0.0, 0.0, [2.0, 1.0, 0.0, 0.0]),
        item(8, MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, 0.0, 0.0, [0.0; 4]),
    ];
    let verdict = kept.judge_path(Some(HOME), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(6))], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
}

#[tokio::test]
async fn takeoff_away_from_home_checks_home_to_wp1() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    // The vehicle climbs at home, not at the takeoff point, and flies from home diagonally
    // through RK P73A. Home to takeoff and takeoff to the waypoint both pass it by.
    let items = vec![
        item(0, MavCmd::MAV_CMD_NAV_TAKEOFF, 127.035, 37.005, [0.0; 4]),
        waypoint(1, 127.035, 37.025),
    ];
    let verdict = kept.judge_path(Some(HOME), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, None)], "{verdict:?}");
    assert_eq!(verified_at(&verdict), NOW - DAY_MS);
}

#[tokio::test]
async fn commands_that_hand_control_elsewhere_are_unverified() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    let with = |extra: Expanded| {
        let mut items = clear_path();
        items.push(extra);
        items
    };
    for command in [
        MavCmd::MAV_CMD_NAV_GUIDED_ENABLE,
        MavCmd::MAV_CMD_NAV_SCRIPT_TIME,
        MavCmd::MAV_CMD_NAV_ATTITUDE_TIME,
    ] {
        let verdict = kept
            .judge(
                &with(item(2, command, 0.0, 0.0, [1.0, 0.0, 0.0, 0.0])),
                Some(NOW),
            )
            .await;
        assert_eq!(
            unverified_reasons(&verdict),
            [UnverifiedReason::UnknownCommand {
                point_index: 2,
                command: command as u32,
            }],
            "{command:?} without a position"
        );
    }
    let verdict = kept
        .judge(&with(loiter_turns(2, 0.0, 0.0, 300.0)), Some(NOW))
        .await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::UnknownCommand {
            point_index: 2,
            command: MavCmd::MAV_CMD_NAV_LOITER_TURNS as u32,
        }],
        "a loiter without a position circles wherever the vehicle is"
    );
    let verdict = kept
        .judge(
            &with(item(
                2,
                MavCmd::MAV_CMD_DO_JUMP,
                0.0,
                0.0,
                [9.0, 1.0, 0.0, 0.0],
            )),
            Some(NOW),
        )
        .await;
    assert!(
        matches!(
            unverified_reasons(&verdict)[..],
            [UnverifiedReason::UnknownCommand { point_index: 2, .. }]
        ),
        "a jump to no item"
    );
    let verdict = kept
        .judge(
            &with(item(
                2,
                MavCmd::MAV_CMD_DO_CHANGE_SPEED,
                0.0,
                0.0,
                [1.0, 5.0, -1.0, 0.0],
            )),
            Some(NOW),
        )
        .await;
    assert_eq!(
        verified_at(&verdict),
        NOW - DAY_MS,
        "a speed change stays put"
    );
}

#[tokio::test]
async fn a_landing_sequence_with_a_return_leaves_home_unknown() {
    let kept = kept().await;
    kept.checked_region(&[]).await;
    let mut items = clear_path();
    items.push(item(2, MavCmd::MAV_CMD_DO_LAND_START, 0.0, 0.0, [0.0; 4]));
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert_eq!(
        verified_at(&verdict),
        NOW - DAY_MS,
        "no return, nothing moved"
    );
    items.push(item(
        3,
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
        0.0,
        0.0,
        [0.0; 4],
    ));
    let verdict = kept.judge(&items, Some(NOW)).await;
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::HomeUnknown],
        "the return may fly the landing sequence instead"
    );
}

/// issue-122 L4. ArduCopter flies a circle of radius 0 at the radius of the last circle it flew,
/// so it keeps the reach of the mission's largest circle. The 0 m circle is about 445 m west of
/// RK P73A; an earlier 600 m circle 440 m further west sets the radius.
#[tokio::test]
async fn a_radius_zero_circle_keeps_the_missions_largest_reach() {
    let kept = kept().await;
    kept.checked_region(&[(PROHIBITED, p73a())]).await;
    let items = vec![
        loiter_turns(0, 127.01, 37.015, 600.0),
        loiter_turns(1, 127.015, 37.015, 0.0),
    ];
    let verdict = kept.judge_path(Some(HOME), &items, Some(NOW)).await;
    assert_eq!(hits_at(&verdict), [(PROHIBITED, Some(1))], "{verdict:?}");
    assert_eq!(
        unverified_reasons(&verdict),
        [UnverifiedReason::LoiterRadiusUnknown { point_index: 1 }]
    );
    assert!(
        matches!(
            decide(&verdict, None, true, &operator(), SYSID),
            Err(AirspaceRefusal::Prohibited { .. })
        ),
        "the zone needs a permit whatever the acknowledgement"
    );

    let mut both_zero = items.clone();
    both_zero[0].item.params[2] = 0.0;
    let verdict = kept.judge_path(Some(HOME), &both_zero, Some(NOW)).await;
    assert!(verdict.hits.is_empty(), "{verdict:?}");
    assert_eq!(
        unverified_reasons(&verdict),
        [
            UnverifiedReason::LoiterRadiusUnknown { point_index: 0 },
            UnverifiedReason::LoiterRadiusUnknown { point_index: 1 },
        ]
    );
}

/// #137: a stale refresh or delete for a deleted region cannot reach a newer one.
#[tokio::test]
async fn a_deleted_spatial_region_id_is_never_given_again() {
    let kept = kept().await;
    let first = kept.region(REGION).await;
    assert!(kept.spatial.delete_region(first).await.unwrap());
    let next = kept.region(REGION).await;
    assert!(next > first, "region {next} reused {first}");
}
