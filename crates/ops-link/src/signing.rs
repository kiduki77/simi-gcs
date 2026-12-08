//! MAVLink 2 signing for one link: the key ring, inbound verification, outgoing timestamps, and
//! whether the flight controller's clock is known yet (spec A-16).
//!
//! Inbound checks the signature before the replay window and records nothing until both pass, so
//! one forged frame cannot move a timestamp and lock out the real vehicle.
//!
//! The replay window follows the MAVLink signing spec. Every `(link id, system, component)`
//! stream keeps its newest timestamp, across restarts too (the link manager loads them from a
//! [`ops_api::SigningTimestampStore`]), and a known stream must move forward. Only a stream never
//! seen on the link is accepted up to one minute behind the newest timestamp seen on the link; the
//! spec asks for that minute because several systems and components share a link and their clocks
//! only meet ours after they hear our frames.
//!
//! A key change rolls out per vehicle. Frames signed with the pending key are accepted, a frame
//! addressed to a vehicle that uses the pending key is signed with it, and the pending key becomes
//! current once every vehicle heard on the link in the last [`PROMOTE_AFTER_SILENCE`] uses it, or
//! at the latest [`PROMOTE_DEADLINE`] after the rollout began. A vehicle's key only moves forward
//! (retired, current, pending), so whoever still holds the old key can neither move a vehicle back
//! to it nor hold the rollout for longer than the deadline. The old key is then retired, not
//! dropped: a vehicle that was out of range during the rollout comes back on it and keeps
//! working, until the operator retires the key or [`RETIRED_KEY_TTL`] passes.
//! While vehicles on the link sign with different keys, every broadcast frame goes out once per
//! key in use.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    LinkEndpoint, LinkSigning, SigningKey, SigningKeys, SigningStream, SigningTimestampStore,
    SigningTimestamps, Stamp, Sysid, VersionedKey,
};
use simi_mavlink::mavlink::{MAVLinkMessageRaw, MAVLinkV2MessageRaw};

/// How long after the transport opens a signed link holds commands while it waits for a signed
/// frame from the flight controller. Until then the FC timestamp is unknown and the FC may drop
/// every command as a replay without a word.
pub const SIGNING_PENDING: Duration = Duration::from_secs(5);

/// Our outgoing stream id. On-board units use 201..=207.
const GCS_SIGNING_LINK_ID: u8 = 0;
/// Signing timestamps count 10 µs units since 2015-01-01 UTC.
const TIMESTAMP_EPOCH_UNIX_S: u64 = 1_420_070_400;
const UNITS_PER_S: u64 = 100_000;
/// A new stream older than the newest timestamp seen by more than this is a replay.
const NEW_STREAM_WINDOW: u64 = 60 * UNITS_PER_S;
const IFLAG_SIGNED: u8 = 0x01;
/// A vehicle silent on the link this long no longer holds back a key promotion, and no longer
/// gets a broadcast copy signed with its key.
pub const PROMOTE_AFTER_SILENCE: Duration = Duration::from_secs(5);
/// The longest a vehicle still on the old key holds back a promotion.
pub const PROMOTE_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// How long a retired key stays valid when nobody retires it.
pub const RETIRED_KEY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Where a signed link stands with its flight controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningPhase {
    /// No frame from the autopilot has decided it yet. `opened` is when the transport last opened
    /// while the FC was never verified; commands wait until [`SIGNING_PENDING`] after it.
    Listening { opened: Option<Stamp> },
    /// The autopilot's frames pass the signature check, so its timestamp is known.
    Verified { at: Stamp },
    /// The autopilot sends unsigned frames on a link that does not enforce signing.
    FcUnsigned { at: Stamp },
}

impl SigningPhase {
    /// Spec A-16: commands wait while the FC clock is unknown, for at most [`SIGNING_PENDING`].
    pub fn holds_commands(self, now: Instant) -> bool {
        match self {
            Self::Listening { opened: None } => true,
            Self::Listening {
                opened: Some(opened),
            } => now.saturating_duration_since(opened.mono) < SIGNING_PENDING,
            Self::Verified { .. } | Self::FcUnsigned { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Accepted,
    Unsigned,
    BadSignature,
    Replay,
}

/// The keys one vehicle's autopilot signed with.
#[derive(Debug, Clone)]
struct VehicleKeys {
    /// The furthest key along the rollout it signed with, and when it last did.
    key: SigningKey,
    heard: Instant,
    /// An older key it signed with after moving to `key`, and when it last did. A frame for the
    /// vehicle goes out under both while this is recent: the vehicle may not have kept the new
    /// key, or a second device answers as its sysid.
    older: Option<(SigningKey, Instant)>,
}

fn recent(heard: Instant, now: Instant) -> bool {
    now.saturating_duration_since(heard) < PROMOTE_AFTER_SILENCE
}

impl VehicleKeys {
    /// The keys the vehicle signed with lately, furthest first.
    fn lately(&self, now: Instant) -> impl Iterator<Item = &SigningKey> {
        let key = recent(self.heard, now).then_some(&self.key);
        let older = self
            .older
            .as_ref()
            .filter(|(_, heard)| recent(*heard, now))
            .map(|(key, _)| key);
        key.into_iter().chain(older)
    }
}

/// The key that was current before the last promotion.
struct Retired {
    key: VersionedKey,
    until: Instant,
}

pub(crate) struct Signing {
    keys: LinkSigning,
    /// When the pending key was first in use here.
    pending_since: Option<Instant>,
    retired: Option<Retired>,
    /// Newest accepted timestamp per stream, the stored ones included.
    streams: SigningTimestamps,
    /// Newest accepted timestamp in this run and when it arrived. Outgoing timestamps follow it.
    observed: Option<(u64, Instant)>,
    /// The keys each vehicle's autopilot signed with.
    vehicles: HashMap<u8, VehicleKeys>,
    last_sent: Option<u64>,
    following: bool,
    phase: SigningPhase,
}

impl Signing {
    pub fn new(keys: LinkSigning, stored: SigningTimestamps) -> Self {
        Self {
            keys,
            pending_since: None,
            retired: None,
            streams: stored,
            observed: None,
            vehicles: HashMap::new(),
            last_sent: None,
            following: false,
            phase: SigningPhase::Listening { opened: None },
        }
    }

    pub fn phase(&self) -> SigningPhase {
        self.phase
    }

    pub fn timestamps(&self) -> &SigningTimestamps {
        &self.streams
    }

    /// The key versions in use at `now`, after a promotion that is due.
    pub fn keys(&mut self, now: Instant) -> SigningKeys {
        self.expire_retired(now);
        self.promote_when_due(now);
        let newest = self
            .keys
            .pending
            .as_ref()
            .map_or(&self.keys.current.key, |pending| &pending.key);
        let mut behind: Vec<Sysid> = self
            .vehicles
            .iter()
            .filter(|(_, vehicle)| vehicle.lately(now).any(|key| key != newest))
            .filter_map(|(system, _)| Sysid::new(*system))
            .collect();
        behind.sort_unstable();
        SigningKeys {
            current: self.keys.current.version,
            pending: self.keys.pending.as_ref().map(|pending| pending.version),
            retired: self.retired.as_ref().map(|retired| retired.key.version),
            behind,
        }
    }

    /// Keeps every observation and the retired key, unless the new keys include it. A key change
    /// can happen in flight and must not hold commands again.
    pub fn replace_keys(&mut self, keys: LinkSigning) {
        if keys.pending != self.keys.pending {
            self.pending_since = None;
        }
        self.keys = keys;
        let in_ring = |retired: &Retired| {
            retired.key.key == self.keys.current.key
                || self
                    .keys
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.key == retired.key.key)
        };
        if self.retired.as_ref().is_some_and(in_ring) {
            self.retired = None;
        }
    }

    /// Drops the retired key if its version is `version` or older.
    pub fn retire_through(&mut self, version: u32) {
        if self
            .retired
            .as_ref()
            .is_some_and(|retired| retired.key.version <= version)
        {
            self.retired = None;
        }
    }

    /// Opens the wait for the FC again, unless the FC was already verified.
    pub fn transport_opened(&mut self, at: Stamp) {
        if let SigningPhase::Listening { .. } = self.phase {
            self.phase = SigningPhase::Listening { opened: Some(at) };
        }
    }

    /// Whether a frame with this verdict may be used at all. Liveness and routing see only these.
    pub fn admits(&self, verdict: Verdict) -> bool {
        verdict == Verdict::Accepted || !self.keys.enforce_inbound
    }

    pub fn check(&mut self, raw: &MAVLinkMessageRaw, at: Stamp) -> Verdict {
        self.expire_retired(at.mono);
        let (verdict, key) = match raw {
            MAVLinkMessageRaw::V1(_) => (Verdict::Unsigned, None),
            MAVLinkMessageRaw::V2(frame) => match self.verify(frame, at.mono) {
                Ok(key) => (Verdict::Accepted, Some(key)),
                Err(verdict) => (verdict, None),
            },
        };
        let from_autopilot = matches!(raw.component_id(), 0 | 1);
        if from_autopilot {
            match verdict {
                Verdict::Accepted => {
                    if !matches!(self.phase, SigningPhase::Verified { .. }) {
                        self.phase = SigningPhase::Verified { at };
                    }
                    if let (Some(key), Ok(system)) = (key, u8::try_from(raw.system_id())) {
                        self.vehicle_signed(system, key, at.mono);
                        self.promote_when_due(at.mono);
                    }
                }
                Verdict::Unsigned if self.admits(verdict) => {
                    if let SigningPhase::Listening { .. } = self.phase {
                        self.phase = SigningPhase::FcUnsigned { at };
                    }
                }
                _ => {}
            }
        }
        verdict
    }

    fn expire_retired(&mut self, now: Instant) {
        if self
            .retired
            .as_ref()
            .is_some_and(|retired| retired.until <= now)
        {
            self.retired = None;
        }
    }

    /// Every key a frame may be signed with: current, pending, retired.
    fn ring(&self) -> impl Iterator<Item = &SigningKey> {
        [
            Some(&self.keys.current.key),
            self.keys.pending.as_ref().map(|pending| &pending.key),
            self.retired.as_ref().map(|retired| &retired.key.key),
        ]
        .into_iter()
        .flatten()
    }

    /// How far along the rollout a key is: retired, current, pending. `None` outside the ring.
    fn step(&self, key: &SigningKey) -> Option<u8> {
        if self.keys.pending.as_ref().is_some_and(|p| p.key == *key) {
            Some(2)
        } else if self.keys.current.key == *key {
            Some(1)
        } else if self.retired.as_ref().is_some_and(|r| r.key.key == *key) {
            Some(0)
        } else {
            None
        }
    }

    /// Records the key a vehicle's autopilot signed with. A key behind the one the vehicle already
    /// moved to does not move it back; it is kept as the vehicle's older key.
    fn vehicle_signed(&mut self, system: u8, key: SigningKey, now: Instant) {
        let behind = self
            .vehicles
            .get(&system)
            .is_some_and(|vehicle| self.step(&key) < self.step(&vehicle.key));
        match self.vehicles.get_mut(&system) {
            Some(vehicle) if behind => vehicle.older = Some((key, now)),
            Some(vehicle) => {
                vehicle.key = key;
                vehicle.heard = now;
            }
            None => {
                self.vehicles.insert(
                    system,
                    VehicleKeys {
                        key,
                        heard: now,
                        older: None,
                    },
                );
            }
        }
    }

    /// Makes the pending key current once a vehicle was heard lately and every one heard lately
    /// signs with it, or once it has waited [`PROMOTE_DEADLINE`], and retires the old current key.
    fn promote_when_due(&mut self, now: Instant) {
        let Some(pending) = &self.keys.pending else {
            return;
        };
        let since = *self.pending_since.get_or_insert(now);
        let mut lately = self
            .vehicles
            .values()
            .filter(|vehicle| recent(vehicle.heard, now))
            .peekable();
        let all_moved = lately.peek().is_some() && lately.all(|vehicle| vehicle.key == pending.key);
        if !all_moved && now.saturating_duration_since(since) < PROMOTE_DEADLINE {
            return;
        }
        if let Some(pending) = self.keys.pending.take() {
            let old = std::mem::replace(&mut self.keys.current, pending);
            self.retired = Some(Retired {
                key: old,
                until: now + RETIRED_KEY_TTL,
            });
        }
    }

    fn verify(&mut self, frame: &MAVLinkV2MessageRaw, now: Instant) -> Result<SigningKey, Verdict> {
        if frame.incompatibility_flags() & IFLAG_SIGNED == 0 {
            return Err(Verdict::Unsigned);
        }
        let key = self
            .ring()
            .find(|key| {
                let mut expected = [0u8; 6];
                frame.calculate_signature(key.0.as_slice(), &mut expected);
                constant_time_eq(&expected, frame.signature_value())
            })
            .cloned()
            .ok_or(Verdict::BadSignature)?;
        let timestamp = frame.signature_timestamp();
        let stream = SigningStream {
            link_id: frame.signature_link_id(),
            system: u8::try_from(frame.system_id()).map_err(|_| Verdict::BadSignature)?,
            component: frame.component_id(),
        };
        match self.streams.get(&stream) {
            Some(seen) if timestamp <= *seen => return Err(Verdict::Replay),
            None if timestamp + NEW_STREAM_WINDOW < self.newest() => {
                return Err(Verdict::Replay);
            }
            _ => {}
        }
        self.streams.insert(stream, timestamp);
        if self.observed.is_none_or(|(newest, _)| timestamp > newest) {
            self.observed = Some((timestamp, now));
        }
        Ok(key)
    }

    /// The newest timestamp seen on the link, stored streams included.
    fn newest(&self) -> u64 {
        self.streams.values().copied().max().unwrap_or(0)
    }

    /// The keys a frame to `to` is signed with: the furthest key the vehicle moved to, plus an
    /// older key it still signed with lately. A broadcast goes under every key a vehicle heard on
    /// the link lately signs with, current first.
    pub fn keys_for(&mut self, to: Option<Sysid>, now: Instant) -> Vec<SigningKey> {
        self.expire_retired(now);
        let active = |key: &SigningKey| self.ring().any(|ring| ring == key);
        let current = self.keys.current.key.clone();
        let mut keys = Vec::new();
        let mut add = |key: &SigningKey| {
            if active(key) && !keys.contains(key) {
                keys.push(key.clone());
            }
        };
        match to {
            None => {
                add(&current);
                for vehicle in self.vehicles.values() {
                    vehicle.lately(now).for_each(&mut add);
                }
            }
            Some(to) => {
                let vehicle = self.vehicles.get(&to.get());
                let moved_to = vehicle.map(|vehicle| &vehicle.key);
                add(moved_to.filter(|key| active(key)).unwrap_or(&current));
                vehicle
                    .into_iter()
                    .for_each(|v| v.lately(now).for_each(&mut add));
            }
        }
        keys
    }

    /// Signs a frame serialized with the signed flag set.
    pub fn sign(
        &mut self,
        frame: &mut MAVLinkV2MessageRaw,
        key: &SigningKey,
        wall: SystemTime,
        now: Instant,
    ) {
        let timestamp = self.next_timestamp(wall, now);
        frame
            .signature_timestamp_bytes_mut()
            .copy_from_slice(&timestamp.to_le_bytes()[..6]);
        *frame.signature_link_id_mut() = GCS_SIGNING_LINK_ID;
        let mut signature = [0u8; 6];
        frame.calculate_signature(&key.0, &mut signature);
        frame.signature_value_mut().copy_from_slice(&signature);
    }

    /// Our wall clock, unless it runs more than the replay window ahead of the FC. Then the FC
    /// clock (its newest timestamp plus the time since), so a GCS clock set wrong cannot push the
    /// FC's stored timestamp into the future. Strictly increasing except for that one jump.
    fn next_timestamp(&mut self, wall: SystemTime, now: Instant) -> u64 {
        let wall = timestamp_at(wall);
        let follow = self.observed.map(|(newest, at)| {
            let elapsed = now.saturating_duration_since(at);
            newest + 1 + elapsed.as_micros() as u64 / 10
        });
        let (target, reset) = match follow {
            None => (wall, false),
            Some(follow) if wall > follow + NEW_STREAM_WINDOW => {
                let reset = !self.following;
                self.following = true;
                (follow, reset)
            }
            Some(follow) => {
                self.following = false;
                (wall.max(follow), false)
            }
        };
        let timestamp = match self.last_sent {
            Some(last) if !reset => target.max(last + 1),
            _ => target,
        };
        self.last_sent = Some(timestamp);
        timestamp
    }
}

/// A [`SigningTimestampStore`] that forgets everything when the process ends. The app replaces
/// it with one backed by its database (G2-09).
#[derive(Debug, Default)]
pub struct MemorySigningTimestamps(Mutex<HashMap<LinkEndpoint, SigningTimestamps>>);

impl SigningTimestampStore for MemorySigningTimestamps {
    fn load(&self, endpoint: &LinkEndpoint) -> SigningTimestamps {
        let stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stored.get(endpoint).cloned().unwrap_or_default()
    }

    fn save(&self, endpoint: &LinkEndpoint, timestamps: &SigningTimestamps) {
        let mut stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = stored.entry(endpoint.clone()).or_default();
        for (stream, newest) in timestamps {
            let slot = kept.entry(*stream).or_default();
            *slot = (*slot).max(*newest);
        }
    }
}

fn timestamp_at(wall: SystemTime) -> u64 {
    let since_unix = wall
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    since_unix
        .as_micros()
        .saturating_sub(u128::from(TIMESTAMP_EPOCH_UNIX_S) * 1_000_000)
        .try_into()
        .map_or(0, |micros: u64| micros / 10)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use simi_mavlink::mavlink::MavHeader;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{HEARTBEAT_DATA, MavMessage};

    use super::*;

    fn keys(current: u8, pending: Option<u8>) -> LinkSigning {
        let versioned = |byte, version| VersionedKey {
            key: SigningKey([byte; 32]),
            version,
        };
        LinkSigning {
            current: versioned(current, 1),
            pending: pending.map(|byte| versioned(byte, 2)),
            enforce_inbound: true,
        }
    }

    fn fresh(keys: LinkSigning) -> Signing {
        Signing::new(keys, SigningTimestamps::new())
    }

    fn stamp(mono: Instant) -> Stamp {
        Stamp {
            wall: SystemTime::now(),
            mono,
        }
    }

    /// A frame from vehicle 1, signed with `key` at `timestamp`.
    fn vehicle_frame(key: u8, timestamp: u64, component: u8) -> MAVLinkMessageRaw {
        frame_from(1, key, timestamp, component)
    }

    fn frame_from(system: u32, key: u8, timestamp: u64, component: u8) -> MAVLinkMessageRaw {
        let header = MavHeader {
            system_id: system,
            component_id: component,
            sequence: 0,
        };
        let mut raw = MAVLinkV2MessageRaw::new();
        raw.serialize_message_for_signing(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        raw.signature_timestamp_bytes_mut()
            .copy_from_slice(&timestamp.to_le_bytes()[..6]);
        *raw.signature_link_id_mut() = 0;
        let mut signature = [0u8; 6];
        raw.calculate_signature(&[key; 32], &mut signature);
        raw.signature_value_mut().copy_from_slice(&signature);
        MAVLinkMessageRaw::V2(raw)
    }

    fn key_bytes(keys: &[SigningKey]) -> Vec<u8> {
        keys.iter().map(|key| key.0[0]).collect()
    }

    #[test]
    fn forged_frame_moves_nothing() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, None));
        assert_eq!(
            signing.check(&vehicle_frame(9, 1_000_000_000, 1), stamp(now)),
            Verdict::BadSignature
        );
        assert_eq!(
            signing.check(&vehicle_frame(1, 500, 1), stamp(now)),
            Verdict::Accepted,
            "a forged far-future timestamp did not raise the replay floor"
        );
        assert_eq!(
            signing.check(&vehicle_frame(1, 500, 1), stamp(now)),
            Verdict::Replay
        );
    }

    #[test]
    fn pending_key_is_promoted_once_every_vehicle_heard_uses_it() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 1, 100, 1), stamp(now));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        assert_eq!(
            signing.check(&frame_from(1, 2, 101, 1), stamp(now)),
            Verdict::Accepted
        );
        let rolling = SigningKeys {
            current: 1,
            pending: Some(2),
            retired: None,
            behind: vec![Sysid::new(2).unwrap()],
        };
        assert_eq!(signing.keys(now), rolling, "vehicle 2 still signs with 1");
        signing.check(&frame_from(2, 2, 101, 1), stamp(now));
        let promoted = SigningKeys {
            current: 2,
            pending: None,
            retired: Some(1),
            behind: Vec::new(),
        };
        assert_eq!(signing.keys(now), promoted);
    }

    #[test]
    fn a_vehicle_key_only_moves_forward() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        assert_eq!(
            signing.check(&frame_from(1, 1, 101, 1), stamp(now)),
            Verdict::Accepted
        );
        let to = |system| Sysid::new(system);
        assert_eq!(
            key_bytes(&signing.keys_for(to(1), now)),
            [2, 1],
            "not moved back, and a copy goes out under the key it used lately"
        );
        let quiet = now + PROMOTE_AFTER_SILENCE;
        signing.check(&frame_from(1, 2, 102, 1), stamp(quiet));
        assert_eq!(key_bytes(&signing.keys_for(to(1), quiet)), [2]);
        signing.check(&frame_from(2, 2, 101, 1), stamp(quiet));
        assert_eq!(signing.keys(quiet).retired, Some(1));
        signing.check(&frame_from(2, 1, 102, 1), stamp(quiet));
        assert_eq!(
            key_bytes(&signing.keys_for(to(2), quiet)),
            [2, 1],
            "a retired-key frame does not move it back either"
        );
    }

    #[test]
    fn a_broadcast_also_goes_under_an_older_key_a_vehicle_used_lately() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        assert_eq!(signing.keys(now).current, 2);
        signing.check(&frame_from(1, 1, 101, 1), stamp(now));
        assert_eq!(key_bytes(&signing.keys_for(None, now)), [2, 1]);
        let quiet = now + PROMOTE_AFTER_SILENCE;
        assert_eq!(key_bytes(&signing.keys_for(None, quiet)), [2]);
    }

    #[test]
    fn behind_lists_vehicles_that_signed_with_an_older_key_lately() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        signing.check(&frame_from(2, 2, 100, 1), stamp(now));
        signing.check(&frame_from(3, 2, 100, 1), stamp(now));
        signing.check(&frame_from(2, 1, 101, 1), stamp(now));
        let nearly = now + PROMOTE_AFTER_SILENCE - Duration::from_millis(1);
        signing.check(&frame_from(1, 2, 101, 1), stamp(nearly));
        signing.check(&frame_from(3, 2, 101, 1), stamp(nearly));
        assert_eq!(signing.keys(nearly).behind, [Sysid::new(2).unwrap()]);
        let quiet = now + PROMOTE_AFTER_SILENCE;
        signing.check(&frame_from(1, 2, 102, 1), stamp(quiet));
        assert!(
            signing.keys(quiet).behind.is_empty(),
            "the old-key frame is {PROMOTE_AFTER_SILENCE:?} old"
        );
    }

    #[test]
    fn the_rollout_waits_at_most_the_deadline() {
        let start = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 1, 100, 1), stamp(start));
        let nearly = start + PROMOTE_DEADLINE - Duration::from_millis(1);
        signing.check(&frame_from(1, 1, 101, 1), stamp(nearly));
        assert_eq!(signing.keys(nearly).pending, Some(2));
        let due = start + PROMOTE_DEADLINE;
        signing.check(&frame_from(1, 1, 102, 1), stamp(due));
        let keys = signing.keys(due);
        assert_eq!((keys.current, keys.retired), (2, Some(1)));
        assert_eq!(keys.behind, [Sysid::new(1).unwrap()]);
        assert_eq!(
            signing.check(&frame_from(1, 1, 103, 1), stamp(due)),
            Verdict::Accepted,
            "the old key stays valid inbound"
        );
        assert_eq!(key_bytes(&signing.keys_for(Sysid::new(1), due)), [1]);
    }

    #[test]
    fn frames_for_a_vehicle_go_out_under_the_key_it_signs_with() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        let to = |value| Sysid::new(value);
        assert_eq!(key_bytes(&signing.keys_for(to(1), now)), [2]);
        assert_eq!(key_bytes(&signing.keys_for(to(2), now)), [1]);
        assert_eq!(key_bytes(&signing.keys_for(to(3), now)), [1], "never heard");
        let mut broadcast = key_bytes(&signing.keys_for(None, now));
        broadcast.sort_unstable();
        assert_eq!(broadcast, [1, 2], "one broadcast copy per key in use");
    }

    #[test]
    fn sign_uses_the_key_it_is_given() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, None));
        let mut raw = MAVLinkV2MessageRaw::new();
        let header = MavHeader {
            system_id: 255,
            component_id: 0,
            sequence: 0,
        };
        raw.serialize_message_for_signing(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        signing.sign(&mut raw, &SigningKey([7; 32]), SystemTime::now(), now);
        let mut expected = [0u8; 6];
        raw.calculate_signature(&[7; 32], &mut expected);
        assert_eq!(expected, raw.signature_value());
    }

    #[test]
    fn a_vehicle_silent_for_five_seconds_does_not_hold_the_promotion() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        let later = now + PROMOTE_AFTER_SILENCE;
        signing.check(&frame_from(1, 2, 101, 1), stamp(later));
        assert_eq!(signing.keys(later).current, 2);
    }

    #[test]
    fn retired_key_works_until_retired_or_a_day_old() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        assert_eq!(signing.keys(now).retired, Some(1));
        assert_eq!(
            signing.check(&frame_from(2, 1, 101, 1), stamp(now)),
            Verdict::Accepted,
            "a vehicle that missed the rollout still gets in"
        );
        let to_two = Sysid::new(2);
        assert_eq!(key_bytes(&signing.keys_for(to_two, now)), [1]);
        signing.retire_through(0);
        assert_eq!(signing.keys(now).retired, Some(1), "an older version");
        signing.retire_through(1);
        assert_eq!(signing.keys(now).retired, None);
        assert_eq!(
            signing.check(&frame_from(2, 1, 102, 1), stamp(now)),
            Verdict::BadSignature
        );
        assert_eq!(key_bytes(&signing.keys_for(to_two, now)), [2]);

        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        let day = Duration::from_secs(24 * 60 * 60);
        let almost = now + day - Duration::from_secs(1);
        assert_eq!(
            signing.check(&frame_from(2, 1, 101, 1), stamp(almost)),
            Verdict::Accepted
        );
        let expired = now + day;
        assert_eq!(
            signing.check(&frame_from(2, 1, 102, 1), stamp(expired)),
            Verdict::BadSignature
        );
    }

    #[test]
    fn new_pending_keys_get_their_own_deadline() {
        let start = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(1, 1, 100, 1), stamp(start));
        let later = start + PROMOTE_DEADLINE / 2;
        signing.replace_keys(keys(1, Some(3)));
        signing.check(&frame_from(1, 1, 101, 1), stamp(later));
        let due = start + PROMOTE_DEADLINE;
        signing.check(&frame_from(1, 1, 102, 1), stamp(due));
        assert_eq!(signing.keys(due).pending.map(|_| ()), Some(()));
        signing.check(&frame_from(1, 1, 103, 1), stamp(later + PROMOTE_DEADLINE));
        assert_eq!(signing.keys(later + PROMOTE_DEADLINE).pending, None);
    }

    #[test]
    fn replace_keys_relabels_vehicles_by_key() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, Some(2)));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        signing.replace_keys(keys(2, Some(3)));
        let to = |value| Sysid::new(value);
        assert_eq!(
            key_bytes(&signing.keys_for(to(1), now)),
            [2],
            "vehicle 1 signs with 2, now the current key"
        );
        assert_eq!(
            key_bytes(&signing.keys_for(to(2), now)),
            [2],
            "vehicle 2's key 1 is in no ring any more"
        );
    }

    #[test]
    fn stored_streams_must_move_forward_and_bound_new_ones() {
        let now = Instant::now();
        let newest = 1_000 * UNITS_PER_S;
        let stream = SigningStream {
            link_id: 0,
            system: 1,
            component: 1,
        };
        let mut signing = Signing::new(keys(1, None), SigningTimestamps::from([(stream, newest)]));
        assert_eq!(
            signing.check(&vehicle_frame(1, newest - 1, 1), stamp(now)),
            Verdict::Replay,
            "a known stream gets no window"
        );
        assert_eq!(
            signing.check(&vehicle_frame(1, newest - 6_000_000, 2), stamp(now)),
            Verdict::Accepted,
            "a new stream may be 60 s behind the newest timestamp on the link"
        );
        assert_eq!(
            signing.check(&frame_from(2, 1, newest - 6_000_001, 1), stamp(now)),
            Verdict::Replay,
            "and no more"
        );
        assert_eq!(
            signing.check(&vehicle_frame(1, newest + 1, 1), stamp(now)),
            Verdict::Accepted
        );
        assert_eq!(signing.timestamps()[&stream], newest + 1);
    }

    #[test]
    fn listening_holds_commands_for_five_seconds_from_open() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, None));
        assert!(signing.phase().holds_commands(now));
        signing.transport_opened(stamp(now));
        let phase = signing.phase();
        assert!(phase.holds_commands(now + SIGNING_PENDING - Duration::from_millis(1)));
        assert!(!phase.holds_commands(now + SIGNING_PENDING));
        signing.check(&vehicle_frame(1, 100, 1), stamp(now));
        assert!(!signing.phase().holds_commands(now));
    }

    #[test]
    fn outgoing_timestamps_follow_an_fc_clock_far_behind() {
        let now = Instant::now();
        let mut signing = fresh(keys(1, None));
        let wall = SystemTime::now();
        let first = signing.next_timestamp(wall, now);
        assert_eq!(first, timestamp_at(wall));
        assert!(signing.next_timestamp(wall, now) > first);
        signing.check(&vehicle_frame(1, 1_000, 1), stamp(now));
        let followed = signing.next_timestamp(wall, now + Duration::from_secs(1));
        assert_eq!(followed, 1_000 + 1 + UNITS_PER_S);
        assert!(signing.next_timestamp(wall, now + Duration::from_secs(1)) > followed);
    }
}
