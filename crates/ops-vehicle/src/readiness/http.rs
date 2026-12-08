//! `GET /api/ops/v1/vehicles/{sysid}/readiness` (spec OPS-12).

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Sysid;
use serde::Serialize;
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use super::{Check, Outcome, Readiness, ReadinessJudge, ReadinessStatus, UnknownCause};
use crate::http::{Moment, Reader, UnknownVehicle};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatusName {
    Ready,
    NotReady,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnknownCauseName {
    Unreachable,
    Unreadable,
    NotConfigured,
}

/// `unknown` is never a pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum OutcomeView {
    Pass,
    Fail {
        reason_code: String,
    },
    Unknown {
        cause: UnknownCauseName,
        reason_code: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct CheckView {
    pub id: String,
    #[serde(flatten)]
    pub outcome: OutcomeView,
    /// What the operator can do next. `null` when there is no one thing to do.
    pub hint_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ReadinessView {
    pub sysid: u8,
    /// Guidance, not a gate: the vehicle and its flight controller decide arming.
    pub status: ReadinessStatusName,
    pub checks: Vec<CheckView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReadinessReading {
    pub server_time: Moment,
    pub readiness: ReadinessView,
}

impl From<&Readiness> for ReadinessView {
    fn from(readiness: &Readiness) -> Self {
        Self {
            sysid: readiness.sysid.get(),
            status: match readiness.status {
                ReadinessStatus::Ready => ReadinessStatusName::Ready,
                ReadinessStatus::NotReady => ReadinessStatusName::NotReady,
                ReadinessStatus::Unknown => ReadinessStatusName::Unknown,
            },
            checks: readiness.checks.iter().map(CheckView::from).collect(),
        }
    }
}

impl From<&Check> for CheckView {
    fn from(check: &Check) -> Self {
        let outcome = match check.outcome {
            Outcome::Pass => OutcomeView::Pass,
            Outcome::Fail { reason } => OutcomeView::Fail {
                reason_code: reason.to_owned(),
            },
            Outcome::Unknown { cause, reason } => OutcomeView::Unknown {
                cause: match cause {
                    UnknownCause::Unreachable => UnknownCauseName::Unreachable,
                    UnknownCause::Unreadable => UnknownCauseName::Unreadable,
                    UnknownCause::NotConfigured => UnknownCauseName::NotConfigured,
                },
                reason_code: reason.to_owned(),
            },
        };
        Self {
            id: check.id.to_owned(),
            outcome,
            hint_code: check.hint_code.map(str::to_owned),
        }
    }
}

#[derive(Clone)]
struct ReadinessApi {
    judge: ReadinessJudge,
    reader: Reader,
}

/// `GET /vehicles/{sysid}/readiness`, for `/api/ops/v1`.
pub fn routes(judge: ReadinessJudge, reader: Reader) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_readiness),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(ReadinessApi { judge, reader })
}

/// The vehicle's pre-flight checks, judged now. Each is `pass`, `fail` or `unknown` with a
/// reason code; an unreachable vehicle is `unknown` as a whole.
#[utoipa::path(
    get,
    path = "/vehicles/{sysid}/readiness",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = ReadinessReading))
)]
async fn get_readiness(
    State(api): State<ReadinessApi>,
    Path(sysid): Path<u8>,
) -> Result<Json<ReadinessReading>, UnknownVehicle> {
    let id = Sysid::new(sysid).ok_or(UnknownVehicle(sysid))?;
    let readiness = api.judge.of(id).await.ok_or(UnknownVehicle(sysid))?;
    Ok(Json(ReadinessReading {
        server_time: api.reader.moment(api.reader.now()),
        readiness: ReadinessView::from(&readiness),
    }))
}
