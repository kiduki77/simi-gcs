//! Updating drone software over the air (DEP-22). A start asks every target afresh and refuses
//! the whole rollout unless each can receive the release and is fresh-disarmed. Each send passes
//! `ArmedGuard(Ota)` right before it, and a vehicle the guard blocks fails its job
//! ([`Gate::Refuse`]). `GET /software/compat` reads cached reports only (DEP-21).

use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use ops_api::{ArmedGuard, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{ApiError, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Store;
use simi_wire::contract::ReportedContracts;

use crate::engine::Engine;
use crate::kind::{BoxFuture, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress};
use crate::kinds::ai_model::FactsUnavailable;
use crate::model::{Job, TransferTarget};
use crate::transfer::Transfer;
use crate::{software_library, trust};

pub use crate::software_library::{FsEvent, FsSeam, Point, PointSeam, Seams};

/// The `kind` rollouts and jobs of this kind are stored with.
pub const KIND: &str = "software";

/// What a `software` job carries, fixed when the rollout starts so a resend is the same request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftwarePayload {
    pub version: String,
    pub build_sha: Option<String>,
    pub bundle_sha256: String,
    pub bundle_size: u64,
}

/// An answer of the vehicle's agent, as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// No answer: no connection, or the exchange failed before an answer. The request may have
/// arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoAnswer;

/// A vehicle's software deploy agent (`dxsky_agent/routes/software_deploy.py`), by the vehicle's
/// sysid, over its signed client.
pub trait SoftwareAgent: Send + Sync + 'static {
    /// `POST /api/v1/software/deploy/jobs` with this JSON body.
    fn submit(&self, sysid: Sysid, body: Vec<u8>) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;

    /// `GET /api/v1/software/deploy/jobs`.
    fn jobs(&self, sysid: Sysid) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;

    /// `POST /api/v1/software/deploy/jobs/{job_id}/cancel`, with the agent's own job id.
    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;
}

/// What a vehicle's `GET /api/v1/capabilities` said about its software.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareReport {
    pub software_version: Option<String>,
    pub build_sha: Option<String>,
    /// `None` when the report had no `contracts` block.
    pub contracts: Option<ReportedContracts>,
    /// The capability words, such as `software_deploy`.
    pub capabilities: Vec<String>,
}

/// What the GCS learned from a vehicle's agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoftwareObserved {
    /// No answer: never since the GCS started (a cached read), or not to this ask (a fresh ask).
    Unanswered,
    /// The capabilities route answered 404.
    TooOld {
        at_ms: i64,
    },
    /// Answered with something this build cannot read.
    Unreadable {
        at_ms: i64,
    },
    Seen {
        report: SoftwareReport,
        at_ms: i64,
    },
}

/// A registered vehicle with what is known of its software.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareVehicle {
    pub sysid: Sysid,
    pub name: Option<String>,
    /// From the registry's origin of the vehicle, never from its report.
    pub transfer: TransferTarget,
    /// A companion is paired in the registry.
    pub paired: bool,
    pub observed: SoftwareObserved,
}

/// The registry and the cached capability reports.
pub trait SoftwareFacts: Send + Sync + 'static {
    /// Every registered vehicle with its cached report. No vehicle I/O.
    fn cached(&self) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>>;

    /// Every registered vehicle, with `sysids` asked afresh first. An asked vehicle that did not
    /// answer is [`SoftwareObserved::Unanswered`].
    fn ask(
        &self,
        sysids: Vec<Sysid>,
    ) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>>;

    /// The vehicle reported a new version committed; its cached report is out of date.
    fn changed(&self, sysid: Sysid);
}

/// The old GCS's version order (`drone_release_version_order.py`): `None` when the two cannot be
/// compared.
pub fn compare(_a: &str, _b: &str) -> Option<Ordering> {
    todo!("G5-29: port the old version order")
}

/// `target` is older than the known `current`.
pub fn is_downgrade(_target: &str, _current: Option<&str>) -> bool {
    todo!("G5-29: port the old downgrade rule")
}

pub struct SoftwareKind {
    #[expect(dead_code, reason = "G5-29 sends through it")]
    agent: Arc<dyn SoftwareAgent>,
    #[expect(dead_code, reason = "G5-29 refreshes it after a commit")]
    facts: Arc<dyn SoftwareFacts>,
    poll_every: Duration,
}

impl SoftwareKind {
    pub fn new(
        agent: Arc<dyn SoftwareAgent>,
        facts: Arc<dyn SoftwareFacts>,
        poll_every: Duration,
    ) -> SoftwareKind {
        SoftwareKind {
            agent,
            facts,
            poll_every,
        }
    }
}

impl JobKindSpec for SoftwareKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        todo!("G5-29: Gate::Refuse(GuardSite::Ota)")
    }

    fn dispatch<'a>(
        &'a self,
        _send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        todo!("G5-29: one dx-software-deploy/1 submit")
    }

    fn observe<'a>(&'a self, _job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        todo!("G5-29: read the agent's job by request id")
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}

pub struct SoftwareParts {
    /// With [`crate::MIGRATIONS`] applied.
    pub store: Store,
    pub engine: Engine,
    pub guard: ArmedGuard,
    pub transfer: Transfer,
    pub facts: Arc<dyn SoftwareFacts>,
    /// `var/drone-releases`.
    pub dir: PathBuf,
    pub seams: Seams,
}

/// The release library, the trusted keys, the compatibility table and the software start.
#[derive(Clone)]
pub struct SoftwareUpdates {
    #[expect(dead_code, reason = "G5-29 reads it")]
    parts: Arc<SoftwareParts>,
}

impl SoftwareUpdates {
    /// Opens the library at `parts.dir`.
    pub async fn open(parts: SoftwareParts) -> Result<SoftwareUpdates, std::io::Error> {
        Ok(SoftwareUpdates {
            parts: Arc::new(parts),
        })
    }

    pub fn routes(&self) -> Routes {
        let spec = |role, audit, assistant| RouteSpec {
            auth: Auth::Session(role),
            audit,
            assistant,
        };
        let read = || Audit::NotAudited("read only");
        Routes::new()
            .route(
                simi_http::handler!(software_library::upload),
                spec(
                    Role::Admin,
                    Audit::Audited(EventKind::setting("fleet.software.upload")),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(software_library::list),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(compat),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(trust::list_keys),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(trust::add_key),
                spec(
                    Role::Admin,
                    Audit::Audited(EventKind::setting("fleet.software.key.add")),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(trust::remove_key),
                spec(
                    Role::Admin,
                    Audit::Audited(EventKind::setting("fleet.software.key.remove")),
                    AssistantClass::Forbidden,
                ),
            )
            .with_state(self.clone())
    }
}

#[utoipa::path(get, path = "/software/compat",
    responses((status = 200, description = "Each vehicle's version next to the newest release")))]
async fn compat(
    State(_software): State<SoftwareUpdates>,
) -> Result<Json<serde_json::Value>, ApiError> {
    todo!("G5-29: the compatibility table from cached reports")
}
