//! Acceptance tests for the clock anchor log (design G6-18, row T3 and the log half of T4). The
//! log is driven with anchors whose receipt stamps the test sets, so no clock runs.

use std::time::{Duration, Instant, SystemTime};

use ops_api::{AnchorFeed, ClockAnchor, LinkId, Stamp, Sysid};
use ops_records::capture_join::AnchorLog;

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;
/// A whole minute of wall time, so minute windows by wall time and by first receipt agree.
const WALL0_S: u64 = 1_765_000_020;

struct Clock {
    mono0: Instant,
}

impl Clock {
    fn new() -> Clock {
        Clock {
            mono0: Instant::now(),
        }
    }

    fn at(&self, t_s: u64) -> Instant {
        self.mono0 + Duration::from_secs(t_s)
    }

    /// An anchor of `sysid` received `t_s` seconds in, on an FC booted 500 s before the start.
    /// `shift_ns` moves its implied boot epoch.
    fn anchor(&self, sysid: u8, t_s: u64, sigma_ms: u64, shift_ns: i64) -> ClockAnchor {
        let wall0_ns = (WALL0_S * S) as i64;
        let fc_boot_ns = (500 + t_s) * S;
        ClockAnchor {
            sysid: Sysid::new(sysid).unwrap(),
            link: LinkId::new(1),
            fc_boot_ns,
            utc_ns: wall0_ns - (500 * S) as i64 + fc_boot_ns as i64 + shift_ns,
            sigma_ns: sigma_ms * MS,
            received: Stamp {
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(WALL0_S + t_s),
                mono: self.at(t_s),
            },
        }
    }
}

fn sorted(mut anchors: Vec<ClockAnchor>) -> Vec<ClockAnchor> {
    anchors.sort_by_key(|anchor| (anchor.sysid.get(), anchor.fc_boot_ns));
    anchors
}

#[test]
fn anchor_log_keeps_best_per_minute() {
    let clock = Clock::new();
    let mut log = AnchorLog::new();
    let sigma_3 = |t: u64| match t {
        25 => 3,
        95 => 2,
        130 => 4,
        _ => 20,
    };
    let sigma_4 = |t: u64| match t {
        40 => 5,
        110 => 6,
        145 => 1,
        _ => 20,
    };
    let mut logged = Vec::new();
    for t in (0..150).step_by(5) {
        logged.extend(log.push(AnchorFeed::Anchor(clock.anchor(3, t, sigma_3(t), 0))));
        logged.extend(log.push(AnchorFeed::Anchor(clock.anchor(4, t, sigma_4(t), 0))));
    }
    assert_eq!(
        sorted(logged),
        sorted(vec![
            clock.anchor(3, 25, 3, 0),
            clock.anchor(3, 95, 2, 0),
            clock.anchor(4, 40, 5, 0),
            clock.anchor(4, 110, 6, 0),
        ]),
        "one anchor per sysid per closed minute, the lowest sigma, its receipt stamp kept"
    );
    assert_eq!(
        log.close_due(clock.at(150)),
        Vec::new(),
        "the third minute is still open"
    );

    let jump = clock.anchor(3, 150, 30, 2 * S as i64);
    assert_eq!(
        log.push(AnchorFeed::Anchor(jump)),
        vec![clock.anchor(3, 130, 4, 0)],
        "an implied-epoch jump over 1 s closes sysid 3's minute early"
    );
    assert_eq!(
        log.close_due(clock.at(170)),
        Vec::new(),
        "sysid 4's minute stays open"
    );
    assert_eq!(
        sorted(log.close_due(clock.at(215))),
        sorted(vec![clock.anchor(4, 145, 1, 0), jump]),
        "the jump opened a fresh minute for sysid 3"
    );
    assert_eq!(log.close_due(clock.at(600)), Vec::new(), "nothing twice");
}

/// T4 (3), the log half: a gate change drops the sysid's open window.
#[test]
fn timesync_respects_identity() {
    let clock = Clock::new();
    let mut log = AnchorLog::new();
    let mut logged = Vec::new();
    for t in (0..=30).step_by(5) {
        logged.extend(log.push(AnchorFeed::Anchor(clock.anchor(11, t, 10, 0))));
    }
    logged.extend(log.push(AnchorFeed::Anchor(clock.anchor(12, 10, 10, 0))));
    logged.extend(log.push(AnchorFeed::Reset(Sysid::new(11).unwrap())));
    assert_eq!(logged, Vec::new(), "a reset logs nothing");
    let after = clock.anchor(11, 40, 15, 0);
    assert_eq!(log.push(AnchorFeed::Anchor(after)), Vec::new());
    assert_eq!(
        sorted(log.close_due(clock.at(600))),
        sorted(vec![clock.anchor(12, 10, 10, 0), after]),
        "sysid 11's anchors from before the gate change are dropped; sysid 12 is untouched"
    );
}
