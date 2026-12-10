//! Spec A-17, A-19, A-22, A-26. The order of requests to each vehicle: one turn per vehicle, the
//! operator's tickets, and the admission check that hands a command to the link.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ops_api::{LinkControl, PadOrderId, Sysid};
use simi_mavlink::MavCommand;

use crate::command::issue::IssueError;
use crate::command::types::Command;
use crate::sequencer::land_here::Generation;

/// Non-emergency operator requests that may wait for one vehicle's turn.
pub(crate) const LANE_WAITING_MAX: usize = 16;

/// A command the server sends on its own, and what it checks at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum InternalKind {
    PadOrder { order: PadOrderId },
    LandHere { wait: Generation },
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
/// admission: a fenced move or an ArduPilot arm with a log-yield hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holds {
    One,
    Two,
}

impl Holds {
    /// `yields` when the arm waits for the companion's log download (A-23).
    pub(crate) fn of(command: &Command, yields: bool) -> Self {
        let _ = (command, yields);
        todo!()
    }
}

/// An operator flight request's place in the vehicle's order. Created only by [`Turn::arrive`].
pub(crate) struct Ticket {
    lane: Arc<Lane>,
    number: u64,
    emergency: bool,
}

/// Every vehicle's lane.
#[derive(Default)]
pub(crate) struct Lanes(Mutex<HashMap<Sysid, Arc<Lane>>>);

impl Lanes {
    pub(crate) fn get(&self, sysid: Sysid) -> Arc<Lane> {
        let _ = (sysid, &self.0);
        todo!()
    }
}

/// One vehicle's turn and book.
pub(crate) struct Lane {
    turn: tokio::sync::Mutex<()>,
    book: Mutex<Book>,
}

struct Book {
    newest: u64,
    admitted: u64,
    undecided: Option<(u64, Command)>,
    waiting: usize,
}

/// The vehicle's turn, held until dropped.
pub(crate) struct Turn {
    lane: Arc<Lane>,
}

impl Lane {
    /// Enters the lane and waits for the turn. `counted` for a non-emergency operator request,
    /// which is refused [`IssueError::Busy`] when [`LANE_WAITING_MAX`] others wait.
    pub(crate) async fn enter(self: &Arc<Self>, counted: bool) -> Result<Turn, IssueError> {
        let _ = (counted, &self.turn, &self.book);
        todo!()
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
        let _ = (sysid, arrival, holds, link, &self.lane);
        todo!()
    }

    /// The admission check of an operator flight request. Ok marks it the newest queued.
    pub(crate) fn admit(&mut self, ticket: &Ticket) -> Result<(), IssueError> {
        let _ = (ticket.number, ticket.emergency, &ticket.lane);
        todo!()
    }
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
