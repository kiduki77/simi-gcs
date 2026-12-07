use std::time::{Duration, Instant, SystemTime};

/// When something was observed. Wall time is for people and records, monotonic time for every age
/// and deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub wall: SystemTime,
    pub mono: Instant,
}

impl Stamp {
    pub fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            mono: Instant::now(),
        }
    }
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Stamp;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Stamp {
        Stamp::now()
    }
}

/// An observation this old or older is stale. Same value as the old GCS and its screen (3 s).
pub const STALE_AFTER: Duration = Duration::from_secs(3);

/// One observed field. A value cannot exist without the stamp it was observed at, and "never
/// observed" is its own case rather than a default.
///
/// Freshness is not stored. [`Fresh::as_of`] reads it from the stamp and the reader's clock, so
/// no holder of a snapshot can label an old value fresh, and an actor that stops publishing cannot
/// leave a fresh label behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fresh<T>(Option<(T, Stamp)>);

/// How an observation stands at one moment, as [`Fresh::as_of`] reads it. Building one by hand
/// changes nothing, because snapshots store [`Fresh`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness<T> {
    Unknown,
    Fresh { value: T, at: Stamp },
    Stale { value: T, at: Stamp },
}

impl<T> Fresh<T> {
    pub const fn unknown() -> Self {
        Self(None)
    }

    pub const fn observed(value: T, at: Stamp) -> Self {
        Self(Some((value, at)))
    }

    pub fn value(&self) -> Option<&T> {
        self.0.as_ref().map(|(value, _)| value)
    }

    pub fn at(&self) -> Option<Stamp> {
        self.0.as_ref().map(|(_, at)| *at)
    }

    /// `None` when never observed, or when the stamp is later than `now`. No clock should produce
    /// a stamp from the future, so a caller treats `None` as too old to trust.
    pub fn age(&self, now: Instant) -> Option<Duration> {
        self.at().and_then(|at| now.checked_duration_since(at.mono))
    }

    /// The observation as it stands at `now`. Fresh while younger than [`STALE_AFTER`], stale from
    /// then on. A stamp later than `now` reads stale.
    pub fn as_of(&self, now: Instant) -> Freshness<&T> {
        let Some((value, at)) = &self.0 else {
            return Freshness::Unknown;
        };
        if self.age(now).is_some_and(|age| age < STALE_AFTER) {
            Freshness::Fresh { value, at: *at }
        } else {
            Freshness::Stale { value, at: *at }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_reads_stale_from_three_seconds() {
        let at = Stamp::now();
        let seen = Fresh::observed(7, at);
        let just_before = at.mono + STALE_AFTER - Duration::from_millis(1);
        assert_eq!(seen.as_of(just_before), Freshness::Fresh { value: &7, at });
        assert_eq!(
            seen.as_of(at.mono + STALE_AFTER),
            Freshness::Stale { value: &7, at }
        );
    }

    #[test]
    fn stamp_from_the_future_reads_stale() {
        let now = Instant::now();
        let at = Stamp {
            wall: SystemTime::now(),
            mono: now + Duration::from_millis(1),
        };
        let seen = Fresh::observed(7, at);
        assert_eq!(seen.as_of(now), Freshness::Stale { value: &7, at });
        assert_eq!(seen.age(now), None);
    }

    #[test]
    fn unknown_has_no_value_or_age() {
        let unknown = Fresh::<u8>::unknown();
        assert_eq!(unknown.value(), None);
        assert_eq!(unknown.age(Instant::now()), None);
        assert_eq!(unknown.as_of(Instant::now()), Freshness::Unknown);
    }
}
