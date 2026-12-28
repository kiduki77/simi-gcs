//! `/api/ops/v1/mission-templates` routes: list, save, delete and insert.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use super::{MissionTemplate, StoredMissionTemplate, TemplateError, TemplateKey, Templates};
use crate::plan::{PlanPoint, PlanStep};

const AUDITED_IN_TRANSACTION: &str =
    "audited in the write's own transaction, so the row exists exactly when the write committed";

/// The template routes, for `/api/ops/v1`.
pub fn routes(templates: Templates) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let write = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
        assistant: AssistantClass::Forbidden,
    };
    let insert = RouteSpec {
        audit: Audit::NotAudited("changes nothing: the steps go back to the caller"),
        ..write
    };
    Routes::new()
        .route(simi_http::handler!(list_templates), read)
        .route(simi_http::handler!(create_template), write)
        .route(simi_http::handler!(update_template), write)
        .route(simi_http::handler!(delete_template), write)
        .route(simi_http::handler!(instantiate_template), insert)
        .with_state(templates)
}

fn key(text: &str) -> Result<TemplateKey, TemplateError> {
    TemplateKey::parse(text).ok_or(TemplateError::UnknownTemplate)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MissionTemplateList {
    /// By name, then key.
    pub templates: Vec<StoredMissionTemplate>,
}

#[utoipa::path(get, path = "/mission-templates",
    responses((status = 200, body = MissionTemplateList), (status = 503, description = "`storage_unavailable`")))]
async fn list_templates(
    State(templates): State<Templates>,
) -> Result<Json<MissionTemplateList>, TemplateError> {
    Ok(Json(MissionTemplateList {
        templates: templates.list().await?,
    }))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateMissionTemplate {
    pub name: String,
    pub template: MissionTemplate,
}

#[utoipa::path(post, path = "/mission-templates", request_body = CreateMissionTemplate,
    responses(
        (status = 200, body = StoredMissionTemplate),
        (status = 422, description = "`invalid_template` with its `problems`, or `invalid_template_name`"),
    ))]
async fn create_template(
    actor: Actor,
    State(templates): State<Templates>,
    Json(body): Json<CreateMissionTemplate>,
) -> Result<Json<StoredMissionTemplate>, TemplateError> {
    Ok(Json(
        templates.create(body.name, body.template, actor).await?,
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMissionTemplate {
    /// The revision the edit started from.
    pub base_revision: u32,
    pub name: String,
    pub template: MissionTemplate,
}

#[utoipa::path(patch, path = "/mission-templates/{key}", params(("key" = String, Path)),
    request_body = UpdateMissionTemplate,
    responses(
        (status = 200, body = StoredMissionTemplate),
        (status = 404, description = "`unknown_template`"),
        (status = 409, description = "`revision_conflict`, with `current_revision`"),
        (status = 422, description = "`invalid_template` with its `problems`, or `invalid_template_name`"),
    ))]
async fn update_template(
    actor: Actor,
    State(templates): State<Templates>,
    Path(text): Path<String>,
    Json(body): Json<UpdateMissionTemplate>,
) -> Result<Json<StoredMissionTemplate>, TemplateError> {
    let saved = templates
        .update(
            key(&text)?,
            body.base_revision,
            body.name,
            body.template,
            actor,
        )
        .await?;
    Ok(Json(saved))
}

#[utoipa::path(delete, path = "/mission-templates/{key}", params(("key" = String, Path)),
    responses((status = 204), (status = 404, description = "`unknown_template`")))]
async fn delete_template(
    actor: Actor,
    State(templates): State<Templates>,
    Path(text): Path<String>,
) -> Result<StatusCode, TemplateError> {
    templates.delete(key(&text)?, actor).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InstantiateMissionTemplate {
    /// Where the template's anchor lands.
    pub anchor: PlanPoint,
}

#[utoipa::path(post, path = "/mission-templates/{key}/instantiate", params(("key" = String, Path)),
    request_body = InstantiateMissionTemplate,
    responses(
        (status = 200, body = Vec<PlanStep>),
        (status = 404, description = "`unknown_template`"),
        (status = 422, description = "`invalid_anchor`"),
        (status = 503, description = "`storage_unavailable`"),
    ))]
async fn instantiate_template(
    State(templates): State<Templates>,
    Path(text): Path<String>,
    Json(body): Json<InstantiateMissionTemplate>,
) -> Result<Json<Vec<PlanStep>>, TemplateError> {
    Ok(Json(templates.instantiate(key(&text)?, body.anchor).await?))
}

impl DomainError for TemplateError {
    fn code(&self) -> &'static str {
        match self {
            TemplateError::UnknownTemplate => "unknown_template",
            TemplateError::RevisionConflict { .. } => "revision_conflict",
            TemplateError::InvalidTemplate(_) => "invalid_template",
            TemplateError::InvalidName => "invalid_template_name",
            TemplateError::InvalidAnchor => "invalid_anchor",
            TemplateError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            TemplateError::UnknownTemplate => StatusCode::NOT_FOUND,
            TemplateError::RevisionConflict { .. } => StatusCode::CONFLICT,
            TemplateError::InvalidTemplate(_)
            | TemplateError::InvalidName
            | TemplateError::InvalidAnchor => StatusCode::UNPROCESSABLE_ENTITY,
            TemplateError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            TemplateError::RevisionConflict { current } => {
                params.insert("current_revision".to_owned(), (*current).into());
            }
            TemplateError::InvalidTemplate(problems) => {
                params.insert(
                    "problems".to_owned(),
                    serde_json::to_value(problems).unwrap_or_default(),
                );
            }
            TemplateError::UnknownTemplate
            | TemplateError::InvalidName
            | TemplateError::InvalidAnchor
            | TemplateError::Storage => {}
        }
        params
    }

    /// The old server had no template routes (MIS-45).
    fn situations() -> &'static [&'static str] {
        &["errors_mission_invalid_template"]
    }
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for TemplateError {}

impl IntoResponse for TemplateError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
