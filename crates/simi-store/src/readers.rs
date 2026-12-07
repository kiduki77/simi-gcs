use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags};
use tokio::sync::Semaphore;

use crate::{BUSY_TIMEOUT, StoreError};

const READERS: usize = 4;

/// Read-only connections. A permit guarantees an idle connection, and the
/// blocking task returns the connection itself, so a cancelled read never
/// loses one.
pub(crate) struct Readers {
    idle: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl Readers {
    pub(crate) fn open(path: &Path) -> Result<Readers, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let idle = (0..READERS)
            .map(|_| {
                let conn = Connection::open_with_flags(path, flags)?;
                conn.busy_timeout(BUSY_TIMEOUT)?;
                Ok(conn)
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(Readers {
            idle: Mutex::new(idle),
            permits: Arc::new(Semaphore::new(READERS)),
        })
    }

    pub(crate) async fn with_connection<T, F>(self: &Arc<Self>, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| StoreError::Closed)?;
        let mut conn = self
            .idle
            .lock()
            .expect("idle pool lock")
            .pop()
            .expect("a permit guarantees an idle connection");
        let pool = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || {
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| f(&mut conn)));
            if !pool.permits.is_closed() {
                pool.idle.lock().expect("idle pool lock").push(conn);
            }
            drop(permit);
            outcome
        });
        match task.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(panic)) => panic::resume_unwind(panic),
            Err(_) => Err(StoreError::Closed),
        }
    }

    pub(crate) fn close(&self) {
        self.permits.close();
        self.idle.lock().expect("idle pool lock").clear();
    }
}
