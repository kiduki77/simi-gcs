//! The software start, `POST /rollouts` with `kind: software` (DEP-22), and the compatibility
//! table, `GET /software/compat` (DEP-21).
//!
//! A start is all or nothing, judged now: every target is asked afresh and judged before any
//! row is written, and the rollout and all its jobs go in one transaction with the busy check.
//! There is no schedule, so the judgement never ages before the first send (appendix C-4).

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use ops_api::{BlockReason, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{Actor, ApiError, AuditOutcome, DomainError, Params};
use simi_store::StoreError;
use simi_wire::contract::{self, Contract, ContractVerdict};
use utoipa::ToSchema;

use super::{
    KIND, SoftwareObserved, SoftwarePayload, SoftwareUpdates, SoftwareVehicle, is_downgrade,
    newest, update_available,
};
use crate::engine::StartError;
use crate::kinds::ai_model::{AiRolloutJob, AiRolloutStarted};
use crate::model::{JobState, NewRollout, RolloutPolicy, Strategy, Target, TransferTarget};
use crate::software_library::{
    self, DroneRelease, Point, ReleaseRow, SoftwareVerdict, actor_name, bundle_path,
};
use crate::transfer::{Artifact, TransferRoute};
use crate::{store, trust};

/// A drone software update of `targets`, sent one vehicle at a time by default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SoftwareRolloutStart {
    /// `software`.
    pub kind: String,
    pub version: String,
    pub targets: Vec<u8>,
    /// Lets a target that runs a newer version go back to this one.
    #[serde(default)]
    pub allow_downgrade: bool,
    /// `one_by_one` (default), `canary` or `manual_batches`.
    #[serde(default = "one_by_one")]
    #[schema(value_type = Object)]
    pub strategy: Strategy,
    #[serde(default)]
    pub max_failures: u32,
}

fn one_by_one() -> Strategy {
    Strategy::OneByOne
}

/// Why a target cannot be updated now. The first that applies, in the order listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    NotRegistered,
    NotPaired,
    Simulated,
    AgentUnreachable,
    AgentTooOld,
    CapabilityUnreadable,
    ContractMismatch,
    TransferUnavailable,
    VehicleBusy,
    AlreadyCurrent,
    DowngradeUnconfirmed,
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

impl From<BlockReason> for Refusal {
    fn from(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => Self::Armed,
            BlockReason::ArmedUnknown => Self::ArmedUnknown,
            BlockReason::Stale => Self::Stale,
            BlockReason::LinkLost => Self::LinkLost,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct RefusedTarget {
    sysid: u8,
    reason: Refusal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartRefusal {
    InvalidRequest,
    UnknownKind,
    NoTargets,
    InvalidTargets,
    InvalidStrategy,
    UnknownRelease,
    BundleIncompatible { verdict: SoftwareVerdict },
    SignerUntrusted,
    BundleMissing,
    TargetsRefused { targets: Vec<RefusedTarget> },
    VehicleBusy { sysids: Vec<u8> },
    FactsUnavailable,
    Storage,
}

impl DomainError for StartRefusal {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_rollout_request",
            Self::UnknownKind => "unknown_rollout_kind",
            Self::NoTargets => "no_targets",
            Self::InvalidTargets => "invalid_targets",
            Self::InvalidStrategy => "invalid_strategy",
            Self::UnknownRelease => "unknown_release",
            Self::BundleIncompatible { .. } => "bundle_incompatible",
            Self::SignerUntrusted => "release_signer_untrusted",
            Self::BundleMissing => "bundle_missing",
            Self::TargetsRefused { .. } => "targets_refused",
            Self::VehicleBusy { .. } => "vehicle_busy",
            Self::FactsUnavailable => "facts_unavailable",
            Self::Storage => "release_store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::InvalidRequest
            | Self::UnknownKind
            | Self::NoTargets
            | Self::InvalidTargets
            | Self::InvalidStrategy => StatusCode::UNPROCESSABLE_ENTITY,
            Self::UnknownRelease => StatusCode::NOT_FOUND,
            Self::BundleIncompatible { .. }
            | Self::SignerUntrusted
            | Self::BundleMissing
            | Self::TargetsRefused { .. }
            | Self::VehicleBusy { .. } => StatusCode::CONFLICT,
            Self::FactsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            Self::BundleIncompatible { verdict } => json!({ "verdict": verdict }),
            Self::TargetsRefused { targets } => json!({ "targets": targets }),
            Self::VehicleBusy { sysids } => json!({ "sysids": sysids }),
            _ => return Params::new(),
        };
        match value {
            Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_software_bundle_changed",
            "vehicle_software_targets_refused",
            "software_update_service_start_update_bundle_incompatible",
            "software_update_service_start_update_bundle_missing",
            "software_update_service_start_update_bundle_missing_2",
            "software_update_service_start_update_no_targets",
            "software_update_service_start_update_targets_refused",
            "app_judge_unknown_release",
        ]
    }
}

impl From<StoreError> for StartRefusal {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "software start store failed");
        StartRefusal::Storage
    }
}

/// `POST /rollouts` named a `kind` no start serves.
pub(crate) fn unknown_kind() -> ApiError {
    StartRefusal::UnknownKind.into()
}

fn checked_targets(ids: &[u8]) -> Result<Vec<Sysid>, StartRefusal> {
    if ids.is_empty() {
        return Err(StartRefusal::NoTargets);
    }
    let mut targets: Vec<Sysid> = Vec::with_capacity(ids.len());
    for &id in ids {
        let sysid = Sysid::new(id).ok_or(StartRefusal::InvalidTargets)?;
        if targets.contains(&sysid) {
            return Err(StartRefusal::InvalidTargets);
        }
        targets.push(sysid);
    }
    Ok(targets)
}

/// One vehicle at a time, never on a schedule.
fn policy(start: &SoftwareRolloutStart, targets: usize) -> Result<RolloutPolicy, StartRefusal> {
    let fits = match start.strategy {
        Strategy::OneByOne | Strategy::ManualBatches { .. } => true,
        Strategy::Canary { size, .. } => size.get() as usize <= targets,
        Strategy::AllAtOnce => false,
    };
    if !fits {
        return Err(StartRefusal::InvalidStrategy);
    }
    Ok(RolloutPolicy {
        strategy: start.strategy,
        max_concurrent: NonZeroU32::MIN,
        max_failures: start.max_failures,
        scheduled_at: None,
    })
}

impl SoftwareUpdates {
    async fn release_row(&self, version: &str) -> Result<Option<ReleaseRow>, StartRefusal> {
        let version = version.to_owned();
        Ok(self
            .parts
            .store
            .read(move |conn| software_library::release(conn, &version))
            .await?)
    }

    /// Why `vehicle` cannot get `version` now, if it cannot. The guard is the last check.
    fn judge(
        &self,
        vehicle: Option<&SoftwareVehicle>,
        busy: bool,
        version: &str,
        allow_downgrade: bool,
    ) -> Option<Refusal> {
        let Some(vehicle) = vehicle else {
            return Some(Refusal::NotRegistered);
        };
        if !vehicle.paired {
            return Some(Refusal::NotPaired);
        }
        if matches!(vehicle.transfer, TransferTarget::Sim { .. }) {
            return Some(Refusal::Simulated);
        }
        let report = match &vehicle.observed {
            SoftwareObserved::Unanswered => return Some(Refusal::AgentUnreachable),
            SoftwareObserved::TooOld { .. } => return Some(Refusal::AgentTooOld),
            SoftwareObserved::Unreadable { .. } => return Some(Refusal::CapabilityUnreadable),
            SoftwareObserved::Seen { report, .. } => report,
        };
        if !report.deploys_software() {
            return Some(Refusal::AgentTooOld);
        }
        if let ContractVerdict::Mismatch(_) =
            contract::verdict(report.contracts.as_ref(), &[Contract::ErrorEnvelope])
        {
            return Some(Refusal::ContractMismatch);
        }
        if self.parts.transfer.base_url_for(vehicle.transfer).is_none() {
            return Some(Refusal::TransferUnavailable);
        }
        if busy {
            return Some(Refusal::VehicleBusy);
        }
        let current = report.software_version.as_deref();
        if current == Some(version) {
            return Some(Refusal::AlreadyCurrent);
        }
        if is_downgrade(version, current) && !allow_downgrade {
            return Some(Refusal::DowngradeUnconfirmed);
        }
        let scope = GuardScope::Vehicles(SysidSet::one(vehicle.sysid));
        match self.parts.guard.check(GuardSite::Ota, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => Some(
                blockers
                    .first()
                    .map_or(BlockReason::ArmedUnknown, |blocker| blocker.reason)
                    .into(),
            ),
        }
    }

    /// The release as a start may send it: known, compatible, signed by a key still trusted,
    /// with its file on disk.
    async fn sendable(&self, version: &str) -> Result<ReleaseRow, StartRefusal> {
        let row = self
            .release_row(version)
            .await?
            .ok_or(StartRefusal::UnknownRelease)?;
        let verdict = row.verdict();
        if verdict != ContractVerdict::Compatible {
            return Err(StartRefusal::BundleIncompatible {
                verdict: SoftwareVerdict::of(&verdict),
            });
        }
        let trusted = self.parts.store.read(trust::trusted).await?;
        if !trusted.still_trusts(&row.key_id, &row.key_fingerprint) {
            return Err(StartRefusal::SignerUntrusted);
        }
        if !bundle_path(&self.parts.dir, &row.bundle_sha256).is_file() {
            return Err(StartRefusal::BundleMissing);
        }
        Ok(row)
    }

    /// Every target asked afresh and judged; the refused ones in target order.
    async fn refusals(
        &self,
        targets: &[Sysid],
        start: &SoftwareRolloutStart,
    ) -> Result<Vec<RefusedTarget>, StartRefusal> {
        let vehicles: BTreeMap<Sysid, SoftwareVehicle> = self
            .parts
            .facts
            .ask(targets.to_vec())
            .await
            .map_err(|_| StartRefusal::FactsUnavailable)?
            .into_iter()
            .map(|vehicle| (vehicle.sysid, vehicle))
            .collect();
        let asked = targets.to_vec();
        let busy = self
            .parts
            .store
            .read(move |conn| store::busy(conn, &asked))
            .await?;
        Ok(targets
            .iter()
            .filter_map(|sysid| {
                let reason = self.judge(
                    vehicles.get(sysid),
                    busy.contains(sysid),
                    &start.version,
                    start.allow_downgrade,
                )?;
                Some(RefusedTarget {
                    sysid: sysid.get(),
                    reason,
                })
            })
            .collect())
    }

    /// Refuses a retry of `version` to `sysid` with the answer a start of it would get. The
    /// vehicle's busy check is the engine's, in the retry's own transaction. A retry carries no
    /// `allow_downgrade`, so it never goes back past what the vehicle runs.
    pub(crate) async fn retry_refusal(&self, version: &str, sysid: Sysid) -> Result<(), ApiError> {
        self.sendable(version).await?;
        let vehicle = self
            .parts
            .facts
            .ask(vec![sysid])
            .await
            .map_err(|_| StartRefusal::FactsUnavailable)?
            .into_iter()
            .find(|vehicle| vehicle.sysid == sysid);
        match self.judge(vehicle.as_ref(), false, version, false) {
            None => Ok(()),
            Some(reason) => Err(StartRefusal::TargetsRefused {
                targets: vec![RefusedTarget {
                    sysid: sysid.get(),
                    reason,
                }],
            }
            .into()),
        }
    }

    /// Inserts the rollout under the library lock, so a prune never deletes the bundle of a job
    /// being inserted.
    async fn insert(
        &self,
        actor: &Actor,
        targets: &[Sysid],
        policy: RolloutPolicy,
        judged: &ReleaseRow,
    ) -> Result<crate::model::RolloutId, StartRefusal> {
        let _library = self.library.lock.lock().await;
        let row = self
            .release_row(&judged.version)
            .await?
            .filter(|row| row.bundle_sha256 == judged.bundle_sha256)
            .ok_or(StartRefusal::UnknownRelease)?;
        let path = bundle_path(&self.parts.dir, &row.bundle_sha256);
        if !path.is_file() {
            return Err(StartRefusal::BundleMissing);
        }
        software_library::point(
            &self.parts.seams,
            Point::StartChecked {
                version: row.version.clone(),
            },
        )
        .await;
        let payload = serde_json::to_value(SoftwarePayload {
            version: row.version.clone(),
            build_sha: row.build_sha.clone(),
            bundle_sha256: row.bundle_sha256.clone(),
            bundle_size: row.bundle_size,
        })
        .expect("a payload serializes");
        let artifact = Artifact {
            route: TransferRoute::SoftwareBundle,
            name: row.bundle_sha256.clone(),
            sha256: row.bundle_sha256.clone(),
            size: row.bundle_size,
            path,
        };
        let new = NewRollout {
            kind: KIND.to_owned(),
            policy,
            targets: targets
                .iter()
                .map(|&sysid| Target {
                    sysid,
                    transfer: TransferTarget::Real,
                    payload: payload.clone(),
                    artifacts: vec![artifact.clone()],
                })
                .collect(),
            created_by: actor_name(actor),
        };
        self.parts
            .engine
            .start(new)
            .await
            .map_err(|error| match error {
                StartError::VehicleBusy(sysids) => StartRefusal::VehicleBusy {
                    sysids: sysids.iter().map(|sysid| sysid.get()).collect(),
                },
                StartError::NoTargets => StartRefusal::NoTargets,
                StartError::DuplicateVehicle(_) => StartRefusal::InvalidTargets,
                StartError::Artifact { name, error } => {
                    tracing::error!(name, ?error, "a release bundle does not match its sha256");
                    StartRefusal::BundleMissing
                }
                StartError::UnknownKind | StartError::Storage => StartRefusal::Storage,
            })
    }

    /// Starts `start` now, or refuses it whole.
    pub(crate) async fn start(
        &self,
        actor: &Actor,
        body: Value,
    ) -> Result<(StatusCode, Extension<AuditOutcome>, Json<AiRolloutStarted>), ApiError> {
        let start: SoftwareRolloutStart =
            serde_json::from_value(body).map_err(|_| StartRefusal::InvalidRequest)?;
        let targets = checked_targets(&start.targets)?;
        let policy = policy(&start, targets.len())?;
        let release = self.sendable(&start.version).await?;
        let refused = self.refusals(&targets, &start).await?;
        if !refused.is_empty() {
            return Err(StartRefusal::TargetsRefused { targets: refused }.into());
        }
        let id = self.insert(actor, &targets, policy, &release).await?;
        let view = self
            .parts
            .engine
            .rollout(&id)
            .await
            .map_err(|_| StartRefusal::Storage)?
            .ok_or(StartRefusal::Storage)?;
        let jobs: Vec<AiRolloutJob> = view
            .jobs
            .iter()
            .map(|job| AiRolloutJob {
                job_id: job.id.as_str().to_owned(),
                sysid: job.sysid.get(),
                wave: job.wave,
            })
            .collect();
        let sysids: Vec<u8> = jobs.iter().map(|job| job.sysid).collect();
        let outcome = json!({
            "rollout_id": id.as_str(),
            "kind": KIND,
            "version": release.version,
            "sysids": sysids,
            "allow_downgrade": start.allow_downgrade,
        });
        let Value::Object(outcome) = outcome else {
            unreachable!("an object literal")
        };
        Ok((
            StatusCode::CREATED,
            Extension(AuditOutcome(outcome)),
            Json(AiRolloutStarted {
                rollout_id: id.as_str().to_owned(),
                jobs,
            }),
        ))
    }
}

/// A vehicle's newest software job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SoftwareUpdateView {
    pub rollout_id: String,
    pub job_id: String,
    pub state: JobState,
    pub word: Option<String>,
    pub reason: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleSoftware {
    pub sysid: u8,
    pub name: Option<String>,
    /// `real` or `sim`, from the registry.
    pub origin: String,
    /// `never`, `too_old`, `unreadable` or `seen`.
    pub observed: String,
    pub observed_at: Option<i64>,
    pub software_version: Option<String>,
    pub build_sha: Option<String>,
    /// The reported rules against every rule this GCS reads.
    pub verdict: SoftwareVerdict,
    /// The agent lists `software_deploy`; unknown until it answered.
    pub software_deploy: Option<bool>,
    pub update_available: bool,
    pub update: Option<SoftwareUpdateView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SoftwareCompat {
    /// Each rule at the version this GCS writes.
    pub gcs_contracts: BTreeMap<String, u32>,
    /// The newest release whose rules this GCS reads.
    pub latest: Option<DroneRelease>,
    pub vehicles: Vec<VehicleSoftware>,
}

/// Each vehicle's newest software job.
fn newest_updates(
    conn: &simi_store::rusqlite::Connection,
) -> Result<BTreeMap<u8, SoftwareUpdateView>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT sysid, rollout_id, id, state, word, reason, json_extract(payload, '$.version')
         FROM (SELECT *, row_number() OVER (PARTITION BY sysid ORDER BY created_at DESC, id DESC)
               AS newest FROM jobs WHERE kind = ?1)
         WHERE newest = 1",
    )?;
    let rows = statement
        .query_map([KIND], |row| {
            let state: String = row.get(3)?;
            Ok((
                row.get::<_, u8>(0)?,
                SoftwareUpdateView {
                    rollout_id: row.get(1)?,
                    job_id: row.get(2)?,
                    state: JobState::parse(&state).unwrap_or(JobState::Lost),
                    word: row.get(4)?,
                    reason: row.get(5)?,
                    version: row.get(6)?,
                },
            ))
        })?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok(rows)
}

fn vehicle_row(
    vehicle: SoftwareVehicle,
    latest: Option<&DroneRelease>,
    update: Option<SoftwareUpdateView>,
) -> VehicleSoftware {
    let (observed, observed_at, report) = match vehicle.observed {
        SoftwareObserved::Unanswered => ("never", None, None),
        SoftwareObserved::TooOld { at_ms } => ("too_old", Some(at_ms), None),
        SoftwareObserved::Unreadable { at_ms } => ("unreadable", Some(at_ms), None),
        SoftwareObserved::Seen { report, at_ms } => ("seen", Some(at_ms), Some(report)),
    };
    let software_version = report
        .as_ref()
        .and_then(|report| report.software_version.clone());
    let verdict = contract::verdict(
        report.as_ref().and_then(|report| report.contracts.as_ref()),
        &Contract::ALL,
    );
    VehicleSoftware {
        sysid: vehicle.sysid.get(),
        name: vehicle.name,
        origin: match vehicle.transfer {
            TransferTarget::Real => "real",
            TransferTarget::Sim { .. } => "sim",
        }
        .to_owned(),
        observed: observed.to_owned(),
        observed_at,
        update_available: update_available(
            software_version.as_deref(),
            latest.map(|latest| latest.version.as_str()),
        ),
        software_version,
        build_sha: report.as_ref().and_then(|report| report.build_sha.clone()),
        verdict: SoftwareVerdict::of(&verdict),
        software_deploy: report.as_ref().map(super::SoftwareReport::deploys_software),
        update,
    }
}

/// Every registered vehicle's reported version next to the newest release. Reads the cache
/// only: no vehicle is asked.
#[utoipa::path(get, path = "/software/compat", responses((status = 200, body = SoftwareCompat)))]
pub(crate) async fn software_compat(
    State(software): State<SoftwareUpdates>,
) -> Result<Json<SoftwareCompat>, ApiError> {
    let releases = software_library::entries(&software)
        .await
        .map_err(StartRefusal::from)?;
    let latest = newest(
        releases
            .iter()
            .filter(|release| release.verdict.state == "compatible"),
        |release| &release.version,
    )
    .cloned();
    let vehicles = software
        .parts
        .facts
        .cached()
        .await
        .map_err(|_| StartRefusal::FactsUnavailable)?;
    let mut updates = software
        .parts
        .store
        .read(newest_updates)
        .await
        .map_err(StartRefusal::from)?;
    let vehicles = vehicles
        .into_iter()
        .map(|vehicle| {
            let update = updates.remove(&vehicle.sysid.get());
            vehicle_row(vehicle, latest.as_ref(), update)
        })
        .collect();
    Ok(Json(SoftwareCompat {
        gcs_contracts: Contract::ALL
            .iter()
            .map(|rule| (rule.name().to_owned(), rule.version().current))
            .collect(),
        latest,
        vehicles,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(strategy: Strategy) -> SoftwareRolloutStart {
        SoftwareRolloutStart {
            kind: KIND.to_owned(),
            version: "1.0.0".to_owned(),
            targets: vec![1, 2],
            allow_downgrade: false,
            strategy,
            max_failures: 0,
        }
    }

    #[test]
    fn a_software_rollout_sends_one_at_a_time_never_on_a_schedule() {
        let canary = |size| Strategy::Canary {
            size: NonZeroU32::new(size).unwrap(),
            hold_s: 0,
        };
        for strategy in [Strategy::OneByOne, canary(2)] {
            let policy = policy(&start(strategy), 2).unwrap();
            assert_eq!(policy.max_concurrent.get(), 1);
            assert_eq!(policy.scheduled_at, None);
        }
        assert_eq!(
            policy(&start(Strategy::AllAtOnce), 2),
            Err(StartRefusal::InvalidStrategy)
        );
        assert_eq!(
            policy(&start(canary(3)), 2),
            Err(StartRefusal::InvalidStrategy)
        );
    }

    #[test]
    fn targets_are_distinct_sysids() {
        assert_eq!(checked_targets(&[]), Err(StartRefusal::NoTargets));
        assert_eq!(checked_targets(&[0]), Err(StartRefusal::InvalidTargets));
        assert_eq!(checked_targets(&[3, 3]), Err(StartRefusal::InvalidTargets));
        assert_eq!(checked_targets(&[3, 1]).unwrap().len(), 2);
    }
}
