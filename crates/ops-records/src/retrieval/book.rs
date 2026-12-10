//! The live book of jobs for the app stream. [`Book::change`] is its only write path.
//!
//! A job's slot frees inside the write that stores how its attempt ended, before the attempt's
//! task publishes that end. A resume, a cancel or a closed landing job can publish in between. So
//! every view that stands over earlier ones takes a fresh epoch, and an attempt's progress, end and
//! panic mark land only while the job is still under the epoch the attempt started with. A cancel
//! made while the attempt's task holds the job is part of that attempt: the task ends with it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use tokio::sync::watch;

use super::{RetrievalBook, RetrievalJob, RetrievalReason, RetrievalState};

/// Finished jobs the book keeps for the stream.
const BOOK_FINISHED: usize = 100;

/// The epoch a view of a job was published under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Epoch(u64);

/// A write an attempt makes to its job's entry. It lands only while the job is under the epoch the
/// attempt started with.
pub(super) enum Change {
    /// The bytes the attempt received so far.
    Progress { id: i64, received: u64 },
    /// A person cancelled the job while the attempt's task held it. The task sees the cancel and
    /// ends with it, so the epoch stays open for that end.
    Cancelled(RetrievalJob),
    /// How the attempt ended, as the store holds it.
    End(RetrievalJob),
    /// The attempt's task panicked: `interrupted` (`task_failed`), which a start resumes.
    Panicked { id: i64 },
}

/// Every write of a job's entry.
enum Write {
    /// A view that stands over every earlier one: an attempt's start, a cancel of a job no task
    /// holds, a closed landing job, a start the watcher's stop cut short.
    Replace(RetrievalJob),
    Attempt(Change),
}

impl Write {
    fn id(&self) -> i64 {
        match self {
            Write::Replace(view) | Write::Attempt(Change::End(view) | Change::Cancelled(view)) => {
                view.id
            }
            Write::Attempt(Change::Progress { id, .. } | Change::Panicked { id }) => *id,
        }
    }
}

pub(super) struct Book {
    sender: watch::Sender<RetrievalBook>,
    /// The epoch each job in the book is under. Locked only inside a book update.
    epochs: Mutex<HashMap<i64, Epoch>>,
    next: AtomicU64,
}

impl Book {
    pub(super) fn new() -> Self {
        Self {
            sender: watch::channel(RetrievalBook::new()).0,
            epochs: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<RetrievalBook> {
        self.sender.subscribe()
    }

    pub(super) fn borrow(&self) -> watch::Ref<'_, RetrievalBook> {
        self.sender.borrow()
    }

    /// Publishes `view` over every earlier view of its job, under a fresh epoch it returns.
    pub(super) fn replace(&self, view: RetrievalJob) -> Epoch {
        let epoch = Epoch(self.next.fetch_add(1, Ordering::Relaxed));
        self.write(epoch, Write::Replace(view));
        epoch
    }

    /// Applies an attempt's `change` while its job is still under `epoch`. Returns whether it
    /// landed.
    pub(super) fn change(&self, epoch: Epoch, change: Change) -> bool {
        self.write(epoch, Write::Attempt(change))
    }

    /// The one write path, in one hold of the book's lock. A replace always lands and puts its job
    /// under `epoch`. An attempt's change lands only while its job is under `epoch`; an end or a
    /// panic mark then closes the epoch, so nothing more of that attempt lands.
    fn write(&self, epoch: Epoch, write: Write) -> bool {
        self.sender.send_if_modified(|book| {
            let mut epochs = self.epochs.lock().unwrap_or_else(PoisonError::into_inner);
            let id = write.id();
            let change = match write {
                Write::Replace(view) => {
                    epochs.insert(id, epoch);
                    book.insert(id, view);
                    None
                }
                Write::Attempt(change) if epochs.get(&id) == Some(&epoch) => Some(change),
                Write::Attempt(_) => return false,
            };
            match change {
                None => {}
                Some(Change::Progress { received, .. }) => match book.get_mut(&id) {
                    Some(job) => job.received_bytes = received,
                    None => return false,
                },
                Some(Change::Cancelled(view)) => {
                    book.insert(id, view);
                }
                Some(Change::End(view)) => {
                    epochs.remove(&id);
                    book.insert(id, view);
                }
                Some(Change::Panicked { .. }) => {
                    epochs.remove(&id);
                    let Some(job) = book.get_mut(&id) else {
                        return false;
                    };
                    job.state = RetrievalState::Interrupted;
                    job.reason = Some(RetrievalReason::TaskFailed);
                }
            }
            let finished: Vec<i64> = book
                .values()
                .filter(|job| !job.state.is_open())
                .map(|job| job.id)
                .collect();
            for id in finished
                .iter()
                .take(finished.len().saturating_sub(BOOK_FINISHED))
            {
                book.remove(id);
                epochs.remove(id);
            }
            true
        })
    }
}
