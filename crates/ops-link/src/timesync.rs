//! TIMESYNC round trips to each heard vehicle's autopilot (design G6-18). The link task asks on
//! every [`TIMESYNC_EVERY_BEATS`]th autopilot HEARTBEAT of a vehicle, 5 s at the 1 Hz both
//! firmwares send, with `tc1 = 0` and its wall time in `ts1`, targeted at that sysid alone. It
//! takes only the autopilot's answer to a request it still holds. The GCS never answers a
//! vehicle's own TIMESYNC request.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime};

use ops_api::Sysid;
use simi_mavlink::GCS_SYSTEM_ID;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavMessage, TIMESYNC_DATA};

/// Autopilot HEARTBEATs between two requests to one sysid. At 1 Hz request and reply cost about
/// 17 B/s per vehicle. Counting HEARTBEATs asks only a vehicle the link still hears.
pub const TIMESYNC_EVERY_BEATS: u32 = 5;
/// A reply slower than this is no anchor: half of it would be the error.
pub const MAX_TIMESYNC_RTT: Duration = Duration::from_secs(1);
/// Requests held per sysid, newest last.
const PENDING_PER_SYSID: usize = 2;

/// One answered request: the FC boot time the autopilot gave and the GCS wall time it maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Answer {
    pub fc_boot_ns: u64,
    pub utc_ns: i64,
    pub sigma_ns: u64,
}

/// The requests a link sent and still waits on, by sysid.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    sent: BTreeMap<Sysid, VecDeque<(i64, Instant)>>,
    /// Autopilot HEARTBEATs since the last request, by sysid.
    beats: BTreeMap<Sysid, u32>,
}

impl Pending {
    /// Counts one autopilot HEARTBEAT of `sysid`, `first` when the link just heard it. True when
    /// a request is due.
    pub fn heartbeat(&mut self, sysid: Sysid, first: bool) -> bool {
        let beats = self.beats.entry(sysid).or_insert(0);
        if first {
            *beats = 0;
        }
        let due = *beats == 0;
        *beats = (*beats + 1) % TIMESYNC_EVERY_BEATS;
        due
    }

    /// The request to `sysid`'s autopilot, sent at wall time `wall`.
    pub fn request(sysid: Sysid, component: u8, wall: SystemTime) -> (MavMessage, i64) {
        let ts1 = wall
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_nanos()).ok())
            .unwrap_or(1)
            .max(1);
        let message = MavMessage::TIMESYNC(TIMESYNC_DATA {
            tc1: 0,
            ts1,
            target_system: sysid.get(),
            target_component: component,
        });
        (message, ts1)
    }

    /// Holds a request that left at monotonic `sent`.
    pub fn sent(&mut self, sysid: Sysid, ts1: i64, sent: Instant) {
        let held = self.sent.entry(sysid).or_default();
        held.push_back((ts1, sent));
        while held.len() > PENDING_PER_SYSID {
            held.pop_front();
        }
    }

    /// The answer a frame from `sysid`'s `component` gives, if it replies to a request still
    /// held. A matched request is used up, whether the reply was quick enough or not.
    pub fn reply(
        &mut self,
        sysid: Sysid,
        from_autopilot: bool,
        sync: &TIMESYNC_DATA,
        received: Instant,
    ) -> Option<Answer> {
        let to_us = sync.target_system == 0 || sync.target_system == GCS_SYSTEM_ID;
        if !from_autopilot || sync.tc1 <= 0 || !to_us {
            return None;
        }
        let held = self.sent.get_mut(&sysid)?;
        let at = held.iter().position(|(ts1, _)| *ts1 == sync.ts1)?;
        let (ts1, sent) = held.remove(at)?;
        let rtt = received.checked_duration_since(sent)?;
        if rtt > MAX_TIMESYNC_RTT {
            return None;
        }
        let half = u64::try_from(rtt.as_nanos() / 2).ok()?;
        Some(Answer {
            fc_boot_ns: u64::try_from(sync.tc1).ok()?,
            utc_ns: ts1.checked_add(i64::try_from(half).ok()?)?,
            sigma_ns: half,
        })
    }

    /// Drops what is held for a sysid the link no longer hears.
    pub fn forget(&mut self, sysid: Sysid) {
        self.sent.remove(&sysid);
        self.beats.remove(&sysid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sysid(value: u8) -> Sysid {
        Sysid::new(value).unwrap()
    }

    fn answer(ts1: i64, tc1: i64, target_system: u8) -> TIMESYNC_DATA {
        TIMESYNC_DATA {
            tc1,
            ts1,
            target_system,
            target_component: 0,
        }
    }

    #[test]
    fn only_the_two_newest_requests_are_held() {
        let start = Instant::now();
        let mut pending = Pending::default();
        for ts1 in 1..=3 {
            pending.sent(sysid(3), ts1, start);
        }
        let later = start + Duration::from_millis(10);
        assert_eq!(
            pending.reply(sysid(3), true, &answer(1, 5, 255), later),
            None
        );
        assert!(
            pending
                .reply(sysid(3), true, &answer(2, 5, 255), later)
                .is_some()
        );
        assert!(
            pending
                .reply(sysid(3), true, &answer(3, 5, 0), later)
                .is_some()
        );
    }

    #[test]
    fn a_reply_for_another_sysid_or_a_forgotten_one_matches_nothing() {
        let start = Instant::now();
        let mut pending = Pending::default();
        pending.sent(sysid(3), 7, start);
        assert_eq!(
            pending.reply(sysid(4), true, &answer(7, 5, 255), start),
            None
        );
        pending.forget(sysid(3));
        assert_eq!(
            pending.reply(sysid(3), true, &answer(7, 5, 255), start),
            None
        );
    }

    #[test]
    fn a_request_is_due_on_the_first_heartbeat_and_every_fifth_after() {
        let mut pending = Pending::default();
        let due: Vec<bool> = (0..11)
            .map(|beat| pending.heartbeat(sysid(3), beat == 0))
            .collect();
        assert_eq!(
            due,
            [
                true, false, false, false, false, true, false, false, false, false, true
            ]
        );
        assert!(pending.heartbeat(sysid(3), true), "heard again: at once");
    }

    #[test]
    fn the_request_is_targeted_and_carries_wall_time() {
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_000_000);
        let (message, ts1) = Pending::request(sysid(9), 1, wall);
        assert_eq!(ts1, 1_765_000_000 * 1_000_000_000);
        let MavMessage::TIMESYNC(sync) = message else {
            panic!("a TIMESYNC");
        };
        assert_eq!(
            (sync.tc1, sync.target_system, sync.target_component),
            (0, 9, 1)
        );
    }
}
