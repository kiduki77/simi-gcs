//! G4-22 R14 to R18, P17, V19: one fair turn per vehicle, shared by previews, pushes, start checks
//! and readiness reads.

mod safety_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ops_api::UnverifiedCause;
use ops_mission::safety::{Busy, Holder, Reuse, TURN_WAIT};
use safety_support::*;
use serde_json::json;
use tokio::time::Instant;

/// R14, P17.
#[tokio::test(start_paused = true)]
async fn concurrent_safety_turn_refused() {
    for (holder, text) in [
        (Holder::Push, "push"),
        (Holder::Preview, "preview"),
        (Holder::Verify, "verify"),
    ] {
        let rig = Rig::ardupilot().await;
        let held = rig.turns.take(sysid(S1), holder, TURN_WAIT).await.unwrap();
        let started = Instant::now();
        let error = rig.prepare(&empty(), rtl(10)).await.err().expect("busy");
        assert!(started.elapsed() >= TURN_WAIT, "waited the whole turn wait");
        assert_eq!(code(&error), "safety_busy");
        assert_eq!(error.status().as_u16(), 409);
        assert_eq!(params(&error)["holder"], json!(text));
        assert!(rig.lock().reads.is_empty(), "nothing read while busy");
        drop(held);
    }

    // A double submission: the first plan holds the turn until it is pushed or dropped.
    let rig = Rig::ardupilot().await;
    let first = rig.prepare(&empty(), rtl(10)).await.unwrap();
    rig.forget_sends();
    let error = rig.prepare(&empty(), rtl(10)).await.err().expect("busy");
    assert_eq!(code(&error), "safety_busy");
    assert_eq!(params(&error)["holder"], json!("push"));
    assert!(rig.lock().reads.is_empty());
    rig.push_plan(first, &[]).await.unwrap();
    rig.prepare(&empty(), rtl(10))
        .await
        .expect("free once the first push is done");
}

/// R15, V19.
#[tokio::test(start_paused = true)]
async fn safety_waits_for_readiness_read() {
    let rig = Arc::new(Rig::ardupilot().await);
    let readiness = rig.turns.take_for_read(sysid(S1)).await;
    let prepare = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { rig.prepare(&empty(), rtl(10)).await.map(drop) }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !prepare.is_finished(),
        "prepare waits for the readiness read"
    );
    assert!(
        rig.lock().reads.is_empty(),
        "no safety read while readiness reads"
    );
    drop(readiness);
    prepare
        .await
        .unwrap()
        .expect("prepare goes once the readiness read is done");

    // The other way round: readiness waits for a start check that holds the turn.
    rig.push(&empty(), rtl(10)).await.unwrap();
    rig.vehicle.hold_reads();
    let verify = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { rig.verify(Reuse::Fresh).await }
    });
    settle().await;
    let got_turn = Arc::new(AtomicBool::new(false));
    let reader = tokio::spawn({
        let rig = Arc::clone(&rig);
        let got_turn = Arc::clone(&got_turn);
        async move {
            let turn = rig.turns.take_for_read(sysid(S1)).await;
            got_turn.store(true, Ordering::SeqCst);
            drop(turn);
        }
    });
    settle().await;
    assert!(
        !got_turn.load(Ordering::SeqCst),
        "readiness waits while the check reads"
    );
    rig.vehicle.release_reads();
    assert_eq!(verify.await.unwrap(), Ok(()));
    reader.await.unwrap();
    assert!(got_turn.load(Ordering::SeqCst));
}

/// R17.
#[tokio::test(start_paused = true)]
async fn dropped_turn_waiter_or_holder_frees_the_queue() {
    // (1) A waiter dropped while it waits leaves the queue.
    let rig = Arc::new(Rig::ardupilot().await);
    rig.push(&empty(), rtl(10)).await.unwrap();
    let a = rig
        .turns
        .take(sysid(S1), Holder::Push, TURN_WAIT)
        .await
        .unwrap();
    let b = tokio::spawn({
        let turns = rig.turns.clone();
        async move {
            turns
                .take(sysid(S1), Holder::Preview, Duration::from_secs(3600))
                .await
                .map(drop)
        }
    });
    settle().await;
    b.abort();
    let _ = b.await;
    drop(a);
    let readiness = tokio::time::timeout(
        Duration::from_millis(10),
        rig.turns.take_for_read(sysid(S1)),
    )
    .await
    .expect("readiness goes at once");
    drop(readiness);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), rig.verify(Reuse::Fresh))
            .await
            .expect("the check goes at once"),
        Ok(())
    );

    // (2) A holder whose work is aborted midway gives the turn up.
    rig.vehicle.hold_reads();
    let preparing = tokio::spawn({
        let rig = Arc::clone(&rig);
        async move { rig.prepare(&empty(), rtl(10)).await.map(drop) }
    });
    settle().await;
    assert!(
        !rig.lock().reads.is_empty() || !preparing.is_finished(),
        "prepare is under way"
    );
    preparing.abort();
    let _ = preparing.await;
    rig.vehicle.release_reads();
    let next = tokio::time::timeout(
        Duration::from_millis(10),
        rig.turns.take(sysid(S1), Holder::Preview, TURN_WAIT),
    )
    .await
    .expect("the next goes at once");
    assert!(next.is_ok());
    drop(next);

    // (3) A plan dropped without a push gives the turn up.
    let plan = rig.prepare(&empty(), rtl(10)).await.unwrap();
    drop(plan);
    let next = tokio::time::timeout(
        Duration::from_millis(10),
        rig.turns.take(sysid(S1), Holder::Push, TURN_WAIT),
    )
    .await
    .expect("the next goes at once");
    assert!(next.is_ok());
}

/// R18.
#[tokio::test(start_paused = true)]
async fn timed_out_take_leaves_the_queue() {
    let turns = ops_mission::safety::VehicleTurns::new();
    let a = turns
        .take(sysid(S1), Holder::Push, TURN_WAIT)
        .await
        .unwrap();
    let b = tokio::spawn({
        let turns = turns.clone();
        async move {
            turns
                .take(sysid(S1), Holder::Preview, Duration::from_secs(1))
                .await
                .map(drop)
        }
    });
    settle().await;
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let c = tokio::spawn({
        let turns = turns.clone();
        let order = Arc::clone(&order);
        async move {
            let turn = turns
                .take(sysid(S1), Holder::Verify, Duration::from_secs(60))
                .await
                .unwrap();
            order.lock().unwrap().push("c");
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(turn);
        }
    });
    settle().await;
    let d = tokio::spawn({
        let turns = turns.clone();
        let order = Arc::clone(&order);
        async move {
            let turn = turns.take_for_read(sysid(S1)).await;
            order.lock().unwrap().push("d");
            drop(turn);
        }
    });
    settle().await;
    assert_eq!(
        b.await.unwrap(),
        Err(Busy {
            holder: Some(Holder::Push)
        }),
        "b timed out and says who holds the turn"
    );
    drop(a);
    c.await.unwrap();
    d.await.unwrap();
    assert_eq!(
        *order.lock().unwrap(),
        vec!["c", "d"],
        "the rest keep their order"
    );

    let free = tokio::time::timeout(
        Duration::from_millis(10),
        turns.take(sysid(S1), Holder::Push, TURN_WAIT),
    )
    .await
    .expect("nobody is left in the queue");
    assert!(free.is_ok());
}

/// V20, in this file because it is about the turn: a check waits for a push that holds it.
#[tokio::test(start_paused = true)]
async fn verify_busy_while_push_holds_turn() {
    let rig = Rig::ardupilot().await;
    rig.push(&empty(), rtl(10)).await.unwrap();
    let plan = rig.prepare(&empty(), rtl(10)).await.unwrap();
    rig.forget_sends();
    let started = Instant::now();
    assert_eq!(rig.verify(Reuse::Fresh).await, Err(UnverifiedCause::Busy));
    assert!(started.elapsed() <= ops_mission::safety::VERIFY_DEADLINE);
    assert!(rig.lock().reads.is_empty(), "the check read nothing");
    drop(plan);
    assert_eq!(rig.verify(Reuse::Fresh).await, Ok(()));
}
