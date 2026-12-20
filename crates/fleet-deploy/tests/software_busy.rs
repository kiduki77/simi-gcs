//! A software start and the vehicles other rollouts hold (G5-29 rows O20 and O23).

mod ai_support;
mod software_support;

use ai_support::{Seen, yield_once};
use axum::http::StatusCode;
use fleet_deploy::kinds::software::Point;
use fleet_deploy::{HaltReason, JobState, RolloutId, RolloutStatus};
use serde_json::{Value, json};
use software_support::{DroneCall, Held, Signer, Submit, Sw, seen};

fn signer() -> Signer {
    Signer::new(0x0b, "dxsky-release-b")
}

fn rollout_id(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

/// Runs `start` a few runtime steps while `held` holds the library, then lets it go.
async fn race<F: std::future::Future<Output = (StatusCode, Value)>>(
    held: &mut Held,
    start: F,
) -> (StatusCode, Value) {
    tokio::pin!(start);
    for _ in 0..16 {
        tokio::select! {
            biased;
            answer = &mut start => {
                held.release();
                return answer;
            }
            () = yield_once() => {}
        }
    }
    held.release();
    start.await
}

#[tokio::test]
async fn software_start_twice_one_rollout() {
    let dir = tempfile::tempdir().unwrap();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer(), &["1.0.0"]).await;
    sw.facts.put(seen(1, "0.9.0"));
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.drone.on_submit(1, Submit::Accept("downloading"));

    let mut held = sw.hooks.hold(Point::StartChecked {
        version: "1.0.0".to_owned(),
    });
    let second = async {
        held.arrived().await;
        race(&mut held, sw.start("1.0.0", &[1])).await
    };
    let ((first, started), (other, refused)) = tokio::join!(sw.start("1.0.0", &[1]), second);

    assert_eq!(first, StatusCode::CREATED, "{started}");
    assert_eq!(other, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "vehicle_busy", "{refused}");
    assert_eq!(refused["params"]["sysids"], json!([1]), "{refused}");
    assert_eq!(sw.rollouts().await, 1);
}

#[tokio::test]
async fn halted_rollout_keeps_rest_busy() {
    let dir = tempfile::tempdir().unwrap();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer(), &["1.0.0"]).await;
    for id in 1..=3 {
        sw.facts.put(seen(id, "0.9.0"));
        sw.world.fleet.set(id, Seen::Disarmed);
        sw.drone.on_submit(id, Submit::Accept("downloading"));
    }
    let fleet = sw.world.fleet.clone();
    sw.drone.hook(move |call| {
        if call.is_submit() && call.sysid() == 1 {
            fleet.set(2, Seen::Armed);
        }
    });
    let (status, started) = sw.start("1.0.0", &[1, 2, 3]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout = rollout_id(&started);
    sw.drone
        .until(|calls| calls.iter().any(DroneCall::is_submit))
        .await;
    sw.drone.set_state(1, "committed");
    let second = sw.until_ended(&rollout, 2).await;
    assert_eq!(second.state, JobState::Failed, "{second:?}");
    while sw.world.view(&rollout).await.status == RolloutStatus::Running {
        yield_once().await;
    }
    assert_eq!(
        sw.world.view(&rollout).await.status,
        RolloutStatus::Halted {
            reason: HaltReason::FailureCap
        }
    );
    assert_eq!(sw.world.job_of(&rollout, 3).await.state, JobState::Queued);

    let (status, refused) = sw.start("1.0.0", &[3]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["params"]["targets"],
        json!([{ "sysid": 3, "reason": "vehicle_busy" }]),
        "a vehicle left queued by a halted rollout is still busy: {refused}"
    );

    sw.world.engine.cancel(&rollout).await.unwrap();
    let (status, started) = sw.start("1.0.0", &[3]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
}
