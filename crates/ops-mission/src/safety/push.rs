//! The write phase: acknowledgements, parameters, rally points, the onboard fence, then everything
//! read back and compared. Nothing is rolled back; pushing again writes only what still differs.

use std::collections::BTreeSet;
use std::sync::Arc;

use ops_api::{
    ArmedGuard, GuardDecision, GuardScope, GuardSite, Onboard, ParamName, Sysid, SysidSet,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_mavlink::{FirmwareBuild, ParamValue};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use super::{
    AckWarning, ConfirmLinkLoss, CurrentLinkLoss, EffectiveSafety, FenceFault, FenceHash,
    FirmwareName, LinkLossChoice, OperatorChoice, ParamWrite, PassCache, PortError, RallyFault,
    RawParam, ReadSet, RowOutcome, SafetyError, SafetyField, SafetyPlan, SafetyVehicle,
    SafetyWarning, Staged, Turn, judge, read_names, version_text,
};
use crate::plan::{FenceAction, RallyPoint};

/// Proof that every safety value landed and read back. Only [`push_safety`] makes one, and an
/// upload opens its mission transaction only with one.
pub struct SafetyPushed {
    applied: SafetyApplied,
}

impl SafetyPushed {
    pub fn applied(&self) -> &SafetyApplied {
        &self.applied
    }
}

/// A push made for a mission upload: the proof, and the vehicle's turn, kept until the mission
/// transaction ends so no safety-only push can slip in between (G4-09 B7). Only the upload's own
/// push makes one.
pub struct HeldPush {
    pushed: SafetyPushed,
    _turn: Turn,
}

impl HeldPush {
    pub fn pushed(&self) -> &SafetyPushed {
        &self.pushed
    }
}

/// What a push left on the vehicle, for the upload record, the verification and the response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SafetyApplied {
    pub firmware: FirmwareName,
    /// `"4.6.3"`. A push never runs without the version.
    pub firmware_version: String,
    /// The build from the AUTOPILOT_VERSION frame prepare read (R20).
    pub firmware_build: AppliedBuild,
    /// For information only: unique within one server run.
    pub link_epoch: u64,
    pub params: Vec<AppliedParam>,
    pub link_loss: AppliedLinkLoss,
    /// Names only read, with the values the judgment used. The final read-back found them
    /// unchanged.
    pub premises: Vec<RawParam>,
    pub rally: AppliedRally,
    pub fence: Option<AppliedFence>,
    /// The hash of the fence items the vehicle holds, as G2-17 hashes them: what the push judged
    /// and the read-back found. The start check compares the vehicle's fence with it (G4-37).
    pub fence_sha256: String,
    pub warnings: Vec<SafetyWarning>,
    pub verified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedParam {
    pub name: String,
    pub fields: BTreeSet<SafetyField>,
    pub previous: ExactValue,
    pub value: ExactValue,
    pub wrote: bool,
    pub compared: Compared,
}

/// A parameter value written exactly (`"i4537"`, or `"f"` and the float32 bits in hex) and as a
/// number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ExactValue {
    pub exact: String,
    pub value: f64,
}

/// The part of a value the read-back and the start check compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Compared {
    Whole,
    /// The bits the push owns and the bits it recorded without owning.
    Bits {
        owned: u32,
        recorded: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedLinkLoss {
    pub choice: LinkLossChoice,
    pub confirm: Option<ConfirmLinkLoss>,
    /// The vehicle's link-loss values as read before the push, decoded.
    pub vehicle: CurrentLinkLoss,
}

/// `flight_sw_version` whole and `flight_custom_version` as hex, its bytes in the order sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedBuild {
    pub sw_version: u32,
    pub custom_version: String,
}

impl From<FirmwareBuild> for AppliedBuild {
    fn from(build: FirmwareBuild) -> AppliedBuild {
        AppliedBuild {
            sw_version: build.sw_version,
            custom_version: build
                .custom_version
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedRally {
    pub previous: Vec<RallyPoint>,
    pub value: Vec<RallyPoint>,
    pub wrote: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppliedFence {
    pub names: Vec<String>,
    pub action: FenceAction,
    pub wrote: bool,
}

/// A push that stopped: why, how far each item got, and what the vehicle may hold.
#[derive(Debug, Clone, PartialEq)]
pub struct SafetyFailure {
    pub error: SafetyError,
    pub progress: Vec<ItemOutcome>,
    pub onboard: OnboardChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnboardChange {
    Untouched,
    Changed,
    Unknown,
}

/// One parameter name, `rally` or `fence`, and how far it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ItemOutcome {
    pub item: String,
    pub outcome: ItemState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Written,
    Unchanged,
    Failed,
    NotAttempted,
}

impl ExactValue {
    pub fn of(value: ParamValue) -> ExactValue {
        match value {
            ParamValue::Int(int) => ExactValue {
                exact: format!("i{int}"),
                value: int as f64,
            },
            ParamValue::Real(real) => ExactValue {
                exact: format!("f{:08x}", real.to_bits()),
                value: f64::from(real),
            },
        }
    }

    /// The value written exactly, back. `None` for text no push wrote.
    pub fn parse(&self) -> Option<ParamValue> {
        let (kind, digits) = self.exact.split_at_checked(1)?;
        match kind {
            "i" => digits.parse().ok().map(ParamValue::Int),
            "f" => u32::from_str_radix(digits, 16)
                .ok()
                .map(|bits| ParamValue::Real(f32::from_bits(bits))),
            _ => None,
        }
    }
}

/// Integers exactly, reals by their float32 bits.
pub(crate) fn same(a: ParamValue, b: ParamValue) -> bool {
    match (a, b) {
        (ParamValue::Int(a), ParamValue::Int(b)) => a == b,
        (ParamValue::Real(a), ParamValue::Real(b)) => a.to_bits() == b.to_bits(),
        _ => false,
    }
}

/// `landed` with the bits recorded for `name` as prepare judged them: the read-back holds the
/// owned bits to what the write left and the recorded bits to the judgment.
fn with_judged_record(staged: &Staged, name: &ParamName, landed: ParamValue) -> ParamValue {
    let Some(judge::Recorded::Bits(bits)) = staged.recorded.get(name) else {
        return landed;
    };
    match (landed, staged.judged.value(name.as_str())) {
        (ParamValue::Int(landed), Some(ParamValue::Int(judged))) => {
            let bits = i64::from(*bits);
            ParamValue::Int((landed & !bits) | (judged & bits))
        }
        _ => landed,
    }
}

/// Rally points as the vehicle stores them: degE7 and float32 metres. A point read back never
/// equals the plan's f64 exactly.
pub(crate) fn same_rally(a: &[RallyPoint], b: &[RallyPoint]) -> bool {
    let wire = |point: &RallyPoint| {
        (
            (point.at.lat_deg * 1e7).round() as i64,
            (point.at.lon_deg * 1e7).round() as i64,
            (point.alt_m as f32).to_bits(),
        )
    };
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| wire(a) == wire(b))
}

impl Compared {
    /// Whether `read` matches `expected` in the compared part.
    pub(crate) fn matches(self, expected: ParamValue, read: ParamValue) -> bool {
        match (self, expected, read) {
            (Compared::Whole, _, _) => same(expected, read),
            (Compared::Bits { owned, recorded }, ParamValue::Int(a), ParamValue::Int(b)) => {
                let mask = i64::from(owned | recorded);
                a & mask == b & mask
            }
            (Compared::Bits { .. }, _, _) => false,
        }
    }
}

impl DomainError for SafetyFailure {
    fn code(&self) -> &'static str {
        self.error.code()
    }

    fn status(&self) -> axum::http::StatusCode {
        self.error.status()
    }

    fn params(&self) -> Params {
        let mut params = self.error.params();
        params.insert("progress".to_owned(), json!(self.progress));
        params.insert("onboard".to_owned(), json!(self.onboard));
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

const PUSH: EventKind = EventKind::setting("ops.mission.safety_push");

/// Writes `plan`. Each actual write passes the guard right before it; the final read-back must
/// match what was written and what the judgment read. Success replaces the vehicle's verified
/// record. Runs to its end even when the caller goes away, so a push never stops between a write
/// and its audit row.
pub async fn push_safety(
    vehicle: Arc<dyn SafetyVehicle>,
    guard: ArmedGuard,
    store: Store,
    cache: PassCache,
    plan: SafetyPlan,
    acks: Vec<AckWarning>,
    actor: Actor,
) -> Result<SafetyPushed, SafetyFailure> {
    let (pushed, turn) = spawn_push(vehicle, guard, store, cache, plan, acks, actor).await;
    drop(turn);
    pushed
}

/// [`push_safety`] for a mission upload: on success the vehicle's turn stays with the proof until
/// the mission transaction ends.
pub(crate) async fn push_for_upload(
    vehicle: Arc<dyn SafetyVehicle>,
    guard: ArmedGuard,
    store: Store,
    cache: PassCache,
    plan: SafetyPlan,
    acks: Vec<AckWarning>,
    actor: Actor,
) -> Result<HeldPush, SafetyFailure> {
    let (pushed, turn) = spawn_push(vehicle, guard, store, cache, plan, acks, actor).await;
    pushed.map(|pushed| HeldPush {
        pushed,
        _turn: turn,
    })
}

async fn spawn_push(
    vehicle: Arc<dyn SafetyVehicle>,
    guard: ArmedGuard,
    store: Store,
    cache: PassCache,
    plan: SafetyPlan,
    acks: Vec<AckWarning>,
    actor: Actor,
) -> (Result<SafetyPushed, SafetyFailure>, Turn) {
    let push =
        async move { run_push(vehicle.as_ref(), &guard, &store, &cache, plan, &acks, actor).await };
    tokio::spawn(push)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

async fn run_push(
    vehicle: &dyn SafetyVehicle,
    guard: &ArmedGuard,
    store: &Store,
    cache: &PassCache,
    plan: SafetyPlan,
    acks: &[AckWarning],
    actor: Actor,
) -> (Result<SafetyPushed, SafetyFailure>, Turn) {
    let SafetyPlan {
        effective,
        warnings,
        fences: _,
        fences_settled,
        staged,
        choice,
        turn,
    } = plan;
    let result: Result<SafetyPushed, SafetyFailure> = async {
        let mut push = Push::new(&staged, &effective);
        check_acks(&warnings, acks, fences_settled).map_err(|error| push.fail(error))?;
        let sysid = staged.sysid;
        let audit = Audit {
            store,
            actor: actor.clone(),
            sysid,
            choice: &choice,
            acks,
        };
        if push.writes_anything() {
            if let GuardDecision::Blocked(blockers) = guard_check(guard, sysid) {
                return Err(push.fail(SafetyError::MaintenanceBlocked { blockers }));
            }
            cache.forget(sysid);
            if let Err(error) = audit.start(&push).await {
                return Err(push.fail(error));
            }
            push.started = true;
        }
        let outcome = push.run(vehicle, guard, actor).await;
        let result = match outcome {
            Ok(()) => push.read_back(vehicle).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(fence) => {
                let applied = push.applied(&choice, warnings, &fence);
                cache.forget(sysid);
                audit
                    .finish(&push, Some(&applied))
                    .await
                    .map(|()| SafetyPushed { applied })
                    .map_err(|error| push.fail(error))
            }
            Err(error) => {
                let failure = push.fail(error);
                if (push.started || choice.confirm().is_some())
                    && let Err(error) = audit.finish(&push, None).await
                {
                    tracing::error!(
                        ?error,
                        sysid = sysid.get(),
                        "safety push failure not audited"
                    );
                }
                Err(failure)
            }
        }
    }
    .await;
    (result, turn)
}

/// `fences_settled`: the fence judgment dropped `rtl_fence_not_judged`, so its acknowledgement,
/// given for the warning the preview showed, is not unexpected.
fn check_acks(
    warnings: &[SafetyWarning],
    acks: &[AckWarning],
    fences_settled: bool,
) -> Result<(), SafetyError> {
    let required: BTreeSet<AckWarning> = warnings.iter().filter_map(SafetyWarning::ack).collect();
    let given: BTreeSet<AckWarning> = acks.iter().copied().collect();
    let missing: Vec<AckWarning> = required.difference(&given).copied().collect();
    if !missing.is_empty() {
        return Err(SafetyError::WarningAckRequired { warnings: missing });
    }
    let stale: Vec<AckWarning> = given
        .difference(&required)
        .copied()
        .filter(|ack| !(fences_settled && *ack == AckWarning::RtlFenceNotJudged))
        .collect();
    if !stale.is_empty() {
        return Err(SafetyError::WarningAckUnexpected { warnings: stale });
    }
    Ok(())
}

fn guard_check(guard: &ArmedGuard, sysid: Sysid) -> GuardDecision {
    guard.check(
        GuardSite::MissionSafetyPush,
        &GuardScope::Vehicles(SysidSet::one(sysid)),
    )
}

/// One parameter row as the push carries it.
struct Row {
    write: ParamWrite,
    /// What the row leaves on the vehicle.
    wanted: ParamValue,
    state: ItemState,
    previous: ParamValue,
    /// What the vehicle holds after the row, once known.
    landed: Option<ParamValue>,
    sends: u8,
}

/// A stage that is not a parameter: rally points or the onboard fence.
#[derive(Clone, Copy)]
struct Stage {
    needed: bool,
    state: ItemState,
}

/// The push as it goes.
struct Push<'a> {
    staged: &'a Staged,
    effective: &'a EffectiveSafety,
    rows: Vec<Row>,
    rally: Stage,
    fence: Stage,
    onboard: OnboardChange,
    /// The start row was written and the record cleared.
    started: bool,
    /// The sealed names as the final read-back found them, once every stage verified.
    sealed: ReadSet,
}

impl<'a> Push<'a> {
    fn new(staged: &'a Staged, effective: &'a EffectiveSafety) -> Push<'a> {
        let mut rows: Vec<Row> = staged
            .rows
            .iter()
            .filter_map(|write| {
                let judged = staged.judged.value(write.name.as_str())?;
                let wanted = staged.landed(write, judged).unwrap_or(judged);
                let equal = same(wanted, judged);
                Some(Row {
                    write: write.clone(),
                    wanted,
                    state: if equal {
                        ItemState::Unchanged
                    } else {
                        ItemState::NotAttempted
                    },
                    previous: judged,
                    landed: equal.then_some(judged),
                    sends: 0,
                })
            })
            .collect();
        // Rows the vehicle already holds come first in the progress, so everything after the
        // row a push stopped at was not attempted.
        rows.sort_by_key(|row| row.state != ItemState::Unchanged);
        let rally_needed = !same_rally(&effective.rally, &staged.rally_previous);
        let fence_needed = staged.fence.as_ref().is_some_and(|fence| !fence.held);
        Push {
            staged,
            effective,
            rows,
            rally: Stage {
                needed: rally_needed,
                state: if rally_needed {
                    ItemState::NotAttempted
                } else {
                    ItemState::Unchanged
                },
            },
            fence: Stage {
                needed: fence_needed,
                state: if fence_needed {
                    ItemState::NotAttempted
                } else {
                    ItemState::Unchanged
                },
            },
            onboard: OnboardChange::Untouched,
            started: false,
            sealed: ReadSet::default(),
        }
    }

    fn writes_anything(&self) -> bool {
        self.rally.needed
            || self.fence.needed
            || self
                .rows
                .iter()
                .any(|row| row.state == ItemState::NotAttempted)
    }

    fn progress(&self) -> Vec<ItemOutcome> {
        let mut progress: Vec<ItemOutcome> = self
            .rows
            .iter()
            .map(|row| ItemOutcome {
                item: row.write.name.as_str().to_owned(),
                outcome: row.state,
            })
            .collect();
        progress.push(ItemOutcome {
            item: "rally".to_owned(),
            outcome: self.rally.state,
        });
        if self.staged.fence.is_some() {
            progress.push(ItemOutcome {
                item: "fence".to_owned(),
                outcome: self.fence.state,
            });
        }
        progress
    }

    fn fail(&self, error: SafetyError) -> SafetyFailure {
        SafetyFailure {
            error,
            progress: self.progress(),
            onboard: self.onboard,
        }
    }

    fn changed(&mut self) {
        if self.onboard == OnboardChange::Untouched {
            self.onboard = OnboardChange::Changed;
        }
    }

    /// Parameters, rally points, then the onboard fence. Stops at the first that does not land.
    async fn run(
        &mut self,
        vehicle: &dyn SafetyVehicle,
        guard: &ArmedGuard,
        actor: Actor,
    ) -> Result<(), SafetyError> {
        self.write_params(vehicle).await?;
        let sysid = self.staged.sysid;
        if self.rally.needed {
            if let GuardDecision::Blocked(blockers) = guard_check(guard, sysid) {
                return Err(SafetyError::MaintenanceBlocked { blockers });
            }
            let uploaded = vehicle
                .upload_rally(sysid, self.effective.rally.clone())
                .await;
            self.rally.state = if uploaded.is_ok() {
                ItemState::Written
            } else {
                ItemState::Failed
            };
            match uploaded {
                Ok(()) => self.changed(),
                Err(fault) => {
                    self.after_transfer(match &fault {
                        RallyFault::Transfer(error) => error.onboard(),
                        RallyFault::Decode(_) | RallyFault::NotVerified => Onboard::Unknown,
                    });
                    return Err(SafetyError::RallyFailed(fault));
                }
            }
        }
        if let (true, Some(fence)) = (self.fence.needed, &self.staged.fence) {
            if let GuardDecision::Blocked(blockers) = guard_check(guard, sysid) {
                return Err(SafetyError::MaintenanceBlocked { blockers });
            }
            let uploaded = vehicle
                .upload_fence(sysid, fence.names.clone(), fence.action, actor)
                .await;
            self.fence.state = if uploaded.is_ok() {
                ItemState::Written
            } else {
                ItemState::Failed
            };
            match uploaded {
                Ok(()) => self.changed(),
                Err(FenceFault::Blocked(blockers)) => {
                    self.fence.state = ItemState::NotAttempted;
                    return Err(SafetyError::MaintenanceBlocked { blockers });
                }
                Err(fault) => {
                    if let FenceFault::Transfer(error) = &fault {
                        self.after_transfer(error.onboard());
                    }
                    return Err(SafetyError::FenceFailed(fault));
                }
            }
        }
        Ok(())
    }

    /// What a failed transfer leaves: a vehicle already changed stays changed.
    fn after_transfer(&mut self, onboard: Onboard) {
        if self.onboard == OnboardChange::Untouched && onboard == Onboard::Unknown {
            self.onboard = OnboardChange::Unknown;
        }
    }

    async fn write_params(&mut self, vehicle: &dyn SafetyVehicle) -> Result<(), SafetyError> {
        let pending: Vec<usize> = (0..self.rows.len())
            .filter(|i| self.rows[*i].state == ItemState::NotAttempted)
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let writes = pending
            .iter()
            .map(|i| self.rows[*i].write.clone())
            .collect();
        let outcomes = vehicle
            .write_params(self.staged.sysid, self.staged.epoch, writes)
            .await
            .map_err(SafetyError::from)?;
        let mut stopped = None;
        for (i, outcome) in pending.into_iter().zip(outcomes) {
            let row = &mut self.rows[i];
            match outcome {
                RowOutcome::Unchanged(value) => {
                    row.state = ItemState::Unchanged;
                    row.previous = value;
                    row.landed = Some(value);
                }
                RowOutcome::Written {
                    previous,
                    read,
                    sends,
                } => {
                    row.state = ItemState::Written;
                    row.previous = previous;
                    row.landed = Some(read);
                    row.sends = sends;
                    if self.onboard == OnboardChange::Untouched {
                        self.onboard = OnboardChange::Changed;
                    }
                }
                RowOutcome::Rejected { previous, read } => {
                    row.state = ItemState::Failed;
                    row.previous = previous;
                    let wanted = self
                        .staged
                        .landed(&row.write, previous)
                        .unwrap_or(row.wanted);
                    if !same(read, previous) && self.onboard == OnboardChange::Untouched {
                        self.onboard = OnboardChange::Changed;
                    }
                    stopped.get_or_insert(SafetyError::NotVerified {
                        item: row.write.name.as_str().to_owned(),
                        wanted: ExactValue::of(wanted),
                        read: Some(ExactValue::of(read)),
                    });
                }
                RowOutcome::Unknown { previous } => {
                    row.state = ItemState::Failed;
                    row.previous = previous;
                    self.onboard = OnboardChange::Unknown;
                    stopped.get_or_insert(SafetyError::Unconfirmed {
                        item: row.write.name.as_str().to_owned(),
                    });
                }
                RowOutcome::Refused(error) => {
                    row.state = match error {
                        PortError::Blocked(_) => ItemState::NotAttempted,
                        _ => ItemState::Failed,
                    };
                    if error == PortError::EpochChanged {
                        self.onboard = OnboardChange::Unknown;
                    }
                    stopped.get_or_insert(SafetyError::from(error));
                }
                RowOutcome::NotAttempted => {}
            }
        }
        if stopped.is_none() {
            stopped = self.recorded_changed();
        }
        stopped.map_or(Ok(()), Err)
    }

    /// A written row whose recorded bits the vehicle no longer held as prepare judged them when
    /// the parameter stage read it fresh. The judgment, and the warnings shown for it, no longer
    /// hold, so the operator prepares again.
    fn recorded_changed(&self) -> Option<SafetyError> {
        self.rows.iter().find_map(|row| {
            let name = &row.write.name;
            let judged = self.staged.judged.value(name.as_str())?;
            let compared = match self.staged.recorded.get(name)? {
                judge::Recorded::Whole => Compared::Whole,
                judge::Recorded::Bits(bits) => Compared::Bits {
                    owned: 0,
                    recorded: *bits,
                },
            };
            (!compared.matches(judged, row.previous)).then(|| SafetyError::NotVerified {
                item: name.as_str().to_owned(),
                wanted: ExactValue::of(judged),
                read: Some(ExactValue::of(row.landed.unwrap_or(row.previous))),
            })
        })
    }

    /// Every name, the rally points and the fence read again and compared: written names with
    /// what landed, premises and recorded names with what the judgment read, the fence with what
    /// was judged. The names a stage writes are kept as read once the rally points and the fence
    /// verified. Gives the hash of the fence items the vehicle holds.
    async fn read_back(&mut self, vehicle: &dyn SafetyVehicle) -> Result<FenceHash, SafetyError> {
        let staged = self.staged;
        let sysid = staged.sysid;
        let mut expected: Vec<(ParamName, ParamValue, Compared)> = self
            .rows
            .iter()
            .map(|row| {
                let compared = staged.compared(Some(&row.write), &row.write.name);
                let landed = row.landed.unwrap_or(row.wanted);
                (
                    row.write.name.clone(),
                    with_judged_record(staged, &row.write.name, landed),
                    compared,
                )
            })
            .collect();
        for name in staged.recorded.keys() {
            if self.rows.iter().all(|row| &row.write.name != name)
                && let Some(judged) = staged.judged.value(name.as_str())
            {
                let compared = match (staged.compared(None, name), staged.sealed.get(name)) {
                    (Compared::Bits { owned, recorded }, Some(judge::Recorded::Bits(sealed))) => {
                        Compared::Bits {
                            owned,
                            recorded: recorded & !sealed,
                        }
                    }
                    (compared, _) => compared,
                };
                expected.push((name.clone(), judged, compared));
            }
        }
        for name in &staged.premises {
            if let Some(judged) = staged.judged.value(name.as_str()) {
                expected.push((name.clone(), judged, Compared::Whole));
            }
        }
        let mut names: Vec<ParamName> = expected.iter().map(|(name, ..)| name.clone()).collect();
        for name in staged.sealed.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        let read = read_names(vehicle, sysid, &names, None)
            .await
            .map_err(SafetyError::ReadFailed)?;
        for (name, wanted, compared) in &expected {
            let got = read.0.get(name).copied();
            if !got.is_some_and(|got| compared.matches(*wanted, got)) {
                return Err(SafetyError::NotVerified {
                    item: name.as_str().to_owned(),
                    wanted: ExactValue::of(*wanted),
                    read: got.map(ExactValue::of),
                });
            }
        }
        let rally = vehicle
            .download_rally(sysid)
            .await
            .map_err(SafetyError::RallyUnreadable)?;
        if !same_rally(&rally, &self.effective.rally) {
            return Err(SafetyError::RallyFailed(RallyFault::NotVerified));
        }
        let fence = match &staged.fence {
            Some(fence) => {
                let holds = vehicle
                    .fence_holds(sysid, fence.judged.clone(), fence.action)
                    .await
                    .map_err(SafetyError::FenceFailed)?;
                if !holds {
                    return Err(SafetyError::FenceFailed(FenceFault::NotVerified));
                }
                fence.judged.clone()
            }
            None => {
                let held = vehicle
                    .download_fence(sysid)
                    .await
                    .map_err(|error| SafetyError::FenceFailed(FenceFault::Transfer(error)))?;
                if staged
                    .fence_judged
                    .as_ref()
                    .is_some_and(|judged| *judged != held.hash)
                {
                    return Err(SafetyError::FenceFailed(FenceFault::NotVerified));
                }
                held.hash
            }
        };
        self.sealed = ReadSet(
            read.0
                .into_iter()
                .filter(|(name, _)| staged.sealed.contains_key(name))
                .collect(),
        );
        Ok(fence)
    }

    fn applied(
        &self,
        choice: &OperatorChoice,
        warnings: Vec<SafetyWarning>,
        fence: &FenceHash,
    ) -> SafetyApplied {
        let staged = self.staged;
        let mut params: Vec<AppliedParam> = staged
            .rows
            .iter()
            .filter_map(|write| self.rows.iter().find(|row| row.write.name == write.name))
            .map(|row| AppliedParam {
                name: row.write.name.as_str().to_owned(),
                fields: row.write.fields.clone(),
                previous: ExactValue::of(row.previous),
                value: ExactValue::of(row.landed.unwrap_or(row.wanted)),
                wrote: row.state == ItemState::Written,
                compared: staged.compared(Some(&row.write), &row.write.name),
            })
            .collect();
        for name in staged.recorded.keys() {
            if self.rows.iter().any(|row| &row.write.name == name) {
                continue;
            }
            let Some(judged) = staged.judged.value(name.as_str()) else {
                continue;
            };
            let fields =
                if super::link_loss::link_loss_names(staged.firmware).contains(&name.as_str()) {
                    BTreeSet::from([SafetyField::GcsLinkLoss])
                } else {
                    BTreeSet::new()
                };
            let value = self.sealed.0.get(name).copied().unwrap_or(judged);
            params.push(AppliedParam {
                name: name.as_str().to_owned(),
                fields,
                previous: ExactValue::of(judged),
                value: ExactValue::of(value),
                wrote: false,
                compared: staged.compared(None, name),
            });
        }
        SafetyApplied {
            firmware: FirmwareName::of(staged.firmware),
            firmware_version: version_text(staged.version),
            firmware_build: AppliedBuild::from(staged.build),
            link_epoch: staged.epoch.get(),
            params,
            link_loss: AppliedLinkLoss {
                choice: choice.choice(),
                confirm: choice.confirm(),
                vehicle: staged.vehicle_link_loss.clone(),
            },
            premises: staged
                .premises
                .iter()
                .filter_map(|name| {
                    Some(RawParam::of(
                        name.as_str(),
                        staged.judged.value(name.as_str())?,
                    ))
                })
                .chain(
                    staged
                        .sealed
                        .iter()
                        .filter(|(_, part)| **part == judge::Recorded::Whole)
                        .filter_map(|(name, _)| {
                            Some(RawParam::of(name.as_str(), *self.sealed.0.get(name)?))
                        }),
                )
                .collect(),
            rally: AppliedRally {
                previous: staged.rally_previous.clone(),
                value: self.effective.rally.clone(),
                wrote: self.rally.state == ItemState::Written,
            },
            fence: staged.fence.as_ref().map(|fence| AppliedFence {
                names: fence
                    .names
                    .iter()
                    .map(|name| name.as_str().to_owned())
                    .collect(),
                action: fence.action,
                wrote: self.fence.state == ItemState::Written,
            }),
            fence_sha256: fence.as_str().to_owned(),
            warnings,
            verified_at_ms: unix_ms(),
        }
    }

    /// The audit row's items: every parameter, the rally points and the fence.
    fn items(&self) -> Vec<serde_json::Value> {
        let mut items: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                json!({
                    "item": row.write.name.as_str(),
                    "previous": ExactValue::of(row.previous),
                    "wanted": ExactValue::of(row.wanted),
                    "read": row.landed.map(ExactValue::of),
                    "outcome": row.state,
                    "sends": row.sends,
                })
            })
            .collect();
        items.push(json!({ "item": "rally", "outcome": self.rally.state }));
        if self.staged.fence.is_some() {
            items.push(json!({ "item": "fence", "outcome": self.fence.state }));
        }
        items
    }

    fn wrote(&self) -> bool {
        self.onboard != OnboardChange::Untouched
    }
}

/// The push's audit rows and the verification record.
struct Audit<'a> {
    store: &'a Store,
    actor: Actor,
    sysid: Sysid,
    choice: &'a OperatorChoice,
    acks: &'a [AckWarning],
}

impl Audit<'_> {
    fn params(&self, phase: &str, outcome: &str, push: &Push<'_>) -> serde_json::Value {
        json!({
            "sysid": self.sysid.get(),
            "phase": phase,
            "outcome": outcome,
            "link_loss": { "choice": self.choice.choice(), "confirm": self.choice.confirm() },
            "acks": self.acks,
            "wrote": push.wrote(),
            "items": push.items(),
        })
    }

    /// Before the first write: the record goes and the start row is written, durably.
    async fn start(&self, push: &Push<'_>) -> Result<(), SafetyError> {
        let sysid = i64::from(self.sysid.get());
        let actor = self.actor.clone();
        let target = target(self.sysid);
        let params = self.params("start", "started", push);
        self.store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "DELETE FROM mission_safety_verified WHERE sysid = ?1",
                    [sysid],
                )
                .map_err(StoreError::from)?;
                record_audit(tx, &actor, PUSH, &target, &params).map_err(StoreError::from)
            })
            .await
            .map_err(|_| SafetyError::Storage)
    }

    /// The end row, and on success the new record in the same transaction.
    async fn finish(
        &self,
        push: &Push<'_>,
        applied: Option<&SafetyApplied>,
    ) -> Result<(), SafetyError> {
        let sysid = i64::from(self.sysid.get());
        let actor = self.actor.clone();
        let target = target(self.sysid);
        let audited =
            (push.started || push.wrote() || self.choice.confirm().is_some()).then(|| {
                self.params(
                    "end",
                    if applied.is_some() {
                        "verified"
                    } else {
                        "failed"
                    },
                    push,
                )
            });
        let record = match applied {
            Some(applied) => Some((
                applied.firmware.as_str(),
                applied.firmware_version.clone(),
                applied.link_epoch as i64,
                serde_json::to_string(applied).map_err(|_| SafetyError::Storage)?,
                applied.verified_at_ms,
            )),
            None => None,
        };
        self.store
            .write(Durability::Critical, move |tx| {
                if let Some((firmware, version, epoch, json, at)) = &record {
                    tx.execute(
                        "DELETE FROM mission_safety_verified WHERE sysid = ?1",
                        [sysid],
                    )
                    .map_err(StoreError::from)?;
                    tx.execute(
                        "INSERT INTO mission_safety_verified \
                         (sysid, firmware, firmware_version, link_epoch, applied_json, verified_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![sysid, firmware, version, epoch, json, at],
                    )
                    .map_err(StoreError::from)?;
                }
                if let Some(audited) = &audited {
                    record_audit(tx, &actor, PUSH, &target, audited).map_err(StoreError::from)?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .map_err(|_| SafetyError::Storage)
    }
}

fn target(sysid: Sysid) -> String {
    format!("/vehicles/{}/mission/safety", sysid.get())
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}
