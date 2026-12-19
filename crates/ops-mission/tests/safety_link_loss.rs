//! G4-22 section 2.4: the operator's link-loss choice, its request boundary, its warnings, and
//! what `keep_vehicle` records and compares.

mod safety_support;

use ops_api::UnverifiedCause;
use ops_mission::plan::{AltitudeFrame, MissionItem, PlanAltitude};
use ops_mission::safety::{
    AckWarning, Compared, ConfirmLinkLoss, CurrentLinkLoss, LinkLossChoice, Reuse, SafetyWarning,
    require_link_loss,
};
use safety_support::*;
use serde_json::json;
use simi_http::ApiError;

fn boundary(link_loss: Option<LinkLossChoice>, confirm: Option<ConfirmLinkLoss>) -> ApiError {
    match require_link_loss(link_loss, confirm) {
        Ok(choice) => panic!("refused, got {:?}", choice.choice()),
        Err(error) => ApiError::from(error),
    }
}

fn above_home(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Relative,
    }
}

/// Takeoff, one waypoint, then `end`.
fn mission(end: MissionItem) -> Vec<MissionItem> {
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

fn waypoint_end() -> MissionItem {
    MissionItem::Waypoint {
        at: Some(point(36.352, 127.382)),
        alt: above_home(30.0),
        hold_s: 0.0,
        accept_radius_m: 0.0,
    }
}

fn loiter_unlimited() -> MissionItem {
    MissionItem::LoiterUnlimited {
        at: Some(point(36.352, 127.382)),
        alt: above_home(30.0),
    }
}

fn loiter_time() -> MissionItem {
    MissionItem::LoiterTime {
        at: Some(point(36.352, 127.382)),
        alt: above_home(30.0),
        time_s: 30.0,
    }
}

fn ends_ignored(warnings: &[SafetyWarning]) -> bool {
    warnings
        .iter()
        .any(|warning| matches!(warning, SafetyWarning::MissionEndIgnoresLinkLoss { .. }))
}

/// [`warnings_for`] with `profile` (amendment A15).
async fn warnings_with(
    rig: &Rig,
    profile: &ops_mission::plan::SafetyProfile,
    choice: LinkLossChoice,
    end: MissionItem,
) -> Vec<SafetyWarning> {
    let items = mission(end);
    match rig.prepare_for(profile, choice, Some(&items), &[]).await {
        Ok(plan) => plan.warnings,
        Err(error) => panic!("prepare passes: {error:?}"),
    }
}

async fn warnings_for(rig: &Rig, choice: LinkLossChoice, end: MissionItem) -> Vec<SafetyWarning> {
    let items = mission(end);
    match rig.prepare_for(&empty(), choice, Some(&items), &[]).await {
        Ok(plan) => plan.warnings,
        Err(error) => panic!("prepare passes: {error:?}"),
    }
}

/// U1.
#[test]
fn link_loss_required_refused() {
    for confirm in [None, Some(ConfirmLinkLoss::Off)] {
        let error = boundary(None, confirm);
        assert_eq!(code(&error), "link_loss_required");
        assert_eq!(error.status().as_u16(), 422);
    }
}

/// U6.
#[tokio::test]
async fn keep_vehicle_records_vehicle_values() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(5));
    rig.lock().put("FS_GCS_TIMEOUT", real(20.0));
    rig.lock().put("FS_OPTIONS", int(0));
    let pushed = rig.push(&empty(), keep()).await.unwrap();
    let sent = rig.sent();
    for name_ in ["FS_GCS_ENABLE", "FS_GCS_TIMEOUT"] {
        assert!(
            !sent.contains(&name_.to_owned()),
            "{name_} not written: {sent:?}"
        );
    }
    let applied = pushed.applied();
    assert_eq!(applied.link_loss.choice, keep());
    assert_eq!(
        applied.link_loss.confirm,
        Some(ConfirmLinkLoss::KeepVehicle)
    );
    assert_eq!(applied.link_loss.vehicle, CurrentLinkLoss::Choice(land(20)));
    let enable = applied
        .params
        .iter()
        .find(|param| param.name == "FS_GCS_ENABLE")
        .expect("the GCS value is recorded");
    assert!(!enable.wrote);
    assert_eq!(enable.value.exact, "i5");
    assert_eq!(enable.previous.exact, "i5");
}

/// U7, U8.
#[test]
fn link_loss_confirm_required() {
    for (choice, confirm) in [
        (off(), None),
        (keep(), None),
        (off(), Some(ConfirmLinkLoss::KeepVehicle)),
        (keep(), Some(ConfirmLinkLoss::Off)),
    ] {
        let error = boundary(Some(choice), confirm);
        assert_eq!(
            code(&error),
            "link_loss_confirm_required",
            "{choice:?} {confirm:?}"
        );
        assert_eq!(error.status().as_u16(), 409);
        let got = params(&error);
        assert_eq!(
            got["choice"],
            serde_json::to_value(choice).unwrap(),
            "{got}"
        );
        assert!(got["warnings"].is_array(), "{got}");
    }
    let error = boundary(Some(off()), None);
    let warnings = params(&error)["warnings"].clone();
    assert!(
        warnings
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == &json!("no_gcs_failsafe") || w["code"] == json!("no_gcs_failsafe")),
        "U13: the 409 carries the warning: {warnings}"
    );
    assert!(require_link_loss(Some(off()), Some(ConfirmLinkLoss::Off)).is_ok());
    assert!(require_link_loss(Some(keep()), Some(ConfirmLinkLoss::KeepVehicle)).is_ok());
}

/// U9.
#[test]
fn confirm_with_active_choice_refused() {
    for choice in [rtl(10), land(10), continues(10)] {
        for confirm in [ConfirmLinkLoss::Off, ConfirmLinkLoss::KeepVehicle] {
            let error = boundary(Some(choice), Some(confirm));
            assert_eq!(code(&error), "link_loss_confirm_unexpected");
            assert_eq!(error.status().as_u16(), 422);
            assert_eq!(
                params(&error)["choice"],
                serde_json::to_value(choice).unwrap()
            );
        }
        assert!(require_link_loss(Some(choice), None).is_ok());
    }
}

/// U10.
#[tokio::test]
async fn confirmed_off_or_keep_always_audited() {
    for (choice, confirm) in [(off(), "off"), (keep(), "keep_vehicle")] {
        let rig = Rig::ardupilot().await;
        // The RC rows and, for off, FS_GCS_ENABLE already hold what the push wants.
        rig.lock().put("FS_THR_ENABLE", int(1));
        rig.lock().put("FS_OPTIONS", int(0b0_0100));
        rig.push(&empty(), choice).await.unwrap();
        assert!(
            rig.sent().is_empty(),
            "{choice:?}: nothing to write: {:?}",
            rig.sent()
        );
        let rows = rig.audits("ops.mission.safety_push").await;
        assert!(
            !rows.is_empty(),
            "{choice:?}: a row even with nothing written"
        );
        let row = rows.last().unwrap();
        assert_eq!(row["sysid"], json!(1), "{row}");
        assert_eq!(row["link_loss"]["confirm"], json!(confirm), "{row}");
        assert_eq!(
            row["link_loss"]["choice"],
            serde_json::to_value(choice).unwrap(),
            "{row}"
        );
        if let Some(wrote) = row.get("wrote") {
            assert_eq!(wrote, &json!(false), "{row}");
        }
        for item in row["items"].as_array().into_iter().flatten() {
            assert_ne!(item["outcome"], json!("written"), "{row}");
        }
    }
}

/// U11.
#[test]
fn link_loss_timeout_bounded() {
    for timeout in [0, 4, 121, 600] {
        for choice in [
            LinkLossChoice::Rtl {
                gcs_timeout_s: timeout,
            },
            LinkLossChoice::Land {
                gcs_timeout_s: timeout,
            },
            LinkLossChoice::Continue {
                gcs_timeout_s: timeout,
            },
        ] {
            let error = boundary(Some(choice), None);
            assert_eq!(code(&error), "link_loss_invalid");
            assert_eq!(error.status().as_u16(), 422);
            assert_eq!(
                params(&error),
                json!({ "field": "gcs_timeout_s", "min": 5, "max": 120 })
            );
        }
    }
    for timeout in [5, 120] {
        assert!(require_link_loss(Some(rtl(timeout)), None).is_ok());
    }
}

/// U12, U12c.
#[tokio::test]
async fn mission_end_warns_when_link_loss_continues() {
    let rig = Rig::ardupilot().await;
    assert!(ends_ignored(
        &warnings_for(&rig, continues(10), waypoint_end()).await
    ));
    let rig = Rig::ardupilot().await;
    assert!(ends_ignored(
        &warnings_for(&rig, continues(10), loiter_unlimited()).await
    ));
    let rig = Rig::ardupilot().await;
    assert!(!ends_ignored(
        &warnings_for(&rig, continues(10), MissionItem::Land).await
    ));
    let rig = Rig::ardupilot().await;
    assert!(
        !ends_ignored(&warnings_for(&rig, continues(10), MissionItem::Rtl).await),
        "final altitude 0 lands"
    );
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(-100));
    assert!(
        !ends_ignored(&warnings_for(&rig, continues(10), MissionItem::Rtl).await),
        "a final altitude below 0 lands"
    );
    for choice in [rtl(10), land(10)] {
        let rig = Rig::ardupilot().await;
        assert!(
            !ends_ignored(&warnings_for(&rig, choice, waypoint_end()).await),
            "{choice:?}"
        );
    }

    let rig = Rig::px4().await;
    assert!(ends_ignored(
        &warnings_for(&rig, continues(10), loiter_unlimited()).await
    ));
    for end in [
        MissionItem::Rtl,
        MissionItem::Land,
        loiter_time(),
        waypoint_end(),
    ] {
        let rig = Rig::px4().await;
        assert!(
            !ends_ignored(&warnings_for(&rig, continues(10), end.clone()).await),
            "{end:?}"
        );
    }
}

/// U12a.
#[tokio::test]
async fn mission_end_warning_needs_ack() {
    let rig = Rig::ardupilot().await;
    let items = mission(waypoint_end());
    let plan = rig
        .prepare_for(&empty(), continues(10), Some(&items), &[])
        .await
        .unwrap();
    let error = rig
        .push_plan(plan, &[])
        .await
        .err()
        .expect("refused without the ack");
    assert_eq!(code(&error), "warning_ack_required");
    assert_eq!(error.status().as_u16(), 422);
    assert_eq!(
        params(&error)["warnings"],
        json!(["mission_end_ignores_link_loss"])
    );
    assert!(rig.sent().is_empty());

    let rig = Rig::ardupilot().await;
    rig.push_for(
        &empty(),
        continues(10),
        Some(&items),
        &[],
        &[AckWarning::MissionEndIgnoresLinkLoss],
    )
    .await
    .unwrap();
}

/// U12b.
#[tokio::test]
async fn stale_warning_ack_refused() {
    let rig = Rig::ardupilot().await;
    let items = mission(waypoint_end());
    let plan = rig
        .prepare_for(&empty(), rtl(10), Some(&items), &[])
        .await
        .unwrap();
    let error = rig
        .push_plan(plan, &[AckWarning::MissionEndIgnoresLinkLoss])
        .await
        .err()
        .expect("a stale ack is refused");
    assert_eq!(code(&error), "warning_ack_unexpected");
    assert_eq!(error.status().as_u16(), 422);
    assert_eq!(
        params(&error)["warnings"],
        json!(["mission_end_ignores_link_loss"])
    );
    assert!(rig.sent().is_empty());
}

/// U12d. Amendment A15: the profile carries a landing battery reserve, so the hover (M1) warns
/// instead of refusing (M4).
#[tokio::test]
async fn rtl_end_with_final_altitude_warns() {
    let landing = with_battery(25, ops_mission::plan::ReserveAction::Land);
    let rig = Rig::ardupilot().await;
    rig.lock().put("RTL_ALT_FINAL", int(200));
    assert!(ends_ignored(
        &warnings_with(&rig, &landing, continues(10), MissionItem::Rtl).await
    ));

    let rig = Rig::ardupilot_47().await;
    rig.lock().put("RTL_ALT_FINAL_M", real(2.0));
    assert!(ends_ignored(
        &warnings_with(&rig, &landing, continues(10), MissionItem::Rtl).await
    ));
}

/// U12e, U12f.
#[tokio::test]
async fn keep_vehicle_mission_end_follows_vehicle_bits() {
    for (enable, options, warns) in [
        (1, 18, true),
        (3, 0b10, true),
        (5, 0b10, true),
        (1, 16, false),
        (1, 0, false),
    ] {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FS_GCS_ENABLE", int(enable));
        rig.lock().put("FS_OPTIONS", int(options));
        let warnings = warnings_for(&rig, keep(), waypoint_end()).await;
        assert_eq!(
            ends_ignored(&warnings),
            warns,
            "FS_GCS_ENABLE {enable}, FS_OPTIONS {options}"
        );
    }

    for (except, end, warns) in [
        (0b010, MissionItem::Rtl, true),
        (0b010, waypoint_end(), true),
        (0b001, loiter_unlimited(), true),
        (0b001, MissionItem::Rtl, false),
        (0b000, loiter_unlimited(), false),
    ] {
        let rig = Rig::px4().await;
        rig.lock().put("NAV_DLL_ACT", int(2));
        rig.lock().put("COM_DLL_EXCEPT", int(except));
        let warnings = warnings_for(&rig, keep(), end.clone()).await;
        assert_eq!(
            ends_ignored(&warnings),
            warns,
            "COM_DLL_EXCEPT {except:#b}, end {end:?}"
        );
    }
    let rig = Rig::px4().await;
    rig.lock().put("NAV_DLL_ACT", int(0));
    rig.lock().put("COM_DLL_EXCEPT", int(0b010));
    let warnings = warnings_for(&rig, keep(), loiter_unlimited()).await;
    assert!(!ends_ignored(&warnings));
    assert!(warnings.contains(&SafetyWarning::NoGcsFailsafe));
}

/// U13.
#[tokio::test]
async fn off_warns_no_failsafe_in_gcs_modes() {
    for rig in [Rig::ardupilot().await, Rig::px4().await] {
        let plan = rig.prepare(&empty(), off()).await.unwrap();
        assert!(
            plan.warnings.contains(&SafetyWarning::NoGcsFailsafe),
            "{:?}",
            plan.warnings
        );
        let pushed = rig.push_plan(plan, &[]).await.unwrap();
        assert!(
            pushed
                .applied()
                .warnings
                .contains(&SafetyWarning::NoGcsFailsafe)
        );
    }
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(0));
    let plan = rig.prepare(&empty(), keep()).await.unwrap();
    assert!(plan.warnings.contains(&SafetyWarning::NoGcsFailsafe));

    let rig = Rig::ardupilot().await;
    let plan = rig.prepare(&empty(), rtl(10)).await.unwrap();
    assert!(!plan.warnings.contains(&SafetyWarning::NoGcsFailsafe));
}

/// U15.
#[tokio::test]
async fn keep_vehicle_accepts_vehicle_specific() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(3));
    let pushed = rig.push(&empty(), keep()).await.unwrap();
    assert!(matches!(
        pushed.applied().link_loss.vehicle,
        CurrentLinkLoss::VehicleSpecific { .. }
    ));
    assert!(
        same(rig.held("FS_GCS_ENABLE"), int(3)),
        "the vehicle keeps its value"
    );
}

/// U17.
#[tokio::test]
async fn keep_vehicle_warns_inert_gcs_failsafe() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(1));
    rig.lock().put("FS_GCS_TIMEOUT", real(10.0));
    rig.lock().put("FS_OPTIONS", int(0));
    rig.lock().put("SYSID_MYGCS", int(254));
    let plan = rig.prepare(&empty(), keep()).await.unwrap();
    assert!(
        plan.warnings.contains(&SafetyWarning::GcsFailsafeInert),
        "{:?}",
        plan.warnings
    );
    rig.push_plan(plan, &[]).await.unwrap();
}

/// U19.
#[tokio::test]
async fn keep_vehicle_compares_recorded_gcs_values() {
    let rig = Rig::ardupilot().await;
    let pushed = rig.push(&empty(), keep()).await.unwrap();
    let compared = |name_: &str| {
        pushed
            .applied()
            .params
            .iter()
            .find(|param| param.name == name_)
            .unwrap_or_else(|| panic!("{name_} recorded"))
            .compared
    };
    assert_eq!(compared("FS_GCS_ENABLE"), Compared::Whole);
    assert_eq!(compared("FS_GCS_TIMEOUT"), Compared::Whole);
    assert_eq!(
        compared("FS_OPTIONS"),
        Compared::Bits {
            owned: 0b0_0101,
            recorded: 0b1_0010
        }
    );

    let rig = Rig::px4().await;
    let pushed = rig.push(&empty(), keep()).await.unwrap();
    let compared = |name_: &str| {
        pushed
            .applied()
            .params
            .iter()
            .find(|param| param.name == name_)
            .unwrap_or_else(|| panic!("{name_} recorded"))
            .compared
    };
    assert_eq!(compared("NAV_DLL_ACT"), Compared::Whole);
    assert_eq!(compared("COM_DL_LOSS_T"), Compared::Whole);
    assert_eq!(
        compared("COM_DLL_EXCEPT"),
        Compared::Bits {
            owned: 0,
            recorded: 0b111
        }
    );
}

/// U20.
#[tokio::test]
async fn keep_vehicle_recorded_change_refuses_start() {
    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(1));
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.put("FS_GCS_ENABLE", int(5));
    });
    let error = rig
        .push(&empty(), keep())
        .await
        .err()
        .expect("the change is caught");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(error.status().as_u16(), 409);
    let got = params(&error);
    assert_eq!(got["item"], json!("FS_GCS_ENABLE"));
    assert_eq!(got["wanted"]["exact"], json!("i1"), "{got}");
    assert_eq!(got["read"]["exact"], json!("i5"), "{got}");
    assert!(rig.record().await.is_none());

    let rig = Rig::ardupilot().await;
    rig.lock().put("FS_GCS_ENABLE", int(1));
    rig.push(&empty(), keep()).await.unwrap();
    rig.lock().put("FS_GCS_ENABLE", int(5));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("FS_GCS_ENABLE")
        })
    );
}
