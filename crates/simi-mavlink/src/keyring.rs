//! MAVLink 2 signing without I/O: one vehicle's key ring, the signature check, the replay window,
//! which key a vehicle signs with, and the timestamp of an outgoing frame.
//!
//! A frame is checked against the signature first and the replay window second, and nothing is
//! recorded until both pass, so one forged frame cannot move a timestamp and lock out the real
//! vehicle.
//!
//! The replay window is one vehicle's, whichever of our links a frame arrived on, and follows the
//! MAVLink signing spec. Every `(link id, system, component)` stream keeps its newest timestamp
//! and a known stream must move forward. A stream never seen is accepted up to one minute behind
//! the local signing time: the newest timestamp the vehicle sent or our own signing clock,
//! whichever is later. The spec asks for that minute because several components share a link and
//! their clocks only meet ours after they hear our frames.
//!
//! A vehicle's key only moves forward (retired, current, pending), so whoever still holds an old
//! key cannot move the vehicle back to it.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant, SystemTime};

use mavlink::{MAVLinkMessageRaw, MAVLinkV2MessageRaw};

/// How long a retired key stays valid when nobody retires it.
pub const RETIRED_KEY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// A key a vehicle signed with this long ago is no longer one it signs with.
pub const KEY_IN_USE: Duration = Duration::from_secs(5);

/// Signing timestamps count 10 µs units since 2015-01-01 UTC.
const TIMESTAMP_EPOCH_UNIX_S: u64 = 1_420_070_400;
const UNITS_PER_S: u64 = 100_000;
/// A new stream older than the newest timestamp seen by more than this is a replay.
const NEW_STREAM_WINDOW: u64 = 60 * UNITS_PER_S;
/// Signing timestamps are 48 bits.
pub const MAX_TIMESTAMP: u64 = (1 << 48) - 1;
/// Our clock never follows a vehicle timestamp further ahead of our wall clock than this, so one
/// frame near the 48-bit end cannot run our timestamps out.
pub const FOLLOW_AHEAD_LIMIT: Duration = Duration::from_secs(60 * 60);
const IFLAG_SIGNED: u8 = 0x01;

/// MAVLink 2 signing secret. Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningKey(pub [u8; 32]);

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(..)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedKey {
    pub key: SigningKey,
    pub version: u32,
}

/// One MAVLink 2 signing stream on a link: the signer's system and component and the link id it
/// signs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SigningStream {
    pub link_id: u8,
    pub system: u8,
    pub component: u8,
}

/// The newest accepted signing timestamp of every stream heard on one link.
pub type SigningTimestamps = BTreeMap<SigningStream, u64>;

/// Why a frame did not pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rejection {
    Unsigned,
    BadSignature,
    Replay,
}

/// How far along a key change a key is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyStep {
    Retired,
    Current,
    Pending,
}

/// Whether the frame carries a signature at all.
pub fn is_signed(frame: &MAVLinkV2MessageRaw) -> bool {
    frame.incompatibility_flags() & IFLAG_SIGNED != 0
}

/// Whether the frame's signature was made with `key`. Compares in constant time.
pub fn signed_by(frame: &MAVLinkV2MessageRaw, key: &SigningKey) -> bool {
    let mut expected = [0u8; 6];
    frame.calculate_signature(key.0.as_slice(), &mut expected);
    constant_time_eq(&expected, frame.signature_value())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The keys one vehicle's frames may be signed with: current, the pending key it is moving to,
/// and the key that was current before the last promotion.
#[derive(Debug, Clone)]
pub struct KeyRing {
    current: VersionedKey,
    pending: Option<VersionedKey>,
    retired: Option<(VersionedKey, Instant)>,
}

impl KeyRing {
    pub fn new(current: VersionedKey, pending: Option<VersionedKey>) -> Self {
        Self {
            current,
            pending,
            retired: None,
        }
    }

    pub fn current(&self) -> &VersionedKey {
        &self.current
    }

    pub fn pending(&self) -> Option<&VersionedKey> {
        self.pending.as_ref()
    }

    pub fn retired(&self) -> Option<&VersionedKey> {
        self.retired.as_ref().map(|(key, _)| key)
    }

    fn keys(&self) -> impl Iterator<Item = &VersionedKey> {
        [Some(&self.current), self.pending(), self.retired()]
            .into_iter()
            .flatten()
    }

    /// `None` outside the ring.
    pub fn step(&self, key: &SigningKey) -> Option<KeyStep> {
        if self.pending().is_some_and(|pending| pending.key == *key) {
            Some(KeyStep::Pending)
        } else if self.current.key == *key {
            Some(KeyStep::Current)
        } else if self.retired().is_some_and(|retired| retired.key == *key) {
            Some(KeyStep::Retired)
        } else {
            None
        }
    }

    /// The key in the ring that signed the frame.
    pub fn signer(&self, frame: &MAVLinkV2MessageRaw) -> Option<&VersionedKey> {
        self.keys().find(|key| signed_by(frame, &key.key))
    }

    /// Makes the pending key current and retires the old current key for [`RETIRED_KEY_TTL`].
    /// False when no key is pending.
    pub fn promote(&mut self, now: Instant) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        let old = std::mem::replace(&mut self.current, pending);
        self.retired = Some((old, now + RETIRED_KEY_TTL));
        true
    }

    /// Takes new keys from whoever configures them. When the new current key is the one that was
    /// pending, that is the promotion and the old current key is retired. The retired key stays
    /// unless the new keys include it.
    pub fn replace(&mut self, current: VersionedKey, pending: Option<VersionedKey>, now: Instant) {
        if self
            .pending()
            .is_some_and(|waiting| waiting.key == current.key)
        {
            self.promote(now);
        }
        self.current = current;
        self.pending = pending;
        let in_ring = |key: &SigningKey| {
            self.current.key == *key || self.pending().is_some_and(|pending| pending.key == *key)
        };
        if self.retired().is_some_and(|retired| in_ring(&retired.key)) {
            self.retired = None;
        }
    }

    /// Drops the retired key if its version is `version` or older.
    pub fn retire_through(&mut self, version: u32) {
        if self
            .retired()
            .is_some_and(|retired| retired.version <= version)
        {
            self.retired = None;
        }
    }

    /// Drops the retired key once its time is up.
    pub fn expire(&mut self, now: Instant) {
        if self
            .retired
            .as_ref()
            .is_some_and(|(_, until)| *until <= now)
        {
            self.retired = None;
        }
    }
}

/// The newest accepted timestamp of every stream one vehicle signs, on all links together.
#[derive(Debug, Clone, Default)]
pub struct ReplayWindow {
    streams: SigningTimestamps,
}

impl ReplayWindow {
    /// Starts from the timestamps accepted before, so a frame recorded then is still a replay.
    pub fn new(stored: SigningTimestamps) -> Self {
        Self { streams: stored }
    }

    pub fn timestamps(&self) -> &SigningTimestamps {
        &self.streams
    }

    pub fn newest(&self) -> Option<u64> {
        self.streams.values().copied().max()
    }

    fn admits(&self, stream: SigningStream, timestamp: u64, local: u64) -> bool {
        match self.streams.get(&stream) {
            Some(seen) => timestamp > *seen,
            None => {
                let local = local.max(self.newest().unwrap_or(0));
                timestamp + NEW_STREAM_WINDOW >= local
            }
        }
    }
}

/// A frame that passed: the key that signed it and its timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub key: VersionedKey,
    pub timestamp: u64,
}

/// Checks a frame against the vehicle's ring, then against the replay window, and records its
/// timestamp when both pass. `local` is our signing clock now, which bounds a new stream.
pub fn verify(
    ring: &KeyRing,
    window: &mut ReplayWindow,
    frame: &MAVLinkMessageRaw,
    local: u64,
) -> Result<Verified, Rejection> {
    let MAVLinkMessageRaw::V2(frame) = frame else {
        return Err(Rejection::Unsigned);
    };
    if !is_signed(frame) {
        return Err(Rejection::Unsigned);
    }
    let key = ring.signer(frame).ok_or(Rejection::BadSignature)?;
    let timestamp = frame.signature_timestamp();
    let stream = SigningStream {
        link_id: frame.signature_link_id(),
        system: u8::try_from(frame.system_id()).map_err(|_| Rejection::BadSignature)?,
        component: frame.component_id(),
    };
    if !window.admits(stream, timestamp, local) {
        return Err(Rejection::Replay);
    }
    window.streams.insert(stream, timestamp);
    Ok(Verified {
        key: key.clone(),
        timestamp,
    })
}

/// The keys one vehicle's autopilot signed with.
#[derive(Debug, Clone)]
pub struct KeyUse {
    /// The furthest key along the key change it signed with, and when it last did.
    key: SigningKey,
    heard: Instant,
    /// An older key it signed with after moving to `key`, and when it last did. A frame for the
    /// vehicle goes out under both while this is recent: the vehicle may not have kept the new
    /// key, or a second device answers as its sysid.
    older: Option<(SigningKey, Instant)>,
}

fn recent(heard: Instant, now: Instant) -> bool {
    now.saturating_duration_since(heard) < KEY_IN_USE
}

impl KeyUse {
    pub fn new(key: SigningKey, now: Instant) -> Self {
        Self {
            key,
            heard: now,
            older: None,
        }
    }

    /// Records a key the vehicle signed with. A key behind the one it already moved to does not
    /// move it back; it is kept as the vehicle's older key.
    pub fn signed(&mut self, ring: &KeyRing, key: SigningKey, now: Instant) {
        if ring.step(&key) < ring.step(&self.key) {
            self.older = Some((key, now));
        } else {
            self.key = key;
            self.heard = now;
        }
    }

    /// The keys the vehicle signed with in the last [`KEY_IN_USE`], furthest first.
    pub fn lately(&self, now: Instant) -> impl Iterator<Item = &SigningKey> {
        let key = recent(self.heard, now).then_some(&self.key);
        let older = self
            .older
            .as_ref()
            .filter(|(_, heard)| recent(*heard, now))
            .map(|(key, _)| key);
        key.into_iter().chain(older)
    }
}

/// The keys a frame to the vehicle is signed with: the furthest key it moved to, or the current
/// key when it never signed or its key left the ring, plus an older key it still signed with
/// lately.
pub fn outgoing_keys(ring: &KeyRing, used: Option<&KeyUse>, now: Instant) -> Vec<SigningKey> {
    let active = |key: &SigningKey| ring.step(key).is_some();
    let moved_to = used.map(|used| &used.key).filter(|key| active(key));
    let mut keys = vec![moved_to.unwrap_or(&ring.current.key).clone()];
    for key in used.into_iter().flat_map(|used| used.lately(now)) {
        if active(key) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

/// The timestamps of our outgoing signed frames to one vehicle, on all links together.
#[derive(Debug, Clone, Default)]
pub struct SigningClock {
    /// Newest timestamp accepted from the vehicle and when it arrived.
    observed: Option<(u64, Instant)>,
    last_sent: Option<u64>,
    following: bool,
    saturated: bool,
}

impl SigningClock {
    /// Notes a timestamp accepted from the vehicle. False, noting nothing, when it is more than
    /// [`FOLLOW_AHEAD_LIMIT`] ahead of `wall`.
    pub fn observe(&mut self, timestamp: u64, wall: SystemTime, now: Instant) -> bool {
        let limit = timestamp_at(wall).saturating_add(units(FOLLOW_AHEAD_LIMIT));
        if timestamp > limit {
            return false;
        }
        if self.observed.is_none_or(|(newest, _)| timestamp > newest) {
            self.observed = Some((timestamp, now));
        }
        true
    }

    /// Our wall clock, unless it runs more than the replay window ahead of the vehicle. Then the
    /// vehicle's clock (its newest timestamp plus the time since), so a GCS clock set wrong
    /// cannot push the vehicle's stored timestamp into the future. Strictly increasing except for
    /// that one jump, and never past [`MAX_TIMESTAMP`]: there it stays and [`Self::saturated`]
    /// turns true.
    pub fn next(&mut self, wall: SystemTime, now: Instant) -> u64 {
        let (target, follows) = self.target(wall, now);
        let reset = follows && !self.following;
        self.following = follows;
        let timestamp = match self.last_sent {
            Some(last) if !reset => target.max(last.saturating_add(1)),
            _ => target,
        };
        self.saturated |= timestamp >= MAX_TIMESTAMP;
        let timestamp = timestamp.min(MAX_TIMESTAMP);
        self.last_sent = Some(timestamp);
        timestamp
    }

    /// The local signing time for the replay window: what [`Self::next`] would give, without
    /// stepping.
    pub fn now(&self, wall: SystemTime, now: Instant) -> u64 {
        let (target, _) = self.target(wall, now);
        target.min(MAX_TIMESTAMP)
    }

    /// Our timestamps reached the 48-bit end. The vehicle drops every frame we sign until its
    /// stored timestamp is reset.
    pub fn saturated(&self) -> bool {
        self.saturated
    }

    fn target(&self, wall: SystemTime, now: Instant) -> (u64, bool) {
        let wall = timestamp_at(wall);
        let follow = self.observed.map(|(newest, at)| {
            newest
                .saturating_add(1)
                .saturating_add(units(now.saturating_duration_since(at)))
        });
        match follow {
            None => (wall, false),
            Some(follow) if wall > follow.saturating_add(NEW_STREAM_WINDOW) => (follow, true),
            Some(follow) => (wall.max(follow), false),
        }
    }
}

/// A duration in signing timestamp units.
pub fn units(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros() / 10).unwrap_or(u64::MAX)
}

/// The signing timestamp of a wall-clock time.
pub fn timestamp_at(wall: SystemTime) -> u64 {
    let since_unix = wall
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    since_unix
        .as_micros()
        .saturating_sub(u128::from(TIMESTAMP_EPOCH_UNIX_S) * 1_000_000)
        .try_into()
        .map_or(0, |micros: u64| micros / 10)
}

/// Signs a frame serialized with the signed flag set.
pub fn sign(frame: &mut MAVLinkV2MessageRaw, key: &SigningKey, link_id: u8, timestamp: u64) {
    frame
        .signature_timestamp_bytes_mut()
        .copy_from_slice(&timestamp.to_le_bytes()[..6]);
    *frame.signature_link_id_mut() = link_id;
    let mut signature = [0u8; 6];
    frame.calculate_signature(&key.0, &mut signature);
    frame.signature_value_mut().copy_from_slice(&signature);
}

#[cfg(test)]
mod tests {
    use mavlink::MavHeader;
    use mavlink::dialects::ardupilotmega::{HEARTBEAT_DATA, MavMessage};

    use super::*;

    fn versioned(byte: u8, version: u32) -> VersionedKey {
        VersionedKey {
            key: SigningKey([byte; 32]),
            version,
        }
    }

    fn ring(current: u8, pending: Option<u8>) -> KeyRing {
        KeyRing::new(
            versioned(current, 1),
            pending.map(|byte| versioned(byte, 2)),
        )
    }

    fn frame_from(system: u32, key: u8, timestamp: u64, component: u8) -> MAVLinkMessageRaw {
        let header = MavHeader {
            system_id: system,
            component_id: component,
            sequence: 0,
        };
        let mut raw = MAVLinkV2MessageRaw::new();
        raw.serialize_message_for_signing(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        sign(&mut raw, &SigningKey([key; 32]), 0, timestamp);
        MAVLinkMessageRaw::V2(raw)
    }

    fn check(
        ring: &KeyRing,
        window: &mut ReplayWindow,
        key: u8,
        ts: u64,
    ) -> Result<u32, Rejection> {
        verify(ring, window, &frame_from(1, key, ts, 1), 0).map(|verified| verified.key.version)
    }

    fn key_bytes(keys: &[SigningKey]) -> Vec<u8> {
        keys.iter().map(|key| key.0[0]).collect()
    }

    #[test]
    fn signing_key_is_not_printed() {
        assert_eq!(format!("{:?}", SigningKey([0xAB; 32])), "SigningKey(..)");
        assert!(!format!("{:?}", ring(0xAB, Some(0xCD))).contains("171"));
    }

    #[test]
    fn forged_frame_moves_nothing() {
        let ring = ring(1, None);
        let mut window = ReplayWindow::default();
        assert_eq!(
            check(&ring, &mut window, 9, 1_000_000_000),
            Err(Rejection::BadSignature)
        );
        assert!(window.timestamps().is_empty());
        assert_eq!(
            check(&ring, &mut window, 1, 500),
            Ok(1),
            "a forged far-future timestamp did not raise the replay floor"
        );
        assert_eq!(check(&ring, &mut window, 1, 500), Err(Rejection::Replay));
    }

    #[test]
    fn unsigned_and_mavlink_1_frames_are_unsigned() {
        let ring = ring(1, None);
        let mut window = ReplayWindow::default();
        let header = MavHeader {
            system_id: 1,
            component_id: 1,
            sequence: 0,
        };
        let message = MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT);
        let mut v2 = MAVLinkV2MessageRaw::new();
        v2.serialize_message(header, &message);
        assert_eq!(
            verify(&ring, &mut window, &MAVLinkMessageRaw::V2(v2), 0),
            Err(Rejection::Unsigned)
        );
        let mut v1 = mavlink::MAVLinkV1MessageRaw::new();
        v1.serialize_message(header, &message);
        assert_eq!(
            verify(&ring, &mut window, &MAVLinkMessageRaw::V1(v1), 0),
            Err(Rejection::Unsigned)
        );
    }

    #[test]
    fn a_frame_signed_with_another_ring_is_a_bad_signature() {
        let (a, b) = (ring(1, None), ring(2, None));
        let mut window = ReplayWindow::default();
        assert_eq!(check(&a, &mut window, 2, 100), Err(Rejection::BadSignature));
        assert_eq!(check(&b, &mut window, 2, 100), Ok(1));
    }

    #[test]
    fn stored_streams_must_move_forward_and_bound_new_ones() {
        let newest = 1_000 * UNITS_PER_S;
        let stream = SigningStream {
            link_id: 0,
            system: 1,
            component: 1,
        };
        let ring = ring(1, None);
        let mut window = ReplayWindow::new(SigningTimestamps::from([(stream, newest)]));
        let mut check = |system, ts, component| {
            verify(&ring, &mut window, &frame_from(system, 1, ts, component), 0)
        };
        assert_eq!(
            check(1, newest - 1, 1).err(),
            Some(Rejection::Replay),
            "a known stream gets no window"
        );
        assert!(
            check(1, newest - 6_000_000, 2).is_ok(),
            "a new stream may be 60 s behind the vehicle's newest timestamp"
        );
        assert_eq!(
            check(2, newest - 6_000_001, 1).err(),
            Some(Rejection::Replay),
            "and no more"
        );
        assert!(check(1, newest + 1, 1).is_ok());
        assert_eq!(window.timestamps()[&stream], newest + 1);
    }

    #[test]
    fn promotion_retires_the_old_key_until_retired_or_a_day_old() {
        let now = Instant::now();
        let mut keys = ring(1, Some(2));
        assert!(keys.promote(now));
        assert!(!keys.promote(now), "nothing pending any more");
        assert_eq!(
            (keys.current().version, keys.retired().map(|r| r.version)),
            (2, Some(1))
        );
        let mut window = ReplayWindow::default();
        assert_eq!(check(&keys, &mut window, 1, 100), Ok(1), "still accepted");
        keys.retire_through(0);
        assert!(keys.retired().is_some(), "an older version");
        keys.retire_through(1);
        assert_eq!(
            check(&keys, &mut window, 1, 101),
            Err(Rejection::BadSignature)
        );

        let mut keys = ring(1, Some(2));
        keys.promote(now);
        keys.expire(now + RETIRED_KEY_TTL - Duration::from_secs(1));
        assert!(keys.retired().is_some());
        keys.expire(now + RETIRED_KEY_TTL);
        assert!(keys.retired().is_none());
    }

    #[test]
    fn replacing_keys_with_the_pending_one_as_current_is_the_promotion() {
        let now = Instant::now();
        let mut keys = ring(1, Some(2));
        keys.replace(versioned(2, 2), None, now);
        assert_eq!(keys.retired().map(|r| r.version), Some(1));

        let mut keys = ring(1, Some(2));
        keys.promote(now);
        keys.replace(versioned(2, 2), Some(versioned(3, 3)), now);
        assert_eq!(
            keys.retired().map(|r| r.version),
            Some(1),
            "already promoted here; the retired key stays"
        );
        assert_eq!(keys.pending().map(|p| p.version), Some(3));

        keys.replace(versioned(1, 4), None, now);
        assert!(keys.retired().is_none(), "the retired key is current again");
        assert_eq!(
            keys.step(&SigningKey([2; 32])),
            None,
            "replaced, not retired"
        );
    }

    #[test]
    fn a_vehicle_key_only_moves_forward() {
        let now = Instant::now();
        let keys = ring(1, Some(2));
        let key = |byte| SigningKey([byte; 32]);
        assert_eq!(
            key_bytes(&outgoing_keys(&keys, None, now)),
            [1],
            "never heard"
        );
        let mut used = KeyUse::new(key(1), now);
        assert_eq!(key_bytes(&outgoing_keys(&keys, Some(&used), now)), [1]);
        used.signed(&keys, key(2), now);
        assert_eq!(key_bytes(&outgoing_keys(&keys, Some(&used), now)), [2]);
        used.signed(&keys, key(1), now);
        assert_eq!(
            key_bytes(&outgoing_keys(&keys, Some(&used), now)),
            [2, 1],
            "not moved back, and a copy goes out under the key it used lately"
        );
        let quiet = now + KEY_IN_USE;
        used.signed(&keys, key(2), quiet);
        assert_eq!(key_bytes(&outgoing_keys(&keys, Some(&used), quiet)), [2]);

        let mut promoted = keys.clone();
        promoted.promote(quiet);
        used.signed(&promoted, key(1), quiet);
        assert_eq!(
            key_bytes(&outgoing_keys(&promoted, Some(&used), quiet)),
            [2, 1],
            "a retired-key frame does not move it back either"
        );
    }

    #[test]
    fn a_key_that_left_the_ring_is_not_signed_with() {
        let now = Instant::now();
        let used = KeyUse::new(SigningKey([1; 32]), now);
        let replaced = KeyRing::new(versioned(5, 3), None);
        assert_eq!(key_bytes(&outgoing_keys(&replaced, Some(&used), now)), [5]);
    }

    #[test]
    fn sign_uses_the_key_and_timestamp_it_is_given() {
        let mut raw = MAVLinkV2MessageRaw::new();
        let header = MavHeader {
            system_id: 255,
            component_id: 0,
            sequence: 0,
        };
        raw.serialize_message_for_signing(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        let key = SigningKey([7; 32]);
        sign(&mut raw, &key, 3, 4_242);
        assert!(is_signed(&raw) && signed_by(&raw, &key));
        assert!(!signed_by(&raw, &SigningKey([8; 32])));
        assert_eq!(
            (raw.signature_link_id(), raw.signature_timestamp()),
            (3, 4_242)
        );
    }

    #[test]
    fn outgoing_timestamps_follow_a_vehicle_clock_far_behind() {
        let now = Instant::now();
        let mut clock = SigningClock::default();
        let wall = SystemTime::now();
        let first = clock.next(wall, now);
        assert_eq!(first, timestamp_at(wall));
        assert!(clock.next(wall, now) > first);
        assert!(clock.observe(1_000, wall, now));
        let followed = clock.next(wall, now + Duration::from_secs(1));
        assert_eq!(followed, 1_000 + 1 + UNITS_PER_S);
        assert!(clock.next(wall, now + Duration::from_secs(1)) > followed);
    }

    #[test]
    fn a_new_stream_is_bounded_by_the_local_clock() {
        let ring = ring(1, None);
        let mut window = ReplayWindow::default();
        let local = 1_000 * UNITS_PER_S;
        let mut check = |ts| verify(&ring, &mut window, &frame_from(1, 1, ts, 1), local);
        assert_eq!(
            check(1).err(),
            Some(Rejection::Replay),
            "no baseline does not open the window to any old timestamp"
        );
        assert_eq!(
            check(local - NEW_STREAM_WINDOW - 1).err(),
            Some(Rejection::Replay)
        );
        assert!(check(local - NEW_STREAM_WINDOW).is_ok());
    }

    #[test]
    fn a_timestamp_far_ahead_of_the_wall_clock_is_not_followed() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let mut clock = SigningClock::default();
        let far = MAX_TIMESTAMP - 3;
        assert!(!clock.observe(far, wall, now), "ignored");
        let next = clock.next(wall, now);
        assert_eq!(
            next,
            timestamp_at(wall),
            "our clock stays on the wall clock"
        );
        assert!(!clock.saturated());
        let near = timestamp_at(wall) + units(FOLLOW_AHEAD_LIMIT);
        assert!(
            clock.observe(near, wall, now),
            "within the limit is followed"
        );
        assert!(clock.next(wall, now) > near);
    }

    #[test]
    fn the_clock_saturates_at_48_bits_instead_of_wrapping() {
        let now = Instant::now();
        let epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(TIMESTAMP_EPOCH_UNIX_S);
        let wall = epoch + Duration::from_micros((MAX_TIMESTAMP - 1) * 10);
        let mut clock = SigningClock::default();
        assert_eq!(clock.next(wall, now), MAX_TIMESTAMP - 1);
        assert!(!clock.saturated());
        assert_eq!(clock.next(wall, now), MAX_TIMESTAMP);
        assert_eq!(
            clock.next(wall, now),
            MAX_TIMESTAMP,
            "stays, never wraps to 0"
        );
        assert!(clock.saturated());
    }
}
