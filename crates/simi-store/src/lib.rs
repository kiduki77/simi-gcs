//! SQLite storage for every Simi domain.
//!
//! One thread owns the only write connection and runs write transactions one
//! at a time, in submission order. A check and the write that depends on it go
//! in the same `write` closure, so no other write can land between them.
//! Reads run on a pool of read-only connections and see only committed data.

mod error;
pub mod lineage;
mod lock;
mod migrate;
mod readers;
mod snapshot;
mod writer;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use rusqlite;
use rusqlite::{Connection, Transaction};

pub use error::{ConstraintKind, StoreError};
pub use migrate::{Applied, Migration, MigrationSet};
pub use writer::Durability;

use lock::InstanceLock;
use readers::Readers;
use writer::Writer;

pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Cheap to clone. Every clone talks to the same writer and reader pool.
#[derive(Clone)]
pub struct Store {
    writer: Writer,
    readers: Arc<Readers>,
}

impl Store {
    /// Opens or creates the database at `path` in WAL mode and takes the
    /// exclusive lock `path` with extension `.lock` (`var/gcs.db` locks
    /// `var/gcs.lock`). A second process gets [`StoreError::AlreadyRunning`].
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        let lock = InstanceLock::acquire(path)?;
        let conn = open_write_connection(path)?;
        let readers = Readers::open(path)?;
        let writer = Writer::spawn(conn, lock)?;
        Ok(Store {
            writer,
            readers: Arc::new(readers),
        })
    }

    /// Runs `f` inside one `BEGIN IMMEDIATE` transaction on the writer. `Ok`
    /// commits and `Err` rolls back. A panic in `f` rolls back and resumes in
    /// the caller; the writer keeps serving.
    ///
    /// The job is queued when `write` is called, not when the future is first
    /// polled, and dropping the future does not cancel it.
    pub fn write<T, E, F>(
        &self,
        durability: Durability,
        f: F,
    ) -> impl Future<Output = Result<T, E>> + Send + 'static
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        self.writer.write(durability, f)
    }

    /// Runs `f` on a read-only connection inside one read transaction, so
    /// every statement in `f` sees the same committed snapshot.
    pub async fn read<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Connection) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        self.readers
            .with_connection(move |conn| {
                let tx = conn.transaction().map_err(StoreError::from)?;
                f(&tx)
            })
            .await?
    }

    /// Applies each set's pending migrations, sets in the given order, in one
    /// critical transaction. Either every pending migration applies or none.
    pub async fn migrate(&self, sets: &[MigrationSet]) -> Result<Vec<Applied>, StoreError> {
        let sets = sets.to_vec();
        self.write(Durability::Critical, move |tx| migrate::apply(tx, &sets))
            .await
    }

    /// Writes a consistent copy of the database to `dest` with `VACUUM INTO`.
    /// `dest` must not exist.
    pub async fn vacuum_into(&self, dest: &Path) -> Result<(), StoreError> {
        let dest = dest.to_path_buf();
        self.readers
            .with_connection(move |conn| snapshot::vacuum_into(conn, &dest))
            .await?
    }

    /// Finishes writes queued before this call, checkpoints the WAL into the
    /// database file, and releases the lock. Later calls on any clone return
    /// [`StoreError::Closed`].
    pub async fn close(self) -> Result<(), StoreError> {
        self.readers.close();
        self.writer.close().await
    }
}

fn open_write_connection(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::WalUnavailable { mode });
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}
