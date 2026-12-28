//! The deploy wizard's routes: `POST /rollouts/preview`, `POST /rollouts`,
//! and one draft per admin and kind at `/drafts?kind=`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use ops_api::{ArmedGuard, BlockReason, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, AuditOutcome, Auth, DomainError, EventKind, HttpError,
    Params, Role, RouteSpec, Routes, record_audit,
};
use simi_store::{Durability, Store, StoreError};
use simi_wire::ai::{AiBlock, AiCapability, ApprovalState, CapabilityReport};
use utoipa::{IntoParams, ToSchema};

use super::release::{DeriveError, DerivedRelease, TMP_DIR, derive_release};
use super::{AiModelPayload, KIND, ModelGate, ModelGateError, ModelTarget};
use crate::engine::{Engine, EngineError, StartError};
use crate::kind::BoxFuture;
use crate::kinds::software::{self, SoftwareRolloutStart, SoftwareUpdates};
use crate::model::{
    Job, JobState, NewRollout, RolloutId, RolloutPolicy, Strategy, Target, TransferTarget,
};
use crate::routes::audit_by;
use crate::transfer::{Artifact, Transfer, TransferRoute, unix_ms};
use crate::{drafts, store, waves};

const DRAFT_SAVE: EventKind = EventKind::setting("fleet.draft.save");

/// The registry's format word for a package this kind deploys.
const DEPLOYABLE_FORMAT: &str = "dxmodel";
/// Bounds of `max_concurrent` (design §6).
const MAX_CONCURRENT: std::ops::RangeInclusive<u32> = 1..=16;
/// The largest draft body kept (design §6).
const MAX_DRAFT_BYTES: usize = 64 * 1024;
const MIB: u64 = 1024 * 1024;

/// What the GCS last learned of a vehicle's agent. No vehicle I/O.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentFacts {
    /// Never answered since the GCS started.
    Never,
    /// Answered with something this build cannot read.
    Unreadable,
    /// The capabilities route answered 404.
    TooOld,
    Seen {
        report: Box<CapabilityReport>,
        /// The registry's verdict for the model being previewed.
        compatibility: Compatibility,
    },
}

/// The model registry's compatibility verdict for one model on one vehicle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compatibility {
    /// The vehicle already runs this model.
    Active,
    Compatible,
    BuildRequired {
        est_s: Option<u64>,
    },
    /// The verdict's state word, such as `unavailable`.
    Incompatible {
        verdict: String,
    },
}

/// A registered vehicle as the preview judges it.
#[derive(Debug, Clone, PartialEq)]
pub struct RolloutVehicle {
    pub sysid: Sysid,
    pub name: Option<String>,
    /// From the registry's origin of the vehicle, never from its report.
    pub transfer: TransferTarget,
    /// A companion is paired in the registry.
    pub paired: bool,
    pub agent: AgentFacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactsUnavailable;

/// The registry and the cached capability reports.
pub trait RolloutFacts: Send + Sync + 'static {
    /// Every registered vehicle, judged against `model_sha256`.
    fn vehicles(
        &self,
        model_sha256: String,
    ) -> BoxFuture<'_, Result<Vec<RolloutVehicle>, FactsUnavailable>>;
}

pub struct AiRolloutParts {
    /// With [`crate::MIGRATIONS`] applied.
    pub store: Store,
    pub engine: Engine,
    pub guard: ArmedGuard,
    pub transfer: Transfer,
    pub facts: Arc<dyn RolloutFacts>,
    pub models: Arc<dyn ModelGate>,
    /// `var/deploy-releases`.
    pub releases: PathBuf,
}

#[derive(Clone)]
pub struct AiRollouts {
    parts: Arc<AiRolloutParts>,
    /// Releases derived since the GCS started, by model sha256, so a later preview of the same
    /// model reads no package.
    derived: Arc<Mutex<HashMap<String, DerivedRelease>>>,
    /// Starts `POST /rollouts` with `kind: software`.
    software: Option<SoftwareUpdates>,
}

impl AiRollouts {
    /// Empties `<releases>/tmp/`, which only a derivation the GCS stopped in can have left.
    pub fn new(parts: AiRolloutParts) -> AiRollouts {
        let tmp = parts.releases.join(TMP_DIR);
        if let Err(error) = std::fs::remove_dir_all(&tmp)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, path = %tmp.display(), "release temp files not removed");
        }
        AiRollouts {
            parts: Arc::new(parts),
            derived: Arc::new(Mutex::new(HashMap::new())),
            software: None,
        }
    }

    /// `POST /rollouts` with `kind: software` starts a drone software update through `software`.
    pub fn with_software(mut self, software: SoftwareUpdates) -> AiRollouts {
        self.software = Some(software);
        self
    }

    pub fn routes(&self) -> Routes {
        let admin = |audit, assistant| RouteSpec {
            auth: Auth::Session(Role::Admin),
            audit,
            assistant,
        };
        Routes::new()
            .route(
                simi_http::handler!(preview),
                admin(Audit::NotAudited("read only"), AssistantClass::Proposal),
            )
            .route(
                simi_http::handler!(start),
                admin(
                    Audit::Audited(EventKind::setting("fleet.rollout.start")),
                    AssistantClass::Proposal,
                ),
            )
            .route(
                simi_http::handler!(get_draft),
                admin(Audit::NotAudited("read only"), AssistantClass::Forbidden),
            )
            .route(
                simi_http::handler!(put_draft),
                admin(Audit::Audited(DRAFT_SAVE), AssistantClass::Forbidden),
            )
            .route(
                simi_http::handler!(delete_draft),
                admin(
                    Audit::Audited(EventKind::setting("fleet.draft.delete")),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(remaining_draft),
                admin(
                    Audit::NotAudited(crate::routes::AUDITED_IN_TRANSACTION),
                    AssistantClass::Forbidden,
                ),
            )
            .with_state(self.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutRequest {
    pub model_sha256: String,
    pub targets: Vec<u8>,
    #[schema(value_type = Object)]
    pub strategy: Strategy,
    pub canary_sysid: Option<u8>,
    pub max_concurrent: u32,
    pub max_failures: u32,
    pub scheduled_at: Option<i64>,
    /// 0 is unlimited.
    pub max_kbps: u64,
}

/// The operator's request with every field optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutDraft {
    pub model_sha256: Option<String>,
    pub targets: Option<Vec<u8>>,
    #[schema(value_type = Option<Object>)]
    pub strategy: Option<Strategy>,
    pub canary_sysid: Option<u8>,
    pub max_concurrent: Option<u32>,
    pub max_failures: Option<u32>,
    pub scheduled_at: Option<i64>,
    pub max_kbps: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiRolloutTargetGroup {
    Deployable,
    AlreadyApplied,
    Excluded,
}

/// Why a vehicle will not get the model. The first that applies, in the
/// order the variants are listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum AiRolloutExclusion {
    NotPaired,
    AgentTooOld,
    CapabilityUnknown,
    TransferUnavailable,
    DeployInProgress,
    StorageInsufficient,
    ApprovalRequired,
    ModelRevoked,
    ModelArchived,
    Incompatible { verdict: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiRolloutWaitReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

impl From<BlockReason> for AiRolloutWaitReason {
    fn from(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => Self::Armed,
            BlockReason::ArmedUnknown => Self::ArmedUnknown,
            BlockReason::Stale => Self::Stale,
            BlockReason::LinkLost => Self::LinkLost,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "note", rename_all = "snake_case")]
pub enum AiRolloutNote {
    /// It downloads now and switches once the GCS sees it disarmed.
    ActivationWaits {
        reason: AiRolloutWaitReason,
    },
    AgentUnreachable,
    StorageMaybeInsufficient,
    BuildRequired {
        est_s: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutTarget {
    pub sysid: u8,
    pub name: Option<String>,
    pub simulated: bool,
    pub group: AiRolloutTargetGroup,
    pub reason: Option<AiRolloutExclusion>,
    pub notes: Vec<AiRolloutNote>,
    pub wave: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutWave {
    pub wave: u32,
    pub sysids: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutPreview {
    pub model_sha256: String,
    pub workload: String,
    pub release_digest: String,
    /// The sysids that get the model, in target order.
    pub applicable: Vec<u8>,
    pub waves: Vec<AiRolloutWave>,
    pub targets: Vec<AiRolloutTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutStart {
    pub request: AiRolloutRequest,
    /// The preview's `applicable`.
    pub expected: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutJob {
    pub job_id: String,
    pub sysid: u8,
    pub wave: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutStarted {
    pub rollout_id: String,
    pub jobs: Vec<AiRolloutJob>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DraftQuery {
    pub kind: String,
}

/// The wizard's refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RolloutError {
    UnknownModel,
    ModelNotDeployable {
        format: String,
    },
    ModelPackageInvalid {
        problem: String,
    },
    /// The registry will not hand out the package's bytes at all: `model_revoked` or
    /// `model_archived`.
    ModelRefused {
        code: &'static str,
    },
    NoTargets,
    InvalidTargets,
    InvalidPolicy {
        field: &'static str,
    },
    PlanStale {
        added: Vec<u8>,
        removed: Vec<u8>,
    },
    VehicleBusy {
        sysids: Vec<u8>,
    },
    DraftNotFound,
    UnknownRollout,
    RolloutNotFinished,
    NothingRemaining,
    RemainingDraftUnsupported {
        kind: String,
    },
    UnknownDraftKind,
    InvalidDraft,
    DraftTooLarge,
    FactsUnavailable,
    /// The release could not be written, or a file already there holds other bytes.
    ReleaseUnavailable,
    Storage,
}

impl DomainError for RolloutError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownModel => "unknown_model",
            Self::ModelNotDeployable { .. } => "model_not_deployable",
            Self::ModelPackageInvalid { .. } => "model_package_invalid",
            Self::ModelRefused { code } => code,
            Self::NoTargets => "no_targets",
            Self::InvalidTargets => "invalid_targets",
            Self::InvalidPolicy { .. } => "invalid_rollout_policy",
            Self::PlanStale { .. } => "plan_stale",
            Self::VehicleBusy { .. } => "vehicle_busy",
            Self::DraftNotFound => "draft_not_found",
            Self::UnknownRollout => "unknown_rollout",
            Self::RolloutNotFinished => "rollout_not_finished",
            Self::NothingRemaining => "nothing_remaining",
            Self::RemainingDraftUnsupported { .. } => "remaining_draft_unsupported",
            Self::UnknownDraftKind => "unknown_draft_kind",
            Self::InvalidDraft => "invalid_draft",
            Self::DraftTooLarge => "draft_too_large",
            Self::FactsUnavailable => "facts_unavailable",
            Self::ReleaseUnavailable => "release_unavailable",
            Self::Storage => "deploy_storage_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownModel | Self::DraftNotFound | Self::UnknownRollout => {
                StatusCode::NOT_FOUND
            }
            Self::ModelNotDeployable { .. }
            | Self::ModelPackageInvalid { .. }
            | Self::NoTargets
            | Self::InvalidTargets
            | Self::InvalidPolicy { .. }
            | Self::UnknownDraftKind
            | Self::InvalidDraft => StatusCode::UNPROCESSABLE_ENTITY,
            Self::ModelRefused { .. }
            | Self::PlanStale { .. }
            | Self::VehicleBusy { .. }
            | Self::RolloutNotFinished
            | Self::NothingRemaining
            | Self::RemainingDraftUnsupported { .. } => StatusCode::CONFLICT,
            Self::DraftTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::FactsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::ReleaseUnavailable | Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            Self::ModelNotDeployable { format } => json!({ "format": format }),
            Self::ModelPackageInvalid { problem } => json!({ "problem": problem }),
            Self::InvalidPolicy { field } => json!({ "field": field }),
            Self::PlanStale { added, removed } => json!({ "added": added, "removed": removed }),
            Self::VehicleBusy { sysids } => json!({ "sysids": sysids }),
            Self::RemainingDraftUnsupported { kind } => json!({ "kind": kind }),
            _ => return Params::new(),
        };
        match value {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_deploy_approval_required",
            "ai_deploy_artifact_missing",
            "ai_deploy_contract_mismatch",
            "ai_deploy_deploy_in_progress",
            "ai_deploy_invalid_ai_deploy_job",
            "ai_deploy_invalid_rollout_draft",
            "ai_deploy_no_draft",
            "ai_deploy_no_targets",
            "ai_deploy_nothing_remaining",
            "ai_deploy_owner_invalid_account",
            "ai_deploy_plan_expired",
            "ai_deploy_plan_stale",
            "ai_deploy_preview_unknown_vehicle",
            "ai_deploy_storage_unavailable",
            "ai_deploy_unknown_release",
            "ai_deployment_service_get_draft_no_draft",
            "ai_deployment_service_preview_unknown_workload",
            "ai_deployment_service_release_unknown_release",
            "ai_deployment_service_remaining_draft_nothing_remaining",
            "ai_deployment_service_run_approval_required",
            "ai_deployment_service_run_no_targets",
            "ai_rollout_drafts_checked_body_invalid_rollout_draft",
            "ai_rollout_drafts_checked_body_invalid_rollout_draft_2",
            "model_registry_service_deploy_release_bundle_too_large",
            "postgres_ai_deployment_store_write_failure_deploy_in_progress",
            "postgres_ai_deployment_store_write_failure_invalid_ai_deploy_job",
        ]
    }
}

impl From<StoreError> for RolloutError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "deploy store failed");
        RolloutError::Storage
    }
}

/// A checked request: the vehicles in request order and the policy the engine runs.
struct Checked {
    targets: Vec<Sysid>,
    canary: Option<Sysid>,
    policy: RolloutPolicy,
}

fn check(request: &AiRolloutRequest) -> Result<Checked, RolloutError> {
    if request.targets.is_empty() {
        return Err(RolloutError::NoTargets);
    }
    let mut seen = HashSet::new();
    let targets = request
        .targets
        .iter()
        .map(|&id| {
            Sysid::new(id)
                .filter(|_| seen.insert(id))
                .ok_or(RolloutError::InvalidTargets)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let canary = match request.canary_sysid {
        None => None,
        Some(id) => Some(
            Sysid::new(id)
                .filter(|sysid| targets.contains(sysid))
                .ok_or(RolloutError::InvalidTargets)?,
        ),
    };
    let max_concurrent = Some(request.max_concurrent)
        .filter(|value| MAX_CONCURRENT.contains(value))
        .and_then(NonZeroU32::new)
        .ok_or(RolloutError::InvalidPolicy {
            field: "max_concurrent",
        })?;
    Ok(Checked {
        targets,
        canary,
        policy: RolloutPolicy {
            strategy: request.strategy,
            max_concurrent,
            max_failures: request.max_failures,
            scheduled_at: request.scheduled_at,
        },
    })
}

/// A vehicle that gets the model, as the job for it will carry.
struct Recipient {
    sysid: Sysid,
    transfer: TransferTarget,
    approval_state: ApprovalState,
}

/// What a preview shows and a start sends.
struct Plan {
    release: DerivedRelease,
    preview: AiRolloutPreview,
    /// In send order: the canary first, then request order.
    sends: Vec<Recipient>,
}

/// The exclusion of a vehicle and, when it is deployable, the approval word its job carries.
enum Judgement {
    Excluded(AiRolloutExclusion),
    AlreadyApplied,
    Deployable {
        approval_state: ApprovalState,
        notes: Vec<AiRolloutNote>,
    },
}

fn required_mb(release: &DerivedRelease) -> u64 {
    (release.release_size + release.blob_size).div_ceil(MIB)
}

impl AiRollouts {
    fn guard(&self) -> &ArmedGuard {
        &self.parts.guard
    }

    /// The release of `model_sha256`, derived on a blocking thread the first time.
    async fn release(&self, model_sha256: &str) -> Result<DerivedRelease, RolloutError> {
        let cached = self
            .derived
            .lock()
            .expect("derived lock")
            .get(model_sha256)
            .cloned();
        if let Some(release) = cached
            && release.blob_path.is_file()
            && release.release_path.is_file()
        {
            return Ok(release);
        }
        let package = self
            .parts
            .models
            .package(model_sha256.to_owned())
            .await
            .map_err(|error| match error {
                ModelGateError::UnknownModel => RolloutError::UnknownModel,
                ModelGateError::SignerTrustUnavailable | ModelGateError::Storage => {
                    RolloutError::FactsUnavailable
                }
                refused => RolloutError::ModelRefused {
                    code: refused.refusal().unwrap_or("model_refused"),
                },
            })?
            .ok_or(RolloutError::UnknownModel)?;
        if package.format != DEPLOYABLE_FORMAT {
            return Err(RolloutError::ModelNotDeployable {
                format: package.format,
            });
        }
        let (releases, sha256) = (self.parts.releases.clone(), model_sha256.to_owned());
        let derived =
            tokio::task::spawn_blocking(move || derive_release(&releases, &sha256, &package.path))
                .await
                .map_err(|_| RolloutError::ReleaseUnavailable)?;
        let release = derived.map_err(|error| match error {
            DeriveError::Package { problem } => RolloutError::ModelPackageInvalid { problem },
            DeriveError::Conflict { path } => {
                tracing::error!(path = %path.display(), "a derived release file holds other bytes");
                RolloutError::ReleaseUnavailable
            }
            DeriveError::Io(error) => {
                tracing::error!(%error, "release not derived");
                RolloutError::ReleaseUnavailable
            }
        })?;
        self.derived
            .lock()
            .expect("derived lock")
            .insert(model_sha256.to_owned(), release.clone());
        Ok(release)
    }

    /// The registry's answer for the model to `target`, asked once per target per plan.
    async fn gate(
        &self,
        asked: &mut HashMap<ModelTarget, Result<ApprovalState, ModelGateError>>,
        model_sha256: &str,
        target: ModelTarget,
    ) -> Result<Result<ApprovalState, AiRolloutExclusion>, RolloutError> {
        let answer = match asked.get(&target) {
            Some(answer) => *answer,
            None => {
                let answer = self
                    .parts
                    .models
                    .gate(model_sha256.to_owned(), target)
                    .await;
                asked.insert(target, answer);
                answer
            }
        };
        match answer {
            Ok(approval) => Ok(Ok(approval)),
            Err(ModelGateError::ApprovalRequired) => Ok(Err(AiRolloutExclusion::ApprovalRequired)),
            Err(ModelGateError::ModelRevoked) => Ok(Err(AiRolloutExclusion::ModelRevoked)),
            Err(ModelGateError::ModelArchived) => Ok(Err(AiRolloutExclusion::ModelArchived)),
            Err(ModelGateError::UnknownModel) => Err(RolloutError::UnknownModel),
            Err(ModelGateError::SignerTrustUnavailable | ModelGateError::Storage) => {
                Err(RolloutError::FactsUnavailable)
            }
        }
    }

    /// The first filter `vehicle` fails, in the wizard's order, or how it gets the model.
    /// Filters that need the agent's facts are skipped when there are none; the GCS's own
    /// still apply.
    async fn judge(
        &self,
        vehicle: &RolloutVehicle,
        release: &DerivedRelease,
        model_sha256: &str,
        asked: &mut HashMap<ModelTarget, Result<ApprovalState, ModelGateError>>,
    ) -> Result<Judgement, RolloutError> {
        use AiRolloutExclusion as Why;
        let excluded = |why| Ok(Judgement::Excluded(why));
        if !vehicle.paired {
            return excluded(Why::NotPaired);
        }
        let mut notes = Vec::new();
        let seen = match &vehicle.agent {
            AgentFacts::Never | AgentFacts::Unreadable => {
                notes.push(AiRolloutNote::AgentUnreachable);
                None
            }
            AgentFacts::TooOld => return excluded(Why::AgentTooOld),
            AgentFacts::Seen {
                report,
                compatibility,
            } => {
                if report.supports(AiCapability::AiDeploy) != Some(true) {
                    return excluded(Why::AgentTooOld);
                }
                if !report.ai.as_ref().is_some_and(AiBlock::understood) {
                    return excluded(Why::CapabilityUnknown);
                }
                Some((report.as_ref(), compatibility))
            }
        };
        if self.parts.transfer.base_url_for(vehicle.transfer).is_none() {
            return excluded(Why::TransferUnavailable);
        }
        let agent_busy = seen.is_some_and(|(report, _)| {
            report
                .ai
                .as_ref()
                .and_then(|ai| ai.deploy.as_ref())
                .is_some_and(|deploy| deploy.active_job_id.is_some())
        });
        let gcs_busy = self
            .parts
            .engine
            .busy(vehicle.sysid)
            .await
            .map_err(|error| {
                tracing::error!(?error, "open deploy jobs unreadable");
                RolloutError::Storage
            })?;
        if agent_busy || gcs_busy {
            return excluded(Why::DeployInProgress);
        }
        if let Some((report, _)) = seen {
            let free_mb = report
                .ai
                .as_ref()
                .and_then(|ai| ai.storage.as_ref())
                .and_then(|storage| storage.free_mb);
            match free_mb {
                Some(free_mb) if free_mb < required_mb(release) => {
                    return excluded(Why::StorageInsufficient);
                }
                Some(_) => {}
                None => notes.push(AiRolloutNote::StorageMaybeInsufficient),
            }
        }
        let approval_state = match self
            .gate(asked, model_sha256, vehicle.transfer.into())
            .await?
        {
            Ok(approval_state) => approval_state,
            Err(why) => return excluded(why),
        };
        match seen.map(|(_, compatibility)| compatibility) {
            Some(Compatibility::Incompatible { verdict }) => {
                return excluded(Why::Incompatible {
                    verdict: verdict.clone(),
                });
            }
            Some(Compatibility::Active) => return Ok(Judgement::AlreadyApplied),
            Some(Compatibility::BuildRequired { est_s }) => {
                notes.push(AiRolloutNote::BuildRequired { est_s: *est_s });
            }
            Some(Compatibility::Compatible) | None => {}
        }
        let scope = GuardScope::Vehicles(SysidSet::one(vehicle.sysid));
        if let GuardDecision::Blocked(blockers) = self.guard().check(GuardSite::AiActivate, &scope)
        {
            let reason = blockers
                .first()
                .map_or(BlockReason::ArmedUnknown, |blocker| blocker.reason);
            notes.insert(
                0,
                AiRolloutNote::ActivationWaits {
                    reason: reason.into(),
                },
            );
        }
        Ok(Judgement::Deployable {
            approval_state,
            notes,
        })
    }

    async fn plan(
        &self,
        request: &AiRolloutRequest,
        checked: &Checked,
    ) -> Result<Plan, RolloutError> {
        let release = self.release(&request.model_sha256).await?;
        let vehicles: BTreeMap<Sysid, RolloutVehicle> = self
            .parts
            .facts
            .vehicles(request.model_sha256.clone())
            .await
            .map_err(|FactsUnavailable| RolloutError::FactsUnavailable)?
            .into_iter()
            .map(|vehicle| (vehicle.sysid, vehicle))
            .collect();
        let mut asked = HashMap::new();
        let mut rows = Vec::new();
        let mut deployable = Vec::new();
        for &sysid in &checked.targets {
            let Some(vehicle) = vehicles.get(&sysid) else {
                rows.push(AiRolloutTarget {
                    sysid: sysid.get(),
                    name: None,
                    simulated: false,
                    group: AiRolloutTargetGroup::Excluded,
                    reason: Some(AiRolloutExclusion::NotPaired),
                    notes: Vec::new(),
                    wave: None,
                });
                continue;
            };
            let judged = self
                .judge(vehicle, &release, &request.model_sha256, &mut asked)
                .await?;
            let (group, reason, notes) = match judged {
                Judgement::Excluded(why) => (AiRolloutTargetGroup::Excluded, Some(why), Vec::new()),
                Judgement::AlreadyApplied => {
                    (AiRolloutTargetGroup::AlreadyApplied, None, Vec::new())
                }
                Judgement::Deployable {
                    approval_state,
                    notes,
                } => {
                    deployable.push(Recipient {
                        sysid,
                        transfer: vehicle.transfer,
                        approval_state,
                    });
                    (AiRolloutTargetGroup::Deployable, None, notes)
                }
            };
            rows.push(AiRolloutTarget {
                sysid: sysid.get(),
                name: vehicle.name.clone(),
                simulated: matches!(vehicle.transfer, TransferTarget::Sim { .. }),
                group,
                reason,
                notes,
                wave: None,
            });
        }
        let applicable: Vec<u8> = deployable.iter().map(|send| send.sysid.get()).collect();
        if let Some(canary) = checked.canary
            && let Some(at) = deployable.iter().position(|send| send.sysid == canary)
        {
            let first = deployable.remove(at);
            deployable.insert(0, first);
        }
        let assigned = checked.policy.strategy.waves(deployable.len());
        let mut waves: Vec<AiRolloutWave> = Vec::new();
        for (send, &wave) in deployable.iter().zip(&assigned) {
            if let Some(row) = rows.iter_mut().find(|row| row.sysid == send.sysid.get()) {
                row.wave = Some(wave);
            }
            match waves.iter_mut().find(|group| group.wave == wave) {
                Some(group) => group.sysids.push(send.sysid.get()),
                None => waves.push(AiRolloutWave {
                    wave,
                    sysids: vec![send.sysid.get()],
                }),
            }
        }
        Ok(Plan {
            preview: AiRolloutPreview {
                model_sha256: request.model_sha256.clone(),
                workload: release.workload.clone(),
                release_digest: release.release_digest.clone(),
                applicable,
                waves,
                targets: rows,
            },
            release,
            sends: deployable,
        })
    }
}

fn artifacts(release: &DerivedRelease) -> Vec<Artifact> {
    vec![
        Artifact {
            route: TransferRoute::AiRelease,
            name: release.release_digest.clone(),
            sha256: release.release_sha256.clone(),
            size: release.release_size,
            path: release.release_path.clone(),
        },
        Artifact {
            route: TransferRoute::AiBlob,
            name: release.blob_sha256.clone(),
            sha256: release.blob_sha256.clone(),
            size: release.blob_size,
            path: release.blob_path.clone(),
        },
    ]
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

#[utoipa::path(post, path = "/rollouts/preview", request_body = AiRolloutRequest,
    responses((status = 200, body = AiRolloutPreview)))]
async fn preview(
    State(rollouts): State<AiRollouts>,
    Json(request): Json<AiRolloutRequest>,
) -> Result<Json<AiRolloutPreview>, ApiError> {
    let checked = check(&request)?;
    let plan = rollouts.plan(&request, &checked).await?;
    Ok(Json(plan.preview))
}

/// `POST /rollouts`: an AI model start, with no `kind` or `kind: ai_model`, or a drone software
/// start with `kind: software`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum RolloutStartBody {
    AiModel(AiRolloutStart),
    Software(SoftwareRolloutStart),
}

#[utoipa::path(post, path = "/rollouts", request_body = RolloutStartBody,
    responses((status = 201, body = AiRolloutStarted)))]
async fn start(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Json(body): Json<serde_json::Value>,
) -> Result<(StatusCode, Extension<AuditOutcome>, Json<AiRolloutStarted>), ApiError> {
    match body.get("kind") {
        None => {}
        Some(serde_json::Value::String(kind)) if kind == KIND => {}
        Some(serde_json::Value::String(kind)) if kind == software::KIND => {
            return match &rollouts.software {
                Some(software) => software.start(&actor, body).await,
                None => Err(software::unknown_kind()),
            };
        }
        Some(_) => return Err(software::unknown_kind()),
    }
    let start: AiRolloutStart = serde_json::from_value(body)
        .map_err(|_| HttpError::Status(StatusCode::UNPROCESSABLE_ENTITY))?;
    start_model(actor, rollouts, start).await
}

/// Starts the rollout the admin previewed. The plan is computed again, and one that no longer
/// names the vehicles the admin saw starts nothing.
async fn start_model(
    actor: Actor,
    rollouts: AiRollouts,
    start: AiRolloutStart,
) -> Result<(StatusCode, Extension<AuditOutcome>, Json<AiRolloutStarted>), ApiError> {
    let request = start.request;
    let checked = check(&request)?;
    let plan = rollouts.plan(&request, &checked).await?;
    let applicable = &plan.preview.applicable;
    let added: Vec<u8> = applicable
        .iter()
        .copied()
        .filter(|id| !start.expected.contains(id))
        .collect();
    let removed: Vec<u8> = start
        .expected
        .iter()
        .copied()
        .filter(|id| !applicable.contains(id))
        .collect();
    if !added.is_empty() || !removed.is_empty() {
        // A vehicle another rollout took since the preview is busy, not a changed plan.
        let mut busy = Vec::new();
        for &id in &removed {
            if let Some(sysid) = Sysid::new(id)
                && rollouts
                    .parts
                    .engine
                    .busy(sysid)
                    .await
                    .map_err(|_| RolloutError::Storage)?
            {
                busy.push(id);
            }
        }
        if !busy.is_empty() {
            return Err(RolloutError::VehicleBusy { sysids: busy }.into());
        }
        return Err(RolloutError::PlanStale { added, removed }.into());
    }
    if plan.sends.is_empty() {
        return Err(RolloutError::NoTargets.into());
    }
    let artifacts = artifacts(&plan.release);
    let targets = plan
        .sends
        .iter()
        .map(|send| Target {
            sysid: send.sysid,
            transfer: send.transfer,
            payload: serde_json::to_value(AiModelPayload {
                model_sha256: request.model_sha256.clone(),
                workload: plan.release.workload.clone(),
                release_digest: plan.release.release_digest.clone(),
                release_sha256: plan.release.release_sha256.clone(),
                release_size: plan.release.release_size,
                blob_sha256: plan.release.blob_sha256.clone(),
                blob_size: plan.release.blob_size,
                approval_state: send.approval_state,
                max_kbps: request.max_kbps,
            })
            .expect("a payload serializes"),
            artifacts: artifacts.clone(),
        })
        .collect();
    let engine = &rollouts.parts.engine;
    let id = engine
        .start(NewRollout {
            kind: KIND.to_owned(),
            policy: checked.policy,
            targets,
            created_by: actor_name(&actor),
        })
        .await
        .map_err(|error| match error {
            StartError::VehicleBusy(sysids) => RolloutError::VehicleBusy {
                sysids: sysids.iter().map(|sysid| sysid.get()).collect(),
            },
            StartError::NoTargets => RolloutError::NoTargets,
            StartError::DuplicateVehicle(_) => RolloutError::InvalidTargets,
            StartError::Artifact { name, error } => {
                tracing::error!(name, ?error, "a derived release file does not match");
                RolloutError::ReleaseUnavailable
            }
            StartError::UnknownKind | StartError::Storage => RolloutError::Storage,
        })?;
    let view = engine
        .rollout(&id)
        .await
        .map_err(|_: EngineError| RolloutError::Storage)?
        .ok_or(RolloutError::Storage)?;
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
    let outcome = match json!({ "rollout_id": id.as_str(), "sysids": sysids }) {
        serde_json::Value::Object(map) => AuditOutcome(map),
        _ => unreachable!("an object literal"),
    };
    Ok((
        StatusCode::CREATED,
        Extension(outcome),
        Json(AiRolloutStarted {
            rollout_id: id.as_str().to_owned(),
            jobs,
        }),
    ))
}

/// The draft owner and kind a request names.
fn draft_key(actor: &Actor, query: &DraftQuery) -> Result<i64, ApiError> {
    if query.kind != KIND {
        return Err(RolloutError::UnknownDraftKind.into());
    }
    match actor {
        Actor::User { id, .. } => Ok(*id),
        Actor::Service { .. } => Err(HttpError::Forbidden.into()),
    }
}

#[utoipa::path(get, path = "/drafts", params(DraftQuery),
    responses((status = 200, body = AiRolloutDraft)))]
async fn get_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
) -> Result<Json<AiRolloutDraft>, ApiError> {
    let owner = draft_key(&actor, &query)?;
    let body = rollouts
        .parts
        .store
        .read(move |conn| drafts::get(conn, owner, KIND))
        .await
        .map_err(RolloutError::from)?
        .ok_or(RolloutError::DraftNotFound)?;
    let draft = serde_json::from_str(&body).map_err(|error| {
        tracing::error!(%error, "a stored draft does not read");
        RolloutError::Storage
    })?;
    Ok(Json(draft))
}

#[utoipa::path(put, path = "/drafts", params(DraftQuery), request_body = AiRolloutDraft,
    responses((status = 200, body = AiRolloutDraft)))]
async fn put_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
    body: axum::body::Bytes,
) -> Result<Json<AiRolloutDraft>, ApiError> {
    let owner = draft_key(&actor, &query)?;
    if body.len() > MAX_DRAFT_BYTES {
        return Err(RolloutError::DraftTooLarge.into());
    }
    let draft: AiRolloutDraft =
        serde_json::from_slice(&body).map_err(|_| RolloutError::InvalidDraft)?;
    let text = serde_json::to_string(&draft).expect("a draft serializes");
    let now = unix_ms(std::time::SystemTime::now());
    rollouts
        .parts
        .store
        .write(Durability::Normal, move |tx| {
            drafts::put(tx, owner, KIND, &text, now)
        })
        .await
        .map_err(RolloutError::from)?;
    Ok(Json(draft))
}

#[utoipa::path(delete, path = "/drafts", params(DraftQuery), responses((status = 204)))]
async fn delete_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
) -> Result<StatusCode, ApiError> {
    let owner = draft_key(&actor, &query)?;
    rollouts
        .parts
        .store
        .write(Durability::Normal, move |tx| {
            drafts::delete(tx, owner, KIND)
        })
        .await
        .map_err(RolloutError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Saves, as the admin's draft, a new rollout of an ended rollout's model to the vehicles it did
/// not finish: failed, lost, canceled or abandoned.
#[utoipa::path(post, path = "/rollouts/{rollout_id}/remaining-draft",
    params(("rollout_id" = String, Path)),
    responses((status = 200, body = AiRolloutDraft)))]
async fn remaining_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    axum::extract::Path(rollout_id): axum::extract::Path<String>,
) -> Result<Json<AiRolloutDraft>, ApiError> {
    let Actor::User { id: owner, .. } = actor else {
        return Err(HttpError::Forbidden.into());
    };
    let by = audit_by(actor, &format!("/rollouts/{rollout_id}/remaining-draft"));
    let id = RolloutId::from_db(rollout_id);
    let now = unix_ms(std::time::SystemTime::now());
    let draft = rollouts
        .parts
        .store
        .write(Durability::Normal, move |tx| {
            let (rollout, jobs) = store::rollout(tx, &id)?.ok_or(RolloutError::UnknownRollout)?;
            if rollout.kind != KIND {
                return Err(RolloutError::RemainingDraftUnsupported { kind: rollout.kind });
            }
            let current = waves::current(&jobs);
            if current.iter().any(|job| !job.state.is_terminal()) {
                return Err(RolloutError::RolloutNotFinished);
            }
            let left: Vec<&Job> = current
                .into_iter()
                .filter(|job| job.state != JobState::Succeeded)
                .collect();
            let first = left.first().ok_or(RolloutError::NothingRemaining)?;
            let payload: AiModelPayload =
                serde_json::from_value(first.payload.clone()).map_err(|_| RolloutError::Storage)?;
            let sysids: Vec<u8> = left.iter().map(|job| job.sysid.get()).collect();
            let draft = AiRolloutDraft {
                model_sha256: Some(payload.model_sha256),
                targets: Some(sysids.clone()),
                strategy: Some(rollout.policy.strategy),
                canary_sysid: None,
                max_concurrent: Some(rollout.policy.max_concurrent.get()),
                max_failures: Some(rollout.policy.max_failures),
                scheduled_at: None,
                max_kbps: Some(payload.max_kbps),
            };
            let text = serde_json::to_string(&draft).expect("a draft serializes");
            drafts::put(tx, owner, KIND, &text, now)?;
            let params = json!({ "rollout_id": id.as_str(), "sysids": sysids });
            record_audit(tx, &by.actor, DRAFT_SAVE, &by.target, &params)
                .map_err(StoreError::from)?;
            Ok(draft)
        })
        .await?;
    Ok(Json(draft))
}
