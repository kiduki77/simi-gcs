//! The job state machine. Every state change the engine records goes
//! through [`next`], so the table below is the whole lifecycle.

use crate::model::JobState;

/// How the vehicle ended a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Finish {
    Succeeded,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// The scheduler picked the job to send.
    Dispatch,
    /// The send did not reach the vehicle, or the vehicle must not take it
    /// yet. The job waits again.
    Requeue,
    /// The vehicle answered with progress.
    Accepted,
    /// The vehicle refused the request.
    Rejected,
    Finished(Finish),
    /// Withdrawn before it was sent.
    Cancel,
    /// Closed by the GCS whatever the vehicle does.
    Abandon,
    /// The vehicle does not know a job it took.
    Lost,
}

impl Event {
    pub const ALL: &[Event] = &[
        Event::Dispatch,
        Event::Requeue,
        Event::Accepted,
        Event::Rejected,
        Event::Finished(Finish::Succeeded),
        Event::Finished(Finish::Failed),
        Event::Finished(Finish::Canceled),
        Event::Cancel,
        Event::Abandon,
        Event::Lost,
    ];
}

const fn finished(finish: Finish) -> JobState {
    match finish {
        Finish::Succeeded => JobState::Succeeded,
        Finish::Failed => JobState::Failed,
        Finish::Canceled => JobState::Canceled,
    }
}

/// The state `event` moves a job in `state` to, or `None` when the event
/// does not apply there. A terminal state takes no event.
pub const fn next(state: JobState, event: Event) -> Option<JobState> {
    use JobState::{Abandoned, Dispatching, Failed, Lost, Queued, Running};
    match (state, event) {
        (Queued, Event::Dispatch) => Some(Dispatching),
        (Queued, Event::Cancel) => Some(JobState::Canceled),
        (Queued | Dispatching | Running, Event::Abandon) => Some(Abandoned),
        (Dispatching, Event::Requeue) => Some(Queued),
        (Dispatching | Running, Event::Accepted) => Some(Running),
        (Dispatching, Event::Rejected) => Some(Failed),
        (Dispatching | Running, Event::Finished(finish)) => Some(finished(finish)),
        (Running, Event::Lost) => Some(Lost),
        (
            Queued,
            Event::Requeue | Event::Accepted | Event::Rejected | Event::Finished(_) | Event::Lost,
        )
        | (Dispatching, Event::Dispatch | Event::Cancel | Event::Lost)
        | (Running, Event::Dispatch | Event::Requeue | Event::Rejected | Event::Cancel)
        | (
            JobState::Succeeded
            | JobState::Failed
            | JobState::Canceled
            | JobState::Abandoned
            | JobState::Lost,
            _,
        ) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::*;

    fn event() -> impl Strategy<Value = Event> {
        proptest::sample::select(Event::ALL)
    }

    proptest! {
        /// Any run of events from a new job keeps the lifecycle's promises.
        #[test]
        fn state_machine_exhaustive(events in proptest::collection::vec(event(), 0..40)) {
            let mut state = JobState::Queued;
            let mut was_sent = false;
            for event in events {
                match next(state, event) {
                    Some(to) => {
                        prop_assert!(!state.is_terminal(), "{state:?} is terminal but took {event:?}");
                        if to == JobState::Succeeded {
                            prop_assert!(was_sent, "succeeded without ever being sent");
                            prop_assert_eq!(event, Event::Finished(Finish::Succeeded));
                        }
                        if state == JobState::Running {
                            prop_assert_ne!(to, JobState::Queued, "a running job never waits again");
                            prop_assert_ne!(to, JobState::Dispatching);
                        }
                        if to == JobState::Failed {
                            prop_assert!(was_sent, "only a sent job fails");
                        }
                        was_sent |= to == JobState::Dispatching;
                        state = to;
                    }
                    None => prop_assert!(
                        state.is_terminal() || !matches!(event, Event::Abandon),
                        "abandon applies to every open job"
                    ),
                }
            }
        }
    }

    #[test]
    fn every_state_is_reachable_and_every_terminal_absorbs() {
        let mut seen = BTreeSet::from([JobState::Queued.as_str()]);
        let mut frontier = vec![JobState::Queued];
        while let Some(state) = frontier.pop() {
            for &event in Event::ALL {
                if let Some(to) = next(state, event)
                    && seen.insert(to.as_str())
                {
                    frontier.push(to);
                }
            }
        }
        let all: BTreeSet<_> = JobState::ALL.iter().map(|state| state.as_str()).collect();
        assert_eq!(seen, all);
        for &state in JobState::ALL.iter().filter(|state| state.is_terminal()) {
            assert!(Event::ALL.iter().all(|&event| next(state, event).is_none()));
        }
    }
}
