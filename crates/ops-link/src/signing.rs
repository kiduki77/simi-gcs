//! MAVLink 2 signing per vehicle (spec FLT-23): each sysid in the signing table is verified with
//! its own keys and gets its frames signed with its own key, and a sysid outside the table is an
//! unsigned vehicle. The key ring, signature check and replay window are
//! [`simi_mavlink::keyring`].
//!
//! What belongs to the vehicle is shared by every link, in [`SharedSigning`]: its key ring, its
//! replay window and our signing clock toward it. A frame accepted on one link is therefore a
//! replay on every other, one vehicle's timestamps never move another vehicle's clock, and the
//! floors survive restarts per vehicle (the app loads them before any link opens). What belongs
//! to one link stays in [`Signing`]: whether the vehicle's autopilot was verified there, which
//! keys it signs with there, and what the link saw.
//!
//! A key change is one vehicle's. Frames signed with its pending key are accepted, and once its
//! autopilot signs a verified frame with the pending key that key is current. Frames to the
//! vehicle go out under the key it signs with on that link. The old key is then retired, not
//! dropped: it stays accepted until an admin retires it or [`RETIRED_KEY_TTL`] passes, so a
//! second unit that still holds it keeps working. A vehicle's key only moves forward, and while
//! it signs with two keys a frame to it goes out under both.
//!
//! A broadcast frame goes out once per key a signed vehicle heard on the link signs with, and
//! once unsigned when the link hears an unsigned vehicle or no signed one. A signed vehicle whose
//! frames arrive but do not pass gets a copy under its current key too, so an autopilot whose
//! clock is behind ours hears our time and catches up.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    BeaconRejection, SigningFloors, SigningKey, SigningObservation, SigningObservations,
    SigningSave, SigningTable, SigningTimestampStore, Stamp, Sysid, VehicleSigning,
};
use simi_mavlink::keyring::{self, KeyRing, KeyUse, Rejection, ReplayWindow, SigningClock, units};
pub use simi_mavlink::keyring::{KEY_IN_USE, RETIRED_KEY_TTL};
use simi_mavlink::mavlink::{MAVLinkMessageRaw, MAVLinkV2MessageRaw};

use crate::beacon::{Beacon, verify_beacon};
use crate::transport::Destination;

/// How long after the transport opens a link holds commands to a signed vehicle while it waits
/// for a signed frame from its flight controller. Until then the FC timestamp is unknown and the
/// FC may drop every command as a replay without a word.
pub const SIGNING_PENDING: Duration = Duration::from_secs(5);

/// How often floors that advanced go to the store, at most. The MAVLink signing spec asks for at
/// least once a minute; a frame accepted since the last save is replayable after a crash, so the
/// gap stays short and [`LOAD_MARGIN`] covers it.
pub const SIGNING_SAVE_EVERY: Duration = Duration::from_secs(1);

/// Loaded floors are raised by this much, more than [`SIGNING_SAVE_EVERY`], so a frame accepted
/// after the last save before a crash is still a replay after the restart.
pub const LOAD_MARGIN: Duration = Duration::from_secs(2);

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

/// A vehicle's signing trouble an operator must see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SigningTrouble {
    /// Our signing timestamps to the vehicle reached the 48-bit end and stay there.
    ClockSaturated,
}

impl SigningTrouble {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClockSaturated => "signing_clock_saturated",
        }
    }
}

/// One signed vehicle's entry in the table and its ring. `ring` is `None` for
/// [`VehicleSigning::KeyMissing`].
struct Keys {
    entry: VehicleSigning,
    ring: Option<KeyRing>,
}

impl Keys {
    fn new(entry: VehicleSigning) -> Self {
        let ring = entry
            .keys()
            .map(|keys| KeyRing::new(keys.current.clone(), keys.pending.clone()));
        Self { entry, ring }
    }
}

#[derive(Default)]
struct Vehicles {
    table: BTreeMap<Sysid, Keys>,
    /// Kept for every vehicle ever signed, in the table or not, so one that comes back still
    /// replays nothing.
    windows: BTreeMap<Sysid, ReplayWindow>,
    clocks: BTreeMap<Sysid, SigningClock>,
    beacons: BTreeMap<Sysid, u64>,
    /// By vehicle, the version through which an admin retired its old keys. A key that retires
    /// later at or below it is dropped at once, whichever came first.
    retired_through: BTreeMap<Sysid, u32>,
    /// The floors moved since they were last taken for a save.
    advanced: bool,
}

/// What every link shares about every signed vehicle. Cheap to clone.
#[derive(Clone, Default)]
pub struct SharedSigning(Arc<Mutex<Vehicles>>);

impl std::fmt::Debug for SharedSigning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedSigning(..)")
    }
}

impl SharedSigning {
    /// Starts from the table and the floors loaded at startup. Each loaded floor is raised by
    /// [`LOAD_MARGIN`], and our clock toward each vehicle starts no lower than its floor.
    pub fn new(table: &SigningTable, floors: &SigningFloors) -> Self {
        let margin = units(LOAD_MARGIN);
        let mut vehicles = Vehicles::default();
        let wall = SystemTime::now();
        let now = crate::link_task::clock();
        for (stream, newest) in &floors.streams {
            let Some(sysid) = Sysid::new(stream.system) else {
                continue;
            };
            let mut streams = vehicles
                .windows
                .remove(&sysid)
                .map(|window| window.timestamps().clone())
                .unwrap_or_default();
            streams.insert(*stream, newest.saturating_add(margin));
            vehicles.windows.insert(sysid, ReplayWindow::new(streams));
        }
        for (sysid, window) in &vehicles.windows {
            if let Some(newest) = window.newest() {
                let clock = vehicles.clocks.entry(*sysid).or_default();
                if !clock.observe(newest, wall, now) {
                    tracing::warn!(
                        sysid = sysid.get(),
                        "stored signing floor far ahead of the clock"
                    );
                }
            }
        }
        for (sysid, newest) in &floors.beacons {
            vehicles
                .beacons
                .insert(*sysid, newest.saturating_add(margin));
        }
        let shared = Self(Arc::new(Mutex::new(vehicles)));
        shared.set_table(table, now);
        shared
    }

    fn lock(&self) -> MutexGuard<'_, Vehicles> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a new table. A vehicle that stays keeps its ring, so the same keys again do not undo
    /// a promotion.
    pub fn set_table(&self, table: &SigningTable, now: Instant) {
        let mut vehicles = self.lock();
        let Vehicles {
            table: kept,
            retired_through,
            ..
        } = &mut *vehicles;
        kept.retain(|sysid, _| table.contains_key(sysid));
        retired_through.retain(|sysid, _| table.contains_key(sysid));
        for (sysid, entry) in table {
            let Some(keys) = kept.get_mut(sysid) else {
                kept.insert(*sysid, Keys::new(entry.clone()));
                continue;
            };
            let ring_of = |entry: &VehicleSigning| {
                entry.keys().map(|k| (k.current.clone(), k.pending.clone()))
            };
            if ring_of(&keys.entry) != ring_of(entry) {
                match (&mut keys.ring, entry.keys()) {
                    (Some(ring), Some(new)) => {
                        ring.replace(new.current.clone(), new.pending.clone(), now);
                        if let Some(version) = retired_through.get(sysid) {
                            ring.retire_through(*version);
                        }
                    }
                    _ => *keys = Keys::new(entry.clone()),
                }
            }
            keys.entry = entry.clone();
        }
    }

    /// Drops the vehicle's retired key if its version is `version` or older, now and whenever
    /// such a key retires later. False when the vehicle is not in the table.
    pub fn retire(&self, sysid: Sysid, version: u32) -> bool {
        let mut vehicles = self.lock();
        let Vehicles {
            table,
            retired_through,
            ..
        } = &mut *vehicles;
        let Some(keys) = table.get_mut(&sysid) else {
            return false;
        };
        let through = retired_through.entry(sysid).or_default();
        *through = (*through).max(version);
        if let Some(ring) = &mut keys.ring {
            ring.retire_through(*through);
        }
        true
    }

    /// Spec A-25 for a vehicle whose beacons must be signed. `None` when its beacons need no
    /// signature.
    pub(crate) fn check_beacon(&self, beacon: &Beacon) -> Option<Result<(), BeaconRejection>> {
        let mut vehicles = self.lock();
        let entry = &vehicles.table.get(&beacon.sysid)?.entry;
        if !entry.requires_signed_beacon() {
            return None;
        }
        let keys = entry.keys().cloned();
        let floor = vehicles.beacons.get(&beacon.sysid).copied();
        let verdict = verify_beacon(beacon, keys.as_ref(), floor);
        Some(verdict.map(|timestamp| {
            vehicles.beacons.insert(beacon.sysid, timestamp);
            vehicles.advanced = true;
        }))
    }

    /// The floors to save: all when `how` is durable, nothing for a periodic save when none
    /// moved.
    pub fn floors_to_save(&self, how: SigningSave) -> Option<SigningFloors> {
        let mut vehicles = self.lock();
        let advanced = std::mem::take(&mut vehicles.advanced);
        let empty = vehicles.windows.is_empty() && vehicles.beacons.is_empty();
        if empty || (how == SigningSave::Periodic && !advanced) {
            return None;
        }
        Some(SigningFloors {
            streams: vehicles
                .windows
                .values()
                .flat_map(|window| window.timestamps().iter().map(|(s, t)| (*s, *t)))
                .collect(),
            beacons: vehicles.beacons.clone(),
        })
    }

    /// Makes the next periodic [`Self::floors_to_save`] save again, for a save that did not
    /// happen.
    pub fn save_failed(&self) {
        self.lock().advanced = true;
    }

    /// Every signed vehicle's trouble.
    pub fn troubles(&self) -> Vec<(Sysid, SigningTrouble)> {
        let vehicles = self.lock();
        vehicles
            .clocks
            .iter()
            .filter(|(sysid, clock)| clock.saturated() && vehicles.table.contains_key(sysid))
            .map(|(sysid, _)| (*sysid, SigningTrouble::ClockSaturated))
            .collect()
    }

    /// The timestamp our next frame to the vehicle would carry, for a SETUP_SIGNING to start it
    /// from.
    pub(crate) fn next_timestamp(&self, sysid: Sysid, wall: SystemTime, now: Instant) -> u64 {
        self.lock().clocks.entry(sysid).or_default().next(wall, now)
    }

    /// Signs a frame serialized with the signed flag set, with our clock toward `sysid`.
    pub(crate) fn sign(
        &self,
        frame: &mut MAVLinkV2MessageRaw,
        sysid: Sysid,
        key: &SigningKey,
        wall: SystemTime,
        now: Instant,
    ) {
        let timestamp = self.next_timestamp(sysid, wall, now);
        keyring::sign(frame, key, GCS_SIGNING_LINK_ID, timestamp);
    }
}

/// What one link knows of one signed vehicle.
struct LinkVehicle {
    /// The keys its autopilot signed with on this link.
    used: Option<KeyUse>,
    phase: SigningPhase,
    seen: SigningObservation,
    /// When a frame from it last arrived here, passed or not.
    last_frame: Option<Instant>,
}

impl LinkVehicle {
    fn new(opened: Option<Stamp>) -> Self {
        Self {
            used: None,
            phase: SigningPhase::Listening { opened },
            seen: SigningObservation::default(),
            last_frame: None,
        }
    }
}

/// One link's signing: the shared vehicles plus what this link knows of each.
pub(crate) struct Signing {
    shared: SharedSigning,
    vehicles: BTreeMap<Sysid, LinkVehicle>,
    /// Something in a vehicle's `seen` changed since [`Self::take_observations`].
    observed: bool,
}

impl Signing {
    pub fn new(shared: SharedSigning) -> Self {
        let sysids: Vec<Sysid> = shared.lock().table.keys().copied().collect();
        let vehicles = sysids
            .iter()
            .map(|sysid| (*sysid, LinkVehicle::new(None)))
            .collect();
        Self {
            shared,
            vehicles,
            observed: !sysids.is_empty(),
        }
    }

    /// The link's standing with one signed vehicle. `None` for an unsigned one.
    pub fn phase(&self, sysid: Sysid) -> Option<SigningPhase> {
        self.vehicles.get(&sysid).map(|vehicle| vehicle.phase)
    }

    /// Follows the shared table. A vehicle that stays keeps what the link knows of it, so a key
    /// change in flight does not hold its commands again. A vehicle that joins waits from `at`
    /// when the transport is `up`.
    pub fn table_changed(&mut self, at: Stamp, up: bool) {
        let shared = self.shared.lock();
        self.vehicles
            .retain(|sysid, _| shared.table.contains_key(sysid));
        for sysid in shared.table.keys() {
            self.vehicles
                .entry(*sysid)
                .or_insert_with(|| LinkVehicle::new(up.then_some(at)));
        }
        self.observed = true;
    }

    /// The sysids whose unverified frames are now dropped and whose autopilot was never verified
    /// here.
    pub fn enforced_unverified(&self) -> Vec<Sysid> {
        let shared = self.shared.lock();
        self.vehicles
            .iter()
            .filter(|(sysid, vehicle)| {
                !matches!(vehicle.phase, SigningPhase::Verified { .. })
                    && shared
                        .table
                        .get(sysid)
                        .is_some_and(|keys| keys.entry.enforced())
            })
            .map(|(sysid, _)| *sysid)
            .collect()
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
        let Some(sysid) = u8::try_from(raw.system_id()).ok().and_then(Sysid::new) else {
            return Checked::Pass { signed: false };
        };
        let mut shared = self.shared.lock();
        let Vehicles {
            table,
            windows,
            clocks,
            retired_through,
            advanced,
            ..
        } = &mut *shared;
        let Some(keys) = table.get_mut(&sysid) else {
            return Checked::Pass { signed: false };
        };
        let vehicle = self
            .vehicles
            .entry(sysid)
            .or_insert_with(|| LinkVehicle::new(None));
        vehicle.last_frame = Some(at.mono);
        self.observed = true;
        let from_autopilot = matches!(raw.component_id(), 0 | 1);
        let verdict = match &mut keys.ring {
            Some(ring) => {
                ring.expire(at.mono);
                let clock = clocks.entry(sysid).or_default();
                let local = clock.now(at.wall, at.mono);
                let window = windows.entry(sysid).or_default();
                keyring::verify(ring, window, raw, local)
            }
            None if is_signed(raw) => Err(Rejection::BadSignature),
            None => Err(Rejection::Unsigned),
        };
        let seen = &mut vehicle.seen;
        match &verdict {
            Ok(verified) => {
                *advanced = true;
                let clock = clocks.entry(sysid).or_default();
                if !clock.observe(verified.timestamp, at.wall, at.mono) {
                    tracing::warn!(
                        sysid = sysid.get(),
                        "verified timestamp far ahead of the wall clock, not followed"
                    );
                }
                seen.counts.verified += 1;
                if from_autopilot && let Some(ring) = &mut keys.ring {
                    seen.signed_with = Some((verified.key.version, at));
                    if !matches!(vehicle.phase, SigningPhase::Verified { .. }) {
                        vehicle.phase = SigningPhase::Verified { at };
                    }
                    let key = verified.key.key.clone();
                    match &mut vehicle.used {
                        Some(used) => used.signed(ring, key, at.mono),
                        None => vehicle.used = Some(KeyUse::new(key, at.mono)),
                    }
                    let moved = ring.pending() == Some(&verified.key);
                    if moved && ring.promote(at.mono) {
                        tracing::info!(
                            sysid = sysid.get(),
                            version = verified.key.version,
                            "vehicle signs with its pending key, now current"
                        );
                        if let Some(version) = retired_through.get(&sysid) {
                            ring.retire_through(*version);
                        }
                    }
                }
            }
            Err(Rejection::Unsigned) => {
                seen.counts.unsigned += 1;
                seen.last_unsigned = Some(at);
                let listening = matches!(vehicle.phase, SigningPhase::Listening { .. });
                if from_autopilot && listening && !keys.entry.enforced() {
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
            Err(rejection) if keys.entry.enforced() => Checked::Drop(rejection),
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
        let seen = |(sysid, vehicle): (&Sysid, &LinkVehicle)| (*sysid, vehicle.seen);
        Some(self.vehicles.iter().map(seen).collect())
    }

    /// The keys a frame goes out under, each with the vehicle whose clock signs it, `None` for an
    /// unsigned copy. A frame to a signed vehicle is signed with the key it moved to, plus an
    /// older key it still signed with lately; nothing goes to a vehicle whose key is missing. A
    /// broadcast goes under every key a signed vehicle among `heard` signed with lately, under
    /// the current key of a signed vehicle whose frames arrive here but do not pass, and unsigned
    /// too when `heard` has an unsigned vehicle or no key is in use.
    pub fn keys_for(
        &mut self,
        to: Destination,
        heard: impl Iterator<Item = Sysid>,
        now: Instant,
    ) -> Vec<Option<(Sysid, SigningKey)>> {
        let mut shared = self.shared.lock();
        match to {
            Destination::Vehicle(sysid) => match shared.table.get_mut(&sysid) {
                Some(Keys {
                    ring: Some(ring), ..
                }) => {
                    ring.expire(now);
                    let used = self.vehicles.get(&sysid).and_then(|v| v.used.as_ref());
                    keyring::outgoing_keys(ring, used, now)
                        .into_iter()
                        .map(|key| Some((sysid, key)))
                        .collect()
                }
                Some(Keys { ring: None, .. }) => Vec::new(),
                None => vec![None],
            },
            Destination::Everyone => {
                let recent = |at: &Option<Instant>| {
                    at.is_some_and(|at| now.saturating_duration_since(at) < KEY_IN_USE)
                };
                let failing = self
                    .vehicles
                    .iter()
                    .filter(|(_, vehicle)| recent(&vehicle.last_frame))
                    .map(|(sysid, _)| *sysid);
                let mut sysids: Vec<Sysid> = heard.chain(failing).collect();
                sysids.sort_unstable();
                sysids.dedup();
                let mut keys: Vec<Option<(Sysid, SigningKey)>> = Vec::new();
                let mut unsigned = false;
                let push = |keys: &mut Vec<_>, sysid, key: &SigningKey| {
                    if !keys
                        .iter()
                        .flatten()
                        .any(|(_, known): &(Sysid, SigningKey)| known == key)
                    {
                        keys.push(Some((sysid, key.clone())));
                    }
                };
                for sysid in sysids {
                    let Some(entry) = shared.table.get_mut(&sysid) else {
                        unsigned = true;
                        continue;
                    };
                    let Some(ring) = &mut entry.ring else {
                        continue;
                    };
                    ring.expire(now);
                    let vehicle = self.vehicles.get(&sysid);
                    let lately: Vec<&SigningKey> = vehicle
                        .and_then(|vehicle| vehicle.used.as_ref())
                        .into_iter()
                        .flat_map(|used| used.lately(now))
                        .filter(|key| ring.step(key).is_some())
                        .collect();
                    for key in &lately {
                        push(&mut keys, sysid, key);
                    }
                    if lately.is_empty() {
                        unsigned = true;
                        if vehicle.is_some_and(|vehicle| recent(&vehicle.last_frame)) {
                            push(&mut keys, sysid, &ring.current().key);
                        }
                    }
                }
                if unsigned || keys.is_empty() {
                    keys.push(None);
                }
                keys
            }
        }
    }

    pub fn shared(&self) -> &SharedSigning {
        &self.shared
    }
}

fn is_signed(raw: &MAVLinkMessageRaw) -> bool {
    matches!(raw, MAVLinkMessageRaw::V2(frame) if keyring::is_signed(frame))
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

/// A [`SigningTimestampStore`] that forgets everything when the process ends.
#[derive(Debug, Default)]
pub struct MemorySigningTimestamps(Mutex<SigningFloors>);

impl MemorySigningTimestamps {
    /// What was saved, for the next start.
    pub fn floors(&self) -> SigningFloors {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SigningTimestampStore for MemorySigningTimestamps {
    fn save(&self, floors: &SigningFloors, _: SigningSave) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .merge(floors);
    }
}

#[cfg(test)]
mod tests {
    use ops_api::{SigningStream, VehicleKeys, VersionedKey};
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
        VehicleSigning::Keys(VehicleKeys {
            current: versioned(current, 1),
            pending: pending.map(|byte| versioned(byte, 2)),
            enforce_inbound,
            require_signed_beacon: false,
        })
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

    fn shared(entries: &[(u8, VehicleSigning)]) -> SharedSigning {
        SharedSigning::new(&table(entries), &SigningFloors::default())
    }

    fn fresh(entries: &[(u8, VehicleSigning)]) -> Signing {
        Signing::new(shared(entries))
    }

    /// The signing epoch, so our clock reads 0 and small test timestamps are fresh.
    fn epoch() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_420_070_400)
    }

    fn stamp(mono: Instant) -> Stamp {
        Stamp {
            wall: epoch(),
            mono,
        }
    }

    fn set_table(signing: &mut Signing, entries: &[(u8, VehicleSigning)], at: Stamp) {
        signing.shared().set_table(&table(entries), at.mono);
        signing.table_changed(at, true);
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

    fn key_bytes(keys: &[Option<(Sysid, SigningKey)>]) -> Vec<Option<u8>> {
        keys.iter()
            .map(|key| key.as_ref().map(|(_, key)| key.0[0]))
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

        set_table(&mut signing, &[(11, rolling.clone()), (12, rolling)], at);
        assert_eq!(
            keys(&mut signing, 11)[0],
            Some(2),
            "the same table again does not move vehicle 11 back"
        );
        signing.shared().retire(sysid(11), 1);
        signing.shared().retire(sysid(12), 1);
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
        set_table(&mut signing, &next, later);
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
        let moved = VehicleSigning::Keys(VehicleKeys {
            current: versioned(2, 2),
            pending: None,
            enforce_inbound: true,
            require_signed_beacon: false,
        });
        set_table(&mut signing, &[(11, moved)], at);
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
    fn a_frame_accepted_on_one_link_is_a_replay_on_every_other() {
        let at = stamp(Instant::now());
        let vehicles = shared(&[(11, entry(1, None, true))]);
        let mut link_a = Signing::new(vehicles.clone());
        let mut link_b = Signing::new(vehicles.clone());
        let frame = frame_from(11, 1, 500, 1);
        assert_eq!(link_a.check(&frame, at), PASS_SIGNED);
        assert_eq!(
            link_b.check(&frame, at),
            Checked::Drop(Rejection::Replay),
            "the replay window is the vehicle's, not the link's"
        );
        assert_eq!(link_a.check(&frame, at), Checked::Drop(Rejection::Replay));
        let seen = link_b.take_observations().unwrap();
        assert_eq!(seen[&sysid(11)].counts.replay, 1);
        let floors = vehicles.floors_to_save(SigningSave::Periodic).unwrap();
        let stream = SigningStream {
            link_id: 0,
            system: 11,
            component: 1,
        };
        assert_eq!(floors.streams, BTreeMap::from([(stream, 500)]));
        assert_eq!(
            vehicles.floors_to_save(SigningSave::Periodic),
            None,
            "saved once"
        );
    }

    #[test]
    fn a_vehicle_with_no_baseline_takes_no_old_timestamp() {
        let now = Instant::now();
        let at = Stamp {
            wall: SystemTime::now(),
            mono: now,
        };
        let mut signing = fresh(&[(11, entry(1, None, true))]);
        assert_eq!(
            signing.check(&frame_from(11, 1, 1, 1), at),
            Checked::Drop(Rejection::Replay),
            "a minute behind our clock at most"
        );
        let fresh_ts = keyring::timestamp_at(at.wall);
        assert_eq!(
            signing.check(&frame_from(11, 1, fresh_ts, 1), at),
            PASS_SIGNED
        );
    }

    #[test]
    fn one_vehicles_timestamps_never_move_anothers_clock() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let at = Stamp { wall, mono: now };
        let vehicles = shared(&[(11, entry(1, None, true)), (12, entry(2, None, true))]);
        let mut signing = Signing::new(vehicles.clone());
        let near_end = keyring::MAX_TIMESTAMP - 3;
        assert_eq!(
            signing.check(&frame_from(12, 2, near_end, 1), at),
            PASS_SIGNED
        );
        let to_11 = vehicles.next_timestamp(sysid(11), wall, now);
        assert_eq!(
            to_11,
            keyring::timestamp_at(wall),
            "vehicle 11 keeps the wall clock"
        );
        let to_12 = vehicles.next_timestamp(sysid(12), wall, now);
        assert!(
            to_12 < near_end,
            "nor does vehicle 12 follow a timestamp hours ahead"
        );
        assert!(vehicles.troubles().is_empty());
    }

    #[test]
    fn a_missing_key_drops_every_frame_and_sends_nothing() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(11, VehicleSigning::KeyMissing)]);
        assert_eq!(
            signing.check(&unsigned_from(11), at),
            Checked::Drop(Rejection::Unsigned)
        );
        assert_eq!(
            signing.check(&frame_from(11, 1, 100, 1), at),
            Checked::Drop(Rejection::BadSignature)
        );
        let to = Destination::Vehicle(sysid(11));
        assert!(signing.keys_for(to, std::iter::empty(), now).is_empty());
        assert_eq!(signing.enforced_unverified(), [sysid(11)]);
    }

    #[test]
    fn loaded_floors_cover_frames_accepted_after_the_last_save() {
        let at = stamp(Instant::now());
        let stream = SigningStream {
            link_id: 0,
            system: 11,
            component: 1,
        };
        let floors = SigningFloors {
            streams: BTreeMap::from([(stream, 1_000)]),
            beacons: BTreeMap::new(),
        };
        let vehicles = SharedSigning::new(&table(&[(11, entry(1, None, true))]), &floors);
        let mut signing = Signing::new(vehicles);
        let lost_save = 1_000 + units(SIGNING_SAVE_EVERY);
        assert_eq!(
            signing.check(&frame_from(11, 1, lost_save, 1), at),
            Checked::Drop(Rejection::Replay),
            "accepted a moment before a crash, never saved"
        );
        let after = 1_000 + units(LOAD_MARGIN) + 1;
        assert_eq!(signing.check(&frame_from(11, 1, after, 1), at), PASS_SIGNED);
    }

    #[test]
    fn an_autopilot_that_fails_the_check_hears_a_heartbeat_under_its_current_key() {
        let now = Instant::now();
        let at = stamp(now);
        let mut signing = fresh(&[(11, entry(1, None, true))]);
        signing.check(&frame_from(11, 9, 100, 1), at);
        let keys = signing.keys_for(Destination::Everyone, std::iter::empty(), now);
        assert_eq!(key_bytes(&keys), [Some(1), None]);
    }
}
