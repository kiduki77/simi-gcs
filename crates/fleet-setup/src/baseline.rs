//! `POST /api/fleet/v1/vehicles/{sysid}/baseline/apply` (spec FLT-35): writes the rows that make
//! the vehicle match a shipped airframe baseline, never a safety parameter, through the parameter
//! batch (FLT-30).

use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec};
use utoipa::ToSchema;

use crate::params::WriteError;
use crate::wizard::Setup;

pub(crate) const APPLY: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the values read back"),
    assistant: AssistantClass::Proposal,
};

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BaselineApplyBody {
    pub baseline_id: String,
    /// The `plan_digest` of the baseline as the wizard preview listed it.
    pub plan_digest: String,
}

/// Writes the previewed baseline rows as one parameter batch.
#[utoipa::path(post, path = "/vehicles/{sysid}/baseline/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = BaselineApplyBody,
    responses((status = 200, description = "The batch as written")))]
pub(crate) async fn baseline_apply(
    _actor: Actor,
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<BaselineApplyBody>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: baseline apply")
}
