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
