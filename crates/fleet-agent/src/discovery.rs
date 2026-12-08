//! Enrollment candidates (spec FLT-01): devices whose signed identity beacon says "I am device X and
//! fly as sysid N", from the address the beacon came from.
//!
//! A candidate is a suggestion to an admin, never a link and never a pairing. Only beacons whose
//! signature checks out against the key they carry, and that are fresh and newer than the last one
//! accepted from that device, count. The list changes only when a device appears, moves, changes
//! sysid, or goes quiet, so subscribers hear changes rather than every beacon.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use simi_wire::beacon::parse_beacon;
use tokio::sync::watch;
use utoipa::ToSchema;

/// A candidate whose beacons stopped this long ago leaves the list. A device beacons once a second.
pub const CANDIDATE_EXPIRY: Duration = Duration::from_secs(60);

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

struct Seen {
    candidate: Candidate,
    last_timestamp_ms: u64,
    last_heard: Instant,
}

pub struct Discovery {
    seen: Mutex<BTreeMap<String, Seen>>,
    candidates: watch::Sender<Candidates>,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            seen: Mutex::new(BTreeMap::new()),
            candidates: watch::Sender::new(Arc::new(Vec::new())),
        }
    }
}

impl Discovery {
    /// The candidates now, then after every change.
    pub fn subscribe(&self) -> watch::Receiver<Candidates> {
        self.candidates.subscribe()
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
        let device_id = beacon.device.device_id().to_owned();
        let mut seen = self.seen.lock().expect("discovery lock");
        let last = seen.get(&device_id).map(|seen| seen.last_timestamp_ms);
        if beacon.fresh(now_ms, last).is_err() {
            return false;
        }
        let candidate = Candidate {
            device_id: device_id.clone(),
            public_key: beacon.device.public_key(),
            sysid: beacon.sysid.get(),
            host: from.to_string(),
        };
        let changed = seen
            .get(&device_id)
            .is_none_or(|known| known.candidate != candidate);
        seen.insert(
            device_id,
            Seen {
                candidate,
                last_timestamp_ms: beacon.timestamp_ms,
                last_heard: now,
            },
        );
        if changed {
            self.publish(&seen);
        }
        true
    }

    /// Drops the candidates not heard for [`CANDIDATE_EXPIRY`].
    pub fn sweep(&self, now: Instant) {
        let mut seen = self.seen.lock().expect("discovery lock");
        let before = seen.len();
        seen.retain(|_, seen| now.duration_since(seen.last_heard) < CANDIDATE_EXPIRY);
        if seen.len() != before {
            self.publish(&seen);
        }
    }

    fn publish(&self, seen: &BTreeMap<String, Seen>) {
        let list = seen.values().map(|seen| seen.candidate.clone()).collect();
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
