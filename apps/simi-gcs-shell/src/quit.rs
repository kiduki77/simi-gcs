//! The quit check (G8-05, spec PLT-42): before the shell closes it asks the server on this PC
//! whether a vehicle may be flying. Only an explicit `clear` closes it without asking.

use std::time::{Duration, Instant};

use crate::lifecycle::Event;

/// The server's quit-check route.
pub const QUIT_CHECK_PATH: &str = "/api/platform/v1/quit-check";
/// How long the whole exchange may take: connect, write and every read together.
pub const QUIT_PROBE_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuitBlocker {
    pub sysid: u8,
    pub name: String,
    pub reason: QuitReason,
}

/// A well-formed answer of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitAnswer {
    Clear,
    Confirm {
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
}

/// Why the check has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    Unreachable,
    TimedOut,
    BadStatus(u16),
    BadBody,
    /// The probe task itself failed.
    ProbeFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitProbe {
    Answered(QuitAnswer),
    NoAnswer(NoAnswer),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitDecision {
    QuitNow,
    Confirm {
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
    ConfirmUnverified(NoAnswer),
}

/// Asks the server on `127.0.0.1:port`, giving up at `deadline`.
pub fn check_quit(_port: u16, _deadline: Instant) -> QuitProbe {
    todo!("G8-05")
}

pub fn decide_quit(_probe: QuitProbe) -> QuitDecision {
    todo!("G8-05")
}

/// The event a finished probe task gives, whether it returned or failed.
pub fn probe_finished<E>(_joined: Result<QuitProbe, E>) -> Event {
    todo!("G8-05")
}

/// The quit dialog's callback, called exactly once: with the operator's answer, or with `false`
/// when it is dropped unanswered.
pub struct OneAnswer<F: FnOnce(bool)> {
    #[expect(dead_code, reason = "G8-05 scaffolding; answer and drop call it")]
    callback: Option<F>,
}

impl<F: FnOnce(bool)> OneAnswer<F> {
    pub fn new(callback: F) -> OneAnswer<F> {
        OneAnswer {
            callback: Some(callback),
        }
    }

    pub fn answer(self, _confirmed: bool) {
        todo!("G8-05")
    }
}

impl<F: FnOnce(bool)> Drop for OneAnswer<F> {
    fn drop(&mut self) {}
}
