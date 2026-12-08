//! The time every session lifetime and login limit is judged by.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// [`Clock::System`] outside tests. Hand a [`ManualClock`] to
/// [`Accounts::with_clock`](crate::Accounts::with_clock) to test a lifetime
/// or a lock without waiting for it.
#[derive(Clone, Default)]
pub enum Clock {
    #[default]
    System,
    Manual(ManualClock),
}

impl Clock {
    pub fn now(&self) -> Instant {
        match self {
            Clock::System => Instant::now(),
            Clock::Manual(manual) => manual.start + manual.elapsed(),
        }
    }

    pub fn wall(&self) -> SystemTime {
        match self {
            Clock::System => SystemTime::now(),
            Clock::Manual(manual) => manual.start_wall + manual.elapsed(),
        }
    }
}

/// Stands still until [`ManualClock::advance`] moves it. Every clone moves
/// together.
#[derive(Clone)]
pub struct ManualClock {
    start: Instant,
    start_wall: SystemTime,
    elapsed: Arc<Mutex<Duration>>,
}

impl ManualClock {
    pub fn new() -> ManualClock {
        ManualClock {
            start: Instant::now(),
            start_wall: SystemTime::now(),
            elapsed: Arc::default(),
        }
    }

    pub fn advance(&self, by: Duration) {
        *self.elapsed.lock().expect("clock lock") += by;
    }

    fn elapsed(&self) -> Duration {
        *self.elapsed.lock().expect("clock lock")
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        ManualClock::new()
    }
}

impl From<ManualClock> for Clock {
    fn from(manual: ManualClock) -> Clock {
        Clock::Manual(manual)
    }
}
