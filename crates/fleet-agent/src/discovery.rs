//! Enrollment candidates (spec FLT-01): devices whose signed identity beacon says "I am device X and
//! fly as sysid N", from the address the beacon came from.
//!
//! A candidate is a suggestion to an admin, never a link and never a pairing. Only beacons whose
//! signature checks out against the key they carry, and that are fresh and newer than the last one
//! accepted from that device, count. Anyone on the LAN can mint a key and so a device id, so the
//! list is bounded in size, per source address, and in how fast it grows, and a new id past a bound
//! is dropped and counted. Subscribers hear the list only from [`Discovery::sweep`], which the
//! assembly calls every [`PUBLISH_INTERVAL`], and only when it changed: a device appeared, moved,
//! changed sysid, or went quiet for [`CANDIDATE_EXPIRY`].

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use simi_wire::beacon::parse_beacon;
use tokio::sync::watch;
use utoipa::ToSchema;

/// A candidate whose beacons stopped this long ago leaves the list at the next sweep. A device
/// beacons once a second.
pub const CANDIDATE_EXPIRY: Duration = Duration::from_secs(60);
/// How often the assembly sweeps, so how often subscribers can hear a new list.
pub const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
pub const MAX_CANDIDATES: usize = 256;
/// One address is one companion computer, or a few behind a router.
pub const MAX_CANDIDATES_PER_HOST: usize = 4;
/// New device ids: this many at once, then one per [`NEW_CANDIDATE_INTERVAL`].
pub const NEW_CANDIDATE_BURST: u32 = 32;
pub const NEW_CANDIDATE_INTERVAL: Duration = Duration::from_millis(100);
/// 251..=255 are ground stations and companions, never a vehicle.
const MAX_VEHICLE_SYSID: u8 = 250;

/// One device that beaconed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Candidate {
    pub device_id: String,
    /// The Ed25519 key the beacon was signed with, in base64url.
    pub public_key: String,
    /// The sysid the device says it flies as.
    pub sysid: u8,
    /// Where its beacons come from.
    pub host: String,
}

/// Every candidate now, by device id.
pub type Candidates = Arc<Vec<Candidate>>;

/// Valid beacons from new device ids that a bound turned away, since start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Dropped {
    /// The list held [`MAX_CANDIDATES`].
    pub list_full: u64,
    /// The source address held [`MAX_CANDIDATES_PER_HOST`].
    pub host_full: u64,
    /// New ids came faster than [`NEW_CANDIDATE_INTERVAL`] after the burst.
    pub rate_limited: u64,
}

struct Seen {
    candidate: Candidate,
    last_timestamp_ms: u64,
    last_heard: Instant,
}

/// The budget for new device ids, a token bucket.
struct NewIds {
    tokens: u32,
    refilled_at: Option<Instant>,
}

impl NewIds {
    fn take(&mut self, now: Instant) -> bool {
        let refilled_at = *self.refilled_at.get_or_insert(now);
        let earned = now.saturating_duration_since(refilled_at).as_nanos()
            / NEW_CANDIDATE_INTERVAL.as_nanos();
        if earned > 0 {
            let earned = u32::try_from(earned).unwrap_or(u32::MAX);
            self.tokens = self.tokens.saturating_add(earned).min(NEW_CANDIDATE_BURST);
            self.refilled_at = Some(if self.tokens == NEW_CANDIDATE_BURST {
                now
            } else {
                refilled_at + NEW_CANDIDATE_INTERVAL * earned
            });
        }
        let Some(left) = self.tokens.checked_sub(1) else {
            return false;
        };
        self.tokens = left;
        true
    }
}

struct State {
    seen: BTreeMap<String, Seen>,
    /// The list changed since the last publish.
    changed: bool,
    new_ids: NewIds,
    dropped: Dropped,
}

pub struct Discovery {
    state: Mutex<State>,
    candidates: watch::Sender<Candidates>,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                seen: BTreeMap::new(),
                changed: false,
                new_ids: NewIds {
                    tokens: NEW_CANDIDATE_BURST,
                    refilled_at: None,
                },
                dropped: Dropped::default(),
            }),
            candidates: watch::Sender::new(Arc::new(Vec::new())),
        }
    }
}

impl Discovery {
    /// The candidates now, then after every sweep that changed them.
    pub fn subscribe(&self) -> watch::Receiver<Candidates> {
        self.candidates.subscribe()
    }

    /// The new device ids turned away so far.
    pub fn dropped(&self) -> Dropped {
        self.state.lock().expect("discovery lock").dropped
    }

    /// One datagram from `from`. `now_ms` is the wall clock the beacon's timestamp is checked
    /// against. True when the datagram was a beacon that counted.
    pub fn observe(&self, datagram: &[u8], from: IpAddr, now_ms: u64, now: Instant) -> bool {
        if !reachable(from) {
            return false;
        }
        let Ok(beacon) = parse_beacon(datagram) else {
            return false;
        };
        if beacon.sysid.get() > MAX_VEHICLE_SYSID {
            return false;
        }
        let device_id = beacon.device.device_id().to_owned();
        let host = from.to_string();
        let mut state = self.state.lock().expect("discovery lock");
        let state = &mut *state;
        let last = state
            .seen
            .get(&device_id)
            .map(|seen| seen.last_timestamp_ms);
        if beacon.fresh(now_ms, last).is_err() {
            return false;
        }
        if last.is_none() {
            if state.seen.len() >= MAX_CANDIDATES {
                state.dropped.list_full += 1;
                return false;
            }
            let from_host = state
                .seen
                .values()
                .filter(|seen| seen.candidate.host == host)
                .count();
            if from_host >= MAX_CANDIDATES_PER_HOST {
                state.dropped.host_full += 1;
                return false;
            }
            if !state.new_ids.take(now) {
                state.dropped.rate_limited += 1;
                return false;
            }
        }
        let candidate = Candidate {
            device_id: device_id.clone(),
            public_key: beacon.device.public_key(),
            sysid: beacon.sysid.get(),
            host,
        };
        state.changed |= state
            .seen
            .get(&device_id)
            .is_none_or(|known| known.candidate != candidate);
        state.seen.insert(
            device_id,
            Seen {
                candidate,
                last_timestamp_ms: beacon.timestamp_ms,
                last_heard: now,
            },
        );
        true
    }

    /// Drops the candidates not heard for [`CANDIDATE_EXPIRY`], then publishes the list if it
    /// changed since the last sweep.
    pub fn sweep(&self, now: Instant) {
        let mut state = self.state.lock().expect("discovery lock");
        let before = state.seen.len();
        state
            .seen
            .retain(|_, seen| now.saturating_duration_since(seen.last_heard) < CANDIDATE_EXPIRY);
        if state.seen.len() != before {
            state.changed = true;
        }
        if !state.changed {
            return;
        }
        state.changed = false;
        let list = state
            .seen
            .values()
            .map(|seen| seen.candidate.clone())
            .collect();
        self.candidates.send_replace(Arc::new(list));
    }
}

/// A beacon from loopback, unspecified, broadcast or multicast names no vehicle.
fn reachable(host: IpAddr) -> bool {
    let host = match host {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    match host {
        IpAddr::V4(v4) => {
            !(v4.is_loopback() || v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast())
        }
        IpAddr::V6(v6) => !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast()),
    }
}
