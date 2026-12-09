//! MAVLink 2 signing on one link, per vehicle (spec FLT-23): each sysid in the signing table is
//! verified with its own keys and gets its frames signed with its own key, and a sysid outside
//! the table is an unsigned vehicle. The key ring, signature check and replay window are
//! [`simi_mavlink::keyring`]; this module keeps one ring per vehicle and the link's one replay
//! window and outgoing clock.
//!
//! The replay window is the link's, across restarts too (the link manager loads the timestamps
//! from an [`ops_api::SigningTimestampStore`]).
//!
//! A key change is one vehicle's. Frames signed with its pending key are accepted, and once its
//! autopilot signs a verified frame with the pending key that key is current on this link: frames
//! to the vehicle are signed with it. The old key is then retired, not dropped: it stays accepted
//! until an admin retires it or [`RETIRED_KEY_TTL`] passes, so a second unit that still holds it
//! keeps working. A vehicle's key only moves forward, and while it signs with two keys a frame to
//! it goes out under both.
//!
//! A broadcast frame goes out once per key a signed vehicle heard on the link signs with, and
//! once unsigned when the link hears an unsigned vehicle or no signed one.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    LinkEndpoint, SigningKey, SigningObservation, SigningObservations, SigningSave, SigningTable,
    SigningTimestampStore, SigningTimestamps, SigningTimestampsUnreadable, Stamp, Sysid,
    VehicleSigning,
};
use simi_mavlink::keyring::{self, KeyRing, KeyUse, Rejection, ReplayWindow, SigningClock};
pub use simi_mavlink::keyring::{KEY_IN_USE, RETIRED_KEY_TTL};
use simi_mavlink::mavlink::{MAVLinkMessageRaw, MAVLinkV2MessageRaw};

use crate::transport::Destination;

/// How long after the transport opens a link holds commands to a signed vehicle while it waits
/// for a signed frame from its flight controller. Until then the FC timestamp is unknown and the
/// FC may drop every command as a replay without a word.
pub const SIGNING_PENDING: Duration = Duration::from_secs(5);

/// Our outgoing stream id. On-board units use 201..=207.
const GCS_SIGNING_LINK_ID: u8 = 0;

/// Where one link stands with one signed vehicle's flight controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningPhase {
    /// No frame from the autopilot has decided it yet. `opened` is when the wait began: the
    /// transport's last open, or the vehicle's entry into the signing table if that came later.
    /// Commands wait until [`SIGNING_PENDING`] after it.
    Listening { opened: Option<Stamp> },
    /// The autopilot's frames pass the signature check, so its timestamp is known.
    Verified { at: Stamp },
    /// The autopilot sends unsigned frames and the vehicle does not enforce signing.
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

/// What the link does with a received frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checked {
    /// Use it. `signed` is true when a signed vehicle sent it and it passed the check.
    Pass { signed: bool },
    /// From a vehicle that enforces signing, and it did not pass.
    Drop(Rejection),
}

struct Vehicle {
    entry: VehicleSigning,
    ring: KeyRing,
    /// The keys its autopilot signed with on this link.
    used: Option<KeyUse>,
    phase: SigningPhase,
    seen: SigningObservation,
}

impl Vehicle {
    fn new(entry: VehicleSigning, opened: Option<Stamp>) -> Self {
        Self {
            ring: KeyRing::new(entry.current.clone(), entry.pending.clone()),
            entry,
            used: None,
            phase: SigningPhase::Listening { opened },
            seen: SigningObservation::default(),
        }
    }
}

pub(crate) struct Signing {
    vehicles: BTreeMap<Sysid, Vehicle>,
    window: ReplayWindow,
    clock: SigningClock,
    /// By vehicle, the version through which an admin retired its old keys. A key that retires
    /// later at or below it is dropped at once, whichever came first.
    retired_through: Arc<BTreeMap<Sysid, u32>>,
    /// Something in a vehicle's `seen` changed since [`Self::take_observations`].
    observed: bool,
}

impl Signing {
    pub fn new(table: &SigningTable, stored: SigningTimestamps) -> Self {
        let vehicles = table
            .iter()
            .map(|(sysid, entry)| (*sysid, Vehicle::new(entry.clone(), None)))
            .collect();
        Self {
            vehicles,
            window: ReplayWindow::new(stored),
            clock: SigningClock::default(),
            retired_through: Arc::default(),
            observed: !table.is_empty(),
        }
    }

    /// The link's standing with one signed vehicle. `None` for an unsigned one.
    pub fn phase(&self, sysid: Sysid) -> Option<SigningPhase> {
        self.vehicles.get(&sysid).map(|vehicle| vehicle.phase)
    }

    pub fn timestamps(&self) -> &SigningTimestamps {
        self.window.timestamps()
    }

    /// Takes a new table. A vehicle that stays keeps what the link knows of it, so a key change in
    /// flight does not hold its commands again. A vehicle that joins waits from `at` when the
    /// transport is `up`.
    pub fn set_table(&mut self, table: &SigningTable, at: Stamp, up: bool) {
        self.vehicles.retain(|sysid, _| table.contains_key(sysid));
        for (sysid, entry) in table {
            match self.vehicles.get_mut(sysid) {
                Some(vehicle) => {
                    let keys =
                        |entry: &VehicleSigning| (entry.current.clone(), entry.pending.clone());
                    // The same keys again must not undo a promotion that happened here.
                    if keys(&vehicle.entry) != keys(entry) {
                        let (current, pending) = keys(entry);
                        vehicle.ring.replace(current, pending, at.mono);
                        if let Some(version) = self.retired_through.get(sysid) {
                            vehicle.ring.retire_through(*version);
                        }
                    }
                    vehicle.entry = entry.clone();
                }
                None => {
                    let vehicle = Vehicle::new(entry.clone(), up.then_some(at));
                    self.vehicles.insert(*sysid, vehicle);
                }
            }
        }
        self.observed = true;
    }

    /// Drops each listed vehicle's retired key if its version is the given one or older, now and
    /// whenever such a key retires later.
    pub fn retire(&mut self, through: Arc<BTreeMap<Sysid, u32>>) {
        for (sysid, version) in through.iter() {
            if let Some(vehicle) = self.vehicles.get_mut(sysid) {
                vehicle.ring.retire_through(*version);
            }
        }
        self.retired_through = through;
    }

    /// Opens the wait for every flight controller again, unless it was already verified.
    pub fn transport_opened(&mut self, at: Stamp) {
        for vehicle in self.vehicles.values_mut() {
            if let SigningPhase::Listening { .. } = vehicle.phase {
                vehicle.phase = SigningPhase::Listening { opened: Some(at) };
            }
        }
    }

    pub fn check(&mut self, raw: &MAVLinkMessageRaw, at: Stamp) -> Checked {
        let sender = u8::try_from(raw.system_id()).ok().and_then(Sysid::new);
        let Some((sysid, vehicle)) =
            sender.and_then(|sysid| Some((sysid, self.vehicles.get_mut(&sysid)?)))
        else {
            return Checked::Pass { signed: false };
        };
        vehicle.ring.expire(at.mono);
        let verdict = keyring::verify(&vehicle.ring, &mut self.window, raw);
        let from_autopilot = matches!(raw.component_id(), 0 | 1);
        let seen = &mut vehicle.seen;
        self.observed = true;
        match &verdict {
            Ok(verified) => {
                self.clock.observe(verified.timestamp, at.mono);
                seen.counts.verified += 1;
                if from_autopilot {
                    seen.signed_with = Some((verified.key.version, at));
                    if !matches!(vehicle.phase, SigningPhase::Verified { .. }) {
                        vehicle.phase = SigningPhase::Verified { at };
                    }
                    let key = verified.key.key.clone();
                    match &mut vehicle.used {
                        Some(used) => used.signed(&vehicle.ring, key, at.mono),
                        None => vehicle.used = Some(KeyUse::new(key, at.mono)),
                    }
                    let moved = vehicle.ring.pending() == Some(&verified.key);
                    if moved && vehicle.ring.promote(at.mono) {
                        tracing::info!(
                            sysid = sysid.get(),
                            version = verified.key.version,
                            "vehicle signs with its pending key, now current"
                        );
                        if let Some(version) = self.retired_through.get(&sysid) {
                            vehicle.ring.retire_through(*version);
                        }
                    }
                }
            }
            Err(Rejection::Unsigned) => {
                seen.counts.unsigned += 1;
                seen.last_unsigned = Some(at);
                let listening = matches!(vehicle.phase, SigningPhase::Listening { .. });
                if from_autopilot && listening && !vehicle.entry.enforce_inbound {
                    vehicle.phase = SigningPhase::FcUnsigned { at };
                }
            }
            Err(Rejection::BadSignature) => {
                seen.counts.bad_signature += 1;
                seen.last_bad_signature = Some(at);
            }
            Err(Rejection::Replay) => {
                seen.counts.replay += 1;
                seen.last_replay = Some(at);
            }
        }
        match verdict {
            Ok(_) => Checked::Pass { signed: true },
            Err(rejection) if vehicle.entry.enforce_inbound => Checked::Drop(rejection),
            Err(_) => Checked::Pass { signed: false },
        }
    }

    /// Whether [`Self::take_observations`] has something new.
    pub fn observed(&self) -> bool {
        self.observed
    }

    /// What the link saw of each signed vehicle, once after it changed.
    pub fn take_observations(&mut self) -> Option<SigningObservations> {
        if !std::mem::take(&mut self.observed) {
            return None;
        }
        let seen = |(sysid, vehicle): (&Sysid, &Vehicle)| (*sysid, vehicle.seen);
        Some(self.vehicles.iter().map(seen).collect())
    }

    /// The keys a frame goes out under, `None` for an unsigned copy. A frame to a signed vehicle
    /// is signed with the key it moved to, plus an older key it still signed with lately. A
    /// broadcast goes under every key a signed vehicle among `heard` signed with lately, and
    /// unsigned too when `heard` has an unsigned vehicle or no key is in use.
    pub fn keys_for(
        &mut self,
        to: Destination,
        heard: impl Iterator<Item = Sysid>,
        now: Instant,
    ) -> Vec<Option<SigningKey>> {
        match to {
            Destination::Vehicle(sysid) => match self.vehicles.get_mut(&sysid) {
                Some(vehicle) => {
                    vehicle.ring.expire(now);
                    keyring::outgoing_keys(&vehicle.ring, vehicle.used.as_ref(), now)
                        .into_iter()
                        .map(Some)
                        .collect()
                }
                None => vec![None],
            },
            Destination::Everyone => {
                let mut keys: Vec<Option<SigningKey>> = Vec::new();
                let mut unsigned = false;
                for sysid in heard {
                    let Some(vehicle) = self.vehicles.get_mut(&sysid) else {
                        unsigned = true;
                        continue;
                    };
                    vehicle.ring.expire(now);
                    let ring = &vehicle.ring;
                    let lately = vehicle.used.iter().flat_map(|used| used.lately(now));
                    let mut signs = false;
                    for key in lately.filter(|key| ring.step(key).is_some()) {
                        signs = true;
                        if !keys.iter().flatten().any(|known| known == key) {
                            keys.push(Some(key.clone()));
                        }
                    }
                    unsigned |= !signs;
                }
                if unsigned || keys.is_empty() {
                    keys.push(None);
                }
                keys
            }
        }
    }

    /// Signs a frame serialized with the signed flag set.
    pub fn sign(
        &mut self,
        frame: &mut MAVLinkV2MessageRaw,
        key: &SigningKey,
        wall: SystemTime,
        now: Instant,
    ) {
        let timestamp = self.clock.next(wall, now);
        keyring::sign(frame, key, GCS_SIGNING_LINK_ID, timestamp);
    }

    /// The timestamp our next signed frame would carry, for a SETUP_SIGNING to start a vehicle
    /// from.
    pub fn next_timestamp(&mut self, wall: SystemTime, now: Instant) -> u64 {
        self.clock.next(wall, now)
    }
}

/// Adds what another link saw of a vehicle: counts add up, and of each time the newest stays.
pub(crate) fn merge_observation(total: &mut SigningObservation, seen: &SigningObservation) {
    fn newest<T: Copy>(total: &mut Option<T>, seen: Option<T>, at: impl Fn(&T) -> Instant) {
        if let Some(seen) = seen
            && total.as_ref().is_none_or(|kept| at(kept) < at(&seen))
        {
            *total = Some(seen);
        }
    }
    newest(&mut total.signed_with, seen.signed_with, |(_, at)| at.mono);
    newest(&mut total.last_unsigned, seen.last_unsigned, |at| at.mono);
    newest(
        &mut total.last_bad_signature,
        seen.last_bad_signature,
        |at| at.mono,
    );
    newest(&mut total.last_replay, seen.last_replay, |at| at.mono);
    newest(
        &mut total.beacon_rejected,
        seen.beacon_rejected,
        |(_, at)| at.mono,
    );
    total.counts.verified += seen.counts.verified;
    total.counts.unsigned += seen.counts.unsigned;
    total.counts.bad_signature += seen.counts.bad_signature;
    total.counts.replay += seen.counts.replay;
    total.counts.beacon_rejected += seen.counts.beacon_rejected;
}

/// A [`SigningTimestampStore`] that forgets everything when the process ends. The app replaces
/// it with one backed by its database (G2-09).
#[derive(Debug, Default)]
pub struct MemorySigningTimestamps(Mutex<HashMap<LinkEndpoint, SigningTimestamps>>);

impl SigningTimestampStore for MemorySigningTimestamps {
    fn load(
        &self,
        endpoint: &LinkEndpoint,
    ) -> Result<SigningTimestamps, SigningTimestampsUnreadable> {
        let stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(stored.get(endpoint).cloned().unwrap_or_default())
    }

    fn save(&self, endpoint: &LinkEndpoint, timestamps: &SigningTimestamps, _: SigningSave) {
        let mut stored = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = stored.entry(endpoint.clone()).or_default();
        for (stream, newest) in timestamps {
            let slot = kept.entry(*stream).or_default();
            *slot = (*slot).max(*newest);
        }
    }
}

#[cfg(test)]
mod tests {
    use ops_api::VersionedKey;
    use simi_mavlink::mavlink::MavHeader;
    use simi_mavlink::mavlink::dialects::ardupilotmega::{HEARTBEAT_DATA, MavMessage};

    use super::*;

    fn versioned(byte: u8, version: u32) -> VersionedKey {
        VersionedKey {
            key: SigningKey([byte; 32]),
            version,
        }
    }

    fn entry(current: u8, pending: Option<u8>, enforce_inbound: bool) -> VehicleSigning {
        VehicleSigning {
            current: versioned(current, 1),
            pending: pending.map(|byte| versioned(byte, 2)),
            enforce_inbound,
            require_signed_beacon: false,
        }
    }

    fn sysid(value: u8) -> Sysid {
        Sysid::new(value).unwrap()
    }

    fn table(entries: &[(u8, VehicleSigning)]) -> SigningTable {
        entries
            .iter()
            .map(|(vehicle, entry)| (sysid(*vehicle), entry.clone()))
            .collect()
    }

    fn fresh(entries: &[(u8, VehicleSigning)]) -> Signing {
        Signing::new(&table(entries), SigningTimestamps::new())
    }

    fn stamp(mono: Instant) -> Stamp {
        Stamp {
            wall: SystemTime::now(),
            mono,
        }
    }

    fn frame_from(system: u8, key: u8, timestamp: u64, component: u8) -> MAVLinkMessageRaw {
        let header = MavHeader {
            system_id: u32::from(system),
            component_id: component,
            sequence: 0,
        };
        let mut raw = MAVLinkV2MessageRaw::new();
        raw.serialize_message_for_signing(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        keyring::sign(&mut raw, &SigningKey([key; 32]), 0, timestamp);
        MAVLinkMessageRaw::V2(raw)
    }

    fn unsigned_from(system: u8) -> MAVLinkMessageRaw {
        let header = MavHeader {
            system_id: u32::from(system),
            component_id: 1,
            sequence: 0,
        };
        let mut raw = MAVLinkV2MessageRaw::new();
        raw.serialize_message(header, &MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
        MAVLinkMessageRaw::V2(raw)
    }

    fn key_bytes(keys: &[Option<SigningKey>]) -> Vec<Option<u8>> {
        keys.iter()
            .map(|key| key.as_ref().map(|key| key.0[0]))
            .collect()
    }

    const PASS_SIGNED: Checked = Checked::Pass { signed: true };
    const PASS_UNSIGNED: Checked = Checked::Pass { signed: false };

    #[test]
    fn each_vehicle_is_verified_with_its_own_key() {
        let at = stamp(Instant::now());
        let mut signing = fresh(&[(11, entry(1, None, true)), (12, entry(2, None, true))]);
        assert_eq!(signing.check(&frame_from(11, 1, 100, 1), at), PASS_SIGNED);
        assert_eq!(signing.check(&frame_from(12, 2, 100, 1), at), PASS_SIGNED);
        assert_eq!(
            signing.check(&frame_from(11, 2, 101, 1), at),
            Checked::Drop(Rejection::BadSignature),
            "vehicle 12's key does not sign for vehicle 11"
        );
        let seen = signing.take_observations().unwrap();
        assert_eq!(seen[&sysid(11)].counts.verified, 1);
        assert_eq!(seen[&sysid(11)].counts.bad_signature, 1);
        assert_eq!(seen[&sysid(11)].last_bad_signature, Some(at));
        assert_eq!(seen[&sysid(12)].signed_with, Some((1, at)));
        assert_eq!(signing.take_observations(), None, "nothing new");
    }

    #[test]
    fn enforcement_is_one_vehicles() {
        let at = stamp(Instant::now());
        let mut signing = fresh(&[(11, entry(1, None, true)), (12, entry(2, None, false))]);
        assert_eq!(
            signing.check(&unsigned_from(11), at),
            Checked::Drop(Rejection::Unsigned)
        );
        assert_eq!(signing.check(&unsigned_from(12), at), PASS_UNSIGNED);
        assert_eq!(
            signing.check(&unsigned_from(13), at),
            PASS_UNSIGNED,
            "not in the table: an unsigned vehicle"
        );
        assert_eq!(
            signing.check(&frame_from(13, 9, 100, 1), at),
            PASS_UNSIGNED,
            "its signature is nobody's to check"
        );
        let seen = signing.take_observations().unwrap();
        assert_eq!(seen[&sysid(11)].counts.unsigned, 1);
        assert_eq!(seen.get(&sysid(13)), None);
    }

    #[test]
    fn a_pending_key_is_promoted_per_vehicle() {
        let now = Instant::now();
        let at = stamp(now);
        let rolling = entry(1, Some(2), true);
        let mut signing = fresh(&[(11, rolling.clone()), (12, rolling.clone())]);
        signing.check(&frame_from(11, 1, 100, 1), at);
        signing.check(&frame_from(12, 1, 100, 1), at);
        signing.check(&frame_from(11, 2, 101, 191), at);
        let to = |vehicle| Destination::Vehicle(sysid(vehicle));
        let keys = |signing: &mut Signing, vehicle| {
            key_bytes(&signing.keys_for(to(vehicle), std::iter::empty(), now))
        };
        assert_eq!(
            keys(&mut signing, 11),
            [Some(1)],
            "a companion's frame promotes nothing"
        );
        signing.check(&frame_from(11, 2, 101, 1), at);
        assert_eq!(keys(&mut signing, 11), [Some(2)]);
        assert_eq!(
            keys(&mut signing, 12),
            [Some(1)],
            "vehicle 12 has not moved"
        );
        assert_eq!(keys(&mut signing, 13), [None], "unsigned vehicle");
        assert_eq!(
            signing.check(&frame_from(11, 1, 102, 1), at),
            PASS_SIGNED,
            "the old key is retired, not dropped"
        );
        assert_eq!(keys(&mut signing, 11), [Some(2), Some(1)]);

        signing.set_table(&table(&[(11, rolling.clone()), (12, rolling)]), at, true);
        assert_eq!(
            keys(&mut signing, 11)[0],
            Some(2),
            "the same table again does not move vehicle 11 back"
        );
        signing.retire(Arc::new(BTreeMap::from([(sysid(11), 1), (sysid(12), 1)])));
        assert_eq!(
            signing.check(&frame_from(11, 1, 103, 1), at),
            Checked::Drop(Rejection::BadSignature)
        );
        assert_eq!(
            signing.check(&frame_from(12, 1, 103, 1), at),
            PASS_SIGNED,
            "vehicle 12's version 1 is still its current key"
        );
        signing.check(&frame_from(12, 2, 104, 1), at);
        assert_eq!(
            signing.check(&frame_from(12, 1, 105, 1), at),
            Checked::Drop(Rejection::BadSignature),
            "retired before the vehicle moved: gone the moment it moves"
        );
    }

    #[test]
    fn a_retired_key_nobody_retires_lasts_a_day() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(12, entry(1, Some(2), true))]);
        signing.check(&frame_from(12, 2, 104, 1), at);
        assert_eq!(signing.check(&frame_from(12, 1, 105, 1), at), PASS_SIGNED);
        let expired = stamp(now + RETIRED_KEY_TTL);
        assert_eq!(
            signing.check(&frame_from(12, 1, 106, 1), expired),
            Checked::Drop(Rejection::BadSignature),
            "a day later the old key is gone"
        );
    }

    #[test]
    fn a_broadcast_goes_once_per_key_in_use_and_unsigned_for_unsigned_vehicles() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(11, entry(1, None, true)), (12, entry(2, None, false))]);
        let everyone = |signing: &mut Signing, heard: &[u8], now| {
            let heard = heard.iter().map(|vehicle| sysid(*vehicle));
            key_bytes(&signing.keys_for(Destination::Everyone, heard, now))
        };
        assert_eq!(everyone(&mut signing, &[], now), [None], "nobody heard yet");
        signing.check(&frame_from(11, 1, 100, 1), at);
        signing.check(&frame_from(12, 2, 100, 1), at);
        assert_eq!(everyone(&mut signing, &[11, 12], now), [Some(1), Some(2)]);
        assert_eq!(
            everyone(&mut signing, &[11, 12, 13], now),
            [Some(1), Some(2), None],
            "vehicle 13 is unsigned"
        );
        assert_eq!(
            everyone(&mut signing, &[11, 12], now + KEY_IN_USE),
            [None],
            "no key was used lately"
        );
    }

    #[test]
    fn commands_wait_per_vehicle_and_a_key_change_does_not_hold_them_again() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(11, entry(1, None, true)), (12, entry(2, None, false))]);
        let holds = |signing: &Signing, vehicle, now| {
            signing
                .phase(sysid(vehicle))
                .map(|phase| phase.holds_commands(now))
        };
        assert_eq!(holds(&signing, 11, now), Some(true), "transport not open");
        signing.transport_opened(at);
        signing.check(&frame_from(11, 1, 100, 1), at);
        assert_eq!(holds(&signing, 11, now), Some(false));
        assert_eq!(holds(&signing, 12, now), Some(true), "vehicle 12 not heard");
        let nearly = now + SIGNING_PENDING - Duration::from_millis(1);
        assert_eq!(holds(&signing, 12, nearly), Some(true));
        assert_eq!(holds(&signing, 12, now + SIGNING_PENDING), Some(false));
        signing.check(&unsigned_from(12), at);
        assert_eq!(
            signing.phase(sysid(12)),
            Some(SigningPhase::FcUnsigned { at })
        );
        assert_eq!(holds(&signing, 13, now), None, "unsigned vehicle");

        let later = stamp(now + Duration::from_secs(60));
        let next = [(11, entry(1, Some(3), true)), (13, entry(4, None, true))];
        signing.set_table(&table(&next), later, true);
        signing.transport_opened(later);
        assert_eq!(
            signing.phase(sysid(11)),
            Some(SigningPhase::Verified { at }),
            "verified before the key change"
        );
        assert_eq!(signing.phase(sysid(12)), None, "left the table");
        assert_eq!(
            signing.phase(sysid(13)),
            Some(SigningPhase::Listening {
                opened: Some(later)
            })
        );
    }

    #[test]
    fn a_table_that_completes_the_key_change_retires_the_old_key_where_it_was_not_seen() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(11, entry(1, Some(2), true))]);
        let moved = VehicleSigning {
            current: versioned(2, 2),
            pending: None,
            enforce_inbound: true,
            require_signed_beacon: false,
        };
        signing.set_table(&table(&[(11, moved)]), at, true);
        assert_eq!(
            signing.check(&frame_from(11, 1, 100, 1), at),
            PASS_SIGNED,
            "a second unit still on the old key"
        );
        let to = Destination::Vehicle(sysid(11));
        assert_eq!(
            key_bytes(&signing.keys_for(to, std::iter::empty(), now)),
            [Some(1)],
            "and it is answered under the key it signs with"
        );
    }

    #[test]
    fn the_replay_window_is_the_links() {
        let at = stamp(Instant::now());
        let mut signing = fresh(&[(11, entry(1, None, true))]);
        assert_eq!(signing.check(&frame_from(11, 1, 500, 1), at), PASS_SIGNED);
        assert_eq!(
            signing.check(&frame_from(11, 1, 500, 1), at),
            Checked::Drop(Rejection::Replay)
        );
        assert_eq!(signing.timestamps().len(), 1);
        let seen = signing.take_observations().unwrap();
        assert_eq!(seen[&sysid(11)].counts.replay, 1);
    }
}
