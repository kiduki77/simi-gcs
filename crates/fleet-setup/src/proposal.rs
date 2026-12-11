//! `POST /api/fleet/v1/vehicles/{sysid}/param-proposal/preview` and `.../param-proposal/apply`
//! (spec FLT-36): a design's parameter proposal beside the vehicle's values, and the
//! administrator's apply of the rows they picked through the parameter batch (FLT-30).

use axum::Json;
use axum::extract::{Path, State};
use serde::Deserialize;
use simi_http::Actor;
use utoipa::ToSchema;

use crate::params::WriteError;
use crate::wizard::Setup;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalPreviewBody {
    /// A `ParamProposal` as its file holds it.
    #[schema(value_type = Object)]
    pub proposal: serde_json::Value,
    /// The rows to plan. Without it, nothing is planned.
    #[serde(default)]
    pub selected: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalApplyBody {
    #[schema(value_type = Object)]
    pub proposal: serde_json::Value,
    /// 1 to 256 parameter names of the proposal.
    pub selected: Vec<String>,
    pub plan_digest: String,
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

/// The proposal's rows beside the vehicle's values, which of them can be picked, and the plan for
/// the picked rows.
#[utoipa::path(post, path = "/vehicles/{sysid}/param-proposal/preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ProposalPreviewBody,
    responses((status = 200, description = "The proposal beside the vehicle")))]
pub(crate) async fn proposal_preview(
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<ProposalPreviewBody>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: proposal preview")
}

/// Writes the picked rows as one parameter batch.
#[utoipa::path(post, path = "/vehicles/{sysid}/param-proposal/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ProposalApplyBody,
    responses((status = 200, description = "The batch as written")))]
pub(crate) async fn proposal_apply(
    _actor: Actor,
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<ProposalApplyBody>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: proposal apply")
}
