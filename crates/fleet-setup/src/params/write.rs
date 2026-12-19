//! Parameter writes (spec FLT-30). A write names a parameter of the vehicle's current list and is
//! encoded with that list's type. The list belongs to one link epoch, so a write is refused once
//! the fleet shows another epoch, and a write that crossed an epoch change is reported as not
//! confirmed. Each write passes `ArmedGuard` right before it is sent (spec appendix B, refuse, no
//! override), the parameter is then read back, and only that item of the list takes the value
//! read.
//!
//! A value outside the descriptions' recommended range needs its own confirmation. A batch is
//! planned first: its digest covers the list it was planned on and every row's old and new
//! value, so it applies only what the operator saw. A batch stops at its first failure and keeps
//! the old values, which a revert writes back in the same epoch.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ops_api::{
    ArmedGuard, BlockReason, GuardDecision, GuardScope, GuardSite, LinkEpoch, LinkUnavailable,
    ParamError, ParamName, ParamReading, Sysid, SysidSet,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, DomainError, EventKind, record_audit};
use simi_mavlink::{Firmware, ParamConvention, ParamEncodeError, ParamType, ParamValue};
use simi_store::{Durability, Store, StoreError};
use tokio::time::Instant;

use super::fetch::{Current, NoCurrentList, ParamList, Params};
use super::metadata::{self, MetadataSupport, ParamMeta};

/// The most rows one batch may change.
pub const MAX_BATCH_ROWS: usize = 256;
/// How many batches stay revertible. Older ones are forgotten first.
const KEPT_BATCHES: usize = 64;

const WRITE: EventKind = EventKind::setting("fleet.params.write");
const BATCH: EventKind = EventKind::setting("fleet.params.batch");
const REVERT: EventKind = EventKind::setting("fleet.params.batch_revert");

/// Writes parameters. Clones share one writer.
#[derive(Clone)]
pub struct ParamWrites {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    params: Params,
    guard: ArmedGuard,
    pub(crate) store: Store,
    /// Vehicles with a write, batch, revert or ESC calibration under way.
    busy: Mutex<BTreeSet<Sysid>>,
    batches: Mutex<Batches>,
}

#[derive(Default)]
struct Batches {
    next_id: u64,
    kept: VecDeque<Batch>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where a value stands against the descriptions' recommended range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeCheck {
    /// Inside the range, or the descriptions give none.
    Within,
    Outside {
        min: Option<f64>,
        max: Option<f64>,
    },
    /// The descriptions give a minimum above the maximum, so no value can be judged inside.
    Unjudgeable {
        min: f64,
        max: f64,
    },
}

impl RangeCheck {
    pub fn of(meta: Option<&ParamMeta>, value: f64) -> RangeCheck {
        let Some(meta) = meta else {
            return RangeCheck::Within;
        };
        match (meta.min, meta.max) {
            (Some(min), Some(max)) if min > max => RangeCheck::Unjudgeable { min, max },
            (min, max) => {
                let below = min.is_some_and(|min| value < min);
                let above = max.is_some_and(|max| value > max);
                if below || above {
                    RangeCheck::Outside { min, max }
                } else {
                    RangeCheck::Within
                }
            }
        }
    }

    fn needs_confirmation(self) -> bool {
        self != RangeCheck::Within
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RangeCheck::Within => "within",
            RangeCheck::Outside { .. } => "outside",
            RangeCheck::Unjudgeable { .. } => "unjudgeable",
        }
    }

    fn audited(self) -> Value {
        match self {
            RangeCheck::Within => json!({ "state": "within" }),
            RangeCheck::Outside { min, max } => {
                json!({ "state": "outside", "min": min, "max": max })
            }
            RangeCheck::Unjudgeable { min, max } => {
                json!({ "state": "unjudgeable", "min": min, "max": max })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidValue {
    NotFinite,
    NotInteger,
    OutOfTypeRange,
    NotRepresentable,
}

impl InvalidValue {
    pub fn as_str(self) -> &'static str {
        match self {
            InvalidValue::NotFinite => "not_finite",
            InvalidValue::NotInteger => "not_integer",
            InvalidValue::OutOfTypeRange => "out_of_type_range",
            InvalidValue::NotRepresentable => "not_representable",
        }
    }
}

impl From<ParamEncodeError> for InvalidValue {
    fn from(error: ParamEncodeError) -> Self {
        match error {
            ParamEncodeError::NotFinite => InvalidValue::NotFinite,
            ParamEncodeError::NotInteger => InvalidValue::NotInteger,
            ParamEncodeError::OutOfRange => InvalidValue::OutOfTypeRange,
            ParamEncodeError::NotRepresentable => InvalidValue::NotRepresentable,
        }
    }
}

/// Why a write, batch, revert or ESC calibration did not happen, or did not end as asked.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteError {
    UnknownVehicle,
    /// No list in the vehicle's current connection yet.
    NotLoaded,
    /// A fetch is replacing the list.
    ListBusy,
    /// The list the value was chosen from is no longer the vehicle's list.
    ListChanged,
    /// The batch was written in an earlier connection of the vehicle.
    EpochChanged,
    UnknownParam(String),
    InvalidValue {
        name: ParamName,
        reason: InvalidValue,
    },
    OutOfRange {
        name: ParamName,
        range: RangeCheck,
    },
    /// Spec appendix B.
    Blocked(BlockReason),
    Busy,
    Link(LinkUnavailable),
    /// The vehicle holds `value` instead of the value written.
    Rejected {
        name: ParamName,
        value: ParamValue,
    },
    /// The write was sent, and nothing says what the vehicle holds now.
    Unconfirmed(ParamName),
    NoChanges,
    TooManyChanges,
    DuplicateParam(ParamName),
    /// Batches write only on a firmware series the descriptions were verified for.
    MetadataUnverified(MetadataSupport),
    PlanDigestMismatch,
    BatchNotFound,
}

impl From<NoCurrentList> for WriteError {
    fn from(reason: NoCurrentList) -> Self {
        match reason {
            NoCurrentList::UnknownVehicle => WriteError::UnknownVehicle,
            NoCurrentList::NotLoaded => WriteError::NotLoaded,
            NoCurrentList::Fetching => WriteError::ListBusy,
        }
    }
}

/// How a write that was sent ended, judged by reading the parameter back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Landed {
    Written(ParamValue),
    /// The vehicle holds another value than the one written.
    Rejected(ParamValue),
    Unknown,
}

impl Landed {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Landed::Written(_) => "written",
            Landed::Rejected(_) => "rejected",
            Landed::Unknown => "unknown",
        }
    }

    pub(crate) fn read(self) -> Option<ParamValue> {
        match self {
            Landed::Written(value) | Landed::Rejected(value) => Some(value),
            Landed::Unknown => None,
        }
    }

    pub(crate) fn into_result(self, name: &ParamName) -> Result<ParamValue, WriteError> {
        match self {
            Landed::Written(value) => Ok(value),
            Landed::Rejected(value) => Err(WriteError::Rejected {
                name: name.clone(),
                value,
            }),
            Landed::Unknown => Err(WriteError::Unconfirmed(name.clone())),
        }
    }
}

/// One parameter of one list, ready to be written.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub sysid: Sysid,
    pub epoch: LinkEpoch,
    pub name: ParamName,
    pub ty: ParamType,
    pub previous: ParamValue,
}

impl Target {
    pub(crate) fn of(
        sysid: Sysid,
        current: &Current,
        name: &ParamName,
    ) -> Result<Target, WriteError> {
        let param = current
            .list
            .params
            .get(name)
            .ok_or_else(|| WriteError::UnknownParam(name.as_str().to_owned()))?;
        Ok(Target {
            sysid,
            epoch: current.epoch,
            name: name.clone(),
            ty: param.ty,
            previous: param.value,
        })
    }

    /// `value` as the list's type encodes it for the vehicle's firmware.
    fn checked(&self, firmware: Firmware, value: f64) -> Result<ParamValue, WriteError> {
        ParamConvention::of(firmware)
            .encode(value, self.ty)
            .map_err(|error| WriteError::InvalidValue {
                name: self.name.clone(),
                reason: error.into(),
            })?;
        Ok(as_param_value(value, self.ty))
    }
}

fn as_param_value(value: f64, ty: ParamType) -> ParamValue {
    match ty {
        ParamType::Int(_) => ParamValue::Int(value as i64),
        ParamType::Real32 => ParamValue::Real(value as f32),
    }
}

pub(crate) fn as_f64(value: ParamValue) -> f64 {
    match value {
        ParamValue::Int(value) => value as f64,
        ParamValue::Real(value) => f64::from(value),
    }
}

/// The descriptions of `name` for the list's firmware and version.
pub(crate) fn described(list: &ParamList, name: &ParamName) -> Option<&'static ParamMeta> {
    let choice = metadata::choose(list.firmware, list.version);
    metadata::set(choice.set).parameters.get(name.as_str())
}

/// A single write that landed as asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Written {
    pub name: ParamName,
    pub ty: ParamType,
    pub previous: ParamValue,
    /// As read back.
    pub value: ParamValue,
}

/// One change a batch asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub name: ParamName,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanRow {
    pub name: ParamName,
    pub ty: ParamType,
    pub previous: ParamValue,
    pub value: ParamValue,
    pub range: RangeCheck,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// SHA-256, hex, of the list the plan was made on and its rows.
    pub digest: String,
    /// By name. Rows whose value is the vehicle's already are left out.
    pub rows: Vec<PlanRow>,
    /// The asked-for parameters that already hold the value.
    pub unchanged: Vec<ParamName>,
}

impl Plan {
    fn out_of_range(&self) -> Option<&PlanRow> {
        self.rows.iter().find(|row| row.range.needs_confirmation())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowOutcome {
    Landed(Landed),
    /// Refused before anything was sent.
    Failed(WriteError),
    NotAttempted,
}

impl RowOutcome {
    fn audited(&self) -> Value {
        match self {
            RowOutcome::Landed(landed) => json!({
                "outcome": landed.as_str(),
                "read_back": landed.read().map(as_f64),
            }),
            RowOutcome::Failed(error) => json!({ "outcome": "failed", "error": error.code() }),
            RowOutcome::NotAttempted => json!({ "outcome": "not_attempted" }),
        }
    }

    /// The vehicle may hold another value than before the batch.
    fn touched(&self) -> bool {
        matches!(self, RowOutcome::Landed(_))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchRow {
    pub name: ParamName,
    pub ty: ParamType,
    pub previous: ParamValue,
    pub value: ParamValue,
    pub outcome: RowOutcome,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    pub id: u64,
    pub sysid: Sysid,
    epoch: LinkEpoch,
    pub rows: Vec<BatchRow>,
}

impl Batch {
    /// Every row was written as asked.
    pub fn applied(&self) -> bool {
        self.rows
            .iter()
            .all(|row| matches!(row.outcome, RowOutcome::Landed(Landed::Written(_))))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RevertRow {
    pub name: ParamName,
    /// The value from before the batch.
    pub value: ParamValue,
    pub outcome: RowOutcome,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reverted {
    pub id: u64,
    pub rows: Vec<RevertRow>,
}

impl Reverted {
    /// Every row the batch touched holds its old value again, as read back.
    pub fn complete(&self) -> bool {
        self.rows.iter().all(|row| match row.outcome {
            RowOutcome::Landed(Landed::Written(_)) => true,
            RowOutcome::Landed(_) | RowOutcome::Failed(_) | RowOutcome::NotAttempted => false,
        })
    }
}

/// Holds a vehicle's turn until dropped.
pub(crate) struct Turn<'a> {
    busy: &'a Mutex<BTreeSet<Sysid>>,
    sysid: Sysid,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(self.busy).remove(&self.sysid);
    }
}

impl ParamWrites {
    /// `store` must have the audit migrations applied.
    pub fn new(params: Params, guard: ArmedGuard, store: Store) -> ParamWrites {
        ParamWrites {
            inner: Arc::new(Inner {
                params,
                guard,
                store,
                busy: Mutex::default(),
                batches: Mutex::default(),
            }),
        }
    }

    /// Writes `value` to `name` of the list `list_revision`. A value outside the
    /// recommended range needs `confirm_out_of_range`. Runs to its end even if the caller goes
    /// away, so a sent write is always read back and audited.
    pub async fn write(
        &self,
        sysid: Sysid,
        name: ParamName,
        value: f64,
        list_revision: u64,
        confirm_out_of_range: bool,
        actor: Actor,
    ) -> Result<Written, WriteError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move {
            inner
                .write(
                    sysid,
                    name,
                    value,
                    list_revision,
                    confirm_out_of_range,
                    actor,
                )
                .await
        })
        .await
    }

    /// The batch `changes` would write to the vehicle's current list.
    pub fn plan(&self, sysid: Sysid, changes: &[Change]) -> Result<Plan, WriteError> {
        self.inner.plan(sysid, changes).map(|(plan, _)| plan)
    }

    /// Writes the batch whose plan has `digest`, in name order, stopping at the first row that
    /// does not land as asked.
    pub async fn apply(
        &self,
        sysid: Sysid,
        changes: Vec<Change>,
        digest: String,
        confirm_out_of_range: bool,
        actor: Actor,
    ) -> Result<Batch, WriteError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move {
            let source = Source {
                site: GuardSite::ParamWrite,
                kind: BATCH,
                context: Map::new(),
            };
            inner
                .apply_at(
                    source,
                    sysid,
                    &changes,
                    &digest,
                    confirm_out_of_range,
                    actor,
                )
                .await
        })
        .await
    }

    /// Writes back the old value of every row the batch touched, newest first. Rows whose
    /// parameter already holds its old value are not written again, so a revert can be repeated.
    pub async fn revert(
        &self,
        sysid: Sysid,
        id: u64,
        actor: Actor,
    ) -> Result<Reverted, WriteError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move { inner.revert(sysid, id, actor).await }).await
    }
}

/// What a mission safety push asks of one parameter (G4-22).
#[derive(Debug, Clone, PartialEq)]
pub enum SafetyWanted {
    Value(f64),
    /// Only the bits of `mask` change, to those of `set`; the vehicle keeps every other bit.
    Bits {
        mask: u32,
        set: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SafetyWrite {
    pub name: ParamName,
    pub wanted: SafetyWanted,
}

/// How one row of a mission safety push ended.
#[derive(Debug, Clone, PartialEq)]
pub enum SafetyRow {
    /// Read right before the write, it already held the wanted value. Nothing was sent.
    Unchanged(ParamValue),
    /// Read back as wanted after `sends` PARAM_SETs.
    Written {
        previous: ParamValue,
        read: ParamValue,
        sends: u8,
    },
    /// The vehicle holds `read`, which is neither the wanted value nor, after the last send, a
    /// lost write.
    Rejected {
        previous: ParamValue,
        read: ParamValue,
    },
    /// Sent, and no read says what the vehicle holds.
    Unknown {
        previous: ParamValue,
    },
    /// Refused before this row was sent.
    Refused(WriteError),
    NotAttempted,
}

impl ParamWrites {
    /// Writes the rows of a mission safety push in order, under the vehicle's write turn, each
    /// read fresh right before it and passed through `GuardSite::MissionSafetyPush`. Stops at the
    /// first row that does not end written or unchanged; the rest are `NotAttempted`. Runs to its
    /// end even if the caller goes away.
    ///
    /// A fresh read that gets no answer in three tries refuses its row with
    /// `WriteError::Unconfirmed`, and one that stays refused as in flight with `WriteError::Busy`.
    pub async fn write_mission_safety(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        writes: Vec<SafetyWrite>,
    ) -> Result<Vec<SafetyRow>, WriteError> {
        let inner = Arc::clone(&self.inner);
        run_to_end(async move { inner.write_mission_safety(sysid, epoch, &writes).await }).await
    }
}

/// Tries per read of a mission safety push. Each try is one ops-link read of up to 3 s.
const SAFETY_READ_TRIES: u32 = 3;
/// PARAM_SETs one row of a mission safety push may take while the vehicle still shows the old
/// value, which means the PARAM_SET was lost.
const SAFETY_SENDS: u8 = 3;
/// The wait before a read refused as in flight is asked again. It spends no try.
const IN_FLIGHT_PAUSE: Duration = Duration::from_millis(200);
/// How long one try waits out other requests for the name. They end within ops-link's 3 s
/// parameter timeout, so a refusal after that counts as a failed try.
const IN_FLIGHT_WAIT: Duration = Duration::from_secs(3);

/// The value the vehicle would hold once `wanted` is written over `fresh`, as the firmware
/// encodes it.
fn safety_value(
    firmware: Firmware,
    fresh: &ParamReading,
    wanted: &SafetyWanted,
) -> Result<ParamValue, InvalidValue> {
    let value = match *wanted {
        SafetyWanted::Value(value) => value,
        SafetyWanted::Bits { mask, set } => {
            let ParamValue::Int(held) = fresh.value else {
                return Err(InvalidValue::NotInteger);
            };
            ((held & !i64::from(mask)) | i64::from(set)) as f64
        }
    };
    let convention = ParamConvention::of(firmware);
    let wire = convention.encode(value, fresh.ty)?;
    Ok(convention.decode(wire, fresh.ty))
}

pub(crate) async fn run_to_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, WriteError>> + Send + 'static,
) -> Result<T, WriteError> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

impl Inner {
    pub(crate) fn params(&self) -> &Params {
        &self.params
    }

    pub(crate) fn turn(&self, sysid: Sysid) -> Result<Turn<'_>, WriteError> {
        if !lock(&self.busy).insert(sysid) {
            return Err(WriteError::Busy);
        }
        Ok(Turn {
            busy: &self.busy,
            sysid,
        })
    }

    /// Checks the guard and the epoch right before the write, sends it, and reads the parameter
    /// back. `Err` only when nothing was sent. `site` must be a literal at every caller, or come
    /// from a [`Source`] built with one, so each place that writes names its appendix B site.
    pub(crate) async fn land(
        &self,
        site: GuardSite,
        target: &Target,
        value: ParamValue,
    ) -> Result<Landed, WriteError> {
        self.still_current(target.sysid, target.epoch)?;
        let scope = GuardScope::Vehicles(SysidSet::one(target.sysid));
        if let GuardDecision::Blocked(blockers) = self.guard.check(site, &scope) {
            let reason = blockers
                .first()
                .map_or(BlockReason::ArmedUnknown, |blocker| blocker.reason);
            return Err(WriteError::Blocked(reason));
        }
        let link = self.params.link();
        let written = link
            .write_param(target.sysid, target.name.clone(), as_f64(value), target.ty)
            .await;
        if let Err(error) = &written
            && let Some(refusal) = not_sent(error, &target.name)
        {
            return Err(refusal);
        }
        let read = link.read_param(target.sysid, target.name.clone()).await;
        let Ok(reading) = read else {
            return Ok(Landed::Unknown);
        };
        if self.still_current(target.sysid, target.epoch).is_err() {
            return Ok(Landed::Unknown);
        }
        self.params.note_value(target.sysid, target.epoch, &reading);
        Ok(if same(reading.value, value) {
            Landed::Written(reading.value)
        } else {
            Landed::Rejected(reading.value)
        })
    }

    /// The fleet still shows `epoch`, the epoch the value was read in.
    fn still_current(&self, sysid: Sysid, epoch: LinkEpoch) -> Result<(), WriteError> {
        let vehicle = self
            .params
            .states()
            .snapshot(sysid)
            .ok_or(WriteError::UnknownVehicle)?;
        if vehicle.link_epoch == epoch {
            Ok(())
        } else {
            Err(WriteError::EpochChanged)
        }
    }

    async fn write_mission_safety(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        writes: &[SafetyWrite],
    ) -> Result<Vec<SafetyRow>, WriteError> {
        let current = self.params.current(sysid)?;
        if current.epoch != epoch {
            return Err(WriteError::EpochChanged);
        }
        let _turn = self.turn(sysid)?;
        let mut rows = Vec::with_capacity(writes.len());
        let mut stopped = false;
        for write in writes {
            let row = if stopped {
                SafetyRow::NotAttempted
            } else {
                let row = self
                    .safety_row(sysid, epoch, current.list.firmware, write)
                    .await;
                stopped = !matches!(row, SafetyRow::Written { .. } | SafetyRow::Unchanged(_));
                row
            };
            rows.push(row);
        }
        Ok(rows)
    }

    /// One row of a mission safety push. When the vehicle still shows the old value after a send,
    /// the PARAM_SET was lost, so the same value goes again, through `land` and its checks.
    async fn safety_row(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        firmware: Firmware,
        write: &SafetyWrite,
    ) -> SafetyRow {
        let fresh = match self.read_tries(sysid, epoch, &write.name).await {
            Ok(fresh) => fresh,
            Err(error) => return SafetyRow::Refused(error),
        };
        let previous = fresh.value;
        let wanted = match safety_value(firmware, &fresh, &write.wanted) {
            Ok(wanted) => wanted,
            Err(reason) => {
                return SafetyRow::Refused(WriteError::InvalidValue {
                    name: write.name.clone(),
                    reason,
                });
            }
        };
        if same(previous, wanted) {
            return SafetyRow::Unchanged(previous);
        }
        let target = Target {
            sysid,
            epoch,
            name: write.name.clone(),
            ty: fresh.ty,
            previous,
        };
        let mut read = previous;
        for sends in 1..=SAFETY_SENDS {
            let landed = match self
                .land(GuardSite::MissionSafetyPush, &target, wanted)
                .await
            {
                Ok(landed) => landed,
                Err(error) => return SafetyRow::Refused(error),
            };
            read = match landed {
                Landed::Written(read) => read,
                Landed::Rejected(read) if !same(read, previous) => read,
                Landed::Rejected(_) | Landed::Unknown => {
                    match self.read_tries(sysid, epoch, &write.name).await {
                        Ok(reading) => reading.value,
                        Err(_) => return SafetyRow::Unknown { previous },
                    }
                }
            };
            if same(read, wanted) {
                return SafetyRow::Written {
                    previous,
                    read,
                    sends,
                };
            }
            if !same(read, previous) {
                return SafetyRow::Rejected { previous, read };
            }
        }
        SafetyRow::Rejected { previous, read }
    }

    /// Reads `name` in up to [`SAFETY_READ_TRIES`] tries, and puts the value into the list. A
    /// value read once the fleet shows another epoch than `epoch` is not the vehicle's.
    async fn read_tries(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        name: &ParamName,
    ) -> Result<ParamReading, WriteError> {
        let link = self.params.link();
        let mut failure = WriteError::Unconfirmed(name.clone());
        for _ in 0..SAFETY_READ_TRIES {
            let until = Instant::now() + IN_FLIGHT_WAIT;
            let read = loop {
                match link.read_param(sysid, name.clone()).await {
                    Err(ParamError::RequestInFlight)
                        if Instant::now() + IN_FLIGHT_PAUSE <= until =>
                    {
                        tokio::time::sleep(IN_FLIGHT_PAUSE).await;
                    }
                    read => break read,
                }
            };
            match read {
                Ok(reading) => {
                    self.still_current(sysid, epoch)?;
                    self.params.note_value(sysid, epoch, &reading);
                    return Ok(reading);
                }
                Err(ParamError::NoResponse) => failure = WriteError::Unconfirmed(name.clone()),
                Err(ParamError::RequestInFlight) => failure = WriteError::Busy,
                Err(error) => {
                    return Err(
                        not_sent(&error, name).unwrap_or(WriteError::Unconfirmed(name.clone()))
                    );
                }
            }
        }
        Err(failure)
    }

    async fn write(
        &self,
        sysid: Sysid,
        name: ParamName,
        value: f64,
        list_revision: u64,
        confirm_out_of_range: bool,
        actor: Actor,
    ) -> Result<Written, WriteError> {
        let current = self.params.current(sysid)?;
        if current.list.revision != list_revision {
            return Err(WriteError::ListChanged);
        }
        let target = Target::of(sysid, &current, &name)?;
        let wanted = target.checked(current.list.firmware, value)?;
        let meta = described(&current.list, &name);
        let range = RangeCheck::of(meta, as_f64(wanted));
        if range.needs_confirmation() && !confirm_out_of_range {
            return Err(WriteError::OutOfRange { name, range });
        }
        let _turn = self.turn(sysid)?;
        let landed = match self.land(GuardSite::ParamWrite, &target, wanted).await {
            Ok(landed) => landed,
            Err(WriteError::EpochChanged) => return Err(WriteError::ListChanged),
            Err(error) => return Err(error),
        };
        let audited = json!({
            "sysid": sysid.get(),
            "name": name.as_str(),
            "previous": as_f64(target.previous),
            "value": as_f64(wanted),
            "read_back": landed.read().map(as_f64),
            "outcome": landed.as_str(),
            "range": range.audited(),
            "out_of_range_confirmed": range.needs_confirmation(),
        });
        audit(&self.store, actor, WRITE, params_target(sysid), audited).await;
        let read = landed.into_result(&name)?;
        Ok(Written {
            name,
            ty: target.ty,
            previous: target.previous,
            value: read,
        })
    }

    fn plan(&self, sysid: Sysid, changes: &[Change]) -> Result<(Plan, Current), WriteError> {
        if changes.is_empty() {
            return Err(WriteError::NoChanges);
        }
        if changes.len() > MAX_BATCH_ROWS {
            return Err(WriteError::TooManyChanges);
        }
        let current = self.params.current(sysid)?;
        let support = metadata::choose(current.list.firmware, current.list.version).support;
        if support != MetadataSupport::Supported {
            return Err(WriteError::MetadataUnverified(support));
        }
        let plan = plan_on(sysid, &current, changes)?;
        Ok((plan, current))
    }

    /// Writes the batch whose plan has `digest`, in name order, passing `ArmedGuard` at the
    /// source's site before each row and stopping at the first row that does not land as asked.
    /// The batch is kept for a revert and audited with the source's kind and context, even when
    /// its first row was refused before anything was sent.
    pub(crate) async fn apply_at(
        &self,
        source: Source,
        sysid: Sysid,
        changes: &[Change],
        digest: &str,
        confirm_out_of_range: bool,
        actor: Actor,
    ) -> Result<Batch, WriteError> {
        let (plan, current) = self.plan(sysid, changes)?;
        if plan.digest != digest {
            return Err(WriteError::PlanDigestMismatch);
        }
        if let Some(row) = plan.out_of_range()
            && !confirm_out_of_range
        {
            return Err(WriteError::OutOfRange {
                name: row.name.clone(),
                range: row.range,
            });
        }
        let _turn = self.turn(sysid)?;
        let mut rows = Vec::with_capacity(plan.rows.len());
        let mut stopped = false;
        for row in &plan.rows {
            let outcome = if stopped {
                RowOutcome::NotAttempted
            } else {
                let target = Target {
                    sysid,
                    epoch: current.epoch,
                    name: row.name.clone(),
                    ty: row.ty,
                    previous: row.previous,
                };
                let outcome = match self.land(source.site, &target, row.value).await {
                    Ok(landed) => RowOutcome::Landed(landed),
                    Err(error) => RowOutcome::Failed(error),
                };
                stopped = !matches!(outcome, RowOutcome::Landed(Landed::Written(_)));
                outcome
            };
            rows.push(BatchRow {
                name: row.name.clone(),
                ty: row.ty,
                previous: row.previous,
                value: row.value,
                outcome,
            });
        }
        let batch = {
            let mut batches = lock(&self.batches);
            batches.next_id += 1;
            let batch = Batch {
                id: batches.next_id,
                sysid,
                epoch: current.epoch,
                rows,
            };
            if batches.kept.len() == KEPT_BATCHES {
                batches.kept.pop_front();
            }
            batches.kept.push_back(batch.clone());
            batch
        };
        let mut audited = json!({
            "sysid": sysid.get(),
            "batch_id": batch.id,
            "plan_digest": plan.digest,
            "out_of_range_confirmed": plan.out_of_range().is_some(),
            "outcome": if batch.applied() { "applied" } else { "stopped" },
            "rows": batch.rows.iter().map(|row| {
                let mut audited = row.outcome.audited();
                audited["name"] = row.name.as_str().into();
                audited["previous"] = as_f64(row.previous).into();
                audited["value"] = as_f64(row.value).into();
                audited
            }).collect::<Vec<_>>(),
        });
        if let Value::Object(fields) = &mut audited {
            fields.extend(source.context);
        }
        audit(
            &self.store,
            actor,
            source.kind,
            params_target(sysid),
            audited,
        )
        .await;
        Ok(batch)
    }

    async fn revert(&self, sysid: Sysid, id: u64, actor: Actor) -> Result<Reverted, WriteError> {
        let batch = lock(&self.batches)
            .kept
            .iter()
            .find(|batch| batch.id == id && batch.sysid == sysid)
            .cloned()
            .ok_or(WriteError::BatchNotFound)?;
        let current = self.params.current(sysid)?;
        if current.epoch != batch.epoch {
            return Err(WriteError::EpochChanged);
        }
        let _turn = self.turn(sysid)?;
        let mut rows = Vec::new();
        let mut refused = None;
        for row in batch.rows.iter().rev().filter(|row| row.outcome.touched()) {
            // A row whose write went unconfirmed may hold the new value whatever the list says.
            let held = current.list.params.get(&row.name).map(|param| param.value);
            let restored = held == Some(row.previous)
                && !matches!(row.outcome, RowOutcome::Landed(Landed::Unknown));
            let outcome = if let Some(error) = &refused {
                RowOutcome::Failed(WriteError::clone(error))
            } else if restored {
                RowOutcome::Landed(Landed::Written(row.previous))
            } else {
                let target = Target {
                    sysid,
                    epoch: batch.epoch,
                    name: row.name.clone(),
                    ty: row.ty,
                    previous: held.unwrap_or(row.value),
                };
                match self
                    .land(GuardSite::ParamWrite, &target, row.previous)
                    .await
                {
                    Ok(landed) => RowOutcome::Landed(landed),
                    Err(error) => {
                        refused = Some(error.clone());
                        RowOutcome::Failed(error)
                    }
                }
            };
            rows.push(RevertRow {
                name: row.name.clone(),
                value: row.previous,
                outcome,
            });
        }
        let reverted = Reverted { id, rows };
        let audited = json!({
            "sysid": sysid.get(),
            "batch_id": id,
            "outcome": if reverted.complete() { "reverted" } else { "incomplete" },
            "rows": reverted.rows.iter().map(|row| {
                let mut audited = row.outcome.audited();
                audited["name"] = row.name.as_str().into();
                audited["value"] = as_f64(row.value).into();
                audited
            }).collect::<Vec<_>>(),
        });
        audit(&self.store, actor, REVERT, params_target(sysid), audited).await;
        Ok(reverted)
    }
}

/// Where a batch comes from: the appendix B site each of its rows passes, and the audit kind and
/// fields its audit row carries besides the rows.
pub(crate) struct Source {
    pub site: GuardSite,
    pub kind: EventKind,
    pub context: Map<String, Value>,
}

/// The batch `changes` would write to `current`, refusing only what cannot be planned: rows that
/// name no parameter of the list, the same parameter twice, or a value its type cannot hold.
pub(crate) fn plan_on(
    sysid: Sysid,
    current: &Current,
    changes: &[Change],
) -> Result<Plan, WriteError> {
    if changes.len() > MAX_BATCH_ROWS {
        return Err(WriteError::TooManyChanges);
    }
    let mut wanted: BTreeMap<&ParamName, f64> = BTreeMap::new();
    for change in changes {
        if wanted.insert(&change.name, change.value).is_some() {
            return Err(WriteError::DuplicateParam(change.name.clone()));
        }
    }
    let mut rows = Vec::new();
    let mut unchanged = Vec::new();
    for (name, value) in wanted {
        let target = Target::of(sysid, current, name)?;
        let value = target.checked(current.list.firmware, value)?;
        if value == target.previous {
            unchanged.push(name.clone());
            continue;
        }
        let meta = described(&current.list, name);
        rows.push(PlanRow {
            name: name.clone(),
            ty: target.ty,
            previous: target.previous,
            value,
            range: RangeCheck::of(meta, as_f64(value)),
        });
    }
    Ok(Plan {
        digest: digest(sysid, &current.list, &rows),
        rows,
        unchanged,
    })
}

/// The refusal when `error` means the write never left the GCS.
fn not_sent(error: &ParamError, name: &ParamName) -> Option<WriteError> {
    match error {
        ParamError::LinkUnavailable(unavailable) => Some(WriteError::Link(*unavailable)),
        ParamError::RequestInFlight => Some(WriteError::Busy),
        ParamError::ProfileUnresolved | ParamError::VehicleUnsupported { .. } => {
            Some(WriteError::UnknownVehicle)
        }
        ParamError::Encode(error) => Some(WriteError::InvalidValue {
            name: name.clone(),
            reason: (*error).into(),
        }),
        ParamError::NoResponse | ParamError::Rejected { .. } | ParamError::Incomplete { .. } => {
            None
        }
    }
}

/// Exact: an integer by value, a float32 by its bits.
fn same(read: ParamValue, wanted: ParamValue) -> bool {
    match (read, wanted) {
        (ParamValue::Real(read), ParamValue::Real(wanted)) => read.to_bits() == wanted.to_bits(),
        (read, wanted) => read == wanted,
    }
}

fn digest(sysid: Sysid, list: &ParamList, rows: &[PlanRow]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "simi-param-batch-1\n{}\n{}\n",
        sysid.get(),
        list.revision
    ));
    for row in rows {
        hasher.update(format!(
            "{}\t{:?}\t{}\t{}\t{}\n",
            row.name.as_str(),
            row.ty,
            value_text(row.previous),
            value_text(row.value),
            row.range.as_str(),
        ));
    }
    hex::encode(hasher.finalize())
}

/// Exact: an integer in decimal, a float32 by its bits.
fn value_text(value: ParamValue) -> String {
    match value {
        ParamValue::Int(value) => format!("i{value}"),
        ParamValue::Real(value) => format!("f{:08x}", value.to_bits()),
    }
}

fn params_target(sysid: Sysid) -> String {
    format!("/vehicles/{}/params", sysid.get())
}

/// An audit row on its own. A failure to write it is logged: the vehicle was already written.
pub(crate) async fn audit(
    store: &Store,
    actor: Actor,
    kind: EventKind,
    target: String,
    audited: Value,
) {
    let written = store
        .write(Durability::Critical, move |tx| {
            record_audit(tx, &actor, kind, &target, &audited).map_err(StoreError::from)
        })
        .await;
    if let Err(error) = written {
        tracing::error!(%error, kind = kind.name(), "parameter write not audited");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::metadata::SetId;

    fn meta(min: Option<f64>, max: Option<f64>) -> ParamMeta {
        ParamMeta {
            summary: None,
            description: None,
            units: None,
            min,
            max,
            increment: None,
            reboot: false,
            values: Vec::new(),
        }
    }

    #[test]
    fn a_range_judges_each_bound_it_has() {
        let both = meta(Some(20.0), Some(2000.0));
        assert_eq!(RangeCheck::of(Some(&both), 20.0), RangeCheck::Within);
        assert_eq!(RangeCheck::of(Some(&both), 2000.0), RangeCheck::Within);
        assert!(matches!(
            RangeCheck::of(Some(&both), 19.9),
            RangeCheck::Outside { .. }
        ));
        let floor = meta(Some(0.0), None);
        assert!(matches!(
            RangeCheck::of(Some(&floor), -1.0),
            RangeCheck::Outside { .. }
        ));
        assert_eq!(RangeCheck::of(Some(&floor), 1e9), RangeCheck::Within);
        assert_eq!(
            RangeCheck::of(Some(&meta(None, None)), 1e9),
            RangeCheck::Within
        );
        assert_eq!(RangeCheck::of(None, 1e9), RangeCheck::Within);
    }

    #[test]
    fn the_shipped_inverted_range_is_unjudgeable_for_every_value() {
        let set = metadata::set(SetId::parse("ardupilot-4.7").unwrap());
        let airbrake = &set.parameters["TA_GSP_AIRBRAKE"];
        assert!(airbrake.min > airbrake.max, "{airbrake:?}");
        for value in [-20.0, -10.0, -5.0, -1.0, 0.0, 20.0] {
            assert!(
                matches!(
                    RangeCheck::of(Some(airbrake), value),
                    RangeCheck::Unjudgeable { .. }
                ),
                "{value}"
            );
        }
        let inverted = set
            .parameters
            .values()
            .filter(|meta| matches!((meta.min, meta.max), (Some(min), Some(max)) if min > max))
            .count();
        assert_eq!(inverted, 1, "the source data has one inverted range");
    }
}
