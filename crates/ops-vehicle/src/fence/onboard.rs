//! Onboard fences (spec OPS-17): registered fences uploaded to a flight controller, which then
//! enforces them itself with the breach action the operator chose.
//!
//! A vehicle has a record only while the GCS last saw it hold exactly what the record says. The
//! record goes before anything is sent, and comes back only once the fence was read back from the
//! vehicle, its hash matched the planned one, and the enable parameters read back as set. A
//! transfer that fails or stops halfway, or a read-back that differs, leaves no record.
//!
//! An upload never makes a flying vehicle breach the fence it receives. While the vehicle is
//! armed or its armed state is not known (`GuardSite::OnboardFenceUpload`), its fresh position
//! must be clear of every uploaded fence by the 3 m breach-clear band, and the operator confirms
//! with the vehicle's name. Both are judged again right before each write.
//!
//! The hash covers each fence item as the flight controller stores it: the vertex command, the
//! vertex count in param1, and latitude and longitude as int32 degrees × 1e7, in item order.
//! The other MISSION_ITEM_INT fields carry nothing a fence vertex means, and PX4 rewrites the frame.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ops_api::{
    ArmedGuard, BlockReason, Clock, Confirmation, FenceKind, FenceName, Firmware, Freshness,
    GuardDecision, GuardScope, GuardSite, LinkControl, LinkEpoch, MissionError, MissionTransfer,
    Onboard, ParamError, ParamName, ParamReading, Profile, Sysid, SysidSet, VehicleStates,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_geo::{LonLat, in_area, to_utmk};
use simi_http::{Actor, DomainError, EventKind, record_audit};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd};
use simi_mavlink::{FencePolygon, ParamValue, Vertex, WireItem, fence_codec};
use simi_store::rusqlite::{self, OptionalExtension, Transaction};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::watch;

use super::clamp::plausible;
use super::{Fence, Fences, Margin};

const UPLOAD: EventKind = EventKind::setting("ops.onboard_fence.upload");
const VERIFY: EventKind = EventKind::setting("ops.onboard_fence.verify");
const CLEAR: EventKind = EventKind::setting("ops.onboard_fence.clear");

/// What the flight controller does on a breach. There is no default: the operator picks one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BreachAction {
    Report,
    Rtl,
    Land,
    Brake,
}

impl BreachAction {
    const ALL: [Self; 4] = [Self::Report, Self::Rtl, Self::Land, Self::Brake];

    /// ArduPilot Copter `FENCE_ACTION`, PX4 `GF_ACTION`. PX4 has no brake; Hold stops in place.
    fn param(self, firmware: Firmware) -> i64 {
        match (firmware, self) {
            (Firmware::ArduPilot, Self::Report) => 0,
            (Firmware::ArduPilot, Self::Rtl) => 1,
            (Firmware::ArduPilot, Self::Land) => 2,
            (Firmware::ArduPilot, Self::Brake) => 4,
            (Firmware::Px4, Self::Report) => 1,
            (Firmware::Px4, Self::Brake) => 2,
            (Firmware::Px4, Self::Rtl) => 3,
            (Firmware::Px4, Self::Land) => 5,
        }
    }

    fn of_param(firmware: Firmware, value: i64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.param(firmware) == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Rtl => "rtl",
            Self::Land => "land",
            Self::Brake => "brake",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.as_str() == text)
    }
}

/// SHA-256 over a fence set as the flight controller stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SetHash([u8; 32]);

impl SetHash {
    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub fn parse(hex: &str) -> Option<Self> {
        let mut bytes = [0u8; 32];
        if hex.len() != 64 {
            return None;
        }
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Some(Self(bytes))
    }

    /// The hash of the items an upload sends.
    pub fn planned(items: &[WireItem]) -> Self {
        Self::of(
            items
                .iter()
                .map(|item| (item.command, item.params[0], item.x, item.y)),
        )
    }

    /// The hash of the items a download read.
    pub fn stored(items: &[MISSION_ITEM_INT_DATA]) -> Self {
        Self::of(
            items
                .iter()
                .map(|item| (item.command, item.param1, item.x, item.y)),
        )
    }

    fn of(items: impl ExactSizeIterator<Item = (MavCmd, f32, i32, i32)>) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"simi.onboard_fence.v1");
        hash.update((items.len() as u32).to_le_bytes());
        for (command, count, lat_e7, lon_e7) in items {
            hash.update((command as u32).to_le_bytes());
            hash.update(count.to_bits().to_le_bytes());
            hash.update(lat_e7.to_le_bytes());
            hash.update(lon_e7.to_le_bytes());
        }
        Self(hash.finalize().into())
    }
}

/// What the GCS last verified a vehicle holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardRecord {
    pub sysid: Sysid,
    /// By name.
    pub fences: Vec<FenceName>,
    pub set_hash: SetHash,
    pub action: BreachAction,
    /// Unix milliseconds.
    pub verified_at_ms: i64,
    pub verified_by: String,
}

/// The vehicle's fence and fence parameters as read from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readback {
    pub set_hash: SetHash,
    pub vertices: usize,
    /// ArduPilot: `FENCE_ENABLE` is 1 and `FENCE_TYPE` has the polygon bit. PX4: `GF_ACTION` is
    /// not None.
    pub enabled: bool,
    /// `None` when the parameter holds a value no [`BreachAction`] sets.
    pub action: Option<BreachAction>,
}

impl Readback {
    fn holds(&self, set_hash: SetHash, action: BreachAction) -> bool {
        self.set_hash == set_hash && self.enabled && self.action == Some(action)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    pub record: OnboardRecord,
    pub vertices: usize,
}

/// What an operator's verify found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    pub readback: Readback,
    /// The record the read-back was compared with, as it was before.
    pub record: Option<OnboardRecord>,
    /// The vehicle holds what the record says. When false, the record is gone.
    pub verified: bool,
    /// The record's fences in the registry now hash differently, or some are gone. `None` without
    /// a record or while the registry is unread.
    pub registry_changed: Option<bool>,
}

/// Why an upload would make the vehicle breach a fence the moment the vehicle enforces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BreachRisk {
    /// The fresh position is on the wrong side of the fence, or less than 3 m from it.
    WrongSide,
    /// The vehicle may be flying and its position is unknown, stale, untrusted, or not a fix.
    PositionUnknown,
}

/// The parameter step that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamStep {
    Enable,
    Disable,
    Read,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OnboardError {
    UnknownVehicle,
    ProfileUnresolved,
    /// Not a multirotor, so no fence goes up (appendix B).
    VehicleUnsupported {
        mav_type: u8,
    },
    NoFences,
    UnknownFence(FenceName),
    /// Not something a fence could be named.
    UnknownFenceName(String),
    /// The fence does not apply to this vehicle.
    NotForVehicle(FenceName),
    /// The registry is unread, which is not the same as no fences.
    RegistryUnread,
    /// Another onboard fence operation or mission transfer with this vehicle is running.
    Busy,
    Transfer(MissionError),
    Param {
        step: ParamStep,
        error: ParamError,
        onboard: Onboard,
    },
    /// The upload went through, but what was read back is not what was sent.
    NotVerified {
        expected: SetHash,
        readback: Readback,
    },
    /// The vehicle is armed or its armed state is unknown. Send again with the vehicle's name.
    ConfirmRequired {
        vehicle_name: String,
        reason: BlockReason,
    },
    /// The vehicle would breach these fences once it holds them. A confirmation does not help:
    /// move the vehicle first. With `PositionUnknown`, every fence of the upload.
    WouldBreach {
        fences: Vec<FenceName>,
        risk: BreachRisk,
    },
    /// The error came after the operation had written to the vehicle, so the vehicle may hold
    /// anything. Wraps only errors that would otherwise say `Untouched`.
    AfterWrite(Box<OnboardError>),
    StorageUnavailable,
}

impl OnboardError {
    /// What the vehicle may hold after the failure.
    pub fn onboard(&self) -> Onboard {
        match self {
            Self::Transfer(error) => error.onboard(),
            Self::Param { onboard, .. } => *onboard,
            Self::NotVerified { .. } | Self::AfterWrite(_) => Onboard::Unknown,
            _ => Onboard::Untouched,
        }
    }

    /// The error itself, without the [`OnboardError::AfterWrite`] wrapper.
    pub fn cause(&self) -> &OnboardError {
        match self {
            Self::AfterWrite(error) => error,
            error => error,
        }
    }

    fn blocked(&self) -> bool {
        matches!(
            self.cause(),
            Self::ConfirmRequired { .. } | Self::WouldBreach { .. }
        )
    }

    fn after_write(self, wrote: bool) -> Self {
        if wrote && self.onboard() == Onboard::Untouched {
            Self::AfterWrite(Box::new(self))
        } else {
            self
        }
    }
}

impl From<MissionError> for OnboardError {
    fn from(error: MissionError) -> Self {
        match error {
            MissionError::Busy => Self::Busy,
            error => Self::Transfer(error),
        }
    }
}

impl From<StoreError> for OnboardError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "onboard fence store failed");
        Self::StorageUnavailable
    }
}

pub type VehicleNames = Arc<dyn Fn(Sysid) -> String + Send + Sync>;

/// Uploads, verifies and clears onboard fences. Clones share one service.
#[derive(Clone)]
pub struct OnboardFences {
    inner: Arc<Inner>,
}

struct Inner {
    transfer: Arc<dyn MissionTransfer>,
    link: Arc<dyn LinkControl>,
    states: Arc<dyn VehicleStates>,
    guard: ArmedGuard,
    clock: Arc<dyn Clock>,
    fences: watch::Receiver<Fences>,
    store: Store,
    names: VehicleNames,
    busy: Mutex<BTreeSet<Sysid>>,
    /// The link epoch in which each vehicle's record was last read back. Kept in memory only: after
    /// a restart nothing says the board answering now is the one that was read.
    read_back_in: Mutex<BTreeMap<Sysid, LinkEpoch>>,
}

/// Holds a vehicle's turn until dropped.
struct Turn<'a> {
    busy: &'a Mutex<BTreeSet<Sysid>>,
    sysid: Sysid,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(self.busy).remove(&self.sysid);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OnboardFences {
    /// `store` must have [`super::MIGRATIONS`] applied. `names` names vehicles in confirmations.
    /// `clock` judges how fresh a position is.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        transfer: Arc<dyn MissionTransfer>,
        link: Arc<dyn LinkControl>,
        states: Arc<dyn VehicleStates>,
        guard: ArmedGuard,
        clock: Arc<dyn Clock>,
        fences: watch::Receiver<Fences>,
        store: Store,
        names: VehicleNames,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                transfer,
                link,
                states,
                guard,
                clock,
                fences,
                store,
                names,
                busy: Mutex::default(),
                read_back_in: Mutex::default(),
            }),
        }
    }

    /// The vehicle's record, if the GCS verified what it holds.
    pub async fn record(&self, sysid: Sysid) -> Result<Option<OnboardRecord>, OnboardError> {
        Ok(load(&self.inner.store, sysid).await?)
    }

    /// The link epoch in which the vehicle's record was last read back, if this server run read it.
    /// A record read back in an earlier epoch may describe another board.
    pub fn read_back_in(&self, sysid: Sysid) -> Option<LinkEpoch> {
        lock(&self.inner.read_back_in).get(&sysid).copied()
    }

    /// Whether the registry would upload exactly what `record` verified: the same fences, still
    /// applying to the vehicle, hashing the same. `None` while the registry is unread.
    pub fn registry_matches(&self, record: &OnboardRecord) -> Option<bool> {
        self.inner
            .registry_hash(record.sysid, &record.fences)
            .map(|hash| hash == Some(record.set_hash))
    }

    /// Uploads the named fences with `action`, turns the fence on, reads it all back, and records
    /// it only when the read-back matches. Runs to its end even if the caller goes away, so a
    /// transfer is never cut between the items and the parameters.
    ///
    /// While the vehicle is armed or its armed state is unknown (`GuardSite::OnboardFenceUpload`),
    /// this needs `confirm` to name the vehicle, and refuses outright when the vehicle's fresh
    /// position would breach one of the fences, or is not known.
    pub async fn upload(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
        action: BreachAction,
        confirm: Option<String>,
        actor: Actor,
    ) -> Result<Uploaded, OnboardError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move {
            inner
                .upload(sysid, names, action, confirm.as_deref(), actor)
                .await
        })
        .await
    }

    /// The polygons an upload of `names` would send, as the vehicle stores them, and their hash.
    /// Reads the registry as it is now.
    pub fn planned(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
    ) -> Result<(Vec<FencePolygon>, SetHash), OnboardError> {
        let names: BTreeSet<FenceName> = names.into_iter().collect();
        let fences = self.inner.selected(sysid, &names)?;
        let polygons: Vec<FencePolygon> = fences.iter().map(|fence| polygon(fence)).collect();
        let planned = fence_codec::encode(&polygons).map_err(MissionError::Codec)?;
        Ok((polygons, SetHash::planned(&planned)))
    }

    /// Whether the vehicle holds exactly the fence items hashing `expected`, the fence on, the
    /// same action. Reads only; neither the record nor the registry is read.
    pub async fn holds(
        &self,
        sysid: Sysid,
        expected: SetHash,
        action: BreachAction,
    ) -> Result<bool, OnboardError> {
        let inner = &self.inner;
        let firmware = inner.firmware(sysid)?;
        let _turn = inner.turn(sysid)?;
        let readback = inner.read_back(firmware, sysid).await?;
        Ok(readback.holds(expected, action))
    }

    /// Reads the fence and its parameters back and compares them with the record. A match
    /// refreshes the record; a mismatch removes it.
    pub async fn verify(&self, sysid: Sysid, actor: Actor) -> Result<Verification, OnboardError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move { inner.verify(sysid, actor).await }).await
    }

    /// Turns the fence off and clears its items. While the vehicle is armed or its armed state is
    /// unknown (`GuardSite::OnboardFenceClear`), this needs `confirm` to name the vehicle, and the
    /// decision is audited. It is never refused outright: a wrong fence may need to go in flight.
    pub async fn clear(
        &self,
        sysid: Sysid,
        confirm: Option<String>,
        actor: Actor,
    ) -> Result<(), OnboardError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move { inner.clear(sysid, confirm.as_deref(), actor).await }).await
    }
}

async fn run_to_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, OnboardError>> + Send + 'static,
) -> Result<T, OnboardError> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

impl Inner {
    async fn upload(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
        action: BreachAction,
        confirm: Option<&str>,
        actor: Actor,
    ) -> Result<Uploaded, OnboardError> {
        let firmware = self.firmware(sysid)?;
        let epoch = self.link_epoch(sysid)?;
        if names.is_empty() {
            return Err(OnboardError::NoFences);
        }
        let names: BTreeSet<FenceName> = names.into_iter().collect();
        let fences = self.selected(sysid, &names)?;
        let polygons: Vec<FencePolygon> = fences.iter().map(|fence| polygon(fence)).collect();
        let planned = fence_codec::encode(&polygons).map_err(MissionError::Codec)?;
        let expected = SetHash::planned(&planned);
        let confirmed = self.upload_gate(sysid, &fences, confirm)?;
        let _turn = self.turn(sysid)?;

        let recheck = || {
            let confirm = confirmed.as_ref().map(|c| c.vehicle_name.as_str());
            self.upload_gate(sysid, &fences, confirm).map(|_| ())
        };
        let mut wrote = false;
        let attempt = async {
            self.send(firmware, sysid, polygons, action, &recheck, &mut wrote)
                .await?;
            let readback = self.read_back(firmware, sysid).await?;
            if !readback.holds(expected, action) {
                return Err(OnboardError::NotVerified { expected, readback });
            }
            Ok(())
        };
        let result = attempt.await.map_err(|error| error.after_write(wrote));

        let fences: Vec<FenceName> = names.into_iter().collect();
        let mut audited = json!({
            "fences": fences.iter().map(FenceName::as_str).collect::<Vec<_>>(),
            "action": action.as_str(),
            "set_hash": expected.hex(),
        });
        confirmation(&mut audited, "onboard_fence_upload", confirmed.as_ref());
        let target = target(sysid);
        if let Err(error) = result {
            ended(&mut audited, Err(&error), "verified");
            audit(&self.store, actor, UPLOAD, target, audited).await;
            return Err(error);
        }
        let record = OnboardRecord {
            sysid,
            fences,
            set_hash: expected,
            action,
            verified_at_ms: unix_ms(),
            verified_by: actor_name(&actor),
        };
        ended(&mut audited, Ok(()), "verified");
        save(&self.store, record.clone(), move |tx| {
            record_audit(tx, &actor, UPLOAD, &target, &audited)
        })
        .await?;
        lock(&self.read_back_in).insert(sysid, epoch);
        Ok(Uploaded {
            record,
            vertices: planned.len(),
        })
    }

    /// Writes the action, the items, then turns the fence on, judging the gate again right before
    /// each write. The action goes first: a fence already on never enforces the new polygon with
    /// the old action. On ArduPilot `FENCE_ENABLE` goes last, and `FENCE_TYPE` only gains the
    /// polygon bit, so the operator's altitude and circle fences stay as they were.
    async fn send(
        &self,
        firmware: Firmware,
        sysid: Sysid,
        polygons: Vec<FencePolygon>,
        action: BreachAction,
        recheck: &(impl Fn() -> Result<(), OnboardError> + Sync),
        wrote: &mut bool,
    ) -> Result<(), OnboardError> {
        let value = action.param(firmware);
        let action_param = match firmware {
            Firmware::ArduPilot => "FENCE_ACTION",
            Firmware::Px4 => "GF_ACTION",
        };
        recheck()?;
        forget(&self.store, sysid, |_| Ok(())).await?;
        self.set(sysid, action_param, |_| value, ParamStep::Enable, wrote)
            .await?;
        recheck()?;
        *wrote = true;
        self.transfer.upload_fence(sysid, polygons).await?;
        if firmware == Firmware::ArduPilot {
            recheck()?;
            self.set(
                sysid,
                "FENCE_TYPE",
                |old| old | POLYGON_BIT,
                ParamStep::Enable,
                wrote,
            )
            .await?;
            recheck()?;
            self.set(sysid, "FENCE_ENABLE", |_| 1, ParamStep::Enable, wrote)
                .await?;
        }
        Ok(())
    }

    async fn verify(&self, sysid: Sysid, actor: Actor) -> Result<Verification, OnboardError> {
        let firmware = self.firmware(sysid)?;
        let epoch = self.link_epoch(sysid)?;
        let _turn = self.turn(sysid)?;
        let readback = self.read_back(firmware, sysid).await?;
        let record = load(&self.store, sysid).await?;
        let Some(record) = record else {
            return Ok(Verification {
                readback,
                record: None,
                verified: false,
                registry_changed: None,
            });
        };
        let verified = readback.holds(record.set_hash, record.action);
        let verified_by = actor_name(&actor);
        let target = target(sysid);
        let audited = json!({
            "set_hash": record.set_hash.hex(),
            "onboard_hash": readback.set_hash.hex(),
            "outcome": if verified { "verified" } else { "mismatch" },
        });
        let audit = move |tx: &Transaction<'_>| record_audit(tx, &actor, VERIFY, &target, &audited);
        if verified {
            let refreshed = OnboardRecord {
                verified_at_ms: unix_ms(),
                verified_by,
                ..record.clone()
            };
            save(&self.store, refreshed, audit).await?;
            lock(&self.read_back_in).insert(sysid, epoch);
        } else {
            forget(&self.store, sysid, audit).await?;
        }
        let registry_changed = self
            .registry_hash(sysid, &record.fences)
            .map(|hash| hash != Some(record.set_hash));
        Ok(Verification {
            readback,
            record: Some(record),
            verified,
            registry_changed,
        })
    }

    async fn clear(
        &self,
        sysid: Sysid,
        confirm: Option<&str>,
        actor: Actor,
    ) -> Result<(), OnboardError> {
        let firmware = self.firmware(sysid)?;
        let site = GuardSite::OnboardFenceClear;
        let confirmed = match self.blocked(site, sysid) {
            None => None,
            Some(reason) => Some(self.confirmed(sysid, reason, confirm)?),
        };
        let _turn = self.turn(sysid)?;
        // A vehicle that was clear may have armed since; it then needs the confirmation too.
        let recheck = || match (&confirmed, self.blocked(site, sysid)) {
            (None, Some(reason)) => Err(OnboardError::ConfirmRequired {
                vehicle_name: (self.names)(sysid),
                reason,
            }),
            _ => Ok(()),
        };
        let mut wrote = false;
        let result = self
            .wipe(firmware, sysid, &recheck, &mut wrote)
            .await
            .map_err(|error| error.after_write(wrote));

        let mut audited = json!({});
        confirmation(&mut audited, "onboard_fence_clear", confirmed.as_ref());
        ended(&mut audited, result.as_ref().map(|_| ()), "done");
        audit(&self.store, actor, CLEAR, target(sysid), audited).await;
        result
    }

    async fn wipe(
        &self,
        firmware: Firmware,
        sysid: Sysid,
        recheck: &(impl Fn() -> Result<(), OnboardError> + Sync),
        wrote: &mut bool,
    ) -> Result<(), OnboardError> {
        recheck()?;
        forget(&self.store, sysid, |_| Ok(())).await?;
        if firmware == Firmware::ArduPilot {
            // Off first: FENCE_ENABLE=1 with no polygon fails ArduPilot's pre-arm check.
            self.set(sysid, "FENCE_ENABLE", |_| 0, ParamStep::Disable, wrote)
                .await?;
            recheck()?;
        }
        *wrote = true;
        self.transfer.clear_fence(sysid).await?;
        Ok(())
    }

    /// Taken before the vehicle is read, so a reconnect during the read leaves the result in the
    /// earlier epoch.
    fn link_epoch(&self, sysid: Sysid) -> Result<LinkEpoch, OnboardError> {
        self.states
            .snapshot(sysid)
            .map(|snapshot| snapshot.link_epoch)
            .ok_or(OnboardError::UnknownVehicle)
    }

    fn firmware(&self, sysid: Sysid) -> Result<Firmware, OnboardError> {
        let snapshot = self
            .states
            .snapshot(sysid)
            .ok_or(OnboardError::UnknownVehicle)?;
        match snapshot.profile {
            Profile::Unresolved => Err(OnboardError::ProfileUnresolved),
            Profile::Unsupported { mav_type } => Err(OnboardError::VehicleUnsupported { mav_type }),
            Profile::Resolved { firmware } => Ok(firmware),
        }
    }

    fn blocked(&self, site: GuardSite, sysid: Sysid) -> Option<BlockReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.guard.check(site, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => blockers.first().map(|blocker| blocker.reason),
        }
    }

    fn confirmed(
        &self,
        sysid: Sysid,
        reason: BlockReason,
        confirm: Option<&str>,
    ) -> Result<Confirmation, OnboardError> {
        let asked = Confirmation {
            vehicle_name: (self.names)(sysid),
            reason,
        };
        asked
            .given(confirm)
            .map_err(|asked| OnboardError::ConfirmRequired {
                vehicle_name: asked.vehicle_name,
                reason: asked.reason,
            })
    }

    /// A fresh disarmed vehicle passes. Any other must be clear of `fences` at a fresh position,
    /// and then named by `confirm`.
    fn upload_gate(
        &self,
        sysid: Sysid,
        fences: &[Arc<Fence>],
        confirm: Option<&str>,
    ) -> Result<Option<Confirmation>, OnboardError> {
        let Some(reason) = self.blocked(GuardSite::OnboardFenceUpload, sysid) else {
            return Ok(None);
        };
        self.clear_of(sysid, fences)?;
        self.confirmed(sysid, reason, confirm).map(Some)
    }

    /// The vehicle's fresh, trusted position is out of every fence's breach-clear band, so the
    /// vehicle's own fence would not trip the moment it is on.
    fn clear_of(&self, sysid: Sysid, fences: &[Arc<Fence>]) -> Result<(), OnboardError> {
        let refuse = |fences: Vec<FenceName>, risk| Err(OnboardError::WouldBreach { fences, risk });
        let unknown = || {
            let names = fences.iter().map(|fence| fence.name.clone()).collect();
            refuse(names, BreachRisk::PositionUnknown)
        };
        let Some(snapshot) = self.states.snapshot(sysid) else {
            return unknown();
        };
        let now = self.clock.now().mono;
        let position = match snapshot.position.as_of(now) {
            Freshness::Fresh { value, .. } if snapshot.identity.observations_trusted() => *value,
            _ => return unknown(),
        };
        let p = LonLat {
            lon: position.lon_deg,
            lat: position.lat_deg,
        };
        if !plausible(&position) || !in_area(p) {
            return unknown();
        }
        let p = to_utmk(p);
        let breached: Vec<FenceName> = fences
            .iter()
            .filter(|fence| fence.in_band(p, Margin::BreachClear))
            .map(|fence| fence.name.clone())
            .collect();
        if breached.is_empty() {
            Ok(())
        } else {
            refuse(breached, BreachRisk::WrongSide)
        }
    }

    fn turn(&self, sysid: Sysid) -> Result<Turn<'_>, OnboardError> {
        if !lock(&self.busy).insert(sysid) {
            return Err(OnboardError::Busy);
        }
        Ok(Turn {
            busy: &self.busy,
            sysid,
        })
    }

    /// The named fences, by name. Each must exist and apply to `sysid`.
    fn selected(
        &self,
        sysid: Sysid,
        names: &BTreeSet<FenceName>,
    ) -> Result<Vec<Arc<Fence>>, OnboardError> {
        let Fences::Loaded(set) = self.fences.borrow().clone() else {
            return Err(OnboardError::RegistryUnread);
        };
        names
            .iter()
            .map(|name| {
                let fence = set
                    .get(name)
                    .ok_or_else(|| OnboardError::UnknownFence(name.clone()))?;
                if !fence.applies_to.includes(sysid) {
                    return Err(OnboardError::NotForVehicle(name.clone()));
                }
                Ok(Arc::clone(fence))
            })
            .collect()
    }

    /// The hash the named fences would upload as now: `Some(None)` when they no longer can.
    fn registry_hash(&self, sysid: Sysid, names: &[FenceName]) -> Option<Option<SetHash>> {
        let names: BTreeSet<FenceName> = names.iter().cloned().collect();
        match self.selected(sysid, &names) {
            Err(OnboardError::RegistryUnread) => None,
            Err(_) => Some(None),
            Ok(fences) => Some(
                fence_codec::encode(&fences.iter().map(|f| polygon(f)).collect::<Vec<_>>())
                    .ok()
                    .map(|planned| SetHash::planned(&planned)),
            ),
        }
    }

    async fn read_back(&self, firmware: Firmware, sysid: Sysid) -> Result<Readback, OnboardError> {
        let downloaded = self.transfer.download_fence(sysid).await?;
        let set_hash = SetHash::stored(&downloaded.wire);
        let vertices = downloaded.wire.len();
        let (enabled, action) = match firmware {
            Firmware::ArduPilot => {
                let enable = self.read(sysid, "FENCE_ENABLE").await?;
                let kinds = self.read(sysid, "FENCE_TYPE").await?;
                let action = self.read(sysid, "FENCE_ACTION").await?;
                (enable == 1 && kinds & POLYGON_BIT != 0, action)
            }
            Firmware::Px4 => {
                let action = self.read(sysid, "GF_ACTION").await?;
                (action != 0, action)
            }
        };
        Ok(Readback {
            set_hash,
            vertices,
            enabled,
            action: BreachAction::of_param(firmware, action),
        })
    }

    async fn read(&self, sysid: Sysid, name: &'static str) -> Result<i64, OnboardError> {
        let reading = self
            .link
            .read_param(sysid, param_name(name))
            .await
            .map_err(|error| OnboardError::Param {
                step: ParamStep::Read,
                error,
                onboard: Onboard::Untouched,
            })?;
        Ok(int(&reading))
    }

    /// Reads the parameter for its type and value, then writes `change(value)` with that type.
    /// `wrote` turns true once the write is sent.
    async fn set(
        &self,
        sysid: Sysid,
        name: &'static str,
        change: impl FnOnce(i64) -> i64,
        step: ParamStep,
        wrote: &mut bool,
    ) -> Result<(), OnboardError> {
        let failed = |error, onboard| OnboardError::Param {
            step,
            error,
            onboard,
        };
        let reading = self
            .link
            .read_param(sysid, param_name(name))
            .await
            .map_err(|error| failed(error, Onboard::Untouched))?;
        let value = change(int(&reading));
        *wrote = true;
        self.link
            .write_param(sysid, param_name(name), value as f64, reading.ty)
            .await
            .map_err(|error| failed(error, Onboard::Unknown))?;
        Ok(())
    }
}

/// ArduPilot `FENCE_TYPE` bit 2: polygons.
const POLYGON_BIT: i64 = 4;

fn param_name(name: &'static str) -> ParamName {
    ParamName::new(name).expect("a fence parameter name is a MAVLink id")
}

fn int(reading: &ParamReading) -> i64 {
    match reading.value {
        ParamValue::Int(value) => value,
        ParamValue::Real(value) => f64::from(value).round() as i64,
    }
}

/// The fence as the vehicle stores it: degrees × 1e7, rounded to the nearest unit (about 1 cm).
fn polygon(fence: &Fence) -> FencePolygon {
    let e7 = |degrees: f64| (degrees * 1e7).round() as i32;
    FencePolygon {
        kind: match fence.kind {
            FenceKind::KeepIn => fence_codec::FenceKind::Inclusion,
            FenceKind::KeepOut => fence_codec::FenceKind::Exclusion,
        },
        vertices: fence
            .polygon
            .ring()
            .iter()
            .map(|p| Vertex {
                lat_e7: e7(p.lat),
                lon_e7: e7(p.lon),
            })
            .collect(),
    }
}

/// The confirmation, if any, in an audit row.
fn confirmation(audited: &mut Value, site: &str, confirmed: Option<&Confirmation>) {
    audited["confirmed"] = confirmed.is_some().into();
    if let Some(confirmed) = confirmed {
        audited["guard_site"] = site.into();
        audited["vehicle_name"] = confirmed.vehicle_name.as_str().into();
        audited["reason"] = confirmed.reason.as_str().into();
    }
}

/// How the operation ended, in an audit row: `done`, `blocked` by the gate, or `failed`, with the
/// error and what the vehicle may hold.
fn ended(audited: &mut Value, result: Result<(), &OnboardError>, done: &str) {
    match result {
        Ok(()) => audited["outcome"] = done.into(),
        Err(error) => {
            audited["outcome"] = if error.blocked() { "blocked" } else { "failed" }.into();
            audited["error"] = error.code().into();
            audited["onboard"] = onboard_name(error.onboard()).into();
        }
    }
}

/// An audit row on its own. A failure to write it is logged: the operation already happened.
async fn audit(store: &Store, actor: Actor, kind: EventKind, target: String, audited: Value) {
    let written = store
        .write(Durability::Critical, move |tx| {
            record_audit(tx, &actor, kind, &target, &audited).map_err(StoreError::from)
        })
        .await;
    if let Err(error) = written {
        tracing::error!(%error, "onboard fence operation not audited");
    }
}

fn target(sysid: Sysid) -> String {
    format!("/vehicles/{}/onboard-fence", sysid.get())
}

pub(crate) fn onboard_name(onboard: Onboard) -> &'static str {
    match onboard {
        Onboard::Untouched => "untouched",
        Onboard::Unknown => "unknown",
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

async fn load(store: &Store, sysid: Sysid) -> Result<Option<OnboardRecord>, StoreError> {
    let row = store
        .read(move |conn| {
            conn.query_row(
                "SELECT fences_json, set_hash, action, verified_at, verified_by
                 FROM onboard_fence_records WHERE sysid = ?1",
                [sysid.get()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(StoreError::from)
        })
        .await?;
    let Some((fences, set_hash, action, verified_at_ms, verified_by)) = row else {
        return Ok(None);
    };
    let parsed = (|| {
        let fences: Vec<String> = serde_json::from_str(&fences).ok()?;
        Some(OnboardRecord {
            sysid,
            fences: fences
                .iter()
                .map(|name| FenceName::new(name))
                .collect::<Option<_>>()?,
            set_hash: SetHash::parse(&set_hash)?,
            action: BreachAction::parse(&action)?,
            verified_at_ms,
            verified_by,
        })
    })();
    if parsed.is_none() {
        // A row this code did not write vouches for nothing.
        tracing::error!(
            sysid = sysid.get(),
            "unreadable onboard fence record ignored"
        );
    }
    Ok(parsed)
}

async fn save<F>(store: &Store, record: OnboardRecord, also: F) -> Result<(), StoreError>
where
    F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
{
    let fences: Value = record
        .fences
        .iter()
        .map(|name| Value::from(name.as_str()))
        .collect();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO onboard_fence_records
                     (sysid, fences_json, set_hash, action, verified_at, verified_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (sysid) DO UPDATE SET
                     fences_json = excluded.fences_json,
                     set_hash = excluded.set_hash,
                     action = excluded.action,
                     verified_at = excluded.verified_at,
                     verified_by = excluded.verified_by",
                (
                    record.sysid.get(),
                    fences.to_string(),
                    record.set_hash.hex(),
                    record.action.as_str(),
                    record.verified_at_ms,
                    &record.verified_by,
                ),
            )?;
            also(tx)?;
            Ok::<_, StoreError>(())
        })
        .await
}

async fn forget<F>(store: &Store, sysid: Sysid, also: F) -> Result<(), StoreError>
where
    F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
{
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "DELETE FROM onboard_fence_records WHERE sysid = ?1",
                [sysid.get()],
            )?;
            also(tx)?;
            Ok::<_, StoreError>(())
        })
        .await
}
