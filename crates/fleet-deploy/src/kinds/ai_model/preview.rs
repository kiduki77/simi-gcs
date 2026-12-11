//! The deploy wizard's routes: `POST /rollouts/preview`, `POST /rollouts`,
//! and one draft per admin and kind at `/drafts?kind=`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use ops_api::{ArmedGuard, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Store;
use simi_wire::ai::CapabilityReport;
use utoipa::{IntoParams, ToSchema};

use super::ModelGate;
use crate::engine::Engine;
use crate::kind::BoxFuture;
use crate::model::{Strategy, TransferTarget};
use crate::transfer::Transfer;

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
}

impl AiRollouts {
    pub fn new(parts: AiRolloutParts) -> AiRollouts {
        AiRollouts {
            parts: Arc::new(parts),
        }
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
                admin(
                    Audit::Audited(EventKind::setting("fleet.draft.save")),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(delete_draft),
                admin(
                    Audit::Audited(EventKind::setting("fleet.draft.delete")),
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
pub enum WaitReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "note", rename_all = "snake_case")]
pub enum AiRolloutNote {
    /// It downloads now and switches once the GCS sees it disarmed.
    ActivationWaits {
        reason: WaitReason,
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
pub struct StartedJob {
    pub job_id: String,
    pub sysid: u8,
    pub wave: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AiRolloutStarted {
    pub rollout_id: String,
    pub jobs: Vec<StartedJob>,
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DraftQuery {
    pub kind: String,
}

#[utoipa::path(post, path = "/rollouts/preview", request_body = AiRolloutRequest,
    responses((status = 200, body = AiRolloutPreview)))]
async fn preview(
    State(rollouts): State<AiRollouts>,
    Json(request): Json<AiRolloutRequest>,
) -> Result<Json<AiRolloutPreview>, ApiError> {
    let _ = (rollouts.parts, request);
    todo!("G5-26: preview")
}

#[utoipa::path(post, path = "/rollouts", request_body = AiRolloutStart,
    responses((status = 201, body = AiRolloutStarted)))]
async fn start(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Json(request): Json<AiRolloutStart>,
) -> Result<(StatusCode, Json<AiRolloutStarted>), ApiError> {
    let _ = (actor, rollouts.parts, request);
    todo!("G5-26: start")
}

#[utoipa::path(get, path = "/drafts", params(DraftQuery),
    responses((status = 200, body = AiRolloutDraft)))]
async fn get_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
) -> Result<Json<AiRolloutDraft>, ApiError> {
    let _ = (actor, rollouts.parts, query);
    todo!("G5-26: read a draft")
}

#[utoipa::path(put, path = "/drafts", params(DraftQuery), request_body = AiRolloutDraft,
    responses((status = 200, body = AiRolloutDraft)))]
async fn put_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
    body: axum::body::Bytes,
) -> Result<Json<AiRolloutDraft>, ApiError> {
    let _ = (actor, rollouts.parts, query, body);
    todo!("G5-26: save a draft")
}

#[utoipa::path(delete, path = "/drafts", params(DraftQuery), responses((status = 204)))]
async fn delete_draft(
    actor: Actor,
    State(rollouts): State<AiRollouts>,
    Query(query): Query<DraftQuery>,
) -> Result<StatusCode, ApiError> {
    let _ = (actor, rollouts.parts, query);
    todo!("G5-26: delete a draft")
}
