use std::path::PathBuf;

use simi_store::{Durability, Store};
use tempfile::TempDir;

use super::*;
use crate::transfer::{Artifact, TransferRoute};

const CARRIED: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const ABSENT: &str = "3333333333333333333333333333333333333333333333333333333333333333";

fn artifact(sha256: &str) -> Artifact {
    Artifact {
        route: TransferRoute::AiBlob,
        name: sha256.to_owned(),
        sha256: sha256.to_owned(),
        size: 1024,
        path: PathBuf::from(format!("files/{sha256}")),
    }
}

/// `(job id, rollout id, sysid, state, artifact sha256s)`.
const JOBS: &[(&str, &str, u8, &str, &[&str])] = &[
    ("job-queued", "rollout-a", 1, "queued", &[CARRIED]),
    (
        "job-dispatching",
        "rollout-a",
        2,
        "dispatching",
        &[OTHER, CARRIED],
    ),
    ("job-running", "rollout-b", 3, "running", &[CARRIED]),
    ("job-succeeded", "rollout-a", 4, "succeeded", &[CARRIED]),
    ("job-failed", "rollout-b", 5, "failed", &[CARRIED]),
    ("job-canceled", "rollout-b", 6, "canceled", &[CARRIED]),
    ("job-abandoned", "rollout-a", 7, "abandoned", &[CARRIED]),
    ("job-lost", "rollout-b", 8, "lost", &[CARRIED]),
    ("job-other", "rollout-b", 9, "queued", &[OTHER]),
    ("job-no-artifacts", "rollout-a", 10, "running", &[]),
];

async fn store_with_jobs(dir: &TempDir) -> Store {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[crate::MIGRATIONS]).await.unwrap();
    store
        .write(Durability::Normal, |tx| {
            for rollout in ["rollout-a", "rollout-b"] {
                tx.execute(
                    "INSERT INTO rollouts (id, kind, strategy, max_concurrent, max_failures, \
                     created_by, created_at) VALUES (?1, 'ai_model', '{}', 1, 0, 'user:admin', 1)",
                    [rollout],
                )?;
            }
            for (position, (id, rollout, sysid, state, shas)) in JOBS.iter().enumerate() {
                let artifacts: Vec<Artifact> = shas.iter().map(|sha| artifact(sha)).collect();
                let open = matches!(*state, "queued" | "dispatching" | "running");
                tx.execute(
                    "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, \
                     payload, artifacts, state, created_at, updated_at, finished_at) \
                     VALUES (?1, ?2, 'ai_model', ?3, 0, ?4, '{}', '{}', ?5, ?6, 1, 2, ?7)",
                    params![
                        id,
                        rollout,
                        sysid,
                        i64::try_from(position).unwrap(),
                        serde_json::to_string(&artifacts).unwrap(),
                        state,
                        (!open).then_some(3_i64),
                    ],
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    store
}

fn expected(rows: &[(&str, &str, u8)]) -> Vec<(JobId, RolloutId, Sysid)> {
    rows.iter()
        .map(|(job, rollout, sysid)| {
            (
                JobId::from_db((*job).to_owned()),
                RolloutId::from_db((*rollout).to_owned()),
                Sysid::new(*sysid).unwrap(),
            )
        })
        .collect()
}

async fn open_jobs(store: &Store, sha256: &'static str) -> Vec<(JobId, RolloutId, Sysid)> {
    let mut jobs = store
        .read(move |conn| open_jobs_with_artifact(conn, sha256))
        .await
        .unwrap();
    jobs.sort_by(|a, b| a.0.cmp(&b.0));
    jobs
}

#[tokio::test]
async fn open_jobs_name_the_models_they_carry() {
    let dir = TempDir::new().unwrap();
    let store = store_with_jobs(&dir).await;

    assert_eq!(
        open_jobs(&store, CARRIED).await,
        expected(&[
            ("job-dispatching", "rollout-a", 2),
            ("job-queued", "rollout-a", 1),
            ("job-running", "rollout-b", 3),
        ]),
        "the queued, dispatching and running jobs carrying the model, and no finished one"
    );
    assert_eq!(
        open_jobs(&store, OTHER).await,
        expected(&[
            ("job-dispatching", "rollout-a", 2),
            ("job-other", "rollout-b", 9)
        ]),
        "a job carrying several artifacts is named for each of them"
    );
    assert_eq!(
        open_jobs(&store, ABSENT).await,
        Vec::new(),
        "a model no job carries has no open jobs"
    );
}

/// One rollout with one job in `state`, stored as the engine writes them.
async fn one_job(dir: &TempDir, state: &'static str) -> (Store, JobId) {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[crate::MIGRATIONS]).await.unwrap();
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO rollouts (id, kind, strategy, max_concurrent, max_failures, \
                 created_by, created_at) \
                 VALUES ('r', 'ai_model', '{\"strategy\":\"all_at_once\"}', 1, 0, 'user:admin', 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, \
                 artifacts, state, created_at, updated_at) \
                 VALUES ('j', 'r', 'ai_model', 1, 0, 0, '{\"via\":\"real\"}', '{}', '[]', ?1, 1, 1)",
                [state],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    (store, JobId::from_db("j".to_owned()))
}

async fn stored(store: &Store, id: &JobId) -> Job {
    let id = id.clone();
    store
        .read(move |conn| job(conn, &id))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_stopped_rollout_has_no_job_taken_for_sending() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id) = one_job(&dir, "queued").await;
    let mut sent = stored(&store, &id).await;
    sent.state = JobState::Dispatching;
    for stop in [
        "UPDATE rollouts SET paused_at = 5",
        "UPDATE rollouts SET paused_at = NULL, canceled_at = 5",
    ] {
        let claimed = sent.clone();
        let taken = store
            .write(Durability::Normal, move |tx| {
                tx.execute(stop, [])?;
                claim(tx, &claimed, 6)
            })
            .await
            .unwrap();
        assert!(!taken, "{stop}");
        assert_eq!(stored(&store, &id).await.state, JobState::Queued, "{stop}");
    }
    let claimed = sent.clone();
    let taken = store
        .write(Durability::Normal, move |tx| {
            tx.execute("UPDATE rollouts SET canceled_at = NULL", [])?;
            claim(tx, &claimed, 7)
        })
        .await
        .unwrap();
    assert!(taken);
    assert_eq!(stored(&store, &id).await.state, JobState::Dispatching);
}

#[tokio::test]
async fn a_sent_job_with_a_cancel_ends_instead_of_waiting_again() {
    for (cancel, back, expected) in [
        (None, JobState::Queued, JobState::Queued),
        (None, JobState::Failed, JobState::Failed),
        (
            Some(CancelResult::Pending),
            JobState::Queued,
            JobState::Canceled,
        ),
        (
            Some(CancelResult::Pending),
            JobState::Failed,
            JobState::Canceled,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = one_job(&dir, "dispatching").await;
        let mut moved = stored(&store, &id).await;
        moved.state = back;
        if back.is_terminal() {
            moved.finished_at = Some(9);
        }
        let written = store
            .write(Durability::Normal, move |tx| {
                if let Some(cancel) = cancel {
                    set_cancel(tx, &moved.id, None, cancel, 8)?;
                }
                transition_unless_canceled(tx, JobState::Dispatching, &moved, 9)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(written.state, expected, "{cancel:?} {back:?}");
        let job = stored(&store, &id).await;
        assert_eq!(job.state, expected, "{cancel:?} {back:?}");
        assert_eq!(job.cancel, cancel, "the cancel word is kept");
    }
}
