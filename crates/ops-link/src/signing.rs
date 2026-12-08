//! MAVLink 2 signing for one link: the key ring, inbound verification, outgoing timestamps, and
//! whether the flight controller's clock is known yet (spec A-16).
//!
//! Inbound checks the signature before the replay window and records nothing until both pass, so
//! one forged frame cannot move a timestamp and lock out the real vehicle.
//!
//! The replay window follows the MAVLink signing spec. A stream already seen must move forward.
//! A new `(link id, system, component)` stream is accepted unless it is more than one minute
//! behind the link's timestamp; the spec asks for that minute because several systems and
//! components share a link and their clocks only meet ours after they hear our frames. The link's
//! timestamp starts at the floor the link manager loads from a [`ops_api::SigningTimestampStore`],
//! so frames recorded before a restart stay replays after it.
//!
//! A key change rolls out per vehicle. Frames signed with the pending key are accepted, a frame
//! addressed to a vehicle that uses the pending key is signed with it, and the pending key becomes
//! current once every vehicle heard on the link in the last [`PROMOTE_AFTER_SILENCE`] uses it.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ops_api::{LinkEndpoint, LinkSigning, SigningTimestampStore, Stamp, Sysid};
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
/// A vehicle silent on the link this long no longer holds back a key promotion.
pub const PROMOTE_AFTER_SILENCE: Duration = Duration::from_secs(5);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySlot {
    Current,
    Pending,
}

pub(crate) struct Signing {
    keys: LinkSigning,
    /// Newest accepted timestamp per (link id, system, component) stream.
    streams: HashMap<(u8, u32, u8), u64>,
    /// The newest timestamp accepted before this link started, from the store.
    floor: u64,
    /// Newest accepted timestamp on any stream and when it arrived.
    observed: Option<(u64, Instant)>,
    /// The key each vehicle's autopilot last signed with, and when.
    vehicles: HashMap<u32, (KeySlot, Instant)>,
    /// Keys after a promotion the manager has not heard about yet.
    promoted: Option<LinkSigning>,
    last_sent: Option<u64>,
    following: bool,
    phase: SigningPhase,
}

impl Signing {
    pub fn new(keys: LinkSigning, floor: u64) -> Self {
        Self {
            keys,
            streams: HashMap::new(),
            floor,
            observed: None,
            vehicles: HashMap::new(),
            promoted: None,
            last_sent: None,
            following: false,
            phase: SigningPhase::Listening { opened: None },
        }
    }

    pub fn phase(&self) -> SigningPhase {
        self.phase
    }

    /// The newest timestamp accepted on this link, the stored floor included.
    pub fn newest(&self) -> u64 {
        self.observed
            .map_or(self.floor, |(newest, _)| newest.max(self.floor))
    }

    /// The keys after a promotion, once.
    pub fn take_promoted(&mut self) -> Option<LinkSigning> {
        self.promoted.take()
    }

    /// Keeps every observation. A key change can happen in flight and must not hold commands
    /// again.
    pub fn replace_keys(&mut self, keys: LinkSigning) {
        self.keys = keys;
        self.promoted = None;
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
        let (verdict, slot) = match raw {
            MAVLinkMessageRaw::V1(_) => (Verdict::Unsigned, None),
            MAVLinkMessageRaw::V2(frame) => match self.verify(frame, at.mono) {
                Ok(slot) => (Verdict::Accepted, Some(slot)),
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
                    if let Some(slot) = slot {
                        self.vehicles.insert(raw.system_id(), (slot, at.mono));
                        self.promote_when_all_moved(at.mono);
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

    /// Makes the pending key current once every vehicle heard lately signs with it.
    fn promote_when_all_moved(&mut self, now: Instant) {
        if self.keys.pending.is_none() {
            return;
        }
        self.vehicles
            .retain(|_, (_, heard)| now.saturating_duration_since(*heard) < PROMOTE_AFTER_SILENCE);
        if !self
            .vehicles
            .values()
            .all(|(slot, _)| *slot == KeySlot::Pending)
        {
            return;
        }
        if let Some(pending) = self.keys.pending.take() {
            self.keys.current = pending;
            for (slot, _) in self.vehicles.values_mut() {
                *slot = KeySlot::Current;
            }
            self.promoted = Some(self.keys.clone());
        }
    }

    fn verify(&mut self, frame: &MAVLinkV2MessageRaw, now: Instant) -> Result<KeySlot, Verdict> {
        if frame.incompatibility_flags() & IFLAG_SIGNED == 0 {
            return Err(Verdict::Unsigned);
        }
        let ring = [
            Some((KeySlot::Current, &self.keys.current.key.0)),
            self.keys
                .pending
                .as_ref()
                .map(|pending| (KeySlot::Pending, &pending.key.0)),
        ];
        let slot = ring
            .into_iter()
            .flatten()
            .find(|(_, key)| {
                let mut expected = [0u8; 6];
                frame.calculate_signature(key.as_slice(), &mut expected);
                constant_time_eq(&expected, frame.signature_value())
            })
            .map(|(slot, _)| slot)
            .ok_or(Verdict::BadSignature)?;
        let timestamp = frame.signature_timestamp();
        let stream = (
            frame.signature_link_id(),
            frame.system_id(),
            frame.component_id(),
        );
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
        Ok(slot)
    }

    /// Signs a frame serialized with the signed flag set. A frame for a vehicle that already
    /// signs with the pending key is signed with it; everything else with the current key.
    pub fn sign(
        &mut self,
        frame: &mut MAVLinkV2MessageRaw,
        to: Option<Sysid>,
        wall: SystemTime,
        now: Instant,
    ) {
        let timestamp = self.next_timestamp(wall, now);
        frame
            .signature_timestamp_bytes_mut()
            .copy_from_slice(&timestamp.to_le_bytes()[..6]);
        *frame.signature_link_id_mut() = GCS_SIGNING_LINK_ID;
        let moved = to
            .and_then(|sysid| self.vehicles.get(&u32::from(sysid.get())))
            .is_some_and(|(slot, _)| *slot == KeySlot::Pending);
        let key = match (&self.keys.pending, moved) {
            (Some(pending), true) => &pending.key.0,
            _ => &self.keys.current.key.0,
        };
        let mut signature = [0u8; 6];
        frame.calculate_signature(key, &mut signature);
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
pub struct MemorySigningTimestamps(Mutex<HashMap<LinkEndpoint, u64>>);

impl SigningTimestampStore for MemorySigningTimestamps {
    fn load(&self, endpoint: &LinkEndpoint) -> Option<u64> {
        let stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        stored.get(endpoint).copied()
    }

    fn save(&self, endpoint: &LinkEndpoint, newest: u64) {
        let mut stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = stored.entry(endpoint.clone()).or_default();
        *kept = (*kept).max(newest);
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
    use ops_api::{SigningKey, VersionedKey};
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

    #[test]
    fn forged_frame_moves_nothing() {
        let now = Instant::now();
        let mut signing = Signing::new(keys(1, None), 0);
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
        let mut signing = Signing::new(keys(1, Some(2)), 0);
        signing.check(&frame_from(1, 1, 100, 1), stamp(now));
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        assert_eq!(
            signing.check(&frame_from(1, 2, 101, 1), stamp(now)),
            Verdict::Accepted
        );
        assert_eq!(
            signing.keys.current.key,
            SigningKey([1; 32]),
            "vehicle 2 still signs with the old key"
        );
        assert!(signing.take_promoted().is_none());
        signing.check(&frame_from(2, 2, 101, 1), stamp(now));
        assert_eq!(signing.keys.current.key, SigningKey([2; 32]));
        assert!(signing.keys.pending.is_none());
        let promoted = signing.take_promoted().expect("the promotion is reported");
        assert_eq!(promoted.current.key, SigningKey([2; 32]));
        assert!(signing.take_promoted().is_none(), "reported once");
    }

    #[test]
    fn frames_for_a_vehicle_on_the_pending_key_are_signed_with_it() {
        let now = Instant::now();
        let mut signing = Signing::new(keys(1, Some(2)), 0);
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        signing.check(&frame_from(1, 2, 100, 1), stamp(now));
        let signed_with = |signing: &mut Signing, to: Option<u8>| {
            let mut raw = MAVLinkV2MessageRaw::new();
            let header = MavHeader {
                system_id: 255,
                component_id: 0,
                sequence: 0,
            };
            raw.serialize_message_for_signing(
                header,
                &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT),
            );
            let to = to.and_then(Sysid::new);
            signing.sign(&mut raw, to, SystemTime::now(), now);
            [1u8, 2].into_iter().find(|key| {
                let mut expected = [0u8; 6];
                raw.calculate_signature(&[*key; 32], &mut expected);
                expected == raw.signature_value()
            })
        };
        assert_eq!(signed_with(&mut signing, Some(1)), Some(2));
        assert_eq!(signed_with(&mut signing, Some(2)), Some(1));
        assert_eq!(signed_with(&mut signing, None), Some(1));
    }

    #[test]
    fn a_vehicle_silent_for_five_seconds_does_not_hold_the_promotion() {
        let now = Instant::now();
        let mut signing = Signing::new(keys(1, Some(2)), 0);
        signing.check(&frame_from(2, 1, 100, 1), stamp(now));
        let later = now + PROMOTE_AFTER_SILENCE;
        signing.check(&frame_from(1, 2, 101, 1), stamp(later));
        assert_eq!(signing.keys.current.key, SigningKey([2; 32]));
    }

    #[test]
    fn stored_floor_turns_old_frames_of_a_new_stream_into_replays() {
        let now = Instant::now();
        let floor = 1_000 * UNITS_PER_S;
        let mut signing = Signing::new(keys(1, None), floor);
        assert_eq!(
            signing.check(&vehicle_frame(1, 1_000, 1), stamp(now)),
            Verdict::Replay
        );
        assert_eq!(
            signing.check(&vehicle_frame(1, floor - NEW_STREAM_WINDOW, 1), stamp(now)),
            Verdict::Accepted,
            "the spec's one minute behind the link's timestamp is allowed"
        );
    }

    #[test]
    fn listening_holds_commands_for_five_seconds_from_open() {
        let now = Instant::now();
        let mut signing = Signing::new(keys(1, None), 0);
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
        let mut signing = Signing::new(keys(1, None), 0);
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
