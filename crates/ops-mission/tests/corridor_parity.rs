//! `parity/fixtures/corridor/`: corridor surveys run through the old GCS (`MissionService.plan`
//! with the `corridor_survey` template, `photo_coverage`), compared with
//! `ops_mission::survey::plan_corridor_survey`.
//!
//! The `hostile` cases are fuzzed lines drawn to break the offset. Most match; the rest are listed
//! in [`KNOWN`] by why they differ, and a listed case that starts to match fails the test too.

use ops_mission::PlanIssueCode;
use ops_mission::plan::{PlanPoint, SurveyBasis};
use ops_mission::survey::LineSegment;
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

/// Why a hostile case may differ from the old planner. Simi never plans a pass the old planner
/// refused except where GEOS split a connected pass ([`Known::GeosSplit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// GEOS returned the pass as two pieces that meet end to end, or with a sliver of a few
    /// centimetres beside it, and the old planner refused it. Simi plans the connected pass, which
    /// lies on the corridor buffer boundary and passes every check. Where GEOS splits it was not
    /// found in the GEOS 3.14.1 `OffsetCurve` source.
    GeosSplit,
    /// Simi refuses a pass the old planner flew: its buffer is the region the raw ring winds
    /// around, and on these folded micro-lines that region leaves the pass in pieces (`split`) or
    /// short of an end (`partial`). Refusing is the safe direction.
    SimiRefuses,
    /// GEOS keeps a stretch of the pass at its start or end that Simi's buffer model leaves out.
    /// Simi's pass is the rest of the old one and still ends within the spacing of the line's
    /// ends, the old planner's own reach rule.
    ShorterPass,
    /// The same pass with one vertex up to 2 cm apart, where GEOS nodes a dense line differently.
    ShiftedVertex,
}

/// Hostile draws (`hostile.draw`) that differ, by why.
const KNOWN: &[(Known, &[u64])] = &[
    (
        Known::GeosSplit,
        &[
            165, 1001, 1247, 1363, 1779, 2472, 2558, 3766, 4865, 5107, 5226, 6444, 7562, 7751,
            8100, 8408, 9275, 10416, 12262, 12826, 15040, 15504, 16280, 16897, 17435, 18745, 19268,
        ],
    ),
    (
        Known::SimiRefuses,
        &[
            177, 379, 736, 752, 1392, 1712, 2200, 2291, 2313, 2502, 2593, 3509, 3510, 3530, 3777,
            4213, 4447, 4763, 4944, 5151, 5367, 5411, 5496, 5520, 5630, 6337, 6987, 7486, 7708,
            8186, 8209, 8246, 8507, 8591, 8987, 9378, 9535, 9924, 10067, 10224, 10461, 10474,
            10658, 10827, 10852, 11085, 11223, 11264, 11295, 11359, 11525, 11908, 12165, 12638,
            12908, 12984, 13046, 13069, 13113, 13302, 13579, 13756, 14373, 14496, 14542, 14599,
            15169, 15224, 15294, 15368, 15587, 15870, 15876, 15955, 16201, 16382, 17081, 17337,
            17536, 17630, 18318, 18341, 18715, 18967, 19069, 19982,
        ],
    ),
    (
        Known::ShorterPass,
        &[
            870, 1138, 1375, 3119, 3937, 3961, 4079, 4514, 4790, 6952, 7220, 8324, 9241, 9678,
            10253, 10637, 10835, 11022, 11029, 11759, 12273, 12613, 13326, 13682, 13838, 13924,
            14214, 14491, 14546, 14799, 14858, 15295, 15702, 17272, 18258, 18714, 19937,
        ],
    ),
    (Known::ShiftedVertex, &[2374, 7221, 17048]),
];

/// How a case differs from the old result.
enum Diff {
    /// The old planner refused with a GEOS split or self-crossing; Simi planned.
    OldSplitSimiPlanned,
    /// The old planner refused another way; Simi planned.
    OldRefusedSimiPlanned(String),
    /// The old planner planned; Simi refused with a collapsed pass.
    SimiCollapsed(String),
    /// Both planned; Simi's waypoints are fewer, each one of the old ones.
    Shorter,
    /// Both planned, same waypoint count, every waypoint within 2 cm.
    Shifted,
    Other(String),
}

impl Diff {
    fn known(&self) -> Option<Known> {
        match self {
            Self::OldSplitSimiPlanned => Some(Known::GeosSplit),
            Self::SimiCollapsed(_) => Some(Known::SimiRefuses),
            Self::Shorter => Some(Known::ShorterPass),
            Self::Shifted => Some(Known::ShiftedVertex),
            Self::OldRefusedSimiPlanned(_) | Self::Other(_) => None,
        }
    }

    fn why(&self) -> String {
        match self {
            Self::OldSplitSimiPlanned => "old refused a split pass, Simi planned".into(),
            Self::OldRefusedSimiPlanned(old) => format!("old refused with {old}, Simi planned"),
            Self::SimiCollapsed(reason) => format!("old planned, Simi refused {reason}"),
            Self::Shorter => "Simi's pass is shorter".into(),
            Self::Shifted => "a vertex moved under 2 cm".into(),
            Self::Other(why) => why.clone(),
        }
    }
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

/// Within 2 cm, for [`Diff::Shifted`] and [`Diff::Shorter`].
const NEAR_DEG: f64 = 2e-7;

fn near(got: PlanPoint, want: &Value) -> bool {
    let want = PlanPoint::deserialize(want).expect("point");
    (got.lat_deg - want.lat_deg).abs() <= NEAR_DEG && (got.lon_deg - want.lon_deg).abs() <= NEAR_DEG
}

/// One case against the old result: `Ok(true)` when both planned and agree, `Ok(false)` when both
/// refused with matching codes.
fn check(case: &Value) -> Result<bool, Diff> {
    let request: CorridorSurvey =
        serde_json::from_value(case["input"].clone()).expect("a corridor request");
    let old = &case["result"];
    let result = plan_corridor_survey(&request);
    if old["outcome"] == "rejected" {
        let code = old["code"].as_str().expect("code");
        let detail = old["detail"].as_str().expect("detail");
        return match result {
            Ok(_) if detail.contains("급하게 꺾여") => Err(Diff::OldSplitSimiPlanned),
            Ok(_) => Err(Diff::OldRefusedSimiPlanned(format!("{code} ({detail})"))),
            Err(issue) if codes_for(code).contains(&issue.code) => Ok(false),
            Err(issue) => Err(Diff::Other(format!(
                "old refused with {code} ({detail}), Simi with {:?} {:?}",
                issue.code, issue.params
            ))),
        };
    }
    let got = match result {
        Ok(got) => got,
        Err(issue) if issue.code == PlanIssueCode::CorridorOffsetCollapsed => {
            return Err(Diff::SimiCollapsed(issue.params["reason"].to_string()));
        }
        Err(issue) => {
            return Err(Diff::Other(format!(
                "old planned, Simi refused with {:?} {:?}",
                issue.code, issue.params
            )));
        }
    };
    let lines = &got.lines;
    let ensure = |ok: bool, what: String| if ok { Ok(()) } else { Err(Diff::Other(what)) };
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
    if waypoints.len() < want.len()
        && waypoints
            .iter()
            .all(|got| want.iter().any(|want| near(*got, want)))
    {
        return Err(Diff::Shorter);
    }
    ensure(
        waypoints.len() == want.len(),
        format!("waypoint count {} vs {}", waypoints.len(), want.len()),
    )?;
    if waypoints
        .iter()
        .zip(want)
        .any(|(got, want)| !close(*got, want))
    {
        if waypoints
            .iter()
            .zip(want)
            .all(|(got, want)| near(*got, want))
        {
            return Err(Diff::Shifted);
        }
        let (i, (got, want)) = waypoints
            .iter()
            .zip(want)
            .enumerate()
            .find(|(_, (got, want))| !close(**got, want))
            .unwrap();
        return Err(Diff::Other(format!(
            "waypoint {i}: got {got:?}, old {want}"
        )));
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
    ensure_basis(got.intent.basis.as_ref(), &old["basis"]).map_err(Diff::Other)?;
    Ok(true)
}

/// The basis spec appendix C-1 checks the camera against: present exactly when the old planner
/// attached a survey basis, with the same fields.
fn ensure_basis(got: Option<&SurveyBasis>, old: &Value) -> Result<(), String> {
    let Some(got) = got else {
        return match old.is_null() {
            true => Ok(()),
            false => Err("old planned a basis, Simi none".into()),
        };
    };
    if old.is_null() {
        return Err("Simi planned a basis, old none".into());
    }
    let got = serde_json::to_value(got).unwrap();
    for key in [
        "survey_id",
        "line_first",
        "line_last",
        "line_total",
        "georeferencing",
        "camera",
    ] {
        if got[key] != old[key] {
            return Err(format!("basis {key}: {} vs {}", got[key], old[key]));
        }
    }
    for key in [
        "target_gsd_m_per_px",
        "front_overlap",
        "side_overlap",
        "gimbal_pitch_deg",
        "trigger_distance_m",
    ] {
        let (g, o) = (got[key].as_f64().unwrap(), old[key].as_f64().unwrap());
        if (g - o).abs() > 1e-9 {
            return Err(format!("basis {key}: {g} vs {o}"));
        }
    }
    Ok(())
}

#[test]
fn corridor_matches_python() {
    let cases = cases();
    let mut planned = 0;
    let mut hostile = 0;
    let mut failures = Vec::new();
    let mut still_known: Vec<u64> = Vec::new();
    for (n, case) in cases.iter().enumerate() {
        let category = case["category"].as_str().unwrap();
        let draw = case["hostile"]["draw"].as_u64();
        let name = format!("case {n} ({category} {draw:?})");
        let listed = draw.and_then(|draw| {
            KNOWN
                .iter()
                .find(|(_, draws)| draws.contains(&draw))
                .map(|(known, _)| *known)
        });
        hostile += usize::from(draw.is_some());
        match (check(case), listed) {
            (Ok(true), None) => planned += 1,
            (Ok(false), None) => {}
            (Ok(_), Some(known)) => failures.push(format!("{name}: listed {known:?} but matches")),
            (Err(diff), Some(known)) if diff.known() == Some(known) => {
                still_known.push(draw.unwrap());
            }
            (Err(diff), _) => failures.push(format!("{name}: {}", diff.why())),
        }
    }
    assert!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(cases.len() - hostile >= 320, "{} cases", cases.len());
    assert!(hostile >= 500, "{hostile} hostile cases");
    assert_eq!(
        still_known.len(),
        KNOWN.iter().map(|(_, draws)| draws.len()).sum::<usize>(),
        "every listed draw is in the fixture"
    );
    assert!(planned >= 450, "{planned} planned cases");
}

/// A pass is the centreline offset sideways: no waypoint of a planned hostile corridor is
/// farther from the line than half the width, which the old planner's buffer backstop held too.
#[test]
fn hostile_passes_stay_in_the_corridor() {
    let mut checked = 0;
    for case in cases().iter().filter(|case| case["category"] == "hostile") {
        let request: CorridorSurvey = serde_json::from_value(case["input"].clone()).unwrap();
        let Ok(planned) = plan_corridor_survey(&request) else {
            continue;
        };
        let reach = request.width_m / 2.0 + f64::min(1.0, planned.lines.line_spacing_m * 0.1);
        for LineSegment { points, .. } in &planned.lines.segments {
            for p in points {
                let d = metres_to_line(*p, &request.centerline);
                assert!(
                    d <= reach + 0.01,
                    "{p:?} is {d} m from the line, reach {reach}"
                );
            }
        }
        checked += 1;
    }
    assert!(checked >= 250, "{checked} planned hostile cases");
}

/// Distance on a local flat projection, good to centimetres over a few kilometres.
fn metres_to_line(p: PlanPoint, line: &[PlanPoint]) -> f64 {
    let m_lat = 111_320.0;
    let m_lon = m_lat * p.lat_deg.to_radians().cos();
    let xy = |q: PlanPoint| {
        (
            (q.lon_deg - p.lon_deg) * m_lon,
            (q.lat_deg - p.lat_deg) * m_lat,
        )
    };
    line.windows(2)
        .map(|w| {
            let (a, b) = (xy(w[0]), xy(w[1]));
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len2 = dx * dx + dy * dy;
            let t = if len2 == 0.0 {
                0.0
            } else {
                (-(a.0 * dx + a.1 * dy) / len2).clamp(0.0, 1.0)
            };
            (a.0 + t * dx).hypot(a.1 + t * dy)
        })
        .fold(f64::INFINITY, f64::min)
}
