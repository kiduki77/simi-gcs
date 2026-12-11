//! G4-22 section 2.9: the stored verification and the check every GCS mission entry runs.

mod safety_support;

use std::sync::Arc;
use std::time::Duration;

use ops_api::{LinkUnavailable, UnverifiedCause};
use ops_mission::safety::{IndexRefusal, PASS_REUSE, Reuse, VERIFY_DEADLINE};
use safety_support::*;
use simi_mavlink::{Firmware, ParamValue};
use simi_store::StoreError;
use tokio::time::Instant;

fn differs(text: &str) -> Result<(), UnverifiedCause> {
    Err(UnverifiedCause::Differs { name: name(text) })
}

async fn pushed(build: fn() -> Vehicle) -> Rig {
    let rig = Rig::new(build()).await;
    rig.push(&with_rtl_alt(40.0), rtl(10))
        .await
        .expect("the push lands");
    rig.forget_sends();
    rig
}

/// V1.
#[tokio::test]
async fn verify_passes_when_equal() {
    for build in [
        Vehicle::ardupilot as fn() -> Vehicle,
        Vehicle::ardupilot_47,
        Vehicle::px4,
    ] {
        let rig = pushed(build).await;
        assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
        assert!(!rig.lock().reads.is_empty(), "the check reads the vehicle");
    }
}

/// V2.
#[tokio::test]
async fn verify_refuses_changed_value() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock().put("RTL_ALT", int(3000));
    assert_eq!(rig.verify(Reuse::Fresh).await, differs("RTL_ALT"));

    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock().put("RC_OPTIONS", int(0b100));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        differs("RC_OPTIONS"),
        "a premise is compared whole"
    );

    let rig = pushed(Vehicle::px4).await;
    rig.lock().put("RTL_TYPE", int(1));
    assert_eq!(rig.verify(Reuse::Fresh).await, differs("RTL_TYPE"));

    let rig = pushed(Vehicle::px4).await;
    let ParamValue::Int(bits) = rig.held("COM_RCL_EXCEPT") else {
        unreachable!()
    };
    rig.lock().put("COM_RCL_EXCEPT", int(bits | 0b10_0000));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Ok(()),
        "bits outside the mask are not compared"
    );
}

/// V3.
#[tokio::test(start_paused = true)]
async fn verify_refuses_when_unreadable() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock()
        .fault_reads("RTL_ALT", [ReadFault::NoResponse; 3]);
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Unreadable {
            name: Some(name("RTL_ALT"))
        })
    );

    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock()
        .fault_reads("FS_OPTIONS", [ReadFault::Link(LinkUnavailable::NoRoute); 3]);
    assert!(matches!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Unreadable { .. })
    ));
}

/// V4.
#[tokio::test]
async fn verify_refuses_without_record() {
    let rig = Rig::ardupilot().await;
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::NeverPushed)
    );
    assert!(
        rig.lock().reads.is_empty(),
        "nothing to compare, nothing read"
    );
}

/// V5.
#[tokio::test]
async fn failed_push_clears_record() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock()
        .fault_writes("RTL_ALT", [WriteFault::Stores(int(3000))]);
    assert!(rig.push(&with_rtl_alt(60.0), rtl(10)).await.is_err());
    assert!(rig.record().await.is_none());
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::NeverPushed)
    );
}

/// V6.
#[tokio::test]
async fn verify_refuses_other_board() {
    let rig = pushed(Vehicle::ardupilot).await;
    {
        let mut vehicle = rig.lock();
        vehicle.firmware = Firmware::Px4;
        vehicle.version = Some(version(1, 18, 0));
    }
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::BoardChanged)
    );
    assert!(rig.lock().reads.is_empty());
}

/// V6a.
#[tokio::test]
async fn verify_refuses_reflashed_firmware() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock().version = Some(version(4, 7, 3));
    let started = Instant::now();
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::BoardChanged)
    );
    assert!(
        rig.lock().reads.is_empty(),
        "no read of a renamed parameter"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
}

/// V6b.
#[tokio::test]
async fn verify_waits_for_firmware_version() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock().version = None;
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Unreadable { name: None })
    );
    assert!(rig.lock().reads.is_empty());
}

/// V6c.
#[tokio::test]
async fn applied_record_always_has_firmware_version() {
    let rig = Rig::px4().await;
    let pushed_ = rig.push(&empty(), rtl(10)).await.unwrap();
    assert_eq!(pushed_.applied().firmware_version, "1.18.0");
    let (_, _, version_, applied) = rig.record().await.unwrap();
    assert_eq!(version_, "1.18.0");
    assert_eq!(applied["firmware_version"], serde_json::json!("1.18.0"));

    let refused = rig
        .store
        .write(simi_store::Durability::Critical, |conn| {
            conn.execute(
                "INSERT INTO mission_safety_verified \
                 (sysid, firmware, firmware_version, link_epoch, applied_json, verified_at_ms) \
                 VALUES (2, 'px4', NULL, 1, '{}', 0)",
                [],
            )
            .map_err(StoreError::from)
        })
        .await;
    assert!(
        refused.is_err(),
        "the store refuses a record without a version"
    );
}

/// V7.
#[tokio::test]
async fn verify_reads_by_name_across_epochs() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.new_epoch();
    rig.lock().index = Err(IndexRefusal::NotLoaded);
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Ok(()),
        "a new epoch is no reason to refuse"
    );
    assert!(rig.lock().reads.contains(&"RTL_ALT".to_owned()));
}

/// V8.
#[tokio::test]
async fn verify_keep_vehicle_against_recorded() {
    let push_keep = || async {
        let rig = Rig::ardupilot().await;
        rig.lock().put("FS_GCS_ENABLE", int(1));
        rig.lock().put("FS_GCS_TIMEOUT", real(10.0));
        rig.push(&empty(), keep()).await.unwrap();
        rig
    };
    let rig = push_keep().await;
    rig.lock().put("FS_GCS_TIMEOUT", real(20.0));
    assert_eq!(rig.verify(Reuse::Fresh).await, differs("FS_GCS_TIMEOUT"));

    let rig = push_keep().await;
    let ParamValue::Int(bits) = rig.held("FS_OPTIONS") else {
        unreachable!()
    };
    rig.lock().put("FS_OPTIONS", int(bits ^ 0b10));
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        differs("FS_OPTIONS"),
        "bit1 is recorded"
    );

    let rig = push_keep().await;
    let ParamValue::Int(bits) = rig.held("FS_OPTIONS") else {
        unreachable!()
    };
    rig.lock().put("FS_OPTIONS", int(bits ^ 0b1000));
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()), "bit3 is not");
}

/// V10.
#[tokio::test]
async fn verify_only_reads() {
    let rig = Arc::new(pushed(Vehicle::ardupilot).await);
    let calls = rig.lock().write_calls;
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
    assert!(rig.sent().is_empty());
    assert_eq!(rig.lock().write_calls, calls);
    assert_eq!(rig.lock().rally_uploads.len(), 0);

    // A G5-16 write while the check reads: what it reads differs.
    rig.vehicle.hold_reads();
    let check = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { rig.verify(Reuse::Fresh).await }
    });
    settle().await;
    rig.lock().put("RTL_ALT", int(100));
    rig.vehicle.release_reads();
    assert_eq!(check.await.unwrap(), differs("RTL_ALT"));
    assert!(
        rig.record().await.is_some(),
        "the check leaves the record alone"
    );
}

/// V13.
#[tokio::test(start_paused = true)]
async fn verify_deadline_enforced() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.lock().fault_reads("RTL_ALT", [ReadFault::Hang]);
    let started = Instant::now();
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Err(UnverifiedCause::Timeout)
    );
    let took = started.elapsed();
    assert!(took >= VERIFY_DEADLINE, "{took:?}");
    assert!(took < VERIFY_DEADLINE + Duration::from_secs(1), "{took:?}");
}

/// V18.
#[tokio::test(start_paused = true)]
async fn verify_reads_names_concurrently_with_retries() {
    let rig = pushed(Vehicle::ardupilot).await;
    for name_ in ["RTL_ALT", "FS_OPTIONS", "FS_GCS_ENABLE"] {
        rig.lock()
            .fault_reads(name_, [ReadFault::Delay(Duration::from_secs(2))]);
    }
    rig.lock().fault_reads(
        "FS_THR_ENABLE",
        [ReadFault::NoResponse, ReadFault::NoResponse],
    );
    let started = Instant::now();
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(4),
        "names are read at once, not one after another: {took:?}"
    );
    let tries = rig
        .lock()
        .reads
        .iter()
        .filter(|n| *n == "FS_THR_ENABLE")
        .count();
    assert_eq!(tries, 3);
}

/// V21.
#[tokio::test(start_paused = true)]
async fn pad_order_reuses_recent_pass() {
    let rig = pushed(Vehicle::ardupilot).await;
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
    rig.forget_sends();
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(
        !rig.lock().reads.is_empty(),
        "a fresh pass is not kept for reuse"
    );

    rig.forget_sends();
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(rig.lock().reads.is_empty(), "reused within {PASS_REUSE:?}");

    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
    assert!(
        !rig.lock().reads.is_empty(),
        "an operator's check always reads"
    );

    rig.forget_sends();
    tokio::time::advance(PASS_REUSE).await;
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(!rig.lock().reads.is_empty(), "too old to reuse");

    rig.forget_sends();
    rig.new_epoch();
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(!rig.lock().reads.is_empty(), "another epoch reads again");

    // A refusal is never reused.
    tokio::time::advance(PASS_REUSE).await;
    rig.lock().put("RTL_ALT", int(100));
    assert_eq!(rig.verify(Reuse::RecentPass).await, differs("RTL_ALT"));
    rig.lock().put("RTL_ALT", int(4000));
    rig.forget_sends();
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(!rig.lock().reads.is_empty());
}

/// V21.
#[tokio::test(start_paused = true)]
async fn push_clears_cached_pass() {
    let rig = pushed(Vehicle::ardupilot).await;
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    rig.push(&with_rtl_alt(40.0), rtl(10)).await.unwrap();
    rig.forget_sends();
    assert_eq!(rig.verify(Reuse::RecentPass).await, Ok(()));
    assert!(
        !rig.lock().reads.is_empty(),
        "a push with nothing written still forgets the pass"
    );

    rig.push(&with_rtl_alt(60.0), rtl(10)).await.unwrap();
    rig.forget_sends();
    rig.lock().put("RTL_ALT", int(4000));
    assert_eq!(
        rig.verify(Reuse::RecentPass).await,
        differs("RTL_ALT"),
        "compared to the new record"
    );
}

/// V31.
#[tokio::test(start_paused = true)]
async fn verify_during_list_fetch_is_transient() {
    let rig = pushed(Vehicle::ardupilot).await;
    rig.new_epoch();
    rig.lock().index = Err(IndexRefusal::ListBusy);
    for name_ in ["RTL_ALT", "FS_OPTIONS"] {
        rig.lock().fault_reads(
            name_,
            [
                ReadFault::NoResponse,
                ReadFault::Delay(Duration::from_secs(2)),
            ],
        );
    }
    assert_eq!(
        rig.verify(Reuse::Fresh).await,
        Ok(()),
        "slow answers still pass"
    );

    rig.lock()
        .fault_reads("RTL_ALT", [ReadFault::NoResponse; 3]);
    let refused = rig.verify(Reuse::Fresh).await;
    assert!(
        matches!(
            refused,
            Err(UnverifiedCause::Unreadable { .. } | UnverifiedCause::Timeout)
        ),
        "lost answers are a transient refusal, never a permanent one: {refused:?}"
    );
}
