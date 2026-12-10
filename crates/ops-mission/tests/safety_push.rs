//! G4-22 section 2.6: the write phase, its read-back, its record and its audit rows.

mod safety_support;

use std::sync::Arc;
use std::time::Duration;

use ops_api::{Armed, LinkEpoch, LinkUnavailable, MissionError, Onboard, UnverifiedCause};
use ops_mission::plan::{FenceAction, ReserveAction, SafetyProfile};
use ops_mission::safety::{Compared, FenceFault, RallyFault, Reuse, SafetyField, SafetyWarning};
use safety_support::*;
use serde_json::{Value, json};
use simi_http::ApiError;

/// Writes on every table: the RTL altitude, the battery reserve, rally points and the fence
/// action, on top of the RC and link-loss rows.
fn full() -> SafetyProfile {
    SafetyProfile {
        rtl_alt_m: Some(40.0),
        rally: vec![rally(36.36, 127.39, 40.0)],
        fence_action: Some(FenceAction::Rtl),
        ..with_battery(25, ReserveAction::Rtl)
    }
}

fn fences() -> Vec<ops_api::FenceName> {
    vec![fence("north")]
}

async fn push_full(rig: &Rig) -> Result<ops_mission::safety::SafetyPushed, ApiError> {
    rig.push_for(&full(), rtl(10), None, &fences(), &[]).await
}

fn outcome_of(error: &ApiError, item: &str) -> String {
    progress(error)
        .into_iter()
        .find(|(name_, _)| name_ == item)
        .unwrap_or_else(|| panic!("{item} in the progress of {error:?}"))
        .1
}

/// Every item after `item` in the progress was not attempted, and every item before it landed.
fn stops_at(error: &ApiError, item: &str, outcome: &str) {
    let rows = progress(error);
    let at = rows
        .iter()
        .position(|(name_, _)| name_ == item)
        .unwrap_or_else(|| panic!("{item} in {rows:?}"));
    assert_eq!(rows[at].1, outcome, "{rows:?}");
    for (name_, got) in &rows[..at] {
        assert!(
            got == "written" || got == "unchanged",
            "{name_} before {item}: {rows:?}"
        );
    }
    for (name_, got) in &rows[at + 1..] {
        assert_eq!(got, "not_attempted", "{name_} after {item}: {rows:?}");
    }
}

/// P1.
#[tokio::test]
async fn push_applies_and_records_previous() {
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::RallyUpload, |vehicle| {
        assert!(!vehicle.sends.is_empty(), "parameters before rally points");
    });
    rig.lock().on(Stage::FenceUpload, |vehicle| {
        assert!(
            !vehicle.rally_uploads.is_empty(),
            "rally points before the fence"
        );
    });
    let pushed = push_full(&rig).await.unwrap();
    let applied = pushed.applied();
    let param = |name_: &str| {
        applied
            .params
            .iter()
            .find(|param| param.name == name_)
            .unwrap_or_else(|| panic!("{name_} in {:?}", applied.params))
            .clone()
    };
    let rtl_alt = param("RTL_ALT");
    assert_eq!(rtl_alt.previous.exact, "i1500");
    assert_eq!(rtl_alt.value.exact, "i4000");
    assert!(rtl_alt.wrote);
    assert_eq!(rtl_alt.compared, Compared::Whole);
    assert_eq!(
        rtl_alt.fields.iter().copied().collect::<Vec<_>>(),
        vec![SafetyField::RtlAlt]
    );
    let options = param("FS_OPTIONS");
    assert_eq!(
        options.compared,
        Compared::Bits {
            owned: 0b1_0111,
            recorded: 0
        }
    );
    assert!(
        options.fields.contains(&SafetyField::RcLoss)
            && options.fields.contains(&SafetyField::GcsLinkLoss)
    );
    let low = param("BATT_LOW_MAH");
    assert_eq!(low.value.exact, format!("f{:08x}", 1300.0_f32.to_bits()));
    assert!(
        applied
            .premises
            .iter()
            .any(|p| p.name == "BATT_CAPACITY" && p.value.exact == "i5200")
    );
    assert_eq!(applied.rally.previous, Vec::new());
    assert_eq!(applied.rally.value, full().rally);
    assert!(applied.rally.wrote);
    let fence_ = applied.fence.as_ref().expect("the fence is recorded");
    assert_eq!(fence_.names, vec!["north".to_owned()]);
    assert_eq!(fence_.action, FenceAction::Rtl);
    assert!(fence_.wrote);
    assert_eq!(rig.lock().fence_uploads.len(), 1);
    assert_eq!(rig.lock().rally_uploads, vec![full().rally]);
}

/// P2.
#[tokio::test]
async fn equal_values_not_written() {
    let rig = Rig::ardupilot().await;
    push_full(&rig).await.unwrap();
    rig.forget_sends();
    push_full(&rig).await.unwrap();
    assert!(rig.sent().is_empty(), "{:?}", rig.sent());
    assert_eq!(rig.lock().rally_uploads.len(), 1);
    assert_eq!(rig.lock().fence_uploads.len(), 1);
    assert!(!rig.lock().reads.is_empty(), "it still reads back");
}

/// P3.
#[tokio::test]
async fn equal_rally_not_uploaded() {
    let rig = Rig::ardupilot().await;
    rig.lock().rally = full().rally;
    let pushed = push_full(&rig).await.unwrap();
    assert!(rig.lock().rally_uploads.is_empty());
    assert!(!pushed.applied().rally.wrote);
}

/// P4.
#[tokio::test]
async fn equal_onboard_fence_not_uploaded() {
    let rig = Rig::ardupilot().await;
    rig.lock().fence = Some((fences(), FenceAction::Rtl));
    let pushed = push_full(&rig).await.unwrap();
    assert!(rig.lock().fence_uploads.is_empty());
    assert!(!pushed.applied().fence.as_ref().unwrap().wrote);
}

/// P5.
#[tokio::test]
async fn b_site_mission_safety_push() {
    let cases = [
        (Some(Armed::Armed), true, true, "armed"),
        (None, true, true, "armed unknown"),
        (Some(Armed::Disarmed), false, true, "link lost"),
        (Some(Armed::Disarmed), true, false, "identity conflict"),
    ];
    for (armed, alive, trusted, case) in cases {
        let rig = Rig::ardupilot().await;
        let plan = rig.prepare(&with_rtl_alt(40.0), rtl(10)).await.unwrap();
        rig.show(armed, alive, trusted);
        let error = rig.push_plan(plan, &[]).await.err().expect(case);
        assert_eq!(code(&error), "maintenance_blocked", "{case}");
        assert_eq!(error.status().as_u16(), 409);
        let blockers = params(&error)["blockers"].clone();
        assert_eq!(blockers[0]["sysid"], json!(1), "{case}: {blockers}");
        assert!(blockers[0]["reason"].is_string(), "{case}: {blockers}");
        assert!(rig.sent().is_empty(), "{case}: nothing written");
    }
}

/// P5a.
#[tokio::test]
async fn armed_vehicle_equal_safety_values_pass() {
    let rig = Rig::ardupilot().await;
    rig.push(&with_rtl_alt(40.0), rtl(10)).await.unwrap();
    rig.arm();
    rig.forget_sends();
    rig.push(&with_rtl_alt(40.0), rtl(10))
        .await
        .expect("nothing to write, so no guard");
    assert!(rig.sent().is_empty());
    assert!(!rig.lock().reads.is_empty(), "it still reads back");
}

/// P6.
#[tokio::test]
async fn armed_mid_push_stops_before_next_write() {
    let rig = Rig::ardupilot().await;
    let arm = rig.arming();
    rig.vehicle.after_send(move |sends| {
        if sends == 2 {
            arm();
        }
    });
    let error = push_full(&rig).await.err().expect("blocked");
    assert_eq!(code(&error), "maintenance_blocked");
    assert_eq!(params(&error)["onboard"], json!("changed"));
    let rows = progress(&error);
    let written: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, (_, o))| o == "written")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(written.len(), 2, "{rows:?}");
    assert_eq!(rig.sent().len(), 2);
    assert!(
        rows[written[1] + 1..]
            .iter()
            .all(|(_, o)| o == "not_attempted"),
        "the blocked row and the rest are not attempted: {rows:?}"
    );
    assert!(rig.lock().rally_uploads.is_empty());
}

/// P7.
#[tokio::test]
async fn safety_readback_mismatch_is_error() {
    let rig = Rig::ardupilot().await;
    rig.lock()
        .fault_writes("RTL_ALT", [WriteFault::Stores(int(3000))]);
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(error.status().as_u16(), 409);
    let got = params(&error);
    assert_eq!(got["item"], json!("RTL_ALT"));
    assert_eq!(got["wanted"]["exact"], json!("i4000"));
    assert_eq!(got["read"]["exact"], json!("i3000"));
    stops_at(&error, "RTL_ALT", "failed");
    assert!(rig.lock().rally_uploads.is_empty());
    assert!(rig.lock().fence_uploads.is_empty());
}

/// P8.
#[tokio::test]
async fn unconfirmed_write_stops_push() {
    let rig = Rig::ardupilot().await;
    rig.lock().fault_writes("RTL_ALT", [WriteFault::Silent]);
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "safety_unconfirmed");
    assert_eq!(error.status().as_u16(), 503);
    assert_eq!(params(&error)["item"], json!("RTL_ALT"));
    assert_eq!(params(&error)["onboard"], json!("unknown"));
    assert!(rig.lock().rally_uploads.is_empty());
}

/// P9, P19.
#[tokio::test]
async fn final_readback_catches_later_change() {
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::RallyUpload, |vehicle| {
        vehicle.put("RTL_ALT", int(3000));
    });
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(params(&error)["item"], json!("RTL_ALT"));
    assert_eq!(params(&error)["read"]["exact"], json!("i3000"));
    assert!(rig.record().await.is_none());

    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::FenceUpload, |vehicle| {
        vehicle.put("BATT_FS_LOW_ACT", int(0));
    });
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(params(&error)["item"], json!("BATT_FS_LOW_ACT"));
}

/// P10.
#[tokio::test]
async fn readback_compares_owned_bits_only() {
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::RallyUpload, |vehicle| {
        let ParamValue::Int(bits) = vehicle.held("FS_OPTIONS") else {
            unreachable!()
        };
        vehicle.put("FS_OPTIONS", int(bits | 0b10_1000));
    });
    push_full(&rig)
        .await
        .expect("bits outside the compared mask may change");
}

use simi_mavlink::ParamValue;

/// K6.
#[tokio::test]
async fn readback_compares_merged_owned_bits() {
    // bit4 belongs to the GCS rows, bit2 to the RC rows: both are compared.
    for bit in [0b1_0000, 0b0_0100] {
        let rig = Rig::ardupilot().await;
        rig.lock().on(Stage::AfterWrites, move |vehicle| {
            let ParamValue::Int(bits) = vehicle.held("FS_OPTIONS") else {
                unreachable!()
            };
            vehicle.put("FS_OPTIONS", int(bits ^ bit));
        });
        let error = rig.push(&empty(), rtl(10)).await.err().expect("caught");
        assert_eq!(code(&error), "safety_not_verified", "bit {bit:#b}");
        assert_eq!(params(&error)["item"], json!("FS_OPTIONS"));
    }
    // keep_vehicle records bit1 and bit4 without owning them: still compared.
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        let ParamValue::Int(bits) = vehicle.held("FS_OPTIONS") else {
            unreachable!()
        };
        vehicle.put("FS_OPTIONS", int(bits ^ 0b10));
    });
    let error = rig.push(&empty(), keep()).await.err().expect("caught");
    assert_eq!(params(&error)["item"], json!("FS_OPTIONS"));
    // bit3 is neither owned nor recorded.
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        let ParamValue::Int(bits) = vehicle.held("FS_OPTIONS") else {
            unreachable!()
        };
        vehicle.put("FS_OPTIONS", int(bits ^ 0b1000));
    });
    rig.push(&empty(), keep())
        .await
        .expect("bit3 is not compared");
}

/// P11.
#[tokio::test]
async fn partial_failure_reports_and_retry_converges() {
    let rig = Rig::ardupilot().await;
    rig.lock()
        .fault_writes("BATT_LOW_MAH", [WriteFault::Stores(real(1.0))]);
    let error = push_full(&rig).await.err().expect("refused");
    stops_at(&error, "BATT_LOW_MAH", "failed");
    let rows = progress(&error);
    assert!(rows.len() >= 6, "{rows:?}");
    let first_sent = rig.sent();
    let audits = rig.audits("ops.mission.safety_push").await;
    assert!(
        audits.iter().any(|row| row["phase"] == json!("end")),
        "{audits:?}"
    );

    rig.forget_sends();
    push_full(&rig).await.expect("the retry converges");
    let second = rig.sent();
    for name_ in &first_sent {
        if name_ != "BATT_LOW_MAH" {
            assert!(
                !second.contains(name_),
                "{name_} landed the first time: {second:?}"
            );
        }
    }
    assert!(second.contains(&"BATT_LOW_MAH".to_owned()));
}

/// P12.
#[tokio::test]
async fn rally_failure_stops_before_fence() {
    let rig = Rig::ardupilot().await;
    rig.lock().rally_upload_fault = Some(RallyFault::Transfer(MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }));
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "safety_rally_failed");
    assert_eq!(error.status().as_u16(), 409);
    assert!(params(&error).get("cause").is_some());
    assert_eq!(params(&error)["onboard"], json!("changed"));
    assert_eq!(outcome_of(&error, "rally"), "failed");
    assert_eq!(outcome_of(&error, "fence"), "not_attempted");
    assert!(rig.lock().fence_uploads.is_empty());
}

/// P13.
#[tokio::test]
async fn fence_failure_reported() {
    for fault in [
        FenceFault::WouldBreach,
        FenceFault::NotVerified,
        FenceFault::RegistryUnread,
    ] {
        let rig = Rig::ardupilot().await;
        rig.lock().fence_fault = Some(fault.clone());
        let error = push_full(&rig).await.err().expect("refused");
        assert_eq!(code(&error), "safety_fence_failed", "{fault:?}");
        assert_eq!(error.status().as_u16(), 409);
        assert!(params(&error).get("cause").is_some(), "{fault:?}");
        assert_eq!(outcome_of(&error, "fence"), "failed");
    }
}

/// P15.
#[tokio::test]
async fn unset_fence_action_leaves_onboard_fence() {
    let rig = Rig::ardupilot().await;
    rig.lock().fence = Some((vec![fence("old")], FenceAction::Land));
    let pushed = rig
        .push_for(&with_rtl_alt(40.0), rtl(10), None, &fences(), &[])
        .await
        .unwrap();
    assert!(rig.lock().fence_uploads.is_empty());
    assert_eq!(
        rig.lock().fence,
        Some((vec![fence("old")], FenceAction::Land))
    );
    assert_eq!(pushed.applied().fence, None);
}

/// P16.
#[tokio::test]
async fn mission_slot_busy_reported() {
    let rig = Rig::ardupilot().await;
    rig.lock().rally_upload_fault = Some(RallyFault::Transfer(MissionError::Busy));
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "mission_busy");
    assert_eq!(error.status().as_u16(), 409);
    assert!(progress(&error).iter().any(|(_, o)| o == "written"));
}

/// P20.
#[tokio::test]
async fn epoch_change_mid_push_stops() {
    let rig = Arc::new(Rig::ardupilot().await);
    let vehicle = Arc::clone(&rig.vehicle);
    rig.vehicle.after_send(move |sends| {
        if sends == 1 {
            vehicle.lock().epoch = LinkEpoch::fresh();
        }
    });
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "link_epoch_changed");
    assert_eq!(error.status().as_u16(), 409);
    assert_eq!(params(&error)["onboard"], json!("unknown"));
    let rows = progress(&error);
    let written = rows
        .iter()
        .position(|(_, o)| o == "written")
        .expect("the first row landed");
    let rest = &rows[written + 1..];
    assert!(
        rest.iter()
            .all(|(_, o)| o == "not_attempted" || o == "failed"),
        "{rows:?}"
    );
    assert!(
        rest.iter().filter(|(_, o)| o == "failed").count() <= 1,
        "{rows:?}"
    );
    assert_eq!(rig.sent().len(), 1);
}

/// P21.
#[tokio::test]
async fn fast_reboot_lost_value_caught_by_readback() {
    let rig = Rig::px4().await;
    let profile = SafetyProfile {
        rtl_alt_m: Some(40.0),
        rally: vec![rally(36.36, 127.39, 40.0)],
        ..SafetyProfile::default()
    };
    rig.lock().on(Stage::RallyUpload, |vehicle| {
        vehicle.put("RTL_RETURN_ALT", real(30.0));
    });
    let error = rig.push(&profile, rtl(10)).await.err().expect("caught");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(params(&error)["item"], json!("RTL_RETURN_ALT"));
    assert_eq!(
        params(&error)["read"]["exact"],
        json!(format!("f{:08x}", 30.0_f32.to_bits()))
    );
}

/// P22.
#[tokio::test]
async fn link_loss_mid_push_reported() {
    let rig = Rig::ardupilot().await;
    rig.lock().write_refusal = Some(ops_mission::safety::PortError::Link(
        LinkUnavailable::NoRoute,
    ));
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "link_down");
    assert_eq!(error.status().as_u16(), 503);
    assert_eq!(params(&error)["onboard"], json!("untouched"));

    let rig = Rig::ardupilot().await;
    rig.lock().fault_writes(
        "BATT_LOW_MAH",
        [WriteFault::Link(LinkUnavailable::Congested)],
    );
    let error = push_full(&rig).await.err().expect("refused");
    assert_eq!(code(&error), "link_congested");
    assert_eq!(params(&error)["onboard"], json!("changed"));
    assert_eq!(outcome_of(&error, "BATT_LOW_MAH"), "failed");
}

/// P23.
#[tokio::test]
async fn push_runs_to_end_after_cancel() {
    let rig = Arc::new(Rig::ardupilot().await);
    rig.vehicle.hold_writes();
    let request = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { push_full(&rig).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig.lock().write_calls == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the push reaches the writes");
    request.abort();
    let _ = request.await;
    rig.vehicle.release_writes();
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig.record().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the push finished after its caller left");
    assert!(!rig.sent().is_empty());
    let audits = rig.audits("ops.mission.safety_push").await;
    assert!(
        audits.iter().any(|row| row["phase"] == json!("end")),
        "{audits:?}"
    );
}

/// P24.
#[tokio::test]
async fn push_audits_start_before_first_write() {
    let rig = Arc::new(Rig::ardupilot().await);
    rig.push(&empty(), rtl(10)).await.unwrap();
    assert!(rig.record().await.is_some());
    let before = rig.audits("ops.mission.safety_push").await.len();
    rig.forget_sends();
    rig.vehicle.hold_writes();
    let push = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { push_full(&rig).await.map(drop) }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig.lock().write_calls < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the push reaches the writes");
    assert!(rig.sent().is_empty(), "no write yet");
    let rows = rig.audits("ops.mission.safety_push").await;
    assert_eq!(rows.len(), before + 1, "{rows:?}");
    assert_eq!(rows.last().unwrap()["phase"], json!("start"));
    assert!(
        rig.record().await.is_none(),
        "the record is cleared before the first write"
    );
    rig.vehicle.release_writes();
    push.await.unwrap().unwrap();
}

/// P25.
#[tokio::test]
async fn no_audit_when_nothing_written() {
    for choice in [rtl(10), land(10), continues(10)] {
        let rig = Rig::ardupilot().await;
        rig.push(&with_rtl_alt(40.0), choice).await.unwrap();
        let before = rig.audits("ops.mission.safety_push").await.len();
        rig.push(&with_rtl_alt(40.0), choice).await.unwrap();
        assert_eq!(
            rig.audits("ops.mission.safety_push").await.len(),
            before,
            "{choice:?}"
        );
    }
}

/// P26.
#[tokio::test]
async fn safety_push_audited_with_sysid() {
    let rig = Rig::ardupilot().await;
    push_full(&rig).await.unwrap();
    let rows = rig.audits("ops.mission.safety_push").await;
    let phases: Vec<&Value> = rows.iter().map(|row| &row["phase"]).collect();
    assert_eq!(phases, vec![&json!("start"), &json!("end")], "{rows:?}");
    for row in &rows {
        assert_eq!(row["sysid"], json!(1), "{row}");
    }
    let end = &rows[1];
    assert_eq!(
        end["link_loss"]["choice"],
        json!({ "action": "rtl", "gcs_timeout_s": 10 })
    );
    let items = end["items"].as_array().expect("items");
    let rtl_alt = items
        .iter()
        .find(|item| item["item"] == json!("RTL_ALT"))
        .expect("RTL_ALT");
    assert_eq!(rtl_alt["outcome"], json!("written"));
    assert!(rtl_alt.get("previous").is_some() && rtl_alt.get("wanted").is_some());
}

/// P28.
#[tokio::test]
async fn safety_only_push() {
    let rig = Rig::ardupilot().await;
    let plan = rig.prepare(&empty(), continues(10)).await.unwrap();
    assert!(
        !plan
            .warnings
            .iter()
            .any(|w| matches!(w, SafetyWarning::MissionEndIgnoresLinkLoss { .. })),
        "no mission, so no mission-end warning"
    );
    let pushed = rig.push_plan(plan, &[]).await.unwrap();
    assert_eq!(pushed.applied().link_loss.choice, continues(10));
    assert!(rig.record().await.is_some());
}

/// P37 (coordinator decision N8 after design review 4).
#[tokio::test]
async fn safety_only_push_warns_when_mission_on_vehicle() {
    let rig = Rig::ardupilot().await;
    rig.lock().mission_on_vehicle = true;
    let pushed = rig.push(&empty(), rtl(10)).await.unwrap();
    assert!(
        pushed
            .applied()
            .warnings
            .contains(&SafetyWarning::MissionOnVehicle)
    );

    let rig = Rig::ardupilot().await;
    let pushed = rig.push(&empty(), rtl(10)).await.unwrap();
    assert!(
        !pushed
            .applied()
            .warnings
            .contains(&SafetyWarning::MissionOnVehicle)
    );
}

/// P29.
#[tokio::test]
async fn push_records_last_verified() {
    let rig = Rig::ardupilot().await;
    let pushed = push_full(&rig).await.unwrap();
    let (first, firmware, version_, applied) = rig.record().await.expect("recorded");
    assert_eq!(firmware, "ardupilot");
    assert_eq!(version_, "4.6.3");
    assert_eq!(applied, serde_json::to_value(pushed.applied()).unwrap());
    assert_eq!(applied["firmware"], json!("ardupilot"));
    assert_eq!(applied["firmware_version"], json!("4.6.3"));

    push_full(&rig).await.unwrap();
    let (second, ..) = rig.record().await.expect("recorded again");
    assert!(
        second > first,
        "a push with nothing written still replaces the record"
    );
}

/// P30.
#[tokio::test]
async fn refused_push_keeps_record() {
    let rig = Rig::ardupilot().await;
    push_full(&rig).await.unwrap();
    let (id, ..) = rig.record().await.unwrap();

    rig.lock().put("RTL_ALT_TYPE", int(1));
    assert!(push_full(&rig).await.is_err());
    assert_eq!(rig.record().await.unwrap().0, id, "refused in prepare");
    rig.lock().put("RTL_ALT_TYPE", int(0));

    let items = vec![
        ops_mission::plan::MissionItem::Takeoff {
            alt: ops_mission::plan::PlanAltitude {
                m: 20.0,
                frame: ops_mission::plan::AltitudeFrame::Relative,
            },
        },
        ops_mission::plan::MissionItem::LoiterUnlimited {
            at: Some(point(36.351, 127.381)),
            alt: ops_mission::plan::PlanAltitude {
                m: 30.0,
                frame: ops_mission::plan::AltitudeFrame::Relative,
            },
        },
    ];
    let error = rig
        .push_for(&with_rtl_alt(60.0), continues(10), Some(&items), &[], &[])
        .await
        .err()
        .expect("the ack is missing");
    assert_eq!(code(&error), "warning_ack_required");
    assert_eq!(
        rig.record().await.unwrap().0,
        id,
        "refused before the first write"
    );
}

/// P33. Only `push_safety` makes the token (its field is private), and it carries what was
/// recorded.
#[tokio::test]
async fn only_push_safety_makes_the_token() {
    let rig = Rig::px4().await;
    let pushed = rig.push(&with_rtl_alt(40.0), rtl(10)).await.unwrap();
    let (.., recorded) = rig.record().await.unwrap();
    assert_eq!(serde_json::to_value(pushed.applied()).unwrap(), recorded);
    assert_eq!(pushed.applied().firmware_version, "1.18.0");
}

/// P34.
#[tokio::test]
async fn final_readback_catches_changed_premise() {
    type Change = fn(&mut Vehicle);
    type Case = (
        fn() -> Vehicle,
        SafetyProfile,
        &'static str,
        Change,
        &'static str,
        &'static str,
    );
    let cases: [Case; 7] = [
        (
            Vehicle::px4,
            empty(),
            "COM_RC_IN_MODE",
            |v| v.put("COM_RC_IN_MODE", int(4)),
            "i3",
            "i4",
        ),
        (
            Vehicle::ardupilot,
            empty(),
            "RC_OPTIONS",
            |v| v.put("RC_OPTIONS", int(1)),
            "i0",
            "i1",
        ),
        (
            Vehicle::px4,
            empty(),
            "RTL_TYPE",
            |v| v.put("RTL_TYPE", int(2)),
            "i0",
            "i2",
        ),
        (
            Vehicle::px4,
            with_battery(10, ReserveAction::Rtl),
            "BAT1_SOURCE",
            |v| v.put("BAT1_SOURCE", int(-1)),
            "i0",
            "i-1",
        ),
        (
            Vehicle::ardupilot,
            with_battery(25, ReserveAction::Rtl),
            "BATT_CAPACITY",
            |v| v.put("BATT_CAPACITY", int(4000)),
            "i5200",
            "i4000",
        ),
        (
            Vehicle::ardupilot,
            empty(),
            "RTL_CONE_SLOPE",
            |v| v.put("RTL_CONE_SLOPE", real(1.0)),
            "f40400000",
            "f3f800000",
        ),
        (
            Vehicle::ardupilot,
            empty(),
            "RTL_ALT_FINAL",
            |v| v.put("RTL_ALT_FINAL", int(200)),
            "i0",
            "i200",
        ),
    ];
    for (build, profile, item, change, wanted, read) in cases {
        let rig = Rig::new(build()).await;
        rig.lock().on(Stage::AfterWrites, change);
        let error = rig
            .push(&profile, rtl(10))
            .await
            .err()
            .unwrap_or_else(|| panic!("{item} caught"));
        assert_eq!(code(&error), "safety_not_verified", "{item}");
        assert_eq!(error.status().as_u16(), 409);
        let got = params(&error);
        assert_eq!(got["item"], json!(item), "{got}");
        assert_eq!(got["wanted"]["exact"], json!(wanted), "{item}: {got}");
        assert_eq!(got["read"]["exact"], json!(read), "{item}: {got}");
        assert!(
            got.get("progress").is_some() && got.get("onboard").is_some(),
            "{got}"
        );
        assert!(rig.record().await.is_none(), "{item}: no record");
    }
}

/// P35 (coordinator decision N1 after design review 4). The fence upload turns the polygon bit
/// on; only bit0 of FENCE_TYPE is compared.
#[tokio::test]
async fn fence_stage_polygon_bit_passes_readback() {
    let rig = Rig::ardupilot().await;
    assert!(same(rig.held("FENCE_TYPE"), int(0b011)));
    let pushed = push_full(&rig)
        .await
        .expect("the polygon bit is not compared");
    assert!(
        same(rig.held("FENCE_TYPE"), int(0b111)),
        "the fake upload set bit2"
    );
    let fence_type = pushed
        .applied()
        .params
        .iter()
        .find(|param| param.name == "FENCE_TYPE")
        .expect("FENCE_TYPE recorded");
    assert_eq!(
        fence_type.compared,
        Compared::Bits {
            owned: 0,
            recorded: 0b1111
        }
    );
    assert!(!fence_type.wrote);

    // Amendment A10: bit2 off after the push turns the onboard polygon fence off, so the start
    // check refuses.
    rig.lock().put("FENCE_TYPE", int(0b011));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("FENCE_TYPE")
        })
    );
    rig.lock().put("FENCE_TYPE", int(0b110));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("FENCE_TYPE")
        })
    );
}

/// P36 (coordinator decision N2 after design review 4).
#[tokio::test]
async fn unset_rtl_alt_is_a_premise() {
    let rig = Rig::ardupilot().await;
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.put("RTL_ALT", int(500));
    });
    let error = rig.push(&empty(), rtl(10)).await.err().expect("caught");
    assert_eq!(code(&error), "safety_not_verified");
    assert_eq!(params(&error)["item"], json!("RTL_ALT"));
    assert_eq!(params(&error)["wanted"]["exact"], json!("i1500"));
    assert_eq!(params(&error)["read"]["exact"], json!("i500"));

    let rig = Rig::px4().await;
    rig.lock().on(Stage::AfterWrites, |vehicle| {
        vehicle.put("RTL_RETURN_ALT", real(5.0));
    });
    let error = rig.push(&empty(), rtl(10)).await.err().expect("caught");
    assert_eq!(params(&error)["item"], json!("RTL_RETURN_ALT"));

    // After a push, the start check compares the premise too.
    let rig = Rig::ardupilot().await;
    rig.push(&empty(), rtl(10)).await.unwrap();
    rig.lock().put("RTL_ALT", int(500));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Differs {
            name: name("RTL_ALT")
        })
    );
}
