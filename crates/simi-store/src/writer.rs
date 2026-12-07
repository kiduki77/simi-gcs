use std::panic::{self, AssertUnwindSafe};
use std::thread;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{mpsc, oneshot};

use crate::StoreError;
use crate::lock::InstanceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Committed and visible once the write resolves, and survives a process
    /// crash. A power cut may lose the last commits (`synchronous=NORMAL`).
    Normal,
    /// This transaction alone commits with `synchronous=FULL`, so it also
    /// survives a power cut once the write resolves.
    Critical,
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

enum Command {
    Run(Job),
    Close(oneshot::Sender<Result<(), StoreError>>),
}

/// Handle to the one thread that owns the write connection. Jobs run one at
/// a time in the order they were submitted.
#[derive(Clone)]
pub(crate) struct Writer {
    commands: mpsc::UnboundedSender<Command>,
}

impl Writer {
    pub(crate) fn spawn(conn: Connection, lock: InstanceLock) -> Result<Writer, StoreError> {
        let (commands, inbox) = mpsc::unbounded_channel();
        thread::Builder::new()
            .name("simi-store-writer".into())
            .spawn(move || run(conn, lock, inbox))?;
        Ok(Writer { commands })
    }

    /// Queues `f` now, before the returned future is first polled. Dropping
    /// the future does not cancel the write.
    pub(crate) fn write<T, E, F>(
        &self,
        durability: Durability,
        f: F,
    ) -> impl Future<Output = Result<T, E>> + Send + 'static
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<StoreError> + Send + 'static,
    {
        let (reply, outcome) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let _ = reply.send(run_transaction(conn, durability, f));
        });
        // A failed send drops `reply`, which the receiver below reports as closed.
        let _ = self.commands.send(Command::Run(job));
        async move {
            match outcome.await {
                Ok(Ok(result)) => result,
                Ok(Err(panic)) => panic::resume_unwind(panic),
                Err(_) => Err(StoreError::Closed.into()),
            }
        }
    }

    pub(crate) async fn close(&self) -> Result<(), StoreError> {
        let (reply, done) = oneshot::channel();
        self.commands
            .send(Command::Close(reply))
            .map_err(|_| StoreError::Closed)?;
        done.await.map_err(|_| StoreError::Closed)?
    }
}

fn run(mut conn: Connection, lock: InstanceLock, mut inbox: mpsc::UnboundedReceiver<Command>) {
    while let Some(command) = inbox.blocking_recv() {
        match command {
            Command::Run(job) => job(&mut conn),
            Command::Close(reply) => {
                let checkpoint = conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                    .map_err(StoreError::from);
                drop(conn);
                drop(lock);
                let _ = reply.send(checkpoint);
                return;
            }
        }
    }
}

fn run_transaction<T, E, F>(
    conn: &mut Connection,
    durability: Durability,
    f: F,
) -> thread::Result<Result<T, E>>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, E>,
    E: From<StoreError>,
{
    let critical = durability == Durability::Critical;
    if critical && let Err(error) = conn.pragma_update(None, "synchronous", "FULL") {
        return Ok(Err(StoreError::from(error).into()));
    }
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| transact(conn, f)));
    if critical {
        // Failing to step back leaves the connection on FULL, which is only slower.
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    }
    outcome
}

fn transact<T, E, F>(conn: &mut Connection, f: F) -> Result<T, E>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, E>,
    E: From<StoreError>,
{
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from)?;
    let value = f(&tx)?;
    tx.commit().map_err(StoreError::from)?;
    Ok(value)
}
