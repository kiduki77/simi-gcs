//! G4-22 section 2.5 and 2.8: the read phase, the preview, and the return targets.

mod safety_support;

use std::time::Duration;

use ops_api::{MissionError, Onboard};
use ops_mission::plan::{
    AltitudeFrame, FenceAction, LinkLossPrefill, MissionItem, PlanAltitude, PrefillAction,
    SafetyProfile,
};
use ops_mission::safety::{
    BUILTIN_SUGGESTION, CurrentLinkLoss, IndexRefusal, LinkLossChoice, RallyFault, RcState,
    SafetyPreview, Suggested, SuggestedFrom, TargetKind, preview_safety,
};
use ops_mission::{Checks, MissionPlan, PlanIssueCode, validate};
use safety_support::*;
use serde_json::json;
use simi_mavlink::CodecError;
use tokio::time::Instant;

fn builtin() -> Suggested {
    Suggested {
        choice: BUILTIN_SUGGESTION,
        source: SuggestedFrom::Builtin,
    }
}

async fn preview(
    rig: &Rig,
    profile: &SafetyProfile,
    choice: Option<LinkLossChoice>,
    suggested: Suggested,
    mission: Option<&[MissionItem]>,
) -> SafetyPreview {
    match preview_safety(
        rig.vehicle.as_ref(),
        &rig.turns,
        sysid(S1),
        profile,
        choice,
        suggested,
        mission,
        &[],
    )
    .await
    {
        Ok(preview) => preview,
        Err(error) => panic!(
            "the preview answers: {:?}",
            simi_http::ApiError::from(error)
        ),
    }
}

fn above_home(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Relative,
    }
}

fn mission_ending(end: MissionItem) -> Vec<MissionItem> {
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
        end,
    ]
}

/// R1, R2.
#[tokio::test]
async fn prepare_needs_param_list() {
    for (refusal, expected) in [
        (IndexRefusal::NotLoaded, "params_not_loaded"),
        (IndexRefusal::ListBusy, "param_list_busy"),
    ] {
        let rig = Rig::ardupilot().await;
        rig.lock().index = Err(refusal);
        let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
        assert_eq!(code(&error), expected);
        assert_eq!(error.status().as_u16(), 409);
        assert!(rig.sent().is_empty());
    }
}

/// R3.
#[tokio::test]
async fn prepare_refuses_unresolved_profile() {
    for (refusal, expected) in [
        (IndexRefusal::ProfileUnresolved, "profile_unresolved"),
        (
            IndexRefusal::VehicleUnsupported { mav_type: 1 },
            "vehicle_unsupported",
        ),
    ] {
        let rig = Rig::ardupilot().await;
        rig.lock().index = Err(refusal);
        let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
        assert_eq!(code(&error), expected);
        assert_eq!(error.status().as_u16(), 409);
        assert!(rig.sent().is_empty());
    }
}

/// R4.
#[tokio::test(start_paused = true)]
async fn read_retries_then_fails() {
    let rig = Rig::ardupilot().await;
    rig.lock()
        .fault_reads("RTL_ALT", [ReadFault::NoResponse, ReadFault::NoResponse]);
    rig.prepare(&empty(), rtl(10))
        .await
        .expect("the third try answers");

    let rig = Rig::ardupilot().await;
    rig.lock()
        .fault_reads("RTL_ALT", [ReadFault::NoResponse; 3]);
    let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
    assert_eq!(code(&error), "safety_read_failed");
    assert_eq!(error.status().as_u16(), 503);
    assert_eq!(params(&error)["name"], json!("RTL_ALT"));
    assert_eq!(params(&error)["cause"], json!("no_response"));
    let tries = rig.lock().reads.iter().filter(|n| *n == "RTL_ALT").count();
    assert_eq!(tries, 3);
    assert!(rig.sent().is_empty());
}

/// R4a.
#[tokio::test(start_paused = true)]
async fn in_flight_read_waits_and_retries() {
    let rig = Rig::ardupilot().await;
    rig.lock().fault_reads(
        "FS_OPTIONS",
        [
            ReadFault::InFlight,
            ReadFault::InFlight,
            ReadFault::InFlight,
            ReadFault::InFlight,
            ReadFault::InFlight,
        ],
    );
    let started = Instant::now();
    rig.prepare(&empty(), rtl(10))
        .await
        .expect("in-flight refusals spend no try");
    assert!(
        started.elapsed() >= Duration::from_millis(5 * 200),
        "paused between asks"
    );
    let asks = rig
        .lock()
        .reads
        .iter()
        .filter(|n| *n == "FS_OPTIONS")
        .count();
    assert_eq!(asks, 6);

    // In flight for good: each try gives up after 3 s, and three tries fail the read.
    let rig = Rig::ardupilot().await;
    rig.lock()
        .fault_reads("FS_OPTIONS", std::iter::repeat_n(ReadFault::InFlight, 1000));
    let started = Instant::now();
    let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
    assert_eq!(code(&error), "safety_read_failed");
    assert_eq!(params(&error)["name"], json!("FS_OPTIONS"));
    assert!(
        started.elapsed() >= Duration::from_secs(9),
        "{:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "{:?}",
        started.elapsed()
    );
}

/// R5, R6.
#[tokio::test]
async fn rally_unreadable_refuses() {
    let rig = Rig::ardupilot().await;
    rig.lock().rally_download_fault = Some(RallyFault::Transfer(MissionError::NoResponse {
        onboard: Onboard::Untouched,
    }));
    let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
    assert_eq!(code(&error), "safety_rally_unreadable");
    assert_eq!(error.status().as_u16(), 503);
    assert!(params(&error).get("cause").is_some());
    assert!(rig.sent().is_empty());

    let rig = Rig::ardupilot().await;
    rig.lock().rally_download_fault = Some(RallyFault::Decode(CodecError::BadWireSeq));
    let error = rig.prepare(&empty(), rtl(10)).await.err().expect("refused");
    assert_eq!(code(&error), "safety_rally_unreadable");
    assert_eq!(params(&error)["cause"], json!("decode"));
    assert!(rig.sent().is_empty());
}

/// R7.
#[tokio::test]
async fn applied_records_vehicle_values_for_unset_fields() {
    let rig = Rig::ardupilot().await;
    let onboard = vec![rally(36.36, 127.39, 40.0)];
    rig.lock().rally = onboard.clone();
    let pushed = rig.push(&empty(), rtl(10)).await.unwrap();
    let applied = pushed.applied();
    let rtl_alt = applied
        .premises
        .iter()
        .find(|premise| premise.name == "RTL_ALT")
        .expect("the vehicle's RTL altitude is recorded when the profile leaves it unset");
    assert_eq!(rtl_alt.value.exact, "i1500");
    assert_eq!(applied.rally.previous, onboard);
    assert_eq!(applied.rally.value, onboard);
    assert!(!applied.rally.wrote);
    assert_eq!(applied.fence, None);
    assert_eq!(applied.firmware_version, "4.6.3");
}

/// R9.
#[tokio::test]
async fn preview_returns_current_values_and_plan() {
    let rig = Rig::ardupilot().await;
    rig.lock().rally = vec![rally(36.36, 127.39, 40.0)];
    let got = preview(&rig, &with_rtl_alt(40.0), None, builtin(), None).await;
    assert_eq!(got.current.link_loss, CurrentLinkLoss::Choice(off()));
    assert!(
        matches!(got.current.rc, RcState::NotEnforced { .. }),
        "{:?}",
        got.current.rc
    );
    assert_eq!(got.current.rtl_alt_m, Some(15.0));
    assert_eq!(got.current.rally, vec![rally(36.36, 127.39, 40.0)]);
    assert_eq!(
        got.current.gcs_sysid.as_ref().map(|p| p.value.value),
        Some(255.0)
    );
    assert_eq!(
        got.current.fence_action.as_ref().map(|p| p.value.value),
        Some(1.0)
    );
    assert!(!got.current.battery.is_empty());
    assert_eq!(got.suggested, builtin());
    assert_eq!(got.choice, rtl(10));
    let rtl_alt = got
        .writes
        .iter()
        .find(|w| w.name == "RTL_ALT")
        .expect("RTL_ALT planned");
    assert_eq!(rtl_alt.current.exact, "i1500");
    assert_eq!(rtl_alt.wanted.exact, "i4000");
    let enable = got
        .writes
        .iter()
        .find(|w| w.name == "FS_GCS_ENABLE")
        .expect("FS_GCS_ENABLE planned");
    assert_eq!(enable.wanted.exact, "i1");
    assert!(got.warnings.is_empty(), "{:?}", got.warnings);
    assert!(
        got.targets
            .candidates
            .iter()
            .any(|target| target.kind == TargetKind::Home)
    );
    assert!(rig.sent().is_empty(), "the preview writes nothing");
    assert!(rig.lock().rally_uploads.is_empty());

    // With a mission whose end ignores the link loss, the warning needs an ack.
    let rig = Rig::ardupilot().await;
    let items = mission_ending(MissionItem::Waypoint {
        at: Some(point(36.352, 127.382)),
        alt: above_home(30.0),
        hold_s: 0.0,
        accept_radius_m: 0.0,
    });
    let got = preview(&rig, &empty(), Some(continues(10)), builtin(), Some(&items)).await;
    let warning = got.warnings.first().expect("the mission end warns");
    assert!(warning.ack_required);
}

/// R10.
#[tokio::test]
async fn suggested_link_loss_source() {
    let rig = Rig::ardupilot().await;
    let from_plan = Suggested {
        choice: LinkLossPrefill {
            action: PrefillAction::Land,
            gcs_timeout_s: 20,
        },
        source: SuggestedFrom::Plan,
    };
    let got = preview(&rig, &empty(), None, from_plan, None).await;
    assert_eq!(got.suggested, from_plan);
    assert_eq!(
        got.choice,
        land(20),
        "without a choice the suggestion is planned"
    );
    let value = serde_json::to_value(got.suggested).unwrap();
    assert_eq!(value["source"], json!("plan"));

    let got = preview(&rig, &empty(), None, builtin(), None).await;
    assert_eq!(got.choice, rtl(10));
    assert_eq!(
        serde_json::to_value(got.suggested).unwrap()["source"],
        json!("builtin")
    );
    assert_eq!(BUILTIN_SUGGESTION.action, PrefillAction::Rtl);
    assert_eq!(BUILTIN_SUGGESTION.gcs_timeout_s, 10);

    let got = preview(&rig, &empty(), Some(off()), from_plan, None).await;
    assert_eq!(
        got.choice,
        off(),
        "the request's choice wins over the suggestion"
    );
}

/// R11.
#[tokio::test]
async fn preview_writes_nothing_and_skips_guard() {
    let rig = Rig::ardupilot().await;
    rig.arm();
    let got = preview(&rig, &with_rtl_alt(40.0), Some(rtl(10)), builtin(), None).await;
    assert!(!got.writes.is_empty());
    assert!(rig.sent().is_empty());
    assert_eq!(rig.lock().write_calls, 0);
    assert!(rig.lock().rally_uploads.is_empty());
    assert!(rig.lock().fence_uploads.is_empty());
}

/// P14.
#[tokio::test]
async fn fence_action_needs_fences() {
    let rig = Rig::ardupilot().await;
    let profile = SafetyProfile {
        fence_action: Some(FenceAction::Rtl),
        ..SafetyProfile::default()
    };
    let error = rig
        .prepare_for(&profile, rtl(10), None, &[])
        .await
        .err()
        .expect("refused");
    assert_eq!(code(&error), "fence_action_without_fences");
    assert_eq!(error.status().as_u16(), 409);
    assert!(rig.sent().is_empty());
    rig.prepare_for(&profile, rtl(10), None, &[fence("north")])
        .await
        .expect("passes with a fence");
}

fn kinds(plan: &ops_mission::safety::SafetyPlan) -> Vec<TargetKind> {
    plan.effective
        .targets
        .candidates
        .iter()
        .map(|target| target.kind)
        .collect()
}

/// N1.
#[tokio::test]
async fn ardupilot_targets_are_superset() {
    let rig = Rig::ardupilot().await;
    rig.lock().set("RALLY_INCL_HOME", int(0), I8);
    rig.lock().set("RALLY_LIMIT_KM", real(0.1), REAL);
    let profile = SafetyProfile {
        rally: vec![rally(36.36, 127.39, 40.0), rally(36.50, 127.60, 40.0)],
        ..SafetyProfile::default()
    };
    let plan = rig.prepare(&profile, rtl(10)).await.unwrap();
    assert_eq!(
        kinds(&plan),
        vec![
            TargetKind::Home,
            TargetKind::Rally { index: 0 },
            TargetKind::Rally { index: 1 }
        ]
    );
    let reads = rig.lock().reads.clone();
    assert!(!reads.contains(&"RALLY_INCL_HOME".to_owned()), "{reads:?}");
    assert!(!reads.contains(&"RALLY_LIMIT_KM".to_owned()), "{reads:?}");

    // An empty profile keeps the vehicle's rally points, so they are the candidates.
    let rig = Rig::ardupilot().await;
    rig.lock().rally = vec![rally(36.36, 127.39, 40.0)];
    let plan = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert_eq!(
        kinds(&plan),
        vec![TargetKind::Home, TargetKind::Rally { index: 0 }]
    );
}

/// N2, N3.
#[tokio::test]
async fn px4_targets_follow_rtl_type() {
    let items = mission_ending(MissionItem::Land);
    // A rally point a few metres from where the mission takes off stays a candidate.
    let profile = SafetyProfile {
        rally: vec![rally(36.35001, 127.38001, 30.0)],
        ..SafetyProfile::default()
    };
    // A22: T25 refuses 5 (decision V3-B2).
    for (rtl_type, landing) in [(0, false), (1, true), (3, true)] {
        let rig = Rig::px4().await;
        rig.lock().put("RTL_TYPE", int(rtl_type));
        let plan = rig
            .prepare_for(&profile, rtl(10), Some(&items), &[])
            .await
            .unwrap();
        let kinds = kinds(&plan);
        assert!(
            kinds.contains(&TargetKind::Home),
            "RTL_TYPE {rtl_type}: {kinds:?}"
        );
        assert!(
            kinds.contains(&TargetKind::Rally { index: 0 }),
            "RTL_TYPE {rtl_type}: {kinds:?}"
        );
        let has_landing = kinds
            .iter()
            .any(|kind| matches!(kind, TargetKind::MissionLanding { .. }));
        assert_eq!(has_landing, landing, "RTL_TYPE {rtl_type}: {kinds:?}");
    }
}

/// N4. Regression guard: the plan check refuses a zero radius, so CIRCLE_RADIUS never matters.
#[test]
fn loiter_turns_radius_never_zero() {
    let plan: MissionPlan = serde_json::from_value(json!({
        "version": 1, "name": "turns", "fences": [], "safety": {},
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": { "m": 20.0, "frame": "relative" } } },
            { "id": "l", "item": { "kind": "loiter_turns", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": { "m": 30.0, "frame": "relative" }, "turns": 2, "radius_m": 0 } },
        ],
        "lanes": [], "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    }))
    .unwrap();
    let issues = validate(
        &plan,
        &Checks {
            launch: Some(point(36.35, 127.38)),
            ..Checks::default()
        },
    );
    assert!(
        issues
            .iter()
            .any(|issue| issue.code == PlanIssueCode::ValueOutOfRange
                && issue
                    .params
                    .get("field")
                    .and_then(|f| f.as_str())
                    .is_some_and(|f| f.contains("radius"))),
        "{issues:?}"
    );
}

/// #106: a return altitude the vehicle reports as NaN is refused by the preview and the
/// safety-only push alike, and a planned one still goes through.
#[tokio::test]
async fn a_non_finite_return_altitude_refuses_the_preview_and_the_push() {
    let mut nan_47 = Vehicle::ardupilot_47();
    nan_47.put("RTL_ALT_M", real(f32::NAN));
    let mut nan_px4 = Vehicle::px4();
    nan_px4.put("RTL_RETURN_ALT", real(f32::NAN));
    for (vehicle, name) in [(nan_47, "RTL_ALT_M"), (nan_px4, "RTL_RETURN_ALT")] {
        let rig = Rig::new(vehicle).await;
        let refused = |error: &simi_http::ApiError| {
            assert_eq!(code(error), "param_value_invalid", "{name}");
            assert_eq!(error.status().as_u16(), 422, "{name}");
            assert_eq!(params(error)["name"], json!(name));
            assert_eq!(params(error)["reason"], json!("not_finite"));
        };

        let error = preview_safety(
            rig.vehicle.as_ref(),
            &rig.turns,
            sysid(S1),
            &empty(),
            Some(rtl(10)),
            builtin(),
            None,
            &[],
        )
        .await
        .expect_err("the preview refuses");
        refused(&simi_http::ApiError::from(error));

        let error = rig.push(&empty(), rtl(10)).await.err().expect("refused");
        refused(&error);
        assert!(rig.sent().is_empty(), "{name}");
        assert_eq!(rig.lock().write_calls, 0, "{name}");

        rig.push(&with_rtl_alt(40.0), rtl(10))
            .await
            .expect("a planned return altitude is judged");
    }
}
