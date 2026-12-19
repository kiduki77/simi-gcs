//! G4-22 revisions 4 and 5: the judged-premise table (section 2.10, 4.12), the PX4 return
//! altitude and landing destination (L10a to L11f), the fence warning (2.11), the hovering return
//! (2.12) and the firmware build (R20, V6d).
//!
//! The table tests walk the fixture `tests/fixtures/safety_table.tsv`, the design's machine table
//! copied verbatim, never `table()`, so the lever (Q3) and the behaviour (Q4, Q5) are two proofs.

mod safety_support;
mod safety_world;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ops_api::link::BoxFuture;
use ops_api::{MissionError, ParamError, ParamName, ParamReading, Sysid, UnverifiedCause};
use ops_mission::PlanIssueCode;
use ops_mission::plan::{
    AltitudeFrame, FenceAction, MissionItem, PlanAltitude, PlanPoint, RallyPoint, ReserveAction,
    SafetyProfile,
};
use ops_mission::safety::rtl::judge_returns;
use ops_mission::safety::table::{Kind, Missing, Release, When, table};
use ops_mission::safety::{
    AckWarning, BUILTIN_SUGGESTION, FenceSet, FenceShape, Px4Cone, READ_BURST, RallyFault,
    ReturnModel, Reuse, SafetyPreview, SafetyReader, SafetyWarning, Suggested, SuggestedFrom,
    TargetKind, VehicleIdentity, preview_safety, px4_return_amsl, read_names,
};
use safety_support::*;
use safety_world::{flown, items, plan as world_plan, step, world};
use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::ApiError;
use simi_mavlink::{FenceKind, FencePolygon, Firmware, IntType, ParamType, ParamValue, Vertex};
use tokio::sync::watch;

const U8: ParamType = ParamType::Int(IntType::U8);

// ---------------------------------------------------------------------------------------------
// The fixture.

const RELEASES: [&str; 4] = ["copter-4.5", "copter-4.6", "copter-4.7", "px4-1.18"];

/// One fixture row for one release, its name spelled out.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    release: String,
    name: String,
    /// `write`, `premise`, `bits`, `fence_stage`, `rally_stage` or `exempt`.
    kind: String,
    bits: u32,
    /// `refuse`, `skip`, or empty for `exempt`.
    missing: String,
    when: String,
}

fn fixture_text() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/safety_table.tsv"
    ))
    .expect("the fixture is in the repository")
}

/// `RC{1..16}_MIN` as `RC1_MIN` to `RC16_MIN`.
fn spell_out(name: &str) -> Vec<String> {
    let (Some(open), Some(close)) = (name.find('{'), name.find('}')) else {
        return vec![name.to_owned()];
    };
    let (low, high) = name[open + 1..close]
        .split_once("..")
        .expect("a range in braces");
    let (low, high): (u32, u32) = (low.parse().unwrap(), high.parse().unwrap());
    (low..=high)
        .map(|n| format!("{}{n}{}", &name[..open], &name[close + 1..]))
        .collect()
}

fn fixture() -> Vec<Row> {
    let mut rows = Vec::new();
    for line in fixture_text().lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let cells: Vec<&str> = line.split('\t').collect();
        assert_eq!(cells.len(), 4, "four tab-separated cells: {line:?}");
        let (kind, missing) = cells[2].split_once('/').unwrap_or((cells[2], ""));
        let (kind, bits) = match kind.strip_prefix("bits(0b") {
            Some(rest) => (
                "bits",
                u32::from_str_radix(rest.trim_end_matches(')'), 2).expect("a binary mask"),
            ),
            None => (kind, 0),
        };
        for release in cells[0].split(',') {
            assert!(RELEASES.contains(&release), "a known release: {line:?}");
            for name in spell_out(cells[1]) {
                rows.push(Row {
                    release: release.to_owned(),
                    name,
                    kind: kind.to_owned(),
                    bits,
                    missing: missing.to_owned(),
                    when: cells[3].to_owned(),
                });
            }
        }
    }
    rows
}

fn rows_of(release: &str) -> Vec<Row> {
    fixture()
        .into_iter()
        .filter(|row| row.release == release && row.kind != "exempt")
        .collect()
}

fn is_ardupilot(release: &str) -> bool {
    release.starts_with("copter-")
}

/// The throttle channel the listed vehicles map: `RCMAP_THROTTLE` or `RC_MAP_THROTTLE` 3.
const THROTTLE: u8 = 3;

/// The rows whose `when` holds for a listed vehicle with a battery reserve and an active choice:
/// every row but the extra battery instances (all off) and the RC channels other than 3.
fn applying(release: &str) -> Vec<Row> {
    rows_of(release)
        .into_iter()
        .filter(|row| match row.when.as_str() {
            "always" | "battery" | "gcs_judged" => true,
            "battery_instance" => false,
            "rc_channel" => {
                row.name == format!("RC{THROTTLE}_MIN") || row.name == format!("RC{THROTTLE}_MAX")
            }
            other => panic!("an unknown when: {other}"),
        })
        .collect()
}

/// The applying rows a push only reads.
fn read_only(release: &str) -> Vec<Row> {
    applying(release)
        .into_iter()
        .filter(|row| row.kind != "write")
        .collect()
}

// ---------------------------------------------------------------------------------------------
// A vehicle that lists every name of its release's table.

fn release_vehicle(release: &str) -> Vehicle {
    match release {
        "copter-4.5" => {
            let mut vehicle = Vehicle::ardupilot();
            vehicle.version = Some(version(4, 5, 7));
            vehicle
        }
        "copter-4.6" => Vehicle::ardupilot(),
        "copter-4.7" => Vehicle::ardupilot_47(),
        "px4-1.18" => Vehicle::px4(),
        other => panic!("an unknown release: {other}"),
    }
}

/// A value each name holds on a fresh vehicle, of the type the firmware reports, that every
/// judgment passes.
fn default_of(release: &str, name: &str) -> (ParamValue, ParamType) {
    let ardupilot = is_ardupilot(release);
    let channel = |suffix: &str| {
        name.strip_prefix("RC")
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|n| n.parse::<u8>().is_ok())
    };
    let battery = name
        .strip_prefix("BATT")
        .and_then(|rest| rest.split_once('_'))
        .filter(|(n, _)| n.parse::<u8>().is_ok())
        .map(|(_, field)| field);
    if channel("_MIN") {
        return if ardupilot {
            (int(1100), I16)
        } else {
            (real(1000.0), REAL)
        };
    }
    if channel("_MAX") {
        return if ardupilot {
            (int(1900), I16)
        } else {
            (real(2000.0), REAL)
        };
    }
    if let Some(field) = battery {
        return match field {
            "MONITOR" | "FS_LOW_ACT" | "FS_CRT_ACT" | "FS_VOLTSRC" => (int(0), I8),
            "LOW_MAH" | "CRT_MAH" | "LOW_VOLT" | "CRT_VOLT" => (real(0.0), REAL),
            "LOW_TIMER" => (int(10), I32),
            "CAPACITY" => (int(3300), I32),
            "OPTIONS" => (int(0), I32),
            other => panic!("no default for BATTn_{other}"),
        };
    }
    match name {
        "RTL_CLIMB_MIN" => (int(0), I16),
        "RTL_CLIMB_MIN_M" => (real(0.0), REAL),
        "RALLY_TOTAL" | "OA_TYPE" | "FENCE_AUTOENABLE" | "FENCE_TOTAL" => (int(0), I8),
        "WPNAV_RADIUS" => (real(200.0), REAL),
        "WP_RADIUS_M" => (real(2.0), REAL),
        "FENCE_MARGIN" => (real(2.0), REAL),
        "FENCE_ALT_MAX_TP" | "FENCE_ALT_MIN_TP" => (int(1), I8),
        "FENCE_RADIUS" => (real(300.0), REAL),
        "FENCE_ALT_MIN" => (real(-10.0), REAL),
        "FENCE_OPTIONS" => (int(0), I16),
        "FS_THR_VALUE" => (int(975), I16),
        "RCMAP_THROTTLE" => (int(i64::from(THROTTLE)), I8),
        "RC_FS_TIMEOUT" => (real(1.0), REAL),
        // A23: 2 (RTL), since Q27 refuses 0 with a battery reserve.
        "BATT_FS_CRT_ACT" => (int(2), I8),
        "BATT_FS_VOLTSRC" => (int(0), I8),
        "BATT_CRT_VOLT" => (real(0.0), REAL),
        "BATT_LOW_TIMER" => (int(10), I32),
        "BATT_LOW_VOLT" => (real(10.5), REAL),
        "BATT_OPTIONS" => (int(0), I32),
        "NAV_MC_ALT_RAD" => (real(0.8), REAL),
        "RTL_LAND_DELAY" | "GF_MAX_HOR_DIST" | "GF_MAX_VER_DIST" => (real(0.0), REAL),
        "NAV_LTR_LAST_DL" | "RC_MAP_FAILSAFE" | "RC_FAILS_THR" => (int(0), I32),
        "RC_MAP_THROTTLE" => (int(i64::from(THROTTLE)), I32),
        "COM_RC_LOSS_T" => (real(2.0), REAL),
        "COM_FAIL_ACT_T" => (real(5.0), REAL),
        "BAT2_SOURCE" | "BAT3_SOURCE" => (int(-1), I32),
        // A23: the revision 6 rows (Q23 to Q28).
        "AFS_ENABLE" | "TMODE_ENABLE" | "CHUTE_ENABLED" => (int(0), I8),
        "CHUTE_CRT_SINK" => (real(0.0), REAL),
        "BATTA_MONITOR" | "BATTB_MONITOR" | "BATTC_MONITOR" | "BATTD_MONITOR" | "BATTE_MONITOR"
        | "BATTF_MONITOR" | "BATTG_MONITOR" => (int(0), I8),
        "CBRK_SUPPLY_CHK" | "COM_GNSSLOSS_ACT" | "COM_WIND_MAX_ACT" | "COM_ARM_ODID" => {
            (int(0), I32)
        }
        "COM_POS_LOW_ACT" => (int(3), I32),
        other => panic!("no default for {other} in {release}"),
    }
}

/// The release's vehicle with every non-exempt fixture name listed.
fn listing(release: &str) -> Vehicle {
    let mut vehicle = release_vehicle(release);
    for row in rows_of(release) {
        if !vehicle.params.contains_key(&row.name) {
            let (value, ty) = default_of(release, &row.name);
            vehicle.set(&row.name, value, ty);
        }
    }
    if !is_ardupilot(release) {
        // Above the 20 % reserve, so the PX4 order check (T14) passes.
        vehicle.put("BAT_LOW_THR", real(0.30));
    }
    vehicle
}

/// A return altitude, a landing battery reserve and nothing else.
fn reserve(release: &str) -> SafetyProfile {
    let percent = if is_ardupilot(release) { 25 } else { 20 };
    SafetyProfile {
        rtl_alt_m: Some(40.0),
        ..with_battery(percent, ReserveAction::Land)
    }
}

/// The name RC loss always writes, put back to a value the push changes, so the next push writes
/// and runs its after-write hook.
fn unsettle(rig: &Rig) {
    let name = match rig.lock().firmware {
        Firmware::ArduPilot => "FS_THR_ENABLE",
        Firmware::Px4 => "NAV_RCL_ACT",
    };
    rig.lock().put(name, int(0));
}

/// Another value of the same type: bit3 flipped for `FENCE_TYPE`, one more otherwise.
fn changed(name: &str, value: ParamValue) -> ParamValue {
    match value {
        ParamValue::Int(bits) if name == "FENCE_TYPE" => int(bits ^ 0b1000),
        ParamValue::Int(value) => int(value + 1),
        ParamValue::Real(value) => real(value + 1.0),
    }
}

fn number(value: ParamValue) -> f64 {
    match value {
        ParamValue::Int(value) => value as f64,
        ParamValue::Real(value) => f64::from(value),
    }
}

/// The names of the record's `params` and `premises`.
fn recorded(applied: &Value) -> (BTreeMap<String, Value>, BTreeMap<String, Value>) {
    let by_name = |key: &str| {
        applied[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key} in {applied}"))
            .iter()
            .map(|entry| (entry["name"].as_str().unwrap().to_owned(), entry.clone()))
            .collect()
    };
    (by_name("params"), by_name("premises"))
}

fn builtin() -> Suggested {
    Suggested {
        choice: BUILTIN_SUGGESTION,
        source: SuggestedFrom::Builtin,
    }
}

async fn preview(
    rig: &Rig,
    profile: &SafetyProfile,
    mission: Option<&[MissionItem]>,
    fences: &[ops_api::FenceName],
) -> Result<SafetyPreview, ApiError> {
    preview_safety(
        rig.vehicle.as_ref(),
        &rig.turns,
        sysid(S1),
        profile,
        Some(rtl(10)),
        builtin(),
        mission,
        fences,
    )
    .await
    .map_err(ApiError::from)
}

fn above_home(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Relative,
    }
}

/// Takeoff, one waypoint, a return to launch.
fn mission() -> Vec<MissionItem> {
    vec![
        MissionItem::Takeoff {
            alt: above_home(20.0),
        },
        MissionItem::Waypoint {
            at: Some(point(36.351, 127.381)),
            alt: above_home(30.0),
            hold_s: 0.0,
            accept_radius_m: 0.0,
        },
        MissionItem::Rtl,
    ]
}

fn warns(warnings: &[SafetyWarning], wanted: fn(&SafetyWarning) -> bool) -> bool {
    warnings.iter().any(wanted)
}

fn fence_warning(warning: &SafetyWarning) -> bool {
    matches!(warning, SafetyWarning::RtlFenceNotJudged)
}

fn hover_warning(warning: &SafetyWarning) -> bool {
    matches!(warning, SafetyWarning::RtlHoverForever { .. })
}

/// An onboard keep-out polygon another tool uploaded.
fn keep_out() -> FenceShape {
    let vertex = |lat_e7, lon_e7| Vertex { lat_e7, lon_e7 };
    FenceShape::Polygon(FencePolygon {
        kind: FenceKind::Exclusion,
        vertices: vec![
            vertex(363_500_000, 1_273_800_000),
            vertex(363_500_000, 1_273_810_000),
            vertex(363_510_000, 1_273_810_000),
        ],
    })
}

fn as_f64(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("a number: {value}"))
}

// ---------------------------------------------------------------------------------------------
// Q1, Q2: one table per release.

/// Q1.
#[tokio::test]
async fn release_selects_one_table() {
    let ap = Firmware::ArduPilot;
    for (firmware, (major, minor, patch), release) in [
        (ap, (4, 5, 0), Some(Release::Copter45)),
        (ap, (4, 5, 7), Some(Release::Copter45)),
        (ap, (4, 6, 3), Some(Release::Copter46)),
        (ap, (4, 7, 0), Some(Release::Copter47)),
        (ap, (4, 7, 3), Some(Release::Copter47)),
        (ap, (4, 4, 4), None),
        (ap, (4, 8, 0), None),
        (Firmware::Px4, (1, 18, 0), Some(Release::Px4v118)),
        (Firmware::Px4, (1, 18, 2), Some(Release::Px4v118)),
        (Firmware::Px4, (1, 17, 0), None),
    ] {
        assert_eq!(
            Release::of(firmware, version(major, minor, patch)),
            release,
            "{firmware:?} {major}.{minor}.{patch}"
        );
    }
    let ids: Vec<&str> = Release::ALL.iter().map(|release| release.id()).collect();
    assert_eq!(ids, RELEASES);

    // Only the chosen table's names are read: 4.7's FENCE_ALT_MAX_TP on a 4.6 vehicle is not.
    let rig = Rig::ardupilot().await;
    rig.lock().set("FENCE_ALT_MAX_TP", int(1), I8);
    rig.lock().set("RTL_CLIMB_MIN", int(0), I16);
    rig.prepare(&empty(), rtl(10)).await.expect("prepared");
    let reads = rig.lock().reads.clone();
    assert!(!reads.contains(&"FENCE_ALT_MAX_TP".to_owned()), "{reads:?}");
    assert!(reads.contains(&"RTL_CLIMB_MIN".to_owned()), "{reads:?}");

    let rig = Rig::ardupilot_47().await;
    rig.lock().set("FENCE_ALT_MAX_TP", int(1), I8);
    rig.prepare(&empty(), rtl(10)).await.expect("prepared");
    let reads = rig.lock().reads.clone();
    assert!(reads.contains(&"FENCE_ALT_MAX_TP".to_owned()), "{reads:?}");
}

/// Q2.
#[tokio::test]
async fn ardupilot_release_without_table_refused() {
    for (major, minor, patch) in [(4, 4, 4), (4, 8, 0)] {
        let rig = Rig::ardupilot().await;
        rig.lock().version = Some(version(major, minor, patch));
        let error = rig
            .prepare(&reserve("copter-4.6"), rtl(10))
            .await
            .err()
            .expect("no table for the release");
        assert_eq!(code(&error), "safety_firmware_unsupported");
        assert_eq!(error.status().as_u16(), 409);
        assert_eq!(
            params(&error),
            json!({ "firmware": "ardupilot", "version": format!("{major}.{minor}.{patch}") })
        );
        assert!(rig.lock().reads.is_empty(), "only the identity is read");
        assert!(rig.sent().is_empty());
    }
}

// ---------------------------------------------------------------------------------------------
// Q3: the lever.

fn kind_text(kind: Kind) -> (String, u32) {
    match kind {
        Kind::Write => ("write".to_owned(), 0),
        Kind::Premise => ("premise".to_owned(), 0),
        Kind::Bits(mask) => ("bits".to_owned(), mask),
        Kind::FenceStage => ("fence_stage".to_owned(), 0),
        Kind::RallyStage => ("rally_stage".to_owned(), 0),
    }
}

fn when_text(when: When) -> &'static str {
    match when {
        When::Always => "always",
        When::Battery => "battery",
        When::BatteryInstance => "battery_instance",
        When::GcsJudged => "gcs_judged",
        When::RcChannel => "rc_channel",
    }
}

fn missing_text(missing: Missing) -> &'static str {
    match missing {
        Missing::Refuse => "refuse",
        Missing::Skip => "skip",
    }
}

/// Q3.
#[test]
fn premise_table_matches_design() {
    let fixture = fixture();
    let fixture_releases: BTreeSet<&str> = fixture.iter().map(|row| row.release.as_str()).collect();
    let code_releases: BTreeSet<&str> = Release::ALL.iter().map(|release| release.id()).collect();
    assert_eq!(code_releases, fixture_releases, "one table per release");
    for release in Release::ALL {
        let id = release.id();
        let design: BTreeSet<(String, String, u32, String, String)> = fixture
            .iter()
            .filter(|row| row.release == id && row.kind != "exempt")
            .map(|row| {
                (
                    row.name.clone(),
                    row.kind.clone(),
                    row.bits,
                    row.missing.clone(),
                    row.when.clone(),
                )
            })
            .collect();
        let rows = table(release);
        let code: BTreeSet<(String, String, u32, String, String)> = rows
            .iter()
            .map(|row| {
                let (kind, bits) = kind_text(row.kind);
                (
                    row.name.as_str().to_owned(),
                    kind,
                    bits,
                    missing_text(row.missing).to_owned(),
                    when_text(row.when).to_owned(),
                )
            })
            .collect();
        assert_eq!(rows.len(), code.len(), "{id}: no name twice");
        let only_code: Vec<_> = code.difference(&design).collect();
        let only_design: Vec<_> = design.difference(&code).collect();
        assert!(
            only_code.is_empty() && only_design.is_empty(),
            "{id}: only in code {only_code:?}, only in the design {only_design:?}"
        );
        let exempt: Vec<&str> = fixture
            .iter()
            .filter(|row| row.release == id && row.kind == "exempt")
            .map(|row| row.name.as_str())
            .collect();
        for row in &rows {
            let name = row.name.as_str();
            let hit = exempt.iter().find(|exempt| match exempt.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => name == **exempt,
            });
            assert!(hit.is_none(), "{id}: {name} is exempt as {hit:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Q4 to Q12: every premise read, recorded, compared.

/// Q4.
#[tokio::test]
async fn every_listed_premise_is_recorded() {
    for release in RELEASES {
        let rig = Rig::new(listing(release)).await;
        let pushed = rig
            .push(&reserve(release), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: the push lands: {error:?}"));
        let applied = serde_json::to_value(pushed.applied()).unwrap();
        let (written, premises) = recorded(&applied);
        for row in applying(release) {
            let held = rig.held(&row.name);
            match row.kind.as_str() {
                "write" => assert!(written.contains_key(&row.name), "{release}: {}", row.name),
                "bits" => {
                    let entry = written
                        .get(&row.name)
                        .unwrap_or_else(|| panic!("{release}: {} recorded", row.name));
                    assert_eq!(
                        entry["compared"],
                        json!({ "kind": "bits", "owned": 0, "recorded": row.bits }),
                        "{release}: {}",
                        row.name
                    );
                }
                _ => {
                    let entry = premises
                        .get(&row.name)
                        .unwrap_or_else(|| panic!("{release}: {} is a premise", row.name));
                    assert_eq!(
                        as_f64(&entry["value"]["value"]),
                        number(held),
                        "{release}: {}",
                        row.name
                    );
                }
            }
        }
        let reads = rig.lock().reads.clone();
        for row in rows_of(release) {
            let other_channel = row.when == "rc_channel"
                && !applying(release)
                    .iter()
                    .any(|applies| applies.name == row.name);
            if row.when == "battery_instance" || other_channel {
                assert!(
                    !written.contains_key(&row.name) && !premises.contains_key(&row.name),
                    "{release}: {} is not compared",
                    row.name
                );
                assert!(
                    !reads.contains(&row.name),
                    "{release}: {} is not read",
                    row.name
                );
            }
        }
    }
}

/// Q5, Q12, Q14, Q17, Q19, M9: every premise changed on its own, for every release.
#[tokio::test]
async fn every_premise_change_refuses() {
    for release in RELEASES {
        let profile = reserve(release);
        let rig = Rig::new(listing(release)).await;
        let compared: Vec<Row> = read_only(release)
            .into_iter()
            .filter(|row| row.kind != "rally_stage")
            .collect();
        assert!(compared.len() >= 24, "{release}: {}", compared.len());

        // Between prepare and the final read-back: not verified, no record.
        for row in &compared {
            unsettle(&rig);
            let held = rig.held(&row.name);
            let name_ = row.name.clone();
            rig.lock().on(Stage::AfterWrites, move |vehicle| {
                vehicle.put(&name_, changed(&name_, held));
            });
            let error = rig
                .push(&profile, rtl(10))
                .await
                .err()
                .unwrap_or_else(|| panic!("{release}: a change of {} is caught", row.name));
            assert_eq!(
                code(&error),
                "safety_not_verified",
                "{release}: {}",
                row.name
            );
            assert_eq!(params(&error)["item"], json!(row.name), "{release}");
            assert!(rig.record().await.is_none(), "{release}: {}", row.name);
            rig.lock().put(&row.name, held);
        }

        // After the push: the start check refuses, for good.
        rig.push(&profile, rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: the push lands: {error:?}"));
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
        for row in read_only(release) {
            let held = rig.held(&row.name);
            rig.lock().put(&row.name, changed(&row.name, held));
            assert_eq!(
                rig.verify(Reuse::Fresh).await,
                Err(UnverifiedCause::Differs {
                    name: name(&row.name)
                }),
                "{release}: {}",
                row.name
            );
            rig.lock().put(&row.name, held);
        }
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
    }
}

/// Q6.
#[tokio::test]
async fn unlisted_premise_is_skipped() {
    // 4.5 has no FENCE_AUTOENABLE, and this board lists no OA_TYPE: neither is read or recorded.
    let mut vehicle = listing("copter-4.5");
    vehicle.params.remove("OA_TYPE");
    vehicle.params.remove("RTL_CLIMB_MIN");
    let rig = Rig::new(vehicle).await;
    let pushed = rig
        .push(&reserve("copter-4.5"), rtl(10))
        .await
        .expect("passes");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (written, premises) = recorded(&applied);
    let reads = rig.lock().reads.clone();
    for absent in ["FENCE_AUTOENABLE", "OA_TYPE", "RTL_CLIMB_MIN"] {
        assert!(!reads.contains(&absent.to_owned()), "{absent} is not read");
        assert!(!written.contains_key(absent) && !premises.contains_key(absent));
    }
    assert!(premises.contains_key("RTL_CONE_SLOPE"));

    // A PX4 board without the skip name NAV_MC_ALT_RAD passes.
    let mut vehicle = listing("px4-1.18");
    vehicle.params.remove("NAV_MC_ALT_RAD");
    let rig = Rig::new(vehicle).await;
    rig.push(&reserve("px4-1.18"), rtl(10))
        .await
        .expect("passes");

    // A refuse name that is not listed is missing, before any write.
    for absent in ["RTL_MIN_DIST", "NAV_ACC_RAD"] {
        let mut vehicle = listing("px4-1.18");
        vehicle.params.remove(absent);
        let rig = Rig::new(vehicle).await;
        let error = rig
            .push(&reserve("px4-1.18"), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{absent} missing refuses"));
        assert_eq!(code(&error), "safety_param_missing");
        assert_eq!(params(&error)["names"], json!([absent]));
        assert!(rig.sent().is_empty());
    }
}

/// Q7, Q16.
#[tokio::test]
async fn premise_outside_allowlist_refused() {
    async fn refused(rig: &Rig, profile: &SafetyProfile, param: &str, value: f64) {
        let error = rig
            .prepare(profile, rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{param} {value} refuses"));
        assert_eq!(code(&error), "safety_param_unsupported", "{param}");
        assert_eq!(error.status().as_u16(), 409);
        assert_eq!(params(&error)["param"], json!(param));
        assert_eq!(as_f64(&params(&error)["value"]), value);
        assert!(rig.sent().is_empty());
        let error = preview(rig, profile, None, &[])
            .await
            .err()
            .unwrap_or_else(|| panic!("the preview refuses {param} too"));
        assert_eq!(code(&error), "safety_param_unsupported", "{param}");
    }

    let ap = reserve("copter-4.6");
    let rig = Rig::new(listing("copter-4.6")).await;
    rig.lock().put("OA_TYPE", int(1));
    refused(&rig, &ap, "OA_TYPE", 1.0).await;

    // A24 (Q27, decision 19): no action, BRAKE and Terminate are refused.
    for action in [0, 5, 7, 8] {
        let rig = Rig::new(listing("copter-4.6")).await;
        rig.lock().put("BATT_FS_CRT_ACT", int(action));
        refused(&rig, &ap, "BATT_FS_CRT_ACT", action as f64).await;
    }
    // Without a battery reserve the battery names are not judged.
    let rig = Rig::new(listing("copter-4.6")).await;
    rig.lock().put("BATT_FS_CRT_ACT", int(5));
    rig.prepare(&with_rtl_alt(40.0), rtl(10))
        .await
        .expect("no battery reserve, no battery judgment");
    // A second battery that is on is judged too; 2 (RTL) passes.
    let rig = Rig::new(listing("copter-4.6")).await;
    rig.lock().put("BATT2_MONITOR", int(4));
    rig.lock().put("BATT2_FS_LOW_ACT", int(5));
    refused(&rig, &ap, "BATT2_FS_LOW_ACT", 5.0).await;
    let rig = Rig::new(listing("copter-4.6")).await;
    rig.lock().put("BATT2_MONITOR", int(4));
    rig.lock().put("BATT2_FS_CRT_ACT", int(2));
    rig.prepare(&ap, rtl(10)).await.expect("2 is allowed");

    let px4 = reserve("px4-1.18");
    let rig = Rig::new(listing("px4-1.18")).await;
    rig.lock().put("NAV_LTR_LAST_DL", int(1));
    refused(&rig, &px4, "NAV_LTR_LAST_DL", 1.0).await;

    // Q16: GF_ACTION 4 (Terminate) read, with no fence stage to replace it.
    let rig = Rig::new(listing("px4-1.18")).await;
    rig.lock().put("GF_ACTION", int(4));
    refused(&rig, &px4, "GF_ACTION", 4.0).await;
    // A fence stage writes its own action, never 4.
    let rig = Rig::new(listing("px4-1.18")).await;
    rig.lock().put("GF_ACTION", int(4));
    let staged = SafetyProfile {
        fence_action: Some(FenceAction::Rtl),
        ..px4.clone()
    };
    rig.prepare_for(&staged, rtl(10), None, &[fence("north")])
        .await
        .expect("the stage's action is the effective one");

    // A hovering return is not this refusal (section 2.12).
    let rig = Rig::new(listing("px4-1.18")).await;
    rig.lock().put("RTL_LAND_DELAY", real(-1.0));
    rig.prepare(&px4, rtl(10))
        .await
        .expect("RTL_LAND_DELAY below 0 warns, with a landing battery action");
}

/// Q8.
#[tokio::test]
async fn extra_battery_instances_are_premises() {
    let release = "copter-4.6";
    let mut vehicle = listing(release);
    vehicle.put("BATT2_MONITOR", int(4));
    vehicle.put("BATT2_LOW_MAH", real(400.0));
    let rig = Rig::new(vehicle).await;
    let pushed = rig.push(&reserve(release), rtl(10)).await.expect("lands");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    let reads = rig.lock().reads.clone();
    for row in rows_of(release) {
        if row.when != "battery_instance" {
            continue;
        }
        if row.name.starts_with("BATT2_") {
            assert!(premises.contains_key(&row.name), "{} recorded", row.name);
        } else {
            assert!(
                !reads.contains(&row.name),
                "{} of an off battery is not read",
                row.name
            );
            assert!(!premises.contains_key(&row.name));
        }
    }
    for monitor in (2..=9).map(|n| format!("BATT{n}_MONITOR")) {
        assert!(premises.contains_key(&monitor), "{monitor} recorded");
    }
    rig.lock().put("BATT2_LOW_MAH", real(300.0));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("BATT2_LOW_MAH")
        })
    );
    rig.lock().put("BATT2_LOW_MAH", real(400.0));
    rig.lock().put("BATT3_MONITOR", int(4));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("BATT3_MONITOR")
        })
    );
}

/// Q9.
#[tokio::test]
async fn battery_premises_only_with_reserve() {
    for release in RELEASES {
        let rig = Rig::new(listing(release)).await;
        let pushed = rig
            .push(&with_rtl_alt(40.0), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: lands: {error:?}"));
        let applied = serde_json::to_value(pushed.applied()).unwrap();
        let (written, premises) = recorded(&applied);
        let battery: Vec<Row> = rows_of(release)
            .into_iter()
            .filter(|row| row.when == "battery" || row.when == "battery_instance")
            .collect();
        for row in &battery {
            assert!(
                !written.contains_key(&row.name) && !premises.contains_key(&row.name),
                "{release}: {} is not compared without a reserve",
                row.name
            );
        }
        for row in battery.iter().filter(|row| row.kind != "write") {
            let held = rig.held(&row.name);
            rig.lock().put(&row.name, changed(&row.name, held));
        }
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
        let shown = preview(&rig, &with_rtl_alt(40.0), None, &[])
            .await
            .expect("previewed");
        assert!(!shown.current.battery.is_empty(), "{release}: still shown");
    }
}

/// Q10.
#[tokio::test]
async fn fence_stage_names_sealed_at_readback() {
    let release = "copter-4.6";
    let profile = SafetyProfile {
        fence_action: Some(FenceAction::Rtl),
        ..reserve(release)
    };
    let rig = Rig::new(listing(release)).await;
    // G2-17's upload turns the fence on, sets its action and counts the points.
    rig.lock().on(Stage::FenceUpload, |vehicle| {
        vehicle.put("FENCE_ENABLE", int(1));
        vehicle.put("FENCE_ACTION", int(1));
        vehicle.put("FENCE_TOTAL", int(5));
    });
    let pushed = rig
        .push_for(&profile, rtl(10), None, &[fence("north")], &[])
        .await
        .expect("the stage's own writes are not compared with prepare");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    for (sealed, value) in [
        ("FENCE_ENABLE", 1.0),
        ("FENCE_ACTION", 1.0),
        ("FENCE_TOTAL", 5.0),
    ] {
        let entry = premises
            .get(sealed)
            .unwrap_or_else(|| panic!("{sealed} sealed"));
        assert_eq!(as_f64(&entry["value"]["value"]), value, "{sealed}");
    }
    for sealed in ["FENCE_ENABLE", "FENCE_ACTION", "FENCE_TOTAL"] {
        let held = rig.held(sealed);
        rig.lock().put(sealed, changed(sealed, held));
        assert_eq!(
            rig.verify(Reuse::Fresh).await,
            Err(UnverifiedCause::Differs { name: name(sealed) }),
            "{sealed}"
        );
        rig.lock().put(sealed, held);
    }

    let release = "px4-1.18";
    let profile = SafetyProfile {
        fence_action: Some(FenceAction::Rtl),
        ..reserve(release)
    };
    let rig = Rig::new(listing(release)).await;
    rig.lock().on(Stage::FenceUpload, |vehicle| {
        vehicle.put("GF_ACTION", int(3));
    });
    let pushed = rig
        .push_for(&profile, rtl(10), None, &[fence("north")], &[])
        .await
        .expect("lands");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    assert_eq!(as_f64(&premises["GF_ACTION"]["value"]["value"]), 3.0);
    rig.lock().put("GF_ACTION", int(2));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("GF_ACTION")
        })
    );
}

/// Q11.
#[tokio::test]
async fn rally_total_sealed_at_readback() {
    let release = "copter-4.6";
    let profile = SafetyProfile {
        rally: vec![rally(36.36, 127.39, 40.0), rally(36.37, 127.40, 40.0)],
        ..reserve(release)
    };
    let rig = Rig::new(listing(release)).await;
    rig.lock().on(Stage::RallyUpload, |vehicle| {
        vehicle.put("RALLY_TOTAL", int(2));
    });
    let pushed = rig
        .push(&profile, rtl(10))
        .await
        .expect("the rally stage sets RALLY_TOTAL itself");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    assert_eq!(as_f64(&premises["RALLY_TOTAL"]["value"]["value"]), 2.0);
    rig.lock().put("RALLY_TOTAL", int(3));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("RALLY_TOTAL")
        })
    );

    // Without rally points of its own the push still seals what it read back.
    let rig = Rig::new(listing(release)).await;
    let pushed = rig.push(&reserve(release), rtl(10)).await.expect("lands");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    assert_eq!(as_f64(&premises["RALLY_TOTAL"]["value"]["value"]), 0.0);
}

// ---------------------------------------------------------------------------------------------
// Q13: twenty reads at once, a sliding window.

/// Answers each name once it is let through, and counts the reads in flight.
#[derive(Default)]
struct Window {
    asked: Mutex<Vec<String>>,
    gates: Mutex<BTreeMap<String, watch::Sender<bool>>>,
    flying: Mutex<(usize, usize)>,
}

impl Window {
    fn gate(&self, name: &str) -> watch::Receiver<bool> {
        self.gates
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| watch::Sender::new(false))
            .subscribe()
    }

    fn release(&self, name: &str) {
        let _ = self.gate(name);
        self.gates.lock().unwrap()[name].send_replace(true);
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl SafetyReader for Window {
    fn identity(&self, _sysid: Sysid) -> Option<VehicleIdentity> {
        None
    }

    fn read_param(
        &self,
        _sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let mut gate = self.gate(name.as_str());
        self.asked.lock().unwrap().push(name.as_str().to_owned());
        {
            let mut flying = self.flying.lock().unwrap();
            flying.0 += 1;
            flying.1 = flying.1.max(flying.0);
        }
        Box::pin(async move {
            let _ = gate.wait_for(|open| *open).await;
            self.flying.lock().unwrap().0 -= 1;
            Ok(ParamReading {
                name,
                value: int(1),
                ty: U8,
                index: 0,
                count: 1,
            })
        })
    }

    fn battery_remaining_reported(&self, _sysid: Sysid) -> bool {
        true
    }

    fn download_rally(&self, _sysid: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>> {
        unreachable!("only parameter reads")
    }

    fn download_fence(&self, _sysid: Sysid) -> BoxFuture<'_, Result<FenceSet, MissionError>> {
        unreachable!("only parameter reads")
    }
}

/// Q13.
#[tokio::test]
async fn reads_ask_at_most_twenty_at_once() {
    assert_eq!(READ_BURST, 20);
    let window = Arc::new(Window::default());
    let names: Vec<ParamName> = (0..25).map(|n| name(&format!("P{n:02}"))).collect();
    let reading = tokio::spawn({
        let window = Arc::clone(&window);
        let names = names.clone();
        async move { read_names(window.as_ref(), sysid(S1), &names, None).await }
    });
    settle().await;
    assert_eq!(
        window.asked().len(),
        20,
        "twenty at once: {:?}",
        window.asked()
    );

    // One answer lets the 21st go out at once, before the other nineteen answer.
    let first = window.asked()[0].clone();
    window.release(&first);
    settle().await;
    assert_eq!(window.asked().len(), 21, "a window, not chunks");

    for name_ in &names {
        window.release(name_.as_str());
        settle().await;
    }
    let read = reading.await.unwrap().expect("every name read");
    assert_eq!(read.0.len(), 25);
    assert!(window.flying.lock().unwrap().1 <= READ_BURST);
}

// ---------------------------------------------------------------------------------------------
// Q20, Q21: the channel the RC-loss threshold is compared on.

/// Q20, Q21.
#[tokio::test]
async fn rc_threshold_channel_is_a_premise() {
    // ArduPilot: RCMAP_THROTTLE picks the channel.
    let rig = Rig::new(listing("copter-4.6")).await;
    let pushed = rig
        .push(&reserve("copter-4.6"), rtl(10))
        .await
        .expect("lands");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    for premise in ["RCMAP_THROTTLE", "RC3_MIN", "RC3_MAX"] {
        assert!(premises.contains_key(premise), "{premise} recorded");
    }
    assert!(!premises.contains_key("RC1_MIN"));
    assert!(!rig.lock().reads.contains(&"RC1_MIN".to_owned()));
    for changed_ in ["RC3_MIN", "RCMAP_THROTTLE"] {
        let held = rig.held(changed_);
        rig.lock().put(changed_, changed(changed_, held));
        assert_eq!(
            rig.verify(Reuse::Fresh).await,
            Err(UnverifiedCause::Differs {
                name: name(changed_)
            })
        );
        rig.lock().put(changed_, held);
    }

    // A channel out of range: only the map is compared.
    let rig = Rig::new(listing("copter-4.6")).await;
    rig.lock().put("RCMAP_THROTTLE", int(17));
    let pushed = rig
        .push(&reserve("copter-4.6"), rtl(10))
        .await
        .expect("lands");
    let applied = serde_json::to_value(pushed.applied()).unwrap();
    let (_, premises) = recorded(&applied);
    assert!(premises.contains_key("RCMAP_THROTTLE"));
    assert!(
        !premises
            .keys()
            .any(|name_| name_.starts_with("RC1") && name_.ends_with("_MIN"))
    );

    // PX4: RC_MAP_FAILSAFE picks the channel when above 0, RC_MAP_THROTTLE otherwise.
    for (failsafe, throttle, channel) in [(0, 3, Some(3)), (5, 3, Some(5)), (0, 0, None)] {
        let rig = Rig::new(listing("px4-1.18")).await;
        rig.lock().put("RC_MAP_FAILSAFE", int(failsafe));
        rig.lock().put("RC_MAP_THROTTLE", int(throttle));
        let pushed = rig
            .push(&reserve("px4-1.18"), rtl(10))
            .await
            .expect("lands");
        let applied = serde_json::to_value(pushed.applied()).unwrap();
        let (_, premises) = recorded(&applied);
        assert!(premises.contains_key("RC_MAP_FAILSAFE"));
        assert!(premises.contains_key("RC_MAP_THROTTLE"));
        let channels: Vec<&String> = premises
            .keys()
            .filter(|name_| {
                name_.starts_with("RC")
                    && (name_.ends_with("_MIN") || name_.ends_with("_MAX"))
                    && name_[2..name_.len() - 4].parse::<u8>().is_ok()
            })
            .collect();
        match channel {
            Some(n) => assert_eq!(
                channels,
                vec![&format!("RC{n}_MAX"), &format!("RC{n}_MIN")],
                "failsafe {failsafe}, throttle {throttle}"
            ),
            None => assert!(channels.is_empty(), "{channels:?}"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// L4e.

/// L4e.
#[tokio::test]
async fn fence_alt_frame_must_be_home() {
    let release = "copter-4.7";
    let capped = |vehicle: &mut Vehicle, frame: i64| {
        vehicle.put("FENCE_ENABLE", int(1));
        vehicle.put("FENCE_TYPE", int(0b011));
        vehicle.put("FENCE_ALT_MAX_TP", int(frame));
    };
    for frame in [0, 2, 3] {
        let rig = Rig::new(listing(release)).await;
        capped(&mut rig.lock(), frame);
        let error = rig
            .prepare(&reserve(release), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("FENCE_ALT_MAX_TP {frame} refuses"));
        assert_eq!(code(&error), "safety_param_unsupported");
        assert_eq!(params(&error)["param"], json!("FENCE_ALT_MAX_TP"));
        assert_eq!(as_f64(&params(&error)["value"]), frame as f64);
        assert!(rig.sent().is_empty());
    }
    let rig = Rig::new(listing(release)).await;
    capped(&mut rig.lock(), 1);
    rig.prepare(&reserve(release), rtl(10))
        .await
        .expect("above home is the model");

    // No cap in force: an off fence, or no altitude bit. The frame is then only compared.
    let rig = Rig::new(listing(release)).await;
    rig.lock().put("FENCE_ALT_MAX_TP", int(0));
    rig.push(&reserve(release), rtl(10))
        .await
        .expect("an off fence caps nothing");
    rig.lock().put("FENCE_ALT_MAX_TP", int(1));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("FENCE_ALT_MAX_TP")
        })
    );
    let rig = Rig::new(listing(release)).await;
    capped(&mut rig.lock(), 0);
    rig.lock().put("FENCE_TYPE", int(0b010));
    rig.prepare(&reserve(release), rtl(10))
        .await
        .expect("no altitude bit, no cap");
}

// ---------------------------------------------------------------------------------------------
// L10a to L11f: the PX4 return.

const HOME: PlanPoint = PlanPoint {
    lat_deg: 37.5,
    lon_deg: 127.44,
};

fn waypoint(id: &str, lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    step(
        id,
        json!({ "kind": "waypoint", "at": { "lat_deg": lat, "lon_deg": lon },
                "alt": { "m": m, "frame": frame }, "hold_s": 0, "accept_radius_m": 0 }),
    )
}

/// A 300 m plateau around home, a 200 m valley east of 127.46E, and a ridge 330 m high in the
/// valley at 37.50N 127.48E.
fn plateau_and_valley(p: LonLat) -> f32 {
    let base = if p.lon <= 127.45 {
        300.0
    } else if p.lon >= 127.46 {
        200.0
    } else {
        300.0 - (p.lon - 127.45) / 0.01 * 100.0
    };
    let d = ((p.lat - 37.50) / 0.002).powi(2) + ((p.lon - 127.48) / 0.002).powi(2);
    (base + 130.0 * (-d).exp()) as f32
}

/// North over the plateau, east into the valley, down to 280 m at B, around the ridge by C, and
/// to the landing waypoint L: the return from B straight to L crosses the ridge.
fn valley_head(landing: (f64, &str)) -> Vec<Value> {
    vec![
        step(
            "takeoff",
            json!({ "kind": "takeoff", "alt": { "m": 30.0, "frame": "relative" } }),
        ),
        waypoint("a", 37.52, 127.44, 330.0, "amsl"),
        waypoint("a2", 37.52, 127.465, 330.0, "amsl"),
        waypoint("b", 37.52, 127.48, 280.0, "amsl"),
        waypoint("c", 37.50, 127.50, 270.0, "amsl"),
        waypoint("l", 37.48, 127.48, landing.0, landing.1),
    ]
}

/// L10a, L10b, L10c.
#[tokio::test]
async fn px4_landing_destination_is_lower_of_land_and_home() {
    let world = world(1200, plateau_and_valley);
    let px4 = || async {
        let rig = Rig::px4().await;
        rig.lock().put("RTL_TYPE", int(1));
        rig.lock().put("RTL_RETURN_ALT", real(60.0));
        rig.lock().put("RTL_CONE_ANG", int(0));
        rig
    };

    // L10a, L10b: a landing at 250 m above sea level, below the 300 m home.
    let head = valley_head((250.0, "amsl"));
    let mission = items(&head, "land");
    let followed = flown(
        &world,
        &world_plan(&head, "land"),
        Firmware::Px4,
        HOME,
        300.0,
    )
    .await;
    let rig = px4().await;
    let plan_ = rig
        .prepare_for(&empty(), rtl(10), Some(&mission), &[])
        .await
        .expect("prepared");
    let landing = plan_
        .effective
        .targets
        .candidates
        .iter()
        .find(|target| matches!(target.kind, TargetKind::MissionLanding { .. }))
        .copied()
        .expect("RTL_TYPE 1 adds the landing");
    let TargetKind::MissionLanding { step: landing_step } = landing.kind else {
        unreachable!()
    };
    assert_eq!(
        landing.landing,
        Some(PlanAltitude {
            m: 250.0,
            frame: AltitudeFrame::Amsl
        }),
        "the landing carries the altitude and frame it lands at"
    );
    let errors = judge_returns(&followed, &plan_.effective, &world.terrain)
        .await
        .expect_err("the return to the lower landing flies at 310 m, under the 330 m ridge");
    let named: Vec<&str> = errors
        .iter()
        .filter(|issue| issue.code == PlanIssueCode::RtlBelowTerrain)
        .filter_map(|issue| issue.params["target"].as_str())
        .collect();
    assert!(
        named.contains(&format!("landing[{landing_step}]").as_str()),
        "{errors:?}"
    );
    drop(plan_);

    // L10c: a landing 30 m above home is above it, so home is the destination, as before.
    let head = valley_head((30.0, "relative"));
    let mission = items(&head, "land");
    let followed = flown(
        &world,
        &world_plan(&head, "land"),
        Firmware::Px4,
        HOME,
        300.0,
    )
    .await;
    let rig = px4().await;
    let plan_ = rig
        .prepare_for(&empty(), rtl(10), Some(&mission), &[])
        .await
        .expect("prepared");
    assert!(plan_.effective.targets.candidates.iter().any(|target| {
        matches!(target.kind, TargetKind::MissionLanding { .. })
            && target.landing == Some(above_home(30.0))
    }));
    assert!(
        judge_returns(&followed, &plan_.effective, &world.terrain)
            .await
            .is_ok(),
        "home at 300 m: every return flies at 360 m"
    );
}

fn cone(half_angle_deg: f64, min_dist_m: f64, acc_rad_m: f64) -> Option<Px4Cone> {
    Some(Px4Cone {
        half_angle_deg,
        min_dist_m,
        acc_rad_m,
    })
}

fn close(got: f64, wanted: f64) -> bool {
    (got - wanted).abs() < 1e-6
}

/// L11a to L11f: destination 100 m, `RTL_RETURN_ALT` 60 m.
#[tokio::test]
async fn px4_return_altitude_formula() {
    let at = |cone: Option<Px4Cone>, start: f64, distance: f64| {
        px4_return_amsl(cone, 60.0, 100.0, start, distance)
    };
    let cases: [(&str, Option<Px4Cone>, f64, f64, f64); 15] = [
        // L11a: no cone.
        ("L11a", None, 105.0, 500.0, 160.0),
        ("L11a", None, 170.0, 500.0, 170.0),
        // L11b: the defaults.
        ("L11b", cone(45.0, 10.0, 10.0), 105.0, 5.0, 110.0),
        ("L11b", cone(45.0, 10.0, 10.0), 105.0, 10.0, 120.0),
        ("L11b", cone(45.0, 10.0, 10.0), 105.0, 10.5, 160.0),
        ("L11b", cone(45.0, 10.0, 10.0), 105.0, 500.0, 160.0),
        // L11c: RTL_MIN_DIST 2000.
        ("L11c", cone(45.0, 2000.0, 10.0), 105.0, 15.0, 120.0),
        ("L11c", cone(45.0, 2000.0, 10.0), 105.0, 30.0, 130.0),
        ("L11c", cone(45.0, 2000.0, 10.0), 105.0, 100.0, 160.0),
        // L11d: a steep cone, and 90 degrees bound to 89.
        (
            "L11d",
            cone(80.0, 2000.0, 10.0),
            105.0,
            300.0,
            100.0 + 300.0 / 80f64.to_radians().tan(),
        ),
        ("L11d", cone(89.0, 2000.0, 10.0), 105.0, 300.0, 120.0),
        // L11e: NAV_ACC_RAD 2.
        ("L11e", cone(45.0, 2000.0, 2.0), 105.0, 15.0, 115.0),
        // L11f: a start above destination + R.
        ("L11f", cone(45.0, 10.0, 10.0), 170.0, 500.0, 170.0),
        ("L11f", cone(45.0, 10.0, 200.0), 170.0, 150.0, 160.0),
        ("L11f", None, 170.0, 150.0, 170.0),
    ];
    for (row, cone_, start, distance, wanted) in cases {
        let got = at(cone_, start, distance);
        assert!(
            close(got, wanted),
            "{row}: {cone_:?}, start {start}, distance {distance}: {got} != {wanted}"
        );
    }
    assert!(
        (at(cone(80.0, 2000.0, 10.0), 105.0, 300.0) - 152.898_094).abs() < 1e-6,
        "L11d: 152.898094"
    );

    // The model prepare builds: no cone at RTL_CONE_ANG 0 or below (rtl.cpp:603), 90 bound to 89,
    // RTL_MIN_DIST and NAV_ACC_RAD as read.
    for (angle, wanted) in [
        (0, None),
        (-5, None),
        (45, cone(45.0, 10.0, 10.0)),
        (90, cone(89.0, 10.0, 10.0)),
    ] {
        let rig = Rig::px4().await;
        rig.lock().put("RTL_CONE_ANG", int(angle));
        let plan_ = rig.prepare(&empty(), rtl(10)).await.expect("prepared");
        match plan_.effective.returns {
            ReturnModel::Px4 { cone, .. } => assert_eq!(cone, wanted, "RTL_CONE_ANG {angle}"),
            ReturnModel::ArduPilot { .. } => panic!("a PX4 model"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// H1 to H8: the fence a return may meet.

/// H1, H2.
#[tokio::test]
async fn rtl_fence_warning_when_fence_can_act() {
    let items = mission();
    let staged = |action| SafetyProfile {
        fence_action: Some(action),
        ..empty()
    };
    // (setup, profile, fence stage, warns)
    type Setup = fn(&mut Vehicle);
    let cases: [(&str, Setup, SafetyProfile, bool); 8] = [
        (
            "enabled, circle, RTL",
            |v| v.put("FENCE_ENABLE", int(1)),
            empty(),
            true,
        ),
        (
            "enabled, floor bit",
            |v| {
                v.put("FENCE_ENABLE", int(1));
                v.put("FENCE_TYPE", int(0b1001));
            },
            empty(),
            true,
        ),
        (
            "auto-enable on takeoff",
            |v| v.set("FENCE_AUTOENABLE", int(1), I8),
            empty(),
            true,
        ),
        ("off and cannot turn on", |_| {}, empty(), false),
        (
            "altitude bit only",
            |v| {
                v.put("FENCE_ENABLE", int(1));
                v.put("FENCE_TYPE", int(0b001));
            },
            empty(),
            false,
        ),
        (
            "action 0 only reports",
            |v| {
                v.put("FENCE_ENABLE", int(1));
                v.put("FENCE_ACTION", int(0));
            },
            empty(),
            false,
        ),
        (
            "stage that only reports",
            |_| {},
            staged(FenceAction::Report),
            false,
        ),
        (
            "stage counts as a polygon",
            |v| v.put("FENCE_TYPE", int(0b001)),
            staged(FenceAction::Rtl),
            true,
        ),
    ];
    for (case, setup, profile, warns_) in cases {
        let rig = Rig::ardupilot().await;
        setup(&mut rig.lock());
        let fences: Vec<_> = if profile.fence_action.is_some() {
            vec![fence("north")]
        } else {
            Vec::new()
        };
        let plan_ = rig
            .prepare_for(&profile, rtl(10), Some(&items), &fences)
            .await
            .unwrap_or_else(|error| panic!("{case}: prepared: {error:?}"));
        assert_eq!(warns(&plan_.warnings, fence_warning), warns_, "{case}");
    }
}

/// H3, H4.
#[tokio::test]
async fn px4_rtl_fence_warning_follows_geofence() {
    let items = mission();
    type Setup = fn(&mut Vehicle);
    // (case, setup, fence stage, warns, fence downloads). G4-37: a fence that can act with no
    // stage is downloaded once to be judged.
    let cases: [(&str, Setup, Option<FenceAction>, bool, usize); 9] = [
        (
            "horizontal limit, Hold",
            |v| v.set("GF_MAX_HOR_DIST", real(500.0), REAL),
            None,
            true,
            1,
        ),
        (
            "vertical limit, Hold",
            |v| v.set("GF_MAX_VER_DIST", real(120.0), REAL),
            None,
            true,
            1,
        ),
        (
            "warning only",
            |v| {
                v.put("GF_ACTION", int(1));
                v.set("GF_MAX_HOR_DIST", real(500.0), REAL);
            },
            None,
            false,
            0,
        ),
        (
            "no action",
            |v| {
                v.put("GF_ACTION", int(0));
                v.set("GF_MAX_HOR_DIST", real(500.0), REAL);
            },
            None,
            false,
            0,
        ),
        ("no limit, no onboard fence", |_| {}, None, false, 1),
        (
            "an onboard fence",
            |v| v.onboard = Some(fence_set(vec![keep_out()], 1)),
            None,
            true,
            1,
        ),
        (
            "the fence check fails",
            |v| {
                v.set("GF_MAX_HOR_DIST", real(0.0), REAL);
                v.set("GF_MAX_VER_DIST", real(0.0), REAL);
                v.fence_download_fault = Some(MissionError::Busy);
            },
            None,
            true,
            1,
        ),
        (
            "stage that only warns",
            |v| v.set("GF_MAX_HOR_DIST", real(500.0), REAL),
            Some(FenceAction::Report),
            false,
            0,
        ),
        ("stage with RTL", |_| {}, Some(FenceAction::Rtl), true, 0),
    ];
    for (case, setup, action, warns_, asks) in cases {
        let rig = Rig::px4().await;
        setup(&mut rig.lock());
        let profile = SafetyProfile {
            fence_action: action,
            ..empty()
        };
        let fences: Vec<_> = if action.is_some() {
            vec![fence("north")]
        } else {
            Vec::new()
        };
        let plan_ = rig
            .prepare_for(&profile, rtl(10), Some(&items), &fences)
            .await
            .unwrap_or_else(|error| panic!("{case}: prepared: {error:?}"));
        assert_eq!(warns(&plan_.warnings, fence_warning), warns_, "{case}");
        assert_eq!(rig.lock().fence_downloads, asks, "{case}: fence downloads");
    }
}

/// H5.
#[tokio::test]
async fn rtl_fence_warning_needs_ack() {
    let items = mission();
    let rig = Rig::ardupilot().await;
    rig.lock().put("FENCE_ENABLE", int(1));
    let error = rig
        .push_for(&empty(), rtl(10), Some(&items), &[], &[])
        .await
        .err()
        .expect("the warning needs an ack");
    assert_eq!(code(&error), "warning_ack_required");
    assert_eq!(error.status().as_u16(), 422);
    assert_eq!(params(&error)["warnings"], json!(["rtl_fence_not_judged"]));
    assert!(rig.sent().is_empty());
    let pushed = rig
        .push_for(
            &empty(),
            rtl(10),
            Some(&items),
            &[],
            &[AckWarning::RtlFenceNotJudged],
        )
        .await
        .expect("acknowledged");
    assert!(warns(&pushed.applied().warnings, fence_warning));

    let rig = Rig::ardupilot().await;
    let error = rig
        .push_for(
            &empty(),
            rtl(10),
            Some(&items),
            &[],
            &[AckWarning::RtlFenceNotJudged],
        )
        .await
        .err()
        .expect("an ack with no warning");
    assert_eq!(code(&error), "warning_ack_unexpected");
    assert_eq!(params(&error)["warnings"], json!(["rtl_fence_not_judged"]));
    assert!(rig.sent().is_empty());
}

/// H6.
#[tokio::test]
async fn safety_only_push_never_warns_rtl_fence() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FENCE_ENABLE", int(1));
    let plan_ = rig.prepare(&empty(), rtl(10)).await.expect("prepared");
    assert!(!warns(&plan_.warnings, fence_warning));
    drop(plan_);
    let shown = preview(&rig, &empty(), None, &[]).await.expect("previewed");
    assert!(!shown.warnings.iter().any(|w| fence_warning(&w.warning)));

    let rig = Rig::px4().await;
    rig.lock().onboard = Some(fence_set(vec![keep_out()], 1));
    let plan_ = rig.prepare(&empty(), rtl(10)).await.expect("prepared");
    assert!(!warns(&plan_.warnings, fence_warning));
    assert_eq!(
        rig.lock().fence_downloads,
        0,
        "not downloaded without a mission"
    );
}

/// H8.
#[tokio::test]
async fn preview_lists_rtl_fence_warning() {
    let items = mission();
    let rig = Rig::ardupilot().await;
    rig.lock().put("FENCE_ENABLE", int(1));
    let shown = preview(&rig, &empty(), Some(&items), &[])
        .await
        .expect("previewed");
    let warnings = serde_json::to_value(&shown.warnings).unwrap();
    assert!(
        warnings.as_array().unwrap().contains(
            &json!({ "warning": { "code": "rtl_fence_not_judged" }, "ack_required": true })
        ),
        "{warnings}"
    );
}

// ---------------------------------------------------------------------------------------------
// M1 to M12: the hovering return.

fn hover_of(warnings: &[SafetyWarning]) -> Option<(String, f64)> {
    warnings.iter().find_map(|warning| match warning {
        SafetyWarning::RtlHoverForever { param, value } => Some((param.clone(), *value)),
        _ => None,
    })
}

/// M1, M2, M5, M6, M12.
#[tokio::test]
async fn rtl_hover_warns_when_battery_lands() {
    let items = mission();
    let land = with_battery(25, ReserveAction::Land);
    let rtl_reserve = with_battery(25, ReserveAction::Rtl);

    // M1, on every path: prepare with and without a mission, and the record.
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    for mission_ in [None, Some(items.as_slice())] {
        let plan_ = rig
            .prepare_for(&land, rtl(10), mission_, &[])
            .await
            .expect("a landing battery action warns");
        assert_eq!(
            hover_of(&plan_.warnings),
            Some(("RTL_ALT_FINAL".to_owned(), 200.0)),
            "mission {}",
            mission_.is_some()
        );
        assert!(
            plan_
                .warnings
                .iter()
                .any(|w| w.ack() == Some(AckWarning::RtlHoverForever))
        );
    }
    let pushed = rig
        .push_for(&land, rtl(10), None, &[], &[AckWarning::RtlHoverForever])
        .await
        .expect("acknowledged");
    assert!(warns(&pushed.applied().warnings, hover_warning));

    let rig = Rig::ardupilot_47().await;
    rig.lock().put("RTL_ALT_FINAL_M", real(2.0));
    let plan_ = rig.prepare(&land, rtl(10)).await.expect("warns");
    assert_eq!(
        hover_of(&plan_.warnings),
        Some(("RTL_ALT_FINAL_M".to_owned(), 2.0))
    );

    // M2: an RTL reserve with a Critical Land action and a Critical mAh threshold.
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    rig.lock().set("BATT_FS_CRT_ACT", int(1), I8);
    rig.lock().put("BATT_CRT_MAH", real(500.0));
    let plan_ = rig.prepare(&rtl_reserve, rtl(10)).await.expect("warns");
    assert_eq!(
        hover_of(&plan_.warnings),
        Some(("RTL_ALT_FINAL".to_owned(), 200.0))
    );

    // M5: PX4 RTL_LAND_DELAY -1, an RTL or a Land reserve; Land lands at Critical even with no
    // emergency threshold.
    for (action, emergency) in [
        (ReserveAction::Rtl, 0.05),
        (ReserveAction::Land, 0.05),
        (ReserveAction::Land, 0.0),
    ] {
        let rig = Rig::px4().await;
        rig.lock().set("RTL_LAND_DELAY", real(-1.0), REAL);
        rig.lock().put("BAT_LOW_THR", real(0.30));
        rig.lock().put("BAT_EMERGEN_THR", real(emergency));
        let plan_ = rig
            .prepare(&with_battery(20, action), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{action:?}, {emergency}: warns: {error:?}"));
        assert_eq!(
            hover_of(&plan_.warnings),
            Some(("RTL_LAND_DELAY".to_owned(), -1.0)),
            "{action:?}, {emergency}"
        );
    }

    // M6: no hover.
    for final_ in [0, -100] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("RTL_ALT_FINAL", int(final_));
        let plan_ = rig.prepare(&empty(), rtl(10)).await.expect("no hover");
        assert!(
            !warns(&plan_.warnings, hover_warning),
            "RTL_ALT_FINAL {final_}"
        );
    }
    for delay in [Some(0.0), Some(5.0), None] {
        let rig = Rig::px4().await;
        if let Some(delay) = delay {
            rig.lock().set("RTL_LAND_DELAY", real(delay), REAL);
        }
        let plan_ = rig.prepare(&empty(), rtl(10)).await.expect("no hover");
        assert!(
            !warns(&plan_.warnings, hover_warning),
            "RTL_LAND_DELAY {delay:?}"
        );
    }

    // M12: a continued mission ending in RTL on the same vehicle warns twice and needs both acks.
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    let plan_ = rig
        .prepare_for(&land, continues(10), Some(&items), &[])
        .await
        .expect("warns");
    assert!(warns(&plan_.warnings, hover_warning));
    assert!(warns(&plan_.warnings, |w| matches!(
        w,
        SafetyWarning::MissionEndIgnoresLinkLoss { .. }
    )));
    let error = rig
        .push_plan(plan_, &[AckWarning::MissionEndIgnoresLinkLoss])
        .await
        .err()
        .expect("both acks needed");
    assert_eq!(code(&error), "warning_ack_required");
    assert_eq!(params(&error)["warnings"], json!(["rtl_hover_forever"]));
    rig.push_for(
        &land,
        continues(10),
        Some(&items),
        &[],
        &[
            AckWarning::MissionEndIgnoresLinkLoss,
            AckWarning::RtlHoverForever,
        ],
    )
    .await
    .expect("both acknowledged");
}

/// M3, M4, M5a.
#[tokio::test]
async fn rtl_hover_refused_when_battery_never_lands() {
    async fn refused(rig: &Rig, profile: &SafetyProfile, param: &str, value: f64, cause: &str) {
        let error = rig
            .prepare(profile, rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{param} {value} refuses: {cause}"));
        assert_eq!(code(&error), "rtl_hover_unbounded");
        assert_eq!(error.status().as_u16(), 409);
        let got = params(&error);
        assert_eq!(got["param"], json!(param));
        assert_eq!(as_f64(&got["value"]), value);
        assert_eq!(got["cause"], json!(cause));
        assert!(rig.sent().is_empty());
        let error = preview(rig, profile, None, &[])
            .await
            .expect_err("the preview refuses too");
        assert_eq!(code(&error), "rtl_hover_unbounded");
    }
    let rtl_reserve = with_battery(25, ReserveAction::Rtl);

    // M3: a Critical action that does not land, no Critical mAh threshold, or no Critical action
    // listed. A25: 0 and 7 are Q27's refusal first; 6 falls back to RTL (decision 19).
    for action in [2, 3, 4, 6] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("RTL_ALT_FINAL", int(200));
        rig.lock().set("BATT_FS_CRT_ACT", int(action), I8);
        rig.lock().put("BATT_CRT_MAH", real(500.0));
        refused(
            &rig,
            &rtl_reserve,
            "RTL_ALT_FINAL",
            200.0,
            "battery_action_never_lands",
        )
        .await;
    }
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    rig.lock().set("BATT_FS_CRT_ACT", int(1), I8);
    refused(
        &rig,
        &rtl_reserve,
        "RTL_ALT_FINAL",
        200.0,
        "battery_action_never_lands",
    )
    .await;
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    refused(
        &rig,
        &rtl_reserve,
        "RTL_ALT_FINAL",
        200.0,
        "battery_action_never_lands",
    )
    .await;

    // M4: no battery reserve, on both firmwares.
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    refused(&rig, &empty(), "RTL_ALT_FINAL", 200.0, "no_battery_reserve").await;
    let rig = Rig::ardupilot_47().await;
    rig.lock().put("RTL_ALT_FINAL_M", real(2.0));
    refused(&rig, &empty(), "RTL_ALT_FINAL_M", 2.0, "no_battery_reserve").await;
    let rig = Rig::px4().await;
    rig.lock().set("RTL_LAND_DELAY", real(-1.0), REAL);
    refused(&rig, &empty(), "RTL_LAND_DELAY", -1.0, "no_battery_reserve").await;

    // M5a: an RTL reserve lands only at EMERGENCY, which never fires at threshold 0.
    let rig = Rig::px4().await;
    rig.lock().set("RTL_LAND_DELAY", real(-1.0), REAL);
    rig.lock().put("BAT_LOW_THR", real(0.30));
    rig.lock().put("BAT_EMERGEN_THR", real(0.0));
    refused(
        &rig,
        &with_battery(20, ReserveAction::Rtl),
        "RTL_LAND_DELAY",
        -1.0,
        "battery_action_never_lands",
    )
    .await;
}

/// M7, M8.
#[tokio::test]
async fn rtl_hover_warning_needs_ack() {
    let items = mission();
    let land = with_battery(25, ReserveAction::Land);
    for mission_ in [None, Some(items.as_slice())] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("RTL_ALT_FINAL", int(200));
        let error = rig
            .push_for(&land, rtl(10), mission_, &[], &[])
            .await
            .err()
            .expect("the hover needs an ack");
        assert_eq!(code(&error), "warning_ack_required");
        assert_eq!(error.status().as_u16(), 422);
        assert_eq!(params(&error)["warnings"], json!(["rtl_hover_forever"]));
        assert!(rig.sent().is_empty());
        rig.push_for(
            &land,
            rtl(10),
            mission_,
            &[],
            &[AckWarning::RtlHoverForever],
        )
        .await
        .expect("acknowledged");
    }

    let rig = Rig::ardupilot().await;
    let error = rig
        .push_for(&land, rtl(10), None, &[], &[AckWarning::RtlHoverForever])
        .await
        .err()
        .expect("an ack with no hover");
    assert_eq!(code(&error), "warning_ack_unexpected");
    assert_eq!(params(&error)["warnings"], json!(["rtl_hover_forever"]));

    // M8: the mission-only warnings never arise on the safety-only push.
    for ack in [
        AckWarning::MissionEndIgnoresLinkLoss,
        AckWarning::RtlFenceNotJudged,
    ] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FENCE_ENABLE", int(1));
        let error = rig
            .push_for(&land, continues(10), None, &[], &[ack])
            .await
            .err()
            .unwrap_or_else(|| panic!("{ack:?} is unexpected without a mission"));
        assert_eq!(code(&error), "warning_ack_unexpected", "{ack:?}");
        assert!(rig.sent().is_empty());
    }
}

/// M11.
#[tokio::test]
async fn preview_lists_rtl_hover_warning() {
    let items = mission();
    let land = with_battery(25, ReserveAction::Land);
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    for mission_ in [None, Some(items.as_slice())] {
        let shown = preview(&rig, &land, mission_, &[])
            .await
            .expect("previewed");
        let warnings = serde_json::to_value(&shown.warnings).unwrap();
        let hover = warnings
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["warning"]["code"] == json!("rtl_hover_forever"))
            .unwrap_or_else(|| panic!("listed: {warnings}"));
        assert_eq!(hover["ack_required"], json!(true));
        assert_eq!(hover["warning"]["param"], json!("RTL_ALT_FINAL"));
        assert_eq!(as_f64(&hover["warning"]["value"]), 200.0);
    }
}

// ---------------------------------------------------------------------------------------------
// R20, V6d: the firmware build.

/// R20.
#[tokio::test]
async fn applied_record_carries_firmware_build() {
    let rig = Rig::ardupilot().await;
    let pushed = rig.push(&empty(), rtl(10)).await.expect("lands");
    let build = json!({
        "sw_version": (4u32 << 24) | (6 << 16) | (3 << 8) | 255,
        "custom_version": "abababababababab",
    });
    assert_eq!(
        serde_json::to_value(pushed.applied()).unwrap()["firmware_build"],
        build
    );
    let (_, _, _, applied) = rig.record().await.expect("recorded");
    assert_eq!(applied["firmware_build"], build);

    // Bytes in the order sent, zeros included.
    for (bytes, hex) in [
        ([0u8; 8], "0000000000000000"),
        (
            [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18],
            "a1b2c3d4e5f60718",
        ),
    ] {
        let rig = Rig::px4().await;
        rig.lock().custom_version = bytes;
        rig.lock().build_type = 64;
        rig.push(&empty(), rtl(10)).await.expect("lands");
        let (_, _, _, applied) = rig.record().await.expect("recorded");
        assert_eq!(
            applied["firmware_build"],
            json!({ "sw_version": (1u32 << 24) | (18 << 16) | 64, "custom_version": hex })
        );
    }
}

/// V6d.
#[tokio::test]
async fn verify_refuses_other_build() {
    let rig = Rig::ardupilot().await;
    rig.push(&empty(), rtl(10)).await.expect("lands");
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));

    // The same 4.6.3 built from another commit.
    rig.lock().custom_version = [0x12; 8];
    rig.forget_sends();
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::BoardChanged)
    );
    assert!(rig.lock().reads.is_empty(), "no name is read");
    rig.lock().custom_version = [0xAB; 8];

    // The same commit as a beta build.
    rig.lock().build_type = 192;
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::BoardChanged)
    );
    rig.lock().build_type = 255;
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));

    // The build not known yet: the version is not either, the same frame.
    rig.lock().version = None;
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Unreadable { name: None })
    );
}

// ---------------------------------------------------------------------------------------------
// Revision 6 and 7: the premises the classification sweep raised (Q23 to Q28), the critical
// battery action (Q27, decision 19) and the battery report the reserve relies on (Q32, Q33).

/// Prepare and the preview both refuse `param` at `value` with the shared code, and nothing is
/// written.
async fn refuses_premise(rig: &Rig, profile: &SafetyProfile, param: &str, value: f64) {
    let error = rig
        .prepare(profile, rtl(10))
        .await
        .err()
        .unwrap_or_else(|| panic!("{param} {value} refuses"));
    assert_eq!(code(&error), "safety_param_unsupported", "{param} {value}");
    assert_eq!(error.status().as_u16(), 409);
    assert_eq!(params(&error)["param"], json!(param));
    assert_eq!(as_f64(&params(&error)["value"]), value, "{param}");
    assert!(rig.sent().is_empty(), "{param} {value}: nothing written");
    let error = preview(rig, profile, None, &[])
        .await
        .err()
        .unwrap_or_else(|| panic!("the preview refuses {param} {value} too"));
    assert_eq!(code(&error), "safety_param_unsupported", "{param} {value}");
}

async fn passes(release: &str, profile: &SafetyProfile, set: &[(&str, ParamValue)], why: &str) {
    let rig = Rig::new(listing(release)).await;
    for (name, value) in set {
        rig.lock().put(name, *value);
    }
    rig.push(profile, rtl(10))
        .await
        .unwrap_or_else(|error| panic!("{release}: {why}: {error:?}"));
}

/// Q23, Q24, Q25, Q26, Q28 (V3-B1, V3-B3).
#[tokio::test]
async fn swept_premises_refuse_their_values() {
    let copters = ["copter-4.5", "copter-4.6", "copter-4.7"];

    // Q23: a battery above the ninth that is on, with a reserve only.
    for letter in 'A'..='G' {
        let monitor = format!("BATT{letter}_MONITOR");
        let rig = Rig::new(listing("copter-4.6")).await;
        rig.lock().put(&monitor, int(4));
        refuses_premise(&rig, &reserve("copter-4.6"), &monitor, 4.0).await;
        passes(
            "copter-4.6",
            &with_rtl_alt(40.0),
            &[(monitor.as_str(), int(4))],
            "no reserve, no battery judgment",
        )
        .await;
    }

    // Q24 (V3-B3): Advanced Failsafe and toy mode, on every copter release, reserve or not.
    for release in copters {
        for (switch, profile) in [
            ("AFS_ENABLE", reserve(release)),
            ("AFS_ENABLE", with_rtl_alt(40.0)),
            ("TMODE_ENABLE", reserve(release)),
            ("TMODE_ENABLE", with_rtl_alt(40.0)),
        ] {
            let rig = Rig::new(listing(release)).await;
            rig.lock().put(switch, int(1));
            refuses_premise(&rig, &profile, switch, 1.0).await;
        }
    }

    // Q25 (V3-B1): the supply breaker's key, with or without a reserve. Another value passes.
    for profile in [reserve("px4-1.18"), with_rtl_alt(40.0)] {
        let rig = Rig::new(listing("px4-1.18")).await;
        rig.lock().put("CBRK_SUPPLY_CHK", int(894_281));
        refuses_premise(&rig, &profile, "CBRK_SUPPLY_CHK", 894_281.0).await;
    }
    passes(
        "px4-1.18",
        &reserve("px4-1.18"),
        &[("CBRK_SUPPLY_CHK", int(894_280))],
        "only the key refuses",
    )
    .await;

    // Q26: each Terminate action refuses; a Terminate-free action passes.
    for (action, terminate, allowed) in [
        ("COM_GNSSLOSS_ACT", 3i32, 2i32),
        ("COM_POS_LOW_ACT", 4, 5),
        ("COM_WIND_MAX_ACT", 4, 5),
        ("COM_ARM_ODID", 5, 4),
    ] {
        let rig = Rig::new(listing("px4-1.18")).await;
        rig.lock().put(action, int(i64::from(terminate)));
        refuses_premise(&rig, &with_rtl_alt(40.0), action, f64::from(terminate)).await;
        passes(
            "px4-1.18",
            &with_rtl_alt(40.0),
            &[(action, int(i64::from(allowed)))],
            action,
        )
        .await;
    }

    // Q28: an enabled parachute passes at sink rate 0 and below (decision 21, review 7 D3), and
    // refuses above it.
    for release in copters {
        for sink in [0.0, -1.0] {
            passes(
                release,
                &reserve(release),
                &[("CHUTE_ENABLED", int(1)), ("CHUTE_CRT_SINK", real(sink))],
                "a sink check that is off",
            )
            .await;
        }
        for profile in [reserve(release), with_rtl_alt(40.0)] {
            let rig = Rig::new(listing(release)).await;
            rig.lock().put("CHUTE_ENABLED", int(1));
            rig.lock().put("CHUTE_CRT_SINK", real(1.0));
            refuses_premise(&rig, &profile, "CHUTE_CRT_SINK", 1.0).await;
        }
    }

    // Unlisted (a build without the feature, or a parachute switched off): skipped.
    let mut vehicle = listing("copter-4.6");
    for name in ["AFS_ENABLE", "TMODE_ENABLE", "CHUTE_CRT_SINK"]
        .into_iter()
        .map(str::to_owned)
        .chain(('A'..='G').map(|letter| format!("BATT{letter}_MONITOR")))
    {
        vehicle.params.remove(&name);
    }
    let rig = Rig::new(vehicle).await;
    rig.push(&reserve("copter-4.6"), rtl(10))
        .await
        .expect("unlisted names are skipped");
    let mut vehicle = listing("px4-1.18");
    for name in [
        "CBRK_SUPPLY_CHK",
        "COM_GNSSLOSS_ACT",
        "COM_POS_LOW_ACT",
        "COM_WIND_MAX_ACT",
        "COM_ARM_ODID",
    ] {
        vehicle.params.remove(name);
    }
    let rig = Rig::new(vehicle).await;
    rig.push(&reserve("px4-1.18"), rtl(10))
        .await
        .expect("unlisted names are skipped");
}

/// Q27 (V3-B4, decision 19): every critical action that ends on the ground or at home passes.
#[tokio::test]
async fn critical_battery_action_lands_or_returns() {
    for release in ["copter-4.5", "copter-4.6", "copter-4.7"] {
        for action in [1, 2, 3, 4, 6] {
            passes(
                release,
                &reserve(release),
                &[("BATT_FS_CRT_ACT", int(action))],
                "a critical action that lands or returns",
            )
            .await;
        }
        for action in [0, 7] {
            let rig = Rig::new(listing(release)).await;
            rig.lock().put("BATT_FS_CRT_ACT", int(action));
            refuses_premise(&rig, &reserve(release), "BATT_FS_CRT_ACT", action as f64).await;
        }
    }
}

/// The value the push read for the vehicle's battery monitor.
fn monitor_of(release: &str, rig: &Rig) -> i64 {
    let name = if is_ardupilot(release) {
        "BATT_MONITOR"
    } else {
        "BAT1_SOURCE"
    };
    number(rig.held(name)) as i64
}

/// Q32 (R7-B1).
#[tokio::test]
async fn battery_reserve_needs_reported_remaining() {
    for release in RELEASES {
        let rig = Rig::new(listing(release)).await;
        rig.lock().battery_remaining_reported = false;
        let monitor = monitor_of(release, &rig);
        let error = rig
            .prepare(&reserve(release), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: no remaining percentage refuses"));
        assert_eq!(code(&error), "battery_monitor_unsuitable", "{release}");
        assert_eq!(error.status().as_u16(), 409);
        assert_eq!(params(&error), json!({ "monitor": monitor }), "{release}");
        let error = preview(&rig, &reserve(release), None, &[])
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: the preview refuses too"));
        assert_eq!(code(&error), "battery_monitor_unsuitable", "{release}");
        let error = rig
            .push(&reserve(release), rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{release}: the push refuses"));
        assert_eq!(code(&error), "battery_monitor_unsuitable", "{release}");
        assert!(rig.sent().is_empty(), "{release}: nothing written");
        assert!(rig.record().await.is_none(), "{release}: no record");

        // No reserve, no battery claim.
        rig.push(&with_rtl_alt(40.0), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: no reserve passes: {error:?}"));

        // The report back: the reserve passes.
        rig.lock().battery_remaining_reported = true;
        rig.push(&reserve(release), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: a reported percentage passes: {error:?}"));
    }
}

/// Q33 (R7-B1).
#[tokio::test]
async fn start_refuses_when_battery_remaining_unreported() {
    assert!(
        UnverifiedCause::BatteryMonitorUnsuitable.kind().permanent(),
        "asking again cannot pass without the operator"
    );
    for release in RELEASES {
        let rig = Rig::new(listing(release)).await;
        rig.push(&reserve(release), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: the push lands: {error:?}"));
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
        rig.lock().battery_remaining_reported = false;
        assert_eq!(
            rig.verify(Reuse::Fresh).await,
            Err(UnverifiedCause::BatteryMonitorUnsuitable),
            "{release}"
        );
        rig.lock().battery_remaining_reported = true;
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");

        // A record without a reserve does not judge the battery.
        let rig = Rig::new(listing(release)).await;
        rig.push(&with_rtl_alt(40.0), rtl(10))
            .await
            .unwrap_or_else(|error| panic!("{release}: the push lands: {error:?}"));
        rig.lock().battery_remaining_reported = false;
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "{release}");
    }
}
