//! `GET /api/fleet/v1/vehicles/{sysid}/param-compare` (spec FLT-36): the linked design's parameter
//! baseline beside the vehicle's values, and the port the assembly fills with the registry's
//! linked design.

use axum::Json;
use axum::extract::{Path, State};
use design_api::{ParamBaseline, VehicleDesignRef};
use ops_api::Sysid;
use simi_http::{AssistantClass, Audit, Auth, BoxFuture, Role, RouteSpec};

use crate::params::WriteError;
use crate::wizard::Setup;

pub(crate) const COMPARE: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("read only"),
    assistant: AssistantClass::Read,
};

/// The registry could not say which design the vehicle is linked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignUnavailable;

/// The design linked to a registered vehicle. `None` when the vehicle has no design or is not
/// registered.
pub trait LinkedDesigns: Send + Sync {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<(VehicleDesignRef, ParamBaseline)>, DesignUnavailable>>;
}

/// The linked design's values for the vehicle's firmware beside the vehicle's current values.
#[utoipa::path(get, path = "/vehicles/{sysid}/param-compare",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, description = "The comparison")))]
pub(crate) async fn param_compare(
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: param compare")
}
