//! Reinspection missions (G6-09d, spec REC-15): a one-vehicle survey mission over the open
//! reshoot zones of a sortie's judgment, saved into the library with its `reinspects` edge.

#![allow(
    dead_code,
    unused_variables,
    reason = "frozen scaffold of the G6-09d acceptance tests; the implementation wires the route"
)]

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_mission::Library;
use ops_mission::library::MissionKey;
use ops_records::judgment::service::Judgments;
use serde::{Deserialize, Serialize};
use simi_http::{ApiError, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_store::Store;
use utoipa::ToSchema;

/// What the reinspection route reads and writes.
pub(crate) struct ReinspectParts {
    pub store: Store,
    pub library: Library,
    pub judgments: Judgments,
}

impl ReinspectParts {
    pub fn new(store: Store, library: Library, judgments: Judgments) -> ReinspectParts {
        ReinspectParts {
            store,
            library,
            judgments,
        }
    }
}

/// `POST /sorties/{device_id}/{sortie_id}/reinspection-mission` body.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct ReinspectionRequest {
    /// The `input_key` of the judgment the operator read.
    pub input_key: String,
    pub vehicles: u32,
    pub name: Option<String>,
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ReinspectionAnswer {
    /// `false` when an earlier request for the same judgment made the mission.
    pub created: bool,
    pub mission: ReinspectionMission,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ReinspectionMission {
    pub key: MissionKey,
    pub revision: u32,
    pub name: String,
}

/// `POST /sorties/{device_id}/{sortie_id}/reinspection-mission`, to nest under `/api/ops/v1`.
pub(crate) fn routes(parts: ReinspectParts) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(reinspection_mission),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("audited in the library's own transaction"),
                assistant: AssistantClass::Proposal,
            },
        )
        .with_state(Arc::new(parts))
}

#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/reinspection-mission",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = ReinspectionRequest,
    responses(
        (status = 201, body = ReinspectionAnswer),
        (status = 200, body = ReinspectionAnswer),
    ))]
async fn reinspection_mission(
    State(parts): State<Arc<ReinspectParts>>,
    Path((device_id, sortie_id)): Path<(String, String)>,
    Json(request): Json<ReinspectionRequest>,
) -> Result<(StatusCode, Json<ReinspectionAnswer>), ApiError> {
    todo!("G6-09d: build and save the reinspection mission")
}

#[cfg(test)]
#[path = "reinspect_tests.rs"]
mod tests;
