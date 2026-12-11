//! `POST /api/fleet/v1/vehicles/{sysid}/setup-wizard/preview` and `.../setup-wizard/apply`
//! (spec FLT-34): the guided setup's questions, prefills, matching baselines and the exact change
//! list, and the administrator's apply of that list through the parameter batch (FLT-30).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Clock;
use serde::Deserialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;

use crate::compare::LinkedDesigns;
use crate::params::{ParamWrites, WriteError};

const PREVIEW: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Operator),
    audit: Audit::NotAudited("reads the vehicle and changes nothing"),
    assistant: AssistantClass::Forbidden,
};

pub(crate) const APPLY: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the values read back"),
    assistant: AssistantClass::Forbidden,
};

/// The setup wizard, baseline apply, design comparison and design proposal routes.
#[derive(Clone)]
#[expect(dead_code, reason = "G5-18 implementation reads these")]
pub struct Setup {
    writes: ParamWrites,
    designs: Arc<dyn LinkedDesigns>,
    clock: Arc<dyn Clock>,
}

impl Setup {
    /// `clock` judges how fresh the vehicle's telemetry is.
    pub fn new(
        writes: ParamWrites,
        designs: Arc<dyn LinkedDesigns>,
        clock: Arc<dyn Clock>,
    ) -> Setup {
        Setup {
            writes,
            designs,
            clock,
        }
    }

    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(setup_wizard_preview), PREVIEW)
            .route(simi_http::handler!(setup_wizard_apply), APPLY)
            .route(
                simi_http::handler!(crate::baseline::baseline_apply),
                crate::baseline::APPLY,
            )
            .route(
                simi_http::handler!(crate::compare::param_compare),
                crate::compare::COMPARE,
            )
            .route(
                simi_http::handler!(crate::proposal::proposal_preview),
                PREVIEW,
            )
            .route(simi_http::handler!(crate::proposal::proposal_apply), APPLY)
            .with_state(self.clone())
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupWizardBody {
    /// Answers by question key.
    pub answers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupWizardApplyBody {
    pub answers: BTreeMap<String, String>,
    /// The `plan.plan_digest` of the preview being confirmed.
    pub plan_digest: String,
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

/// The wizard's questions for this vehicle, its prefills and matching baselines, and the change
/// list the answers make.
#[utoipa::path(post, path = "/vehicles/{sysid}/setup-wizard/preview",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = SetupWizardBody,
    responses((status = 200, description = "The wizard as answered so far")))]
pub(crate) async fn setup_wizard_preview(
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<SetupWizardBody>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: setup wizard preview")
}

/// Writes the previewed change list as one parameter batch, refused while the vehicle is armed or
/// its armed state is unknown.
#[utoipa::path(post, path = "/vehicles/{sysid}/setup-wizard/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = SetupWizardApplyBody,
    responses((status = 200, description = "The batch as written")))]
pub(crate) async fn setup_wizard_apply(
    _actor: Actor,
    State(_setup): State<Setup>,
    Path(_sysid): Path<u8>,
    Json(_body): Json<SetupWizardApplyBody>,
) -> Result<Json<serde_json::Value>, WriteError> {
    todo!("G5-18: setup wizard apply")
}
