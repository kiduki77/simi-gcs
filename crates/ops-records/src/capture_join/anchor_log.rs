//! One clock anchor per vehicle and minute: the lowest-sigma TIMESYNC answer of each window.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ops_api::{AnchorFeed, ClockAnchor, Sysid};

/// How long a window gathers anchors before its best one is logged.
pub const ANCHOR_WINDOW: Duration = Duration::from_secs(60);
/// A change of the FC's implied boot epoch (UTC minus boot time) past this is a reboot or a GCS
/// clock step: the window closes before the new anchor joins it.
pub const EPOCH_JUMP_NS: i64 = 1_000_000_000;

#[derive(Debug, Clone, Copy)]
struct Window {
    opened: Instant,
    best: ClockAnchor,
}

impl Window {
    fn ends(&self) -> Instant {
        self.opened + ANCHOR_WINDOW
    }
}

fn epoch_ns(anchor: &ClockAnchor) -> i64 {
    anchor
        .utc_ns
        .saturating_sub(i64::try_from(anchor.fc_boot_ns).unwrap_or(i64::MAX))
}

/// Keeps, per sysid, the lowest-sigma anchor of each 60 s window, and hands it over when the
/// window closes: 60 s after it opened, or early when the FC's implied epoch jumps.
#[derive(Debug, Default)]
pub struct AnchorLog {
    open: BTreeMap<Sysid, Window>,
}

impl AnchorLog {
    pub fn new() -> AnchorLog {
        AnchorLog::default()
    }

    /// Takes one item of the feed. Returns the anchors of the windows it closed, each to be
    /// recorded as a `clock_anchor` event at its `received` stamp.
    pub fn push(&mut self, feed: AnchorFeed) -> Vec<ClockAnchor> {
        let anchor = match feed {
            AnchorFeed::Anchor(anchor) => anchor,
            AnchorFeed::Reset(sysid) => {
                self.open.remove(&sysid);
                return Vec::new();
            }
        };
        let mut closed = self.close_due(anchor.received.mono);
        let fresh = Window {
            opened: anchor.received.mono,
            best: anchor,
        };
        match self.open.get_mut(&anchor.sysid) {
            None => {
                self.open.insert(anchor.sysid, fresh);
            }
            Some(window) => {
                let jump = epoch_ns(&anchor).abs_diff(epoch_ns(&window.best));
                if jump > EPOCH_JUMP_NS.unsigned_abs() {
                    closed.push(window.best);
                    *window = fresh;
                } else if anchor.sigma_ns < window.best.sigma_ns {
                    window.best = anchor;
                }
            }
        }
        closed
    }

    /// Closes every window that ended by `now`, as [`AnchorLog::push`] does.
    pub fn close_due(&mut self, now: Instant) -> Vec<ClockAnchor> {
        let mut closed = Vec::new();
        self.open.retain(|_, window| {
            let ended = window.ends() <= now;
            if ended {
                closed.push(window.best);
            }
            !ended
        });
        closed
    }

    /// When the next window ends, if one is open.
    pub fn next_due(&self) -> Option<Instant> {
        self.open.values().map(Window::ends).min()
    }

    /// Drops every open window, as a reset of every sysid does: for a reader that lost part of
    /// the feed and cannot tell whether a reset was in it.
    pub fn reset_all(&mut self) {
        self.open.clear();
    }

    /// Closes every open window now, for a feed that ended.
    pub fn close_all(&mut self) -> Vec<ClockAnchor> {
        std::mem::take(&mut self.open)
            .into_values()
            .map(|window| window.best)
            .collect()
    }
}
