//! How old an observation may be. Every age rule of the vehicle actor reads these values and
//! nothing else, and the screen draws the result instead of judging it again (spec OPS-03).
//!
//! A field is stale from [`STALE_AFTER`] on. `ops_api::Fresh::as_of` applies it when anyone reads
//! a snapshot, so a held snapshot never shows an old value as current.

use std::time::{Duration, Instant};

pub use ops_api::STALE_AFTER;
use ops_api::{Fresh, Freshness, Stamp};

/// A vehicle nothing was heard from for this long is offline. Same value as the old screen.
pub const OFFLINE_AFTER: Duration = Duration::from_secs(10);

/// The companion computer leads only while it was heard this recently. Then MAVLink takes over.
pub const COMPANION_SILENCE: Duration = STALE_AFTER;

/// The value only while it is fresh at `now`. Stale is unknown (spec A-2).
pub fn fresh_value<T>(field: &Fresh<T>, now: Instant) -> Option<&T> {
    match field.as_of(now) {
        Freshness::Fresh { value, .. } => Some(value),
        Freshness::Stale { .. } | Freshness::Unknown => None,
    }
}

/// `true` once [`OFFLINE_AFTER`] has passed since the vehicle was last heard. A vehicle never
/// heard is not offline; it is unknown.
pub fn offline(last_heard: Option<Stamp>, now: Instant) -> bool {
    last_heard.is_some_and(|at| !younger_than(at, OFFLINE_AFTER, now))
}

pub fn companion_silent(heard: Stamp, now: Instant) -> bool {
    !younger_than(heard, COMPANION_SILENCE, now)
}

/// The next instant after `now` at which an observation stamped `at` crosses `limit`.
pub fn crossing(at: Option<Stamp>, limit: Duration, now: Instant) -> Option<Instant> {
    at.map(|at| at.mono + limit)
        .filter(|deadline| *deadline > now)
}

/// A stamp later than `now` counts as old, as in `ops_api::Fresh::as_of`.
fn younger_than(at: Stamp, limit: Duration, now: Instant) -> bool {
    now.checked_duration_since(at.mono)
        .is_some_and(|age| age < limit)
}
