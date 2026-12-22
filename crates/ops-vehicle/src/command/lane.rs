//! Spec A-17, A-19, A-22, A-26. The order of requests to each vehicle: one turn per vehicle, the
//! operator's tickets, and the admission check that hands a command to the link.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ops_api::{LinkControl, PadOrderId, Sysid};
use simi_mavlink::{MavCommand, Wire};
use tokio::sync::OwnedMutexGuard;

use crate::command::issue::IssueError;
use crate::command::types::Command;
use crate::sequencer::land_here::Generation;

/// Non-emergency operator requests that may wait for one vehicle's turn. An operator sends one or
/// two at a time; a request outlives a client that left, so the lane bounds them itself.
pub(crate) const LANE_WAITING_MAX: usize = 16;

/// A command the server sends on its own, and what it checks at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InternalKind {
    PadOrder {
        order: PadOrderId,
    },
    LandHere {
        wait: Generation,
    },
    /// A resume's step. `in_mission` for the arm and the mission start, which go only to a
    /// vehicle seen in the mission mode (G4-12).
    Resume {
        after: Generation,
        in_mission: bool,
    },
}

/// What an operator request does on arrival.
pub(crate) enum Arrival<'a> {
    Flight {
        command: &'a Command,
        keep: Option<MavCommand>,
    },
    Payload,
    Unparsed,
}

/// How many times a request takes the turn. `Two` only when it waits between arrival and
/// admission: a fenced move, a command that reads the altitude limit (C-9), an ArduPilot arm with
/// a log-yield hook or a command the safety check (C-8) holds. A two-frame mission start (A-11)
/// also waits for its item frame's answer outside the turn and takes the turn again for its
/// start frame ([`Lane::rejoin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holds {
    One,
    Two,
}

impl Holds {
    /// `yields` when the arm waits for the companion's log download (A-23).
    pub(crate) fn of(command: &Command, yields: bool) -> Self {
        let arm_waits = matches!(command, Command::Arm) && yields;
        if command.fenced_target().is_some() || command.altitude().is_some() || arm_waits {
            Self::Two
        } else {
            Self::One
        }
    }
}

/// An operator flight request's place in the vehicle's order. Created only by [`Turn::arrive`].
pub(crate) struct Ticket {
    lane: Arc<Lane>,
    number: u64,
    emergency: bool,
}

impl Drop for Ticket {
    /// A request that ends between its holds no longer decides: an identical one is new again.
    fn drop(&mut self) {
        let mut book = self.lane.book();
        if book
            .undecided
            .as_ref()
            .is_some_and(|deciding| deciding.number == self.number)
        {
            book.undecided = None;
        }
    }
}

/// Whether an admitted request has frames still to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rest {
    /// A two-frame mission start's item frame: the start frame is still to go, so the request
    /// still decides (A-17).
    More,
    Last,
}

/// Every vehicle's lane. At most one per sysid, never pruned.
#[derive(Default)]
pub(crate) struct Lanes(Mutex<HashMap<Sysid, Arc<Lane>>>);

impl Lanes {
    pub(crate) fn get(&self, sysid: Sysid) -> Arc<Lane> {
        let mut lanes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(lanes.entry(sysid).or_default())
    }
}

/// One vehicle's turn and book.
#[derive(Default)]
pub(crate) struct Lane {
    /// FIFO, so requests take the turn in the order they asked for it.
    turn: Arc<tokio::sync::Mutex<()>>,
    book: Mutex<Book>,
}

#[derive(Default)]
struct Book {
    /// The newest ticket number, 0 before any.
    newest: u64,
    /// The highest ticket number queued to the link.
    admitted: u64,
    /// A two-hold flight request between its holds.
    undecided: Option<Deciding>,
    /// Non-emergency operator requests waiting for the turn.
    waiting: usize,
}

/// A flight request that has not reached its last admission.
struct Deciding {
    number: u64,
    command: Command,
    /// Its first frame, when it could be encoded on arrival.
    first: Option<Wire>,
}

impl Deciding {
    /// Spec A-17. The same command repeats it. Two mission starts whose first frames are the same
    /// bytes are the same request too: ArduPilot's first items 0 and 1 (#125). Other verbs never
    /// compare bytes, so a set_current 0 is newer than a deciding start's item frame.
    fn repeated_by(&self, command: &Command, first: Option<Wire>) -> bool {
        let starts = matches!(
            (&self.command, command),
            (Command::MissionStart { .. }, Command::MissionStart { .. })
        );
        self.command == *command || (starts && first.is_some() && self.first == first)
    }
}

/// The vehicle's turn, held until dropped.
pub(crate) struct Turn {
    lane: Arc<Lane>,
    _held: OwnedMutexGuard<()>,
}

/// A place in [`Book::waiting`], given back when the request gets the turn or ends.
struct Waiting<'a>(&'a Lane);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.book().waiting -= 1;
    }
}

impl Lane {
    /// Only brief, never across an await.
    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Enters the lane and waits for the turn. `counted` for a non-emergency operator request,
    /// which is refused [`IssueError::Busy`] when [`LANE_WAITING_MAX`] others wait.
    pub(crate) async fn enter(self: &Arc<Self>, counted: bool) -> Result<Turn, IssueError> {
        let _waiting = if counted {
            let mut book = self.book();
            if book.waiting >= LANE_WAITING_MAX {
                return Err(IssueError::Busy);
            }
            book.waiting += 1;
            Some(Waiting(self.as_ref()))
        } else {
            None
        };
        Ok(self.take().await)
    }

    /// Takes the turn again for a two-frame mission start's start frame (A-11, A-19). The request
    /// already holds its place, so it takes no place among the waiting and is never refused.
    pub(crate) async fn rejoin(self: &Arc<Self>) -> Turn {
        self.take().await
    }

    async fn take(self: &Arc<Self>) -> Turn {
        let held = Arc::clone(&self.turn).lock_owned().await;
        Turn {
            lane: Arc::clone(self),
            _held: held,
        }
    }
}

impl Turn {
    /// An operator request's arrival (spec A-19): a repeat of the request still deciding, or the
    /// request's ticket, taken after the copies of earlier commands stop. `None` for a request
    /// that takes no ticket.
    pub(crate) async fn arrive(
        &mut self,
        sysid: Sysid,
        arrival: Arrival<'_>,
        holds: Holds,
        link: &dyn LinkControl,
    ) -> Result<Option<Ticket>, IssueError> {
        let (command, keep) = match arrival {
            Arrival::Payload => return Ok(None),
            Arrival::Unparsed => {
                self.next_number();
                link.stop_resends(sysid, None).await;
                return Ok(None);
            }
            Arrival::Flight { command, keep } => (command, keep),
        };
        let first = keep.as_ref().map(MavCommand::wire);
        if self
            .lane
            .book()
            .undecided
            .as_ref()
            .is_some_and(|deciding| deciding.repeated_by(command, first))
        {
            return Err(IssueError::Repeat);
        }
        let number = self.next_number();
        link.stop_resends(sysid, keep).await;
        if holds == Holds::Two {
            self.lane.book().undecided = Some(Deciding {
                number,
                command: command.clone(),
                first,
            });
        }
        Ok(Some(Ticket {
            lane: Arc::clone(&self.lane),
            number,
            emergency: command.emergency(),
        }))
    }

    /// The vehicle's newest request: no earlier one decides any more.
    fn next_number(&mut self) -> u64 {
        let mut book = self.lane.book();
        book.newest += 1;
        book.undecided = None;
        book.newest
    }

    /// Spec A-19, A-26. Whether `ticket` may no longer go out. A non-emergency request goes out
    /// only while it is the newest. An emergency request is dropped only once a later request was
    /// queued to the link: one refused in the GCS never reached the vehicle.
    pub(crate) fn overtaken(&self, ticket: &Ticket) -> bool {
        let book = self.lane.book();
        if ticket.emergency {
            book.admitted >= ticket.number
        } else {
            book.newest != ticket.number
        }
    }

    /// The admission check of an operator flight request. Ok marks it the newest queued. A
    /// request with `Rest::More` frames still decides.
    pub(crate) fn admit(&mut self, ticket: &Ticket, rest: Rest) -> Result<(), IssueError> {
        if self.overtaken(ticket) {
            return Err(IssueError::Overtaken);
        }
        let mut book = self.lane.book();
        book.admitted = ticket.number;
        if rest == Rest::Last
            && book
                .undecided
                .as_ref()
                .is_some_and(|deciding| deciding.number == ticket.number)
        {
            book.undecided = None;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
