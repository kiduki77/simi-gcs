//! Deleting a drone software release no one uses (G8-08, DEP-20), and a `software` retry that
//! races a delete or an upload's prune. Frozen acceptance tests: one per safety, data-loss and
//! contract row T4, S1, S2 and S3 of `designs/G8-08.md` §3, named as the row names it.

mod ai_support;
mod software_support;

use ai_support::{ADMIN, Seen, sha256_hex, yield_once};
use axum::http::StatusCode;
use fleet_deploy::kinds::software::Point;
use fleet_deploy::{JobState, RolloutId};
use serde_json::{Value, json};
use software_support::{Held, Signer, Submit, Sw, bundle, seen};

const DELETE: &str = "fleet.software.delete";

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn signer() -> Signer {
    Signer::new(0x0a, "dxsky-release-a")
}

fn rollout_id(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

/// Polls `other` while the runtime runs a few more steps, then lets `held` go and finishes it.
async fn race<F: std::future::Future<Output = (StatusCode, Value)>>(
    held: &mut Held,
    other: F,
) -> (StatusCode, Value) {
    tokio::pin!(other);
    for _ in 0..16 {
        tokio::select! {
            biased;
            answer = &mut other => {
                held.release();
                return answer;
            }
            () = yield_once() => {}
        }
    }
    held.release();
    other.await
}

/// A vehicle the software start accepts, paired for a retry.
fn ready(sw: &Sw, id: u8) {
    sw.facts.put(seen(id, "0.0.9"));
    sw.world.fleet.set(id, Seen::Disarmed);
    sw.world.vehicles.register(id, true, None, None);
    sw.drone.on_submit(id, Submit::Accept("downloading"));
}

/// A software rollout of `version` to `id` whose only job failed on the vehicle.
async fn failed_update(sw: &Sw, version: &str, id: u8) -> RolloutId {
    let (status, started) = sw.start(version, &[id]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout = rollout_id(&started);
    sw.until_job(&rollout, id, |job| job.state == JobState::Running)
        .await;
    sw.drone.end(id, "failed", Some("install_failed"), "");
    let job = sw.until_ended(&rollout, id).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    rollout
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

async fn delete(sw: &Sw, version: &str) -> (StatusCode, Value) {
    sw.call(ADMIN, "DELETE", &format!("/software/{version}"), None)
        .await
}

/// Every unfinished job's release row is listed and its bundle file is on disk.
async fn no_orphan(sw: &Sw, signer: &Signer) {
    let versions = sw.versions().await;
    for job in sw.world.all_jobs().await {
        if job.state.is_terminal() {
            continue;
        }
        let version = job.payload["version"].as_str().unwrap().to_owned();
        assert!(
            versions.contains(&version),
            "an open job's release row is gone: {job:?}"
        );
        assert!(
            sw.bundle_path(&bundle(signer, &version)).exists(),
            "an open job's bundle file is gone: {job:?}"
        );
    }
}

#[tokio::test]
async fn retry_delete_and_prune_never_orphan_a_job() {
    let signer = signer();

    // The retry holds the library first: it inserts, and the delete sees the job.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer, &["0.1.0", "0.2.0"]).await;
    ready(&sw, 1);
    ready(&sw, 2);
    let first = failed_update(&sw, "0.1.0", 1).await;
    let mut held = sw.hooks.hold(Point::RetryChecked {
        version: "0.1.0".to_owned(),
    });
    let driver = async {
        held.arrived().await;
        race(&mut held, delete(&sw, "0.1.0")).await
    };
    let ((retried, job), (deleted, refusal)) = tokio::join!(retry(&sw, &first, 1), driver);
    assert_eq!(retried, StatusCode::CREATED, "{job}");
    assert_eq!(deleted, StatusCode::CONFLICT, "{refusal}");
    assert_eq!(refusal["code"], "drone_release_in_use", "{refusal}");
    assert!(sw.entry("0.1.0").await.is_some(), "the row is kept");
    assert!(sw.bundle_path(&bundle(&signer, "0.1.0")).exists());
    no_orphan(&sw, &signer).await;

    // The delete comes first: the retry finds no release.
    let second = failed_update(&sw, "0.2.0", 2).await;
    let (status, body) = delete(&sw, "0.2.0").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let jobs_before = sw.world.all_jobs().await.len();
    let (status, refused) = retry(&sw, &second, 2).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_missing", "{refused}");
    assert_eq!(sw.world.all_jobs().await.len(), jobs_before, "no job");
    no_orphan(&sw, &signer).await;

    // An upload's prune holds the library: the retry waits for it, then finds no release.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer, &["0.1.0", "0.2.0", "0.3.0"]).await;
    ready(&sw, 1);
    let first = failed_update(&sw, "0.1.0", 1).await;
    let jobs_before = sw.world.all_jobs().await.len();
    let mut held = sw.hooks.hold(Point::PruneChecked {
        version: "0.1.0".to_owned(),
    });
    let fourth = bundle(&signer, "0.4.0");
    let driver = async {
        held.arrived().await;
        race(&mut held, retry(&sw, &first, 1)).await
    };
    let ((uploaded, upload), (retried, refused)) = tokio::join!(sw.upload(&fourth), driver);
    assert_eq!(uploaded, StatusCode::CREATED, "{upload}");
    assert_eq!(retried, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_missing", "{refused}");
    assert_eq!(sw.versions().await, ["0.2.0", "0.3.0", "0.4.0"]);
    assert_eq!(sw.world.all_jobs().await.len(), jobs_before, "no job");
    no_orphan(&sw, &signer).await;
}

#[tokio::test]
async fn software_delete_refused_while_used() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["0.1.0", "0.2.0"]).await;
    ready(&sw, 1);
    let (status, started) = sw.start("0.1.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout = rollout_id(&started);
    sw.until_job(&rollout, 1, |job| job.state == JobState::Running)
        .await;
    sw.facts.put(seen(2, "0.2.0"));

    let (status, refused) = delete(&sw, "0.1.0").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "drone_release_in_use", "{refused}");
    assert_eq!(refused["params"]["sysids"], json!([1]), "{refused}");
    assert_eq!(
        refused["params"]["rollout_ids"],
        json!([rollout.as_str()]),
        "{refused}"
    );

    let (status, refused) = delete(&sw, "0.2.0").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "drone_release_in_use", "{refused}");
    assert_eq!(
        refused["params"]["sysids"],
        json!([2]),
        "a vehicle reporting it: {refused}"
    );
    assert_eq!(refused["params"]["rollout_ids"], json!([]), "{refused}");

    assert_eq!(sw.versions().await, ["0.1.0", "0.2.0"], "both rows kept");
    for version in ["0.1.0", "0.2.0"] {
        assert!(
            sw.bundle_path(&bundle(&signer, version)).exists(),
            "{version}"
        );
    }
    assert!(sw.world.audits(DELETE).await.is_empty());
}

#[tokio::test]
async fn software_delete_removes_unused() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["0.1.0", "0.2.0"]).await;
    let first = bundle(&signer, "0.1.0");

    let (status, body) = delete(&sw, "0.1.0").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(sw.versions().await, ["0.2.0"]);
    assert_eq!(sw.release_rows().await, 1);
    assert!(
        !sw.bundle_path(&first).exists(),
        "the bundle file is removed"
    );
    let audits = sw.world.audits(DELETE).await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0["version"], "0.1.0", "{audits:?}");
    assert_eq!(
        audits[0].0["bundle_sha256"],
        sha256_hex(&first),
        "{audits:?}"
    );

    // A file the OS will not let go of stays for the next open's sweep; the row goes.
    let stuck = sw.bundle_path(&bundle(&signer, "0.2.0"));
    sw.hooks.refuse_remove(&stuck);
    let (status, body) = delete(&sw, "0.2.0").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(sw.versions().await.is_empty());
    assert!(sw.hooks.removes().contains(&stuck), "the remove was tried");
    assert!(stuck.exists());
    assert_eq!(sw.world.audits(DELETE).await.len(), 2);

    let (status, refused) = delete(&sw, "9.9.9").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_release", "{refused}");
}

#[tokio::test]
async fn software_delete_unknown_use_refuses() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["0.1.0"]).await;
    sw.facts.fail_cached(true);

    let (status, refused) = delete(&sw, "0.1.0").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
    assert_eq!(refused["code"], "facts_unavailable", "{refused}");
    assert_eq!(sw.versions().await, ["0.1.0"], "nothing deleted");
    assert!(sw.bundle_path(&bundle(&signer, "0.1.0")).exists());
    assert!(sw.world.audits(DELETE).await.is_empty());
}
