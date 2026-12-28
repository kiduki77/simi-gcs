//! A `software` retry is refused for every reason a software start of the same version to the
//! same vehicle is (G8-08 fix round 1, DEP-20, DEP-22). Frozen acceptance test for row T7 of
//! `designs/G8-08.md` §3.

mod ai_support;
mod software_support;

use ai_support::{ADMIN, Seen};
use axum::http::StatusCode;
use fleet_deploy::{JobState, RolloutId};
use serde_json::{Value, json};
use software_support::{Signer, Submit, Sw, seen};

fn rollout_id(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

async fn retry(sw: &Sw, rollout: &RolloutId, id: u8) -> (StatusCode, Value) {
    sw.call(
        ADMIN,
        "POST",
        &format!("/rollouts/{rollout}/vehicles/{id}/retry"),
        None,
    )
    .await
}

/// Retrying 1 answers as starting `version` on 1 does, and neither stores a job nor sends.
async fn refused_like_start(sw: &Sw, rollout: &RolloutId, version: &str, code: &str) -> Value {
    let jobs_before = sw.world.all_jobs().await.len();
    let submits_before = sw.drone.submits(1).len();
    let (status, started) = sw.start(version, &[1]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{started}");
    assert_eq!(started["code"], code, "{started}");
    let (status, refused) = retry(sw, rollout, 1).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], started["code"], "{refused}");
    assert_eq!(refused["params"], started["params"], "{refused}");
    assert_eq!(sw.world.all_jobs().await.len(), jobs_before, "no job");
    assert_eq!(sw.drone.submits(1).len(), submits_before, "nothing sent");
    refused
}

#[tokio::test]
async fn software_retry_refused_as_start_would() {
    let dir = tempfile::tempdir().unwrap();
    let sw = Sw::new(dir.path()).await;
    let signer = Signer::new(0x0a, "dxsky-release-a");
    sw.stock(&signer, &["0.1.0", "0.2.0"]).await;
    sw.facts.put(seen(1, "0.0.9"));
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.world.vehicles.register(1, true, None, None);
    sw.drone.on_submit(1, Submit::Accept("downloading"));
    let (status, started) = sw.start("0.1.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout = rollout_id(&started);
    sw.until_job(&rollout, 1, |job| job.state == JobState::Running)
        .await;
    sw.drone.end(1, "failed", Some("install_failed"), "");
    let job = sw.until_ended(&rollout, 1).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");

    // The vehicle now runs a newer release: a retry has no `allow_downgrade`.
    sw.facts.put(seen(1, "0.2.0"));
    let refused = refused_like_start(&sw, &rollout, "0.1.0", "targets_refused").await;
    assert_eq!(
        refused["params"]["targets"],
        json!([{ "sysid": 1, "reason": "downgrade_unconfirmed" }]),
        "{refused}"
    );

    // The failed attempt installed after all.
    sw.facts.put(seen(1, "0.1.0"));
    let refused = refused_like_start(&sw, &rollout, "0.1.0", "targets_refused").await;
    assert_eq!(
        refused["params"]["targets"],
        json!([{ "sysid": 1, "reason": "already_current" }]),
        "{refused}"
    );

    // The key that signed the release is no longer trusted.
    sw.facts.put(seen(1, "0.0.9"));
    let (status, body) = sw
        .call(
            ADMIN,
            "DELETE",
            &format!("/software/trusted-keys/{}", signer.key_id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    refused_like_start(&sw, &rollout, "0.1.0", "release_signer_untrusted").await;

    // Once a start would send again, so does the retry.
    sw.add_key(&signer).await;
    let submits_before = sw.drone.submits(1).len();
    let (status, retried) = retry(&sw, &rollout, 1).await;
    assert_eq!(status, StatusCode::CREATED, "{retried}");
    assert_eq!(retried["retry_of"], job.id.as_str(), "{retried}");
    sw.drone
        .until(|calls| {
            calls
                .iter()
                .filter(|call| call.is_submit() && call.sysid() == 1)
                .count()
                > submits_before
        })
        .await;
}
