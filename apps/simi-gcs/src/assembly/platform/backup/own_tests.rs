//! Implementer-owned rows of G8-01: the schedule's clock rules, the runs list cap, a corrupt
//! copy, and the backup file's privacy on this OS.

use std::sync::Arc;

use ops_api::{FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use simi_store::Durability;
use tempfile::TempDir;
use tokio::sync::watch;

use super::*;

const NOW: i64 = 1_800_000_000_000;

#[test]
fn due_follows_the_wall_clock_and_the_failed_retry() {
    assert!(due(NOW, None, None), "never backed up");
    assert!(!due(NOW, Some(NOW - 23 * HOUR_MS), None));
    assert!(due(NOW, Some(NOW - 24 * HOUR_MS), None));
    assert!(
        due(NOW, Some(NOW + HOUR_MS), None),
        "a backup from the future after the clock stepped back is due"
    );
    assert!(
        !due(NOW, None, Some(NOW - 59 * 60_000)),
        "1 h after a failure"
    );
    assert!(due(NOW, None, Some(NOW - HOUR_MS)));
    assert!(
        due(NOW, None, Some(NOW + HOUR_MS)),
        "a failure from the future does not hold the schedule"
    );
}

#[test]
fn next_due_and_stale() {
    assert_eq!(next_due_ms(NOW, None, None), NOW);
    assert_eq!(
        next_due_ms(NOW, Some(NOW - HOUR_MS), None),
        NOW + 23 * HOUR_MS
    );
    assert_eq!(
        next_due_ms(NOW, None, Some(NOW - 30 * 60_000)),
        NOW + 30 * 60_000
    );
    assert!(stale(NOW, None), "no backup is stale");
    assert!(!stale(NOW, Some(NOW - 48 * HOUR_MS)));
    assert!(stale(NOW, Some(NOW - 48 * HOUR_MS - 1)));
    assert!(!stale(NOW, Some(NOW + HOUR_MS)));
}

#[test]
fn a_copy_that_is_not_a_database_is_corrupt() {
    let dir = TempDir::new().unwrap();
    let copy = dir.path().join("gcs.db");
    std::fs::write(&copy, vec![0x5a; 8192]).unwrap();
    let inspected = Copied::inspect(&copy, dir.path(), false);
    assert!(
        matches!(inspected, Err(Failure::Error(BackupRunError::CopyCorrupt))),
        "{:?}",
        inspected.err()
    );
}

struct NoVehicles(watch::Sender<FleetSnapshot>);

impl VehicleStates for NoVehicles {
    fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
        None
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

/// A GCS with only the tables a backup reads, and its identity key.
async fn open(dir: &TempDir) -> (Backups, Store) {
    let var = dir.path().join("var");
    std::fs::create_dir_all(&var).unwrap();
    let store = Store::open(&var.join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            ops_records::MIGRATIONS,
            super::super::settings::MIGRATIONS,
            MIGRATIONS,
        ])
        .await
        .unwrap();
    GcsIdentity::load_or_create(&var.join(KEY_FILE)).unwrap();
    let guard = ArmedGuard::new(
        Arc::new(NoVehicles(watch::channel(FleetSnapshot::default()).0)),
        Arc::new(SystemClock),
    );
    let backups = Backups::open(BackupParts::product(store.clone(), &var, guard))
        .await
        .unwrap();
    (backups, store)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_backup_file_is_private_on_this_os() {
    let dir = TempDir::new().unwrap();
    let (backups, _store) = open(&dir).await;
    let run = backups.inner.start(Trigger::Schedule, false).await.unwrap();
    backups.settled().await;
    let status = backups.inner.status().await.unwrap();
    assert_eq!(status.runs[0].outcome, BackupOutcome::Done, "{status:?}");
    let file = dir
        .path()
        .join("var")
        .join(BACKUP_DIR)
        .join(run.file_name.unwrap());
    #[cfg(windows)]
    {
        let acl = std::process::Command::new("icacls")
            .arg(&file)
            .output()
            .unwrap();
        assert!(acl.status.success());
        let acl = String::from_utf8_lossy(&acl.stdout);
        assert!(
            !acl.contains("(I)"),
            "no access is inherited from var/: {acl}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runs_list_keeps_a_hundred_rows_and_every_kept_backup() {
    let dir = TempDir::new().unwrap();
    let (_backups, store) = open(&dir).await;
    let counts = store
        .write(Durability::Normal, |tx| {
            for id in 1..=130_i64 {
                let outcome = if id <= KEEP as i64 { "done" } else { "failed" };
                tx.execute(
                    "INSERT INTO backup_runs (trigger, started_at_ms, outcome,
                         includes_sortie_archives, file_name)
                     VALUES ('schedule', ?1, ?2, 0, 'x.tar')",
                    (id, outcome),
                )?;
            }
            keep_newest_runs(tx)?;
            let count = |sql: &str| tx.query_row(sql, [], |row| row.get::<_, i64>(0));
            Ok::<_, StoreError>((
                count("SELECT COUNT(*) FROM backup_runs")?,
                count("SELECT COUNT(*) FROM backup_runs WHERE outcome = 'done'")?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(counts, (100 + KEEP as i64, KEEP as i64));
}
