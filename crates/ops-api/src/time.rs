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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fresh<T> {
    Unknown,
    Fresh { value: T, at: Stamp },
    Stale { value: T, at: Stamp },
}

impl<T> Fresh<T> {
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Unknown => None,
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
        }
    }

    pub fn at(&self) -> Option<Stamp> {
        match self {
            Self::Unknown => None,
            Self::Fresh { at, .. } | Self::Stale { at, .. } => Some(*at),
        }
    }

    pub fn age(&self, now: Instant) -> Option<Duration> {
        self.at().map(|at| now.saturating_duration_since(at.mono))
    }

    /// The observation as it stands at `now`. A snapshot can be read after it was published, so a
    /// `Fresh` older than [`STALE_AFTER`] reads as `Stale`. Nothing turns `Stale` back into `Fresh`.
    pub fn as_of(&self, now: Instant) -> Fresh<&T> {
        match self {
            Self::Unknown => Fresh::Unknown,
            Self::Fresh { value, at } if now.saturating_duration_since(at.mono) < STALE_AFTER => {
                Fresh::Fresh { value, at: *at }
            }
            Self::Fresh { value, at } | Self::Stale { value, at } => {
                Fresh::Stale { value, at: *at }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_at(at: Stamp) -> Fresh<u8> {
        Fresh::Fresh { value: 7, at }
    }

    #[test]
    fn fresh_reads_stale_from_three_seconds() {
        let at = Stamp::now();
        let just_before = at.mono + STALE_AFTER - Duration::from_millis(1);
        assert_eq!(
            fresh_at(at).as_of(just_before),
            Fresh::Fresh { value: &7, at }
        );
        assert_eq!(
            fresh_at(at).as_of(at.mono + STALE_AFTER),
            Fresh::Stale { value: &7, at }
        );
    }

    #[test]
    fn stale_never_reads_fresh() {
        let at = Stamp::now();
        let stale = Fresh::Stale { value: 7, at };
        assert_eq!(stale.as_of(at.mono), Fresh::Stale { value: &7, at });
    }

    #[test]
    fn unknown_has_no_value_or_age() {
        let unknown = Fresh::<u8>::Unknown;
        assert_eq!(unknown.value(), None);
        assert_eq!(unknown.age(Instant::now()), None);
        assert_eq!(unknown.as_of(Instant::now()), Fresh::Unknown);
    }
}
