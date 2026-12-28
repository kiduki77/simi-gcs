//! The `jobs` rebuild that lets a vehicle have a second attempt in one rollout (G8-08). Frozen
//! acceptance test for data-loss row M1 of `designs/G8-08.md` §3.

use std::collections::BTreeMap;
use std::path::Path;

use simi_store::rusqlite::types::Value as Cell;
use simi_store::{Applied, Durability, Store, StoreError};

/// `fleet_deploy` as it stood before `0006`.
const THROUGH_0005: simi_store::MigrationSet = {
    const MIGRATIONS: &[simi_store::Migration] = &[
        simi_store::Migration::new("0001_deploy", include_str!("../migrations/0001_deploy.sql")),
        simi_store::Migration::new(
            "0002_ai_deploy",
            include_str!("../migrations/0002_ai_deploy.sql"),
        ),
        simi_store::Migration::new(
            "0003_control",
            include_str!("../migrations/0003_control.sql"),
        ),
        simi_store::Migration::new(
            "0004_software",
            include_str!("../migrations/0004_software.sql"),
        ),
        simi_store::Migration::new(
            "0005_ai_control",
            include_str!("../migrations/0005_ai_control.sql"),
        ),
    ];
    simi_store::MigrationSet::new("fleet_deploy", MIGRATIONS)
};

/// Every `jobs` column `0005` has.
const JOB_COLUMNS: &str = "id, rollout_id, kind, sysid, wave, position, target, payload, \
     artifacts, base_url, state, hold_reason, holds_slot, word, reason, detail, created_at, \
     updated_at, finished_at, activation_hold, cancel_request, abandon_note";

type Row = BTreeMap<String, Cell>;

/// A store migrated through `0005` holding a rollout with one job in every state, each with its
/// own value in every column, and the events and a ticket that reference them.
async fn store_at_0005(dir: &Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, THROUGH_0005])
        .await
        .unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "INSERT INTO rollouts (id, kind, strategy, max_concurrent, max_failures,
                     scheduled_at, released_wave, failures_acknowledged, halted_at, halt_reason,
                     created_by, created_at, paused_at, canceled_at)
                 VALUES ('r-1', 'ai_model', '{\"strategy\":\"all_at_once\"}', 4, 1, NULL, 0, 1,
                     150, 'failure_cap', 'user:admin', 100, 160, NULL);
                 INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload,
                     artifacts, base_url, state, hold_reason, holds_slot, word, reason, detail,
                     created_at, updated_at, finished_at, activation_hold, cancel_request,
                     abandon_note)
                 VALUES
                     ('j-1', 'r-1', 'ai_model', 1, 0, 0, '\"real\"', '{\"n\":1}', '[]', NULL,
                         'queued', 'armed', 0, NULL, NULL, '', 101, 111, NULL, NULL, NULL, NULL),
                     ('j-2', 'r-1', 'ai_model', 2, 0, 1, '\"real\"', '{\"n\":2}', '[]',
                         'https://127.0.0.1:1', 'dispatching', NULL, 0, 'sending', NULL, '',
                         102, 112, NULL, NULL, 'pending', NULL),
                     ('j-3', 'r-1', 'ai_model', 3, 1, 2, '\"real\"', '{\"n\":3}', '[]',
                         'https://127.0.0.1:1', 'running', NULL, 1, 'staged', NULL, 'ready',
                         103, 113, NULL, 'armed', NULL, NULL),
                     ('j-4', 'r-1', 'ai_model', 4, 1, 3, '\"real\"', '{\"n\":4}', '[]', NULL,
                         'succeeded', NULL, 0, 'committed', NULL, '', 104, 114, 124, NULL,
                         NULL, NULL),
                     ('j-5', 'r-1', 'ai_model', 5, 1, 4, '\"real\"', '{\"n\":5}', '[]', NULL,
                         'failed', NULL, 0, 'failed', 'storage_insufficient', 'full', 105,
                         115, 125, NULL, NULL, NULL),
                     ('j-6', 'r-1', 'ai_model', 6, 2, 5, '\"real\"', '{\"n\":6}', '[]', NULL,
                         'canceled', NULL, 0, 'canceled', NULL, '', 106, 116, 126, NULL,
                         'confirmed', NULL),
                     ('j-7', 'r-1', 'ai_model', 7, 2, 6, '\"real\"', '{\"n\":7}', '[]', NULL,
                         'abandoned', NULL, 0, 'downloading', NULL, '', 107, 117, 127, NULL,
                         'pending', 'parked'),
                     ('j-8', 'r-1', 'ai_model', 8, 2, 7, '\"real\"', '{\"n\":8}', '[]', NULL,
                         'lost', NULL, 0, 'downloading', NULL, '', 108, 118, 128, NULL, NULL,
                         NULL);
                 INSERT INTO job_events (id, job_id, sysid, at, from_state, to_state, word, reason)
                 VALUES
                     (1, 'j-1', 1, 201, NULL, 'queued', NULL, NULL),
                     (2, 'j-2', 2, 202, 'queued', 'dispatching', NULL, NULL),
                     (3, 'j-3', 3, 203, 'dispatching', 'running', 'staged', NULL),
                     (4, 'j-4', 4, 204, 'running', 'succeeded', 'committed', NULL),
                     (5, 'j-5', 5, 205, 'dispatching', 'failed', NULL, 'storage_insufficient'),
                     (6, 'j-6', 6, 206, 'running', 'canceled', 'canceled', NULL),
                     (7, 'j-7', 7, 207, 'running', 'abandoned', NULL, NULL),
                     (8, 'j-8', 8, 208, 'running', 'lost', NULL, NULL);
                 INSERT INTO tickets (sha256, job_id, issued_at, expires_at)
                 VALUES ('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
                     'j-2', 301, 302);",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    store
}

async fn rows(store: &Store, sql: String) -> Vec<Row> {
    store
        .read(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
            let rows = statement
                .query_map([], |row| {
                    names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| Ok((name.clone(), row.get(i)?)))
                        .collect::<Result<Row, _>>()
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
}

async fn every_row(store: &Store) -> Vec<Vec<Row>> {
    vec![
        rows(store, "SELECT * FROM rollouts ORDER BY id".to_owned()).await,
        rows(store, format!("SELECT {JOB_COLUMNS} FROM jobs ORDER BY id")).await,
        rows(store, "SELECT * FROM job_events ORDER BY id".to_owned()).await,
        rows(store, "SELECT * FROM tickets ORDER BY sha256".to_owned()).await,
    ]
}

async fn write(store: &Store, sql: &'static str) -> Result<usize, StoreError> {
    store
        .write(Durability::Normal, move |tx| {
            Ok::<_, StoreError>(tx.execute(sql, [])?)
        })
        .await
}

/// The tables `table`'s foreign keys reference.
async fn references(store: &Store, table: &'static str) -> Vec<String> {
    store
        .read(move |conn| {
            let mut statement = conn.prepare(&format!(
                "SELECT \"table\" FROM pragma_foreign_key_list('{table}')"
            ))?;
            let names = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, StoreError>(names)
        })
        .await
        .unwrap()
}

const RETRY_ROW: &str = "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, \
     payload, artifacts, state, created_at, updated_at, retry_of) VALUES ('j-5b', 'r-1', \
     'ai_model', 5, 1, 4, '\"real\"', '{\"n\":5}', '[]', 'queued', 400, 400, 'j-5')";

#[tokio::test]
async fn migration_0006_keeps_every_job() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_at_0005(dir.path()).await;
    let before = every_row(&store).await;
    assert_eq!(before[1].len(), 8, "one job in every state");

    let applied = store
        .migrate(&[simi_http::MIGRATIONS, fleet_deploy::MIGRATIONS])
        .await
        .unwrap();
    assert_eq!(
        applied,
        [Applied {
            domain: "fleet_deploy",
            name: "0006_retry_activate",
        }]
    );
    assert_eq!(
        every_row(&store).await,
        before,
        "every row and every column of 0005 stays as it was"
    );
    let added = rows(
        &store,
        "SELECT retry_of, staged, activate_requested_at FROM jobs ORDER BY id".to_owned(),
    )
    .await;
    for row in &added {
        assert_eq!(row["retry_of"], Cell::Null, "{row:?}");
        assert_eq!(row["staged"], Cell::Integer(0), "{row:?}");
        assert_eq!(row["activate_requested_at"], Cell::Null, "{row:?}");
    }
    let broken = rows(&store, "PRAGMA foreign_key_check".to_owned()).await;
    assert!(broken.is_empty(), "{broken:?}");
    assert_eq!(references(&store, "job_events").await, ["jobs"]);
    assert_eq!(references(&store, "tickets").await, ["jobs"]);
    let mut job_refs = references(&store, "jobs").await;
    job_refs.sort();
    assert_eq!(job_refs, ["jobs", "rollouts"]);
    let indexes = rows(
        &store,
        "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name"
            .to_owned(),
    )
    .await;
    let indexes: Vec<Cell> = indexes.into_iter().map(|row| row["name"].clone()).collect();
    for name in [
        "job_events_by_job",
        "jobs_by_rollout",
        "jobs_cancel_pending",
        "jobs_one_open_per_vehicle",
        "jobs_retry_of",
        "tickets_by_job",
    ] {
        assert!(
            indexes.contains(&Cell::Text(name.to_owned())),
            "{name} missing from {indexes:?}"
        );
    }

    // A second attempt of one vehicle in the same rollout is a row of its own.
    write(&store, RETRY_ROW).await.expect("a retry row");
    for (refused, why) in [
        (
            "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, \
             artifacts, state, created_at, updated_at, finished_at, retry_of) VALUES ('j-5c', \
             'r-1', 'ai_model', 9, 1, 4, '\"real\"', '{}', '[]', 'failed', 400, 400, 400, 'j-5')",
            "one retry per attempt",
        ),
        (
            "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, \
             artifacts, state, created_at, updated_at) VALUES ('j-1b', 'r-1', 'ai_model', 1, 0, \
             0, '\"real\"', '{}', '[]', 'queued', 400, 400)",
            "a second open job of one vehicle",
        ),
        (
            "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, \
             artifacts, state, created_at, updated_at, finished_at, retry_of) VALUES ('j-x', \
             'r-1', 'ai_model', 10, 0, 0, '\"real\"', '{}', '[]', 'failed', 400, 400, 400, 'nope')",
            "a retry of no job",
        ),
        (
            "UPDATE jobs SET cancel_request = 'pending' WHERE id = 'j-1'",
            "a cancel word on a queued job",
        ),
        (
            "UPDATE jobs SET staged = 1 WHERE id = 'j-1'",
            "staged outside running",
        ),
        (
            "UPDATE jobs SET activate_requested_at = 500 WHERE id = 'j-4'",
            "an activate request outside running",
        ),
        (
            "UPDATE jobs SET abandon_note = 'x' WHERE id = 'j-5'",
            "an abandon note outside abandoned",
        ),
        (
            "UPDATE jobs SET activation_hold = 'armed' WHERE id = 'j-1'",
            "an activation hold outside running",
        ),
        (
            "UPDATE jobs SET finished_at = NULL WHERE id = 'j-4'",
            "a finished job with no finish time",
        ),
    ] {
        assert!(write(&store, refused).await.is_err(), "refused: {why}");
    }
    write(
        &store,
        "UPDATE jobs SET staged = 1, activate_requested_at = 500 WHERE id = 'j-3'",
    )
    .await
    .expect("a running job may carry both");
}
