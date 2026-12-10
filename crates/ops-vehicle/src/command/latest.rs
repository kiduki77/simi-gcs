//! Spec A-19, A-23. The order of requests to each vehicle. A request that can contradict a flight
//! command takes a ticket as it arrives. A request that waits before it goes out (a fence clamp,
//! the log download pause) goes out only if no newer one came meanwhile, and requests reach the
//! link manager's queue one at a time, so none reaches the vehicle after a newer one.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use ops_api::Sysid;

/// The newest request per vehicle, and the turn to hand one to the link manager.
#[derive(Debug, Default)]
pub(crate) struct Latest {
    numbers: Mutex<HashMap<Sysid, u64>>,
    turn: tokio::sync::Mutex<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ticket {
    sysid: Sysid,
    number: u64,
}

impl Latest {
    pub fn take(&self, sysid: Sysid) -> Ticket {
        let mut numbers = self.numbers.lock().unwrap_or_else(PoisonError::into_inner);
        let number = numbers.entry(sysid).or_default();
        *number += 1;
        Ticket {
            sysid,
            number: *number,
        }
    }

    pub fn is_newest(&self, ticket: Ticket) -> bool {
        let numbers = self.numbers.lock().unwrap_or_else(PoisonError::into_inner);
        numbers.get(&ticket.sysid) == Some(&ticket.number)
    }

    /// Runs `step` in its turn, unless a request newer than `ticket` came. One step runs at a
    /// time, so what the steps queue on the link manager is queued in ticket order.
    pub async fn in_turn<F: Future>(
        &self,
        ticket: Option<Ticket>,
        step: impl FnOnce() -> F,
    ) -> Option<F::Output> {
        let _turn = self.turn.lock().await;
        if ticket.is_some_and(|ticket| !self.is_newest(ticket)) {
            return None;
        }
        Some(step().await)
    }
}
