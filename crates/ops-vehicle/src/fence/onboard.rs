//! Onboard fences (spec OPS-17): registered fences uploaded to a flight controller, which then
//! enforces them itself with the breach action the operator chose.
//!
//! A vehicle has a record only while the GCS last saw it hold exactly what the record says. The
//! record goes before anything is sent, and comes back only once the fence was read back from the
//! vehicle, its hash matched the planned one, and the enable parameters read back as set. A
//! transfer that fails or stops halfway, or a read-back that differs, leaves no record.
//!
//! The hash covers each fence item as the flight controller stores it: the vertex command, the
//! vertex count in param1, and latitude and longitude as int32 degrees × 1e7, in item order.
//! The other MISSION_ITEM_INT fields carry nothing a fence vertex means, and PX4 rewrites the frame.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ops_api::{
    ArmedGuard, BlockReason, FenceKind, FenceName, Firmware, GuardDecision, GuardScope, GuardSite,
    LinkControl, MissionError, MissionTransfer, Onboard, ParamError, ParamName, ParamReading,
    Profile, Sysid, SysidSet, VehicleClass, VehicleStates,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, DomainError, EventKind, record_audit};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd};
use simi_mavlink::{FencePolygon, ParamValue, Vertex, WireItem, fence_codec};
use simi_store::rusqlite::{self, OptionalExtension, Transaction};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::watch;

use super::{Fence, Fences};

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

    fn parse(hex: &str) -> Option<Self> {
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
    /// Only multicopters on ArduPilot or PX4 take an onboard fence here.
    UnsupportedVehicle,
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
    StorageUnavailable,
}

impl OnboardError {
    /// What the vehicle may hold after the failure.
    pub fn onboard(&self) -> Onboard {
        match self {
            Self::Transfer(error) => error.onboard(),
            Self::Param { onboard, .. } => *onboard,
            Self::NotVerified { .. } => Onboard::Unknown,
            _ => Onboard::Untouched,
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
    fences: watch::Receiver<Fences>,
    store: Store,
    names: VehicleNames,
    busy: Mutex<BTreeSet<Sysid>>,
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

fn lock(busy: &Mutex<BTreeSet<Sysid>>) -> std::sync::MutexGuard<'_, BTreeSet<Sysid>> {
    busy.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OnboardFences {
    /// `store` must have [`super::MIGRATIONS`] applied. `names` names vehicles in confirmations.
    pub fn new(
        transfer: Arc<dyn MissionTransfer>,
        link: Arc<dyn LinkControl>,
        states: Arc<dyn VehicleStates>,
        guard: ArmedGuard,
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
                fences,
                store,
                names,
                busy: Mutex::default(),
            }),
        }
    }

    /// The vehicle's record, if the GCS verified what it holds.
    pub async fn record(&self, sysid: Sysid) -> Result<Option<OnboardRecord>, OnboardError> {
        Ok(load(&self.inner.store, sysid).await?)
    }

    /// Uploads the named fences with `action`, turns the fence on, reads it all back, and records
    /// it only when the read-back matches. Runs to its end even if the caller goes away, so a
    /// transfer is never cut between the items and the parameters.
    pub async fn upload(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
        action: BreachAction,
        actor: Actor,
    ) -> Result<Uploaded, OnboardError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move { inner.upload(sysid, names, action, actor).await }).await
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
        actor: Actor,
    ) -> Result<Uploaded, OnboardError> {
        let firmware = self.firmware(sysid)?;
        if names.is_empty() {
            return Err(OnboardError::NoFences);
        }
        let names: BTreeSet<FenceName> = names.into_iter().collect();
        let polygons = self.polygons(sysid, &names)?;
        let planned = fence_codec::encode(&polygons).map_err(MissionError::Codec)?;
        let expected = SetHash::planned(&planned);
        let _turn = self.turn(sysid)?;
        forget(&self.store, sysid, |_| Ok(())).await?;

        let attempt = async {
            self.transfer.upload_fence(sysid, polygons).await?;
            self.enable(firmware, sysid, action).await?;
            let readback = self.read_back(firmware, sysid).await?;
            if !readback.holds(expected, action) {
                return Err(OnboardError::NotVerified { expected, readback });
            }
            Ok(())
        };
        let fences: Vec<FenceName> = names.into_iter().collect();
        let mut audited = json!({
            "fences": fences.iter().map(FenceName::as_str).collect::<Vec<_>>(),
            "action": action.as_str(),
            "set_hash": expected.hex(),
        });
        let target = target(sysid);
        if let Err(error) = attempt.await {
            if error.onboard() == Onboard::Untouched {
                return Err(error);
            }
            audited["outcome"] = error.code().into();
            audited["onboard"] = onboard_name(error.onboard()).into();
            let written = self
                .store
                .write(Durability::Critical, move |tx| {
                    record_audit(tx, &actor, UPLOAD, &target, &audited).map_err(StoreError::from)
                })
                .await;
            if let Err(audit_error) = written {
                tracing::error!(%audit_error, "failed onboard fence upload not audited");
            }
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
        audited["outcome"] = "verified".into();
        save(&self.store, record.clone(), move |tx| {
            record_audit(tx, &actor, UPLOAD, &target, &audited)
        })
        .await?;
        Ok(Uploaded {
            record,
            vertices: planned.len(),
        })
    }

    async fn verify(&self, sysid: Sysid, actor: Actor) -> Result<Verification, OnboardError> {
        let firmware = self.firmware(sysid)?;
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
        let confirmed = match self.blocked(sysid) {
            None => None,
            Some(reason) => {
                let vehicle_name = (self.names)(sysid);
                if confirm != Some(vehicle_name.as_str()) {
                    return Err(OnboardError::ConfirmRequired {
                        vehicle_name,
                        reason,
                    });
                }
                Some((vehicle_name, reason))
            }
        };
        let _turn = self.turn(sysid)?;
        let mut audited = json!({ "confirmed": confirmed.is_some() });
        if let Some((vehicle_name, reason)) = &confirmed {
            audited["guard_site"] = "onboard_fence_clear".into();
            audited["vehicle_name"] = vehicle_name.as_str().into();
            audited["reason"] = block_reason_name(*reason).into();
        }
        let target = target(sysid);
        forget(&self.store, sysid, move |tx| {
            record_audit(tx, &actor, CLEAR, &target, &audited)
        })
        .await?;
        // A vehicle that was clear may have armed since; it then needs the confirmation too.
        let recheck = || match (&confirmed, self.blocked(sysid)) {
            (None, Some(reason)) => Err(OnboardError::ConfirmRequired {
                vehicle_name: (self.names)(sysid),
                reason,
            }),
            _ => Ok(()),
        };
        if firmware == Firmware::ArduPilot {
            // Off first: FENCE_ENABLE=1 with no polygon fails ArduPilot's pre-arm check.
            recheck()?;
            self.set(sysid, "FENCE_ENABLE", |_| 0, ParamStep::Disable)
                .await?;
        }
        recheck()?;
        self.transfer.clear_fence(sysid).await?;
        Ok(())
    }

    fn firmware(&self, sysid: Sysid) -> Result<Firmware, OnboardError> {
        let snapshot = self
            .states
            .snapshot(sysid)
            .ok_or(OnboardError::UnknownVehicle)?;
        match snapshot.profile {
            Profile::Unresolved => Err(OnboardError::ProfileUnresolved),
            Profile::Resolved {
                firmware,
                class: VehicleClass::Multicopter,
            } => Ok(firmware),
            Profile::Resolved { .. } => Err(OnboardError::UnsupportedVehicle),
        }
    }

    fn blocked(&self, sysid: Sysid) -> Option<BlockReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.guard.check(GuardSite::OnboardFenceClear, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => blockers.first().map(|blocker| blocker.reason),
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

    /// The named fences as polygons, by name. Each must exist and apply to `sysid`.
    fn polygons(
        &self,
        sysid: Sysid,
        names: &BTreeSet<FenceName>,
    ) -> Result<Vec<FencePolygon>, OnboardError> {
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
                Ok(polygon(fence))
            })
            .collect()
    }

    /// The hash the named fences would upload as now: `Some(None)` when they no longer can.
    fn registry_hash(&self, sysid: Sysid, names: &[FenceName]) -> Option<Option<SetHash>> {
        let names: BTreeSet<FenceName> = names.iter().cloned().collect();
        match self.polygons(sysid, &names) {
            Err(OnboardError::RegistryUnread) => None,
            Err(_) => Some(None),
            Ok(polygons) => Some(
                fence_codec::encode(&polygons)
                    .ok()
                    .map(|planned| SetHash::planned(&planned)),
            ),
        }
    }

    /// Turns the uploaded polygons on with `action`. `FENCE_ENABLE` goes last, so the vehicle
    /// enforces nothing half set up. `FENCE_TYPE` only gains the polygon bit: the operator's
    /// altitude and circle fences stay as they were.
    async fn enable(
        &self,
        firmware: Firmware,
        sysid: Sysid,
        action: BreachAction,
    ) -> Result<(), OnboardError> {
        let value = action.param(firmware);
        match firmware {
            Firmware::ArduPilot => {
                self.set(
                    sysid,
                    "FENCE_TYPE",
                    |old| old | POLYGON_BIT,
                    ParamStep::Enable,
                )
                .await?;
                self.set(sysid, "FENCE_ACTION", |_| value, ParamStep::Enable)
                    .await?;
                self.set(sysid, "FENCE_ENABLE", |_| 1, ParamStep::Enable)
                    .await
            }
            Firmware::Px4 => {
                self.set(sysid, "GF_ACTION", |_| value, ParamStep::Enable)
                    .await
            }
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
    async fn set(
        &self,
        sysid: Sysid,
        name: &'static str,
        change: impl FnOnce(i64) -> i64,
        step: ParamStep,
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

fn target(sysid: Sysid) -> String {
    format!("/vehicles/{}/onboard-fence", sysid.get())
}

pub(crate) fn onboard_name(onboard: Onboard) -> &'static str {
    match onboard {
        Onboard::Untouched => "untouched",
        Onboard::Unknown => "unknown",
    }
}

pub(crate) fn block_reason_name(reason: BlockReason) -> &'static str {
    match reason {
        BlockReason::Armed => "armed",
        BlockReason::ArmedUnknown => "armed_unknown",
        BlockReason::Stale => "stale",
        BlockReason::LinkLost => "link_lost",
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
