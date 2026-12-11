//! Autopilot reboot (spec FLT-32). The reboot ends the vehicle's calibration session first, never
//! overrides the vehicle's own armed refusal, drops the fetched parameter list, and holds the
//! vehicle's setup turn until a list fetched after the reboot lands.

use axum::extract::{Path, State};
use axum::response::Response;
use serde::Deserialize;
use simi_http::Actor;
use utoipa::ToSchema;

use crate::calibration::Calibrations;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RebootBody {
    /// The operator states that the vehicle's links drop while it restarts.
    pub link_drop_acknowledged: bool,
}

/// Reboots a disarmed vehicle's autopilot.
#[utoipa::path(post, path = "/vehicles/{sysid}/reboot",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = RebootBody,
    responses((status = 200)))]
pub(crate) async fn reboot(
    _actor: Actor,
    State(_calibrations): State<Calibrations>,
    Path(_sysid): Path<u8>,
    axum::Json(_body): axum::Json<RebootBody>,
) -> Response {
    todo!("G5-17")
}
