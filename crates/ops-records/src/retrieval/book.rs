//! The live book of jobs for the app stream. [`Book::write`] is its only write path, and
//! [`transition`] decides every write.
//!
//! A job's slot frees inside the write that stores how its attempt ended, before the attempt's
//! task publishes that end. A resume, a cancel or a closed landing job can publish in between. So
//! every view that stands over earlier ones takes a fresh epoch, and an attempt's own writes land
//! only while the job is still under the epoch the attempt started with. A finished job never
//! opens again in the store, so nothing but the stored end of the attempt that holds it writes
//! over a finished entry. That rests on job ids never being given twice, which migration `0007`
//! makes a schema guarantee. A pruned job's id never comes back as a new job.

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

/// A write an attempt makes to its job's entry, under the epoch the attempt started with.
pub(super) enum Change {
    /// The bytes the attempt received so far.
    Progress { id: i64, received: u64 },
    /// A person cancelled the job while the attempt's task held it. The task sees the cancel and
    /// ends with the stored cancel, so the epoch stays open for that end.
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

    fn kind(&self) -> Kind {
        match self {
            Write::Replace(_) => Kind::Replace,
            Write::Attempt(Change::Progress { .. }) => Kind::Progress,
            Write::Attempt(Change::Cancelled(_)) => Kind::Cancelled,
            Write::Attempt(Change::End(view)) => Kind::End {
                finished: !view.state.is_open(),
            },
            Write::Attempt(Change::Panicked { .. }) => Kind::Panicked,
        }
    }
}

/// What the book shows for a job before a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Absent,
    Running,
    /// Open but not running: `paused_armed`, `paused`, `interrupted` or `failed`.
    Stopped,
    /// `verified`, `cancelled` or `superseded`.
    Finished,
}

impl Shown {
    fn of(job: Option<&RetrievalJob>) -> Self {
        match job.map(|job| job.state) {
            None => Shown::Absent,
            Some(RetrievalState::Running) => Shown::Running,
            Some(state) if state.is_open() => Shown::Stopped,
            Some(_) => Shown::Finished,
        }
    }
}

/// A write, as [`transition`] sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Replace,
    Progress,
    Cancelled,
    /// `finished` when the stored end is `verified`, `cancelled` or `superseded`.
    End {
        finished: bool,
    },
    Panicked,
}

/// What a write does to its job's entry and epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Writes the entry. A replace puts the job under its fresh epoch; any other write keeps the
    /// epoch open.
    Write,
    /// Writes the entry and closes the epoch: nothing more of the attempt lands.
    WriteAndClose,
    /// Leaves the entry and closes the epoch.
    Close,
    /// Leaves the entry and the epoch.
    Ignore,
}

/// The book's transitions. `held` is whether the job is still under the epoch the write carries;
/// a replace carries a fresh epoch and ignores it.
fn transition(shown: Shown, kind: Kind, held: bool) -> Outcome {
    use Kind::{Cancelled, End, Panicked, Progress, Replace};
    use Outcome::{Close, Ignore, Write, WriteAndClose};
    use Shown::{Absent, Finished, Running, Stopped};
    match (kind, held, shown) {
        // A replace stands over every open view. A finished job never opens again in the store,
        // so a replace that finds one is older than it: a resume whose start a cancel overtook.
        (Replace, true | false, Absent | Running | Stopped) => Write,
        (Replace, true | false, Finished) => Ignore,
        // A later view stood over the attempt, or its end closed its epoch: nothing of it lands.
        // Verification 1 (a resume) and 2 (a cancel, a closed landing job) were these rows.
        (
            Progress | Cancelled | End { .. } | Panicked,
            false,
            Absent | Running | Stopped | Finished,
        ) => Ignore,
        (Progress, true, Running) => Write,
        (Progress, true, Absent | Stopped | Finished) => Ignore,
        (Cancelled, true, Absent | Running | Stopped) => Write,
        (Cancelled, true, Finished) => Ignore,
        (End { .. }, true, Absent | Running | Stopped) => WriteAndClose,
        // Over the cancel made while the task held the job, the stored end is that cancel. An
        // open end there is a store read that failed, which must not reopen the job.
        (End { finished: true }, true, Finished) => WriteAndClose,
        (End { finished: false }, true, Finished) => Close,
        (Panicked, true, Running) => WriteAndClose,
        // A panic never covers a finished job. Verification 3 (cancel, then a panic) was this row.
        (Panicked, true, Absent | Stopped | Finished) => Close,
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

    /// Publishes `view` over every earlier open view of its job, under a fresh epoch it returns.
    pub(super) fn replace(&self, view: RetrievalJob) -> Epoch {
        let epoch = self.fresh();
        self.write(epoch, Write::Replace(view));
        epoch
    }

    /// Applies an attempt's `change` as [`transition`] allows. Returns whether the entry changed.
    pub(super) fn change(&self, epoch: Epoch, change: Change) -> bool {
        self.write(epoch, Write::Attempt(change))
    }

    fn fresh(&self) -> Epoch {
        Epoch(self.next.fetch_add(1, Ordering::Relaxed))
    }

    /// The one write path, in one hold of the book's lock, doing what [`transition`] says.
    fn write(&self, epoch: Epoch, write: Write) -> bool {
        self.sender.send_if_modified(|book| {
            let mut epochs = self.epochs.lock().unwrap_or_else(PoisonError::into_inner);
            let id = write.id();
            let held = epochs.get(&id) == Some(&epoch);
            let outcome = transition(Shown::of(book.get(&id)), write.kind(), held);
            match outcome {
                Outcome::Ignore => return false,
                Outcome::Close => {
                    epochs.remove(&id);
                    return false;
                }
                Outcome::Write | Outcome::WriteAndClose => {}
            }
            match write {
                Write::Replace(view) => {
                    epochs.insert(id, epoch);
                    book.insert(id, view);
                }
                Write::Attempt(Change::Cancelled(view) | Change::End(view)) => {
                    book.insert(id, view);
                }
                Write::Attempt(Change::Progress { received, .. }) => {
                    if let Some(job) = book.get_mut(&id) {
                        job.received_bytes = received;
                    }
                }
                Write::Attempt(Change::Panicked { .. }) => {
                    if let Some(job) = book.get_mut(&id) {
                        job.state = RetrievalState::Interrupted;
                        job.reason = Some(RetrievalReason::TaskFailed);
                    }
                }
            }
            if outcome == Outcome::WriteAndClose {
                epochs.remove(&id);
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

#[cfg(test)]
mod tests {
    use super::super::RetrievalTrigger;
    use super::*;

    use Kind::{Cancelled, End, Panicked, Progress, Replace};
    use Outcome::{Close, Ignore, Write as W, WriteAndClose as WriteClose};
    use Shown::{Absent, Finished, Running, Stopped};

    const ID: i64 = 7;

    const SHOWN: [Shown; 4] = [Absent, Running, Stopped, Finished];
    const KINDS: [Kind; 6] = [
        Replace,
        Progress,
        Cancelled,
        End { finished: false },
        End { finished: true },
        Panicked,
    ];

    /// Every (shown, write, held) and what it must do. `held` is whether the job is under the
    /// write's epoch.
    #[rustfmt::skip]
    const TABLE: [(Shown, Kind, bool, Outcome); 48] = [
        (Absent,   Replace, false, W),
        (Absent,   Replace, true,  W),
        (Running,  Replace, false, W),
        (Running,  Replace, true,  W),
        (Stopped,  Replace, false, W),
        (Stopped,  Replace, true,  W),
        // Verification 3, non-blocker 1: a resume's `running` after a cancel overtook its start.
        (Finished, Replace, false, Ignore),
        (Finished, Replace, true,  Ignore),

        (Absent,   Progress, false, Ignore),
        (Absent,   Progress, true,  Ignore),
        (Running,  Progress, false, Ignore),
        (Running,  Progress, true,  W),
        (Stopped,  Progress, false, Ignore),
        (Stopped,  Progress, true,  Ignore),
        (Finished, Progress, false, Ignore),
        // Verification 3, non-blocker 3: bytes of a job cancelled under the attempt's epoch.
        (Finished, Progress, true,  Ignore),

        (Absent,   Cancelled, false, Ignore),
        (Absent,   Cancelled, true,  W),
        (Running,  Cancelled, false, Ignore),
        // The cancel made while the attempt's task holds the job.
        (Running,  Cancelled, true,  W),
        (Stopped,  Cancelled, false, Ignore),
        (Stopped,  Cancelled, true,  W),
        (Finished, Cancelled, false, Ignore),
        (Finished, Cancelled, true,  Ignore),

        (Absent,   End { finished: false }, false, Ignore),
        (Absent,   End { finished: false }, true,  WriteClose),
        // Verification 1: the old attempt's `failed` after a resume published `running`.
        (Running,  End { finished: false }, false, Ignore),
        (Running,  End { finished: false }, true,  WriteClose),
        (Stopped,  End { finished: false }, false, Ignore),
        (Stopped,  End { finished: false }, true,  WriteClose),
        // Verification 2: the old attempt's `failed` after a cancel or a closed landing job.
        (Finished, End { finished: false }, false, Ignore),
        // Verification 3, non-blocker 2: `interrupted` from a failed store read over a cancel.
        (Finished, End { finished: false }, true,  Close),

        (Absent,   End { finished: true }, false, Ignore),
        (Absent,   End { finished: true }, true,  WriteClose),
        (Running,  End { finished: true }, false, Ignore),
        (Running,  End { finished: true }, true,  WriteClose),
        (Stopped,  End { finished: true }, false, Ignore),
        (Stopped,  End { finished: true }, true,  WriteClose),
        (Finished, End { finished: true }, false, Ignore),
        // The stored cancel as the end of the attempt that held the job.
        (Finished, End { finished: true }, true,  WriteClose),

        (Absent,   Panicked, false, Ignore),
        (Absent,   Panicked, true,  Close),
        // A panic after a resume took the freed slot.
        (Running,  Panicked, false, Ignore),
        (Running,  Panicked, true,  WriteClose),
        (Stopped,  Panicked, false, Ignore),
        (Stopped,  Panicked, true,  Close),
        (Finished, Panicked, false, Ignore),
        // Verification 3, blocker: a panic after a cancel made while the task held the job.
        (Finished, Panicked, true,  Close),
    ];

    fn job(state: RetrievalState, received_bytes: u64) -> RetrievalJob {
        RetrievalJob {
            id: ID,
            trigger: RetrievalTrigger::Manual,
            sysid: 3,
            device_id: "dx-0123456789ABCDEF".to_owned(),
            sortie_id: "3-20261208T101500Z".to_owned(),
            generation: 1,
            state,
            reason: None,
            file_count: 1,
            total_bytes: 100,
            received_bytes,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn shown_job(shown: Shown) -> Option<RetrievalJob> {
        match shown {
            Absent => None,
            Running => Some(job(RetrievalState::Running, 10)),
            Stopped => Some(job(RetrievalState::Failed, 10)),
            Finished => Some(job(RetrievalState::Cancelled, 10)),
        }
    }

    fn write_of(kind: Kind) -> Write {
        match kind {
            Replace => Write::Replace(job(RetrievalState::Running, 20)),
            Progress => Write::Attempt(Change::Progress {
                id: ID,
                received: 30,
            }),
            Cancelled => Write::Attempt(Change::Cancelled(job(RetrievalState::Cancelled, 40))),
            End { finished: false } => Write::Attempt(Change::End(job(RetrievalState::Failed, 50))),
            End { finished: true } => {
                Write::Attempt(Change::End(job(RetrievalState::Cancelled, 60)))
            }
            Panicked => Write::Attempt(Change::Panicked { id: ID }),
        }
    }

    /// The entry a write that lands leaves.
    fn written(kind: Kind, before: Option<RetrievalJob>) -> Option<RetrievalJob> {
        match write_of(kind) {
            Write::Replace(view) | Write::Attempt(Change::Cancelled(view) | Change::End(view)) => {
                Some(view)
            }
            Write::Attempt(Change::Progress { received, .. }) => before.map(|mut job| {
                job.received_bytes = received;
                job
            }),
            Write::Attempt(Change::Panicked { .. }) => before.map(|mut job| {
                job.state = RetrievalState::Interrupted;
                job.reason = Some(RetrievalReason::TaskFailed);
                job
            }),
        }
    }

    #[test]
    fn the_table_names_every_combination_once() {
        for shown in SHOWN {
            for kind in KINDS {
                for held in [false, true] {
                    let rows = TABLE
                        .iter()
                        .filter(|row| (row.0, row.1, row.2) == (shown, kind, held))
                        .count();
                    assert_eq!(rows, 1, "{shown:?} {kind:?} held={held}");
                }
            }
        }
    }

    /// Each row, through the book: the entry, the job's epoch and the stream's notice.
    #[test]
    fn every_write_does_what_the_table_says() {
        for (shown, kind, held, outcome) in TABLE {
            let case = format!("{shown:?} {kind:?} held={held}");
            assert_eq!(transition(shown, kind, held), outcome, "{case}");

            let book = Book::new();
            let attempt = book.fresh();
            let before = shown_job(shown);
            book.sender.send_modify(|entries| {
                if let Some(job) = before.clone() {
                    entries.insert(ID, job);
                }
            });
            book.epochs.lock().unwrap().insert(ID, attempt);
            let carried = match (kind, held) {
                (Replace, _) | (_, false) => book.fresh(),
                (_, true) => attempt,
            };
            let mut stream = book.subscribe();
            stream.borrow_and_update();

            let landed = book.write(carried, write_of(kind));

            let after = book.borrow().get(&ID).cloned();
            let epoch = book.epochs.lock().unwrap().get(&ID).copied();
            let (entry, kept) = match outcome {
                W => (
                    written(kind, before.clone()),
                    Some(match kind {
                        Replace => carried,
                        _ => attempt,
                    }),
                ),
                WriteClose => (written(kind, before.clone()), None),
                Close => (before.clone(), None),
                Ignore => (before.clone(), Some(attempt)),
            };
            assert_eq!(after, entry, "entry: {case}");
            assert_eq!(epoch, kept, "epoch: {case}");
            let wrote = matches!(outcome, W | WriteClose);
            assert_eq!(landed, wrote, "landed: {case}");
            assert_eq!(
                stream.has_changed().unwrap(),
                wrote,
                "stream notice: {case}"
            );
        }
    }
}
