use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use simi_store::rusqlite::Connection;
use simi_store::{Applied, ConstraintKind, Durability, Migration, MigrationSet, Store, StoreError};
use tempfile::TempDir;

fn db_path(dir: &TempDir) -> PathBuf {
    dir.path().join("gcs.db")
}

async fn open_with_counter(path: &Path) -> Store {
    let store = Store::open(path).unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS counter (id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
                 INSERT OR IGNORE INTO counter (id, v) VALUES (1, 0);",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    store
}

async fn counter(store: &Store) -> i64 {
    store
        .read(|conn| {
            Ok::<_, StoreError>(
                conn.query_row("SELECT v FROM counter WHERE id = 1", [], |r| r.get(0))?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn second_instance_refused() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    let first = Store::open(&path).unwrap();

    let refused = Store::open(&path);
    assert!(
        matches!(refused, Err(StoreError::AlreadyRunning { pid: Some(pid) }) if pid == std::process::id()),
        "second open must name the holder: {:?}",
        refused.err()
    );

    first.close().await.unwrap();
    Store::open(&path).expect("lock is released on close");
}

const KILL_CHILD_DB: &str = "SIMI_STORE_KILL_CHILD_DB";
const WRITTEN: &str = "SIMI_STORE_CRITICAL_WRITE_RESOLVED";

#[test]
fn critical_write_survives_kill() {
    if let Ok(path) = std::env::var(KILL_CHILD_DB) {
        write_critical_then_hang(Path::new(&path));
    }
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["critical_write_survives_kill", "--exact", "--nocapture"])
        .env(KILL_CHILD_DB, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let resolved = stdout
        .lines()
        .map(Result::unwrap)
        .any(|line| line == WRITTEN);
    assert!(resolved, "child exited before its write resolved");
    child.kill().unwrap();
    child.wait().unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let store = Store::open(&path).expect("killed holder releases the lock");
    let value: String = rt
        .block_on(store.read(|conn| {
            conn.query_row("SELECT value FROM settings WHERE key = 'mode'", [], |r| {
                r.get(0)
            })
            .map_err(StoreError::from)
        }))
        .unwrap();
    assert_eq!(value, "armed-guard");
}

fn write_critical_then_hang(path: &Path) -> ! {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let store = Store::open(path).unwrap();
    rt.block_on(store.write(Durability::Critical, |tx| {
        tx.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings (key, value) VALUES ('mode', 'armed-guard');",
        )?;
        Ok::<_, StoreError>(())
    }))
    .unwrap();
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{WRITTEN}").unwrap();
    stdout.flush().unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

const ITEMS: Migration = Migration::new(
    "0001_items",
    "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);",
);
const TAGS: Migration = Migration::new(
    "0002_tags",
    "CREATE TABLE tags (item_id INTEGER NOT NULL REFERENCES items (id), tag TEXT NOT NULL);",
);
const NOTES: Migration =
    Migration::new("0001_notes", "CREATE TABLE notes (id INTEGER PRIMARY KEY);");
const DEMO_V1: MigrationSet = MigrationSet::new("demo", &[ITEMS]);
const DEMO_V2: MigrationSet = MigrationSet::new("demo", &[ITEMS, TAGS]);
const OTHER: MigrationSet = MigrationSet::new("other", &[NOTES]);

fn applied(pairs: &[(&'static str, &'static str)]) -> Vec<Applied> {
    pairs
        .iter()
        .map(|&(domain, name)| Applied { domain, name })
        .collect()
}

async fn table_exists(store: &Store, table: &'static str) -> bool {
    store
        .read(move |conn| {
            Ok::<_, StoreError>(
                conn.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                    [table],
                    |r| r.get::<_, i64>(0),
                )? == 1,
            )
        })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn migrations_apply_once() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&db_path(&dir)).unwrap();

    let first = store.migrate(&[DEMO_V1, OTHER]).await.unwrap();
    assert_eq!(
        first,
        applied(&[("demo", "0001_items"), ("other", "0001_notes")])
    );

    let again = store.migrate(&[DEMO_V1, OTHER]).await.unwrap();
    assert_eq!(again, applied(&[]));

    let upgrade = store.migrate(&[DEMO_V2, OTHER]).await.unwrap();
    assert_eq!(upgrade, applied(&[("demo", "0002_tags")]));
    assert!(table_exists(&store, "tags").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn migrations_newer_than_build_refused() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&db_path(&dir)).unwrap();
    store.migrate(&[DEMO_V2]).await.unwrap();

    let older_build = store.migrate(&[DEMO_V1]).await;
    assert!(
        matches!(
            older_build,
            Err(StoreError::MigrationHistoryMismatch {
                domain: "demo",
                version: 2
            })
        ),
        "{older_build:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_migration_applies_nothing() {
    const BROKEN: MigrationSet = MigrationSet::new(
        "demo",
        &[ITEMS, Migration::new("0002_broken", "CREATE TABLE oops (")],
    );
    let dir = TempDir::new().unwrap();
    let store = Store::open(&db_path(&dir)).unwrap();

    let result = store.migrate(&[OTHER, BROKEN]).await;
    assert!(
        matches!(
            result,
            Err(StoreError::MigrationFailed {
                domain: "demo",
                name: "0002_broken",
                ..
            })
        ),
        "{result:?}"
    );
    assert!(!table_exists(&store, "notes").await);
    assert!(!table_exists(&store, "items").await);

    let retry = store.migrate(&[OTHER, DEMO_V1]).await.unwrap();
    assert_eq!(
        retry,
        applied(&[("other", "0001_notes"), ("demo", "0001_items")])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_migration_domain_refused() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&db_path(&dir)).unwrap();
    let result = store.migrate(&[DEMO_V1, DEMO_V2]).await;
    assert!(
        matches!(result, Err(StoreError::DuplicateDomain { domain: "demo" })),
        "{result:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vacuum_into_opens() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;
    store.migrate(&[DEMO_V1]).await.unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE counter SET v = 42 WHERE id = 1", [])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();

    let copy_dir = TempDir::new().unwrap();
    let copy_path = copy_dir.path().join("backup.db");
    store.vacuum_into(&copy_path).await.unwrap();

    let copy = Store::open(&copy_path).unwrap();
    assert_eq!(counter(&copy).await, 42);
    assert_eq!(copy.migrate(&[DEMO_V1]).await.unwrap(), applied(&[]));
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_writes_are_serialized() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let writers: Vec<_> = (0..200)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .write(Durability::Normal, |tx| {
                        let v: i64 =
                            tx.query_row("SELECT v FROM counter WHERE id = 1", [], |r| r.get(0))?;
                        tx.execute("UPDATE counter SET v = ?1 WHERE id = 1", [v + 1])?;
                        Ok::<_, StoreError>(())
                    })
                    .await
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }

    assert_eq!(counter(&store).await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_apply_in_submission_order() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let pending: Vec<_> = (1..=50)
        .map(|n| {
            store.write(Durability::Normal, move |tx| {
                tx.execute("UPDATE counter SET v = ?1 WHERE id = 1", [n])?;
                Ok::<_, StoreError>(())
            })
        })
        .collect();
    for write in pending.into_iter().rev() {
        write.await.unwrap();
    }

    assert_eq!(counter(&store).await, 50);
}

#[tokio::test(flavor = "multi_thread")]
async fn reader_never_sees_uncommitted_write() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;
    let (entered, in_tx) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();

    let write = store.write(Durability::Normal, move |tx| {
        tx.execute("UPDATE counter SET v = 7 WHERE id = 1", [])?;
        entered.send(()).unwrap();
        released.blocking_recv().unwrap();
        Ok::<_, StoreError>(())
    });
    in_tx.await.unwrap();

    assert_eq!(counter(&store).await, 0, "uncommitted write is visible");
    release.send(()).unwrap();
    write.await.unwrap();
    assert_eq!(counter(&store).await, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn readers_see_only_committed_snapshots() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL);
                 INSERT INTO accounts VALUES (1, 100), (2, 0);",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();

    let transfers = {
        let store = store.clone();
        tokio::spawn(async move {
            for _ in 0..300 {
                store
                    .write(Durability::Normal, |tx| {
                        tx.execute("UPDATE accounts SET balance = balance - 1 WHERE id = 1", [])?;
                        tx.execute("UPDATE accounts SET balance = balance + 1 WHERE id = 2", [])?;
                        Ok::<_, StoreError>(())
                    })
                    .await
                    .unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move {
                for _ in 0..100 {
                    let (a, b) = store
                        .read(|conn| {
                            let balance = |id: i64| {
                                conn.query_row(
                                    "SELECT balance FROM accounts WHERE id = ?1",
                                    [id],
                                    |r| r.get::<_, i64>(0),
                                )
                            };
                            Ok::<_, StoreError>((balance(1)?, balance(2)?))
                        })
                        .await
                        .unwrap();
                    assert_eq!(a + b, 100, "read saw a half-applied transfer");
                }
            })
        })
        .collect();

    transfers.await.unwrap();
    for reader in readers {
        reader.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn critical_write_commits_with_synchronous_full() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&db_path(&dir)).unwrap();
    let synchronous = |durability| {
        store.write(durability, |tx| {
            Ok::<_, StoreError>(tx.pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))?)
        })
    };

    assert_eq!(synchronous(Durability::Critical).await.unwrap(), 2, "FULL");
    assert_eq!(synchronous(Durability::Normal).await.unwrap(), 1, "NORMAL");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_write_rolls_back_whole_transaction() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let result = store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE counter SET v = 5 WHERE id = 1", [])?;
            tx.execute("INSERT INTO counter (id, v) VALUES (1, 0)", [])?;
            Ok::<_, StoreError>(())
        })
        .await;

    assert!(
        matches!(
            result,
            Err(StoreError::Constraint {
                kind: ConstraintKind::PrimaryKey,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(counter(&store).await, 0);
}

#[derive(Debug)]
enum DomainError {
    NameTaken,
    Store(StoreError),
}

impl From<StoreError> for DomainError {
    fn from(error: StoreError) -> Self {
        DomainError::Store(error)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn domain_error_rolls_back_and_reaches_caller() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let result: Result<(), DomainError> = store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE counter SET v = 9 WHERE id = 1", [])
                .map_err(StoreError::from)?;
            Err(DomainError::NameTaken)
        })
        .await;

    match result {
        Err(DomainError::NameTaken) => {}
        Err(DomainError::Store(error)) => panic!("expected the domain error, got {error}"),
        Ok(()) => panic!("expected the domain error, write committed"),
    }
    assert_eq!(counter(&store).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn external_write_lock_maps_to_busy() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    let store = open_with_counter(&path).await;
    let cli = Connection::open(&path).unwrap();
    cli.execute_batch("BEGIN IMMEDIATE").unwrap();

    let started = Instant::now();
    let result = store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE counter SET v = 1 WHERE id = 1", [])?;
            Ok::<_, StoreError>(())
        })
        .await;

    assert!(matches!(result, Err(StoreError::Busy)), "{result:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(4500),
        "gave up after {:?}, before busy_timeout",
        started.elapsed()
    );
    cli.execute_batch("ROLLBACK").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn full_database_maps_to_disk_full() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let result = store
        .write(Durability::Normal, |tx| {
            tx.query_row("PRAGMA max_page_count = 1", [], |_| Ok(()))?;
            tx.execute("CREATE TABLE blobs (data BLOB NOT NULL)", [])?;
            tx.execute("INSERT INTO blobs VALUES (zeroblob(1048576))", [])?;
            Ok::<_, StoreError>(())
        })
        .await;

    assert!(matches!(result, Err(StoreError::DiskFull)), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn panicking_write_reaches_caller_and_writer_survives() {
    let dir = TempDir::new().unwrap();
    let store = open_with_counter(&db_path(&dir)).await;

    let panicked = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .write(Durability::Critical, |tx| -> Result<(), StoreError> {
                    tx.execute("UPDATE counter SET v = 3 WHERE id = 1", [])?;
                    panic!("bug in a write closure");
                })
                .await
        })
        .await
    };
    assert!(panicked.unwrap_err().is_panic());
    assert_eq!(counter(&store).await, 0);

    store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE counter SET v = 4 WHERE id = 1", [])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    assert_eq!(counter(&store).await, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn close_checkpoints_and_refuses_later_calls() {
    let dir = TempDir::new().unwrap();
    let path = db_path(&dir);
    let store = open_with_counter(&path).await;
    let other = store.clone();
    let queued = store.write(Durability::Normal, |tx| {
        tx.execute("UPDATE counter SET v = 11 WHERE id = 1", [])?;
        Ok::<_, StoreError>(())
    });

    store.close().await.unwrap();

    queued.await.expect("write queued before close completes");
    let wal = std::fs::metadata(path.with_extension("db-wal")).map_or(0, |m| m.len());
    assert_eq!(wal, 0, "WAL is checkpointed into the database on close");
    let write = other
        .write(Durability::Normal, |_tx| Ok::<_, StoreError>(()))
        .await;
    assert!(matches!(write, Err(StoreError::Closed)), "{write:?}");
    let read = other.read(|_conn| Ok::<_, StoreError>(())).await;
    assert!(matches!(read, Err(StoreError::Closed)), "{read:?}");

    let reopened = Store::open(&path).unwrap();
    assert_eq!(counter(&reopened).await, 11);
}
