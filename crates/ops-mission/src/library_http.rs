//! `/api/ops/v1/missions` library routes: list, save, move, delete, revisions, revert, export
//! and import.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use crate::file::{FileFormat, ImportError, MAX_IMPORT_BYTES, MissionFile};
use crate::http::FenceSource;
use crate::library::{
    ImportRequest, Imported, Library, LibraryError, Mission, MissionKey, MissionRevision,
    MissionSummary, RevisionInfo,
};
use crate::plan::MissionPlan;
use crate::qgc::{self, ExportError, QgcError};

const AUDITED_IN_TRANSACTION: &str = "audited in the change's own transaction with the revisions \
     it read and wrote, so the row exists exactly when the change committed";

#[derive(Clone)]
struct LibraryApi {
    library: Library,
    fences: Arc<dyn FenceSource>,
}

/// The library routes, for `/api/ops/v1`. Exports read the fence registry for the fences a
/// `.plan` carries.
pub fn routes(library: Library, fences: Arc<dyn FenceSource>) -> Routes {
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
    Routes::new()
        .route(simi_http::handler!(list_missions), read)
        // A card tool: the assistant only drafts a save the operator approves (G7-07).
        .route(
            simi_http::handler!(create_mission),
            RouteSpec {
                assistant: AssistantClass::Proposal,
                ..write
            },
        )
        .route(simi_http::handler!(get_mission), read)
        .route(simi_http::handler!(update_mission), write)
        .route(simi_http::handler!(move_mission), write)
        .route(simi_http::handler!(delete_mission), write)
        .route(simi_http::handler!(list_revisions), read)
        .route(simi_http::handler!(get_revision), read)
        .route(simi_http::handler!(revert_mission), write)
        .route(simi_http::handler!(export_mission), read)
        .route(simi_http::handler!(import_mission), write)
        .with_state(LibraryApi { library, fences })
}

fn key(text: &str) -> Result<MissionKey, LibraryError> {
    MissionKey::parse(text).ok_or(LibraryError::UnknownMission)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MissionList {
    /// Missions not deleted, by folder then name.
    pub missions: Vec<MissionSummary>,
}

#[utoipa::path(get, path = "/missions", responses((status = 200, body = MissionList)))]
async fn list_missions(State(api): State<LibraryApi>) -> Result<Json<MissionList>, LibraryError> {
    Ok(Json(MissionList {
        missions: api.library.list().await?,
    }))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateMission {
    /// `null` is the top level.
    pub folder: Option<String>,
    /// Its `name` is the mission's name.
    pub plan: MissionPlan,
}

/// Saves a new mission as revision 1. A plan that does not pass the plan check is not stored.
#[utoipa::path(post, path = "/missions", request_body = CreateMission,
    responses(
        (status = 200, body = Mission),
        (status = 422, description = "`invalid_mission` with the plan's `issues`, `invalid_mission_name` or `invalid_folder`"),
    ))]
async fn create_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Json(body): Json<CreateMission>,
) -> Result<Json<Mission>, LibraryError> {
    Ok(Json(
        api.library.create(body.folder, body.plan, actor).await?,
    ))
}

#[utoipa::path(get, path = "/missions/{key}", params(("key" = String, Path)),
    responses((status = 200, body = Mission), (status = 404, description = "`unknown_mission`")))]
async fn get_mission(
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
) -> Result<Json<Mission>, LibraryError> {
    Ok(Json(api.library.get(key(&text)?).await?))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMission {
    /// The revision the edit started from.
    pub base_revision: u32,
    pub plan: MissionPlan,
}

/// Saves the plan as the next revision. Refused with `revision_conflict` and `current_revision`
/// when another save got there first; nothing changes, and the screen offers to reload or save
/// under a new name.
#[utoipa::path(patch, path = "/missions/{key}", params(("key" = String, Path)),
    request_body = UpdateMission,
    responses(
        (status = 200, body = Mission),
        (status = 404, description = "`unknown_mission`"),
        (status = 409, description = "`revision_conflict`, with `current_revision`"),
        (status = 422, description = "`invalid_mission` with the plan's `issues`, or `invalid_mission_name`"),
    ))]
async fn update_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
    Json(body): Json<UpdateMission>,
) -> Result<Json<Mission>, LibraryError> {
    let mission = api
        .library
        .update(key(&text)?, body.base_revision, body.plan, actor)
        .await?;
    Ok(Json(mission))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveMission {
    /// The folder to move to; `null` is the top level.
    pub folder: Option<String>,
}

/// Moves a mission to another folder. Not a new revision.
#[utoipa::path(post, path = "/missions/{key}/move", params(("key" = String, Path)),
    request_body = MoveMission,
    responses((status = 200, body = MissionSummary), (status = 404, description = "`unknown_mission`")))]
async fn move_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
    Json(body): Json<MoveMission>,
) -> Result<Json<MissionSummary>, LibraryError> {
    Ok(Json(
        api.library.move_to(key(&text)?, body.folder, actor).await?,
    ))
}

/// Takes a mission off the list. Its revisions stay for the records that name them.
#[utoipa::path(delete, path = "/missions/{key}", params(("key" = String, Path)),
    responses((status = 204), (status = 404, description = "`unknown_mission`")))]
async fn delete_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
) -> Result<StatusCode, LibraryError> {
    api.library.delete(key(&text)?, actor).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RevisionList {
    /// Newest first.
    pub revisions: Vec<RevisionInfo>,
}

#[utoipa::path(get, path = "/missions/{key}/revisions", params(("key" = String, Path)),
    responses((status = 200, body = RevisionList), (status = 404, description = "`unknown_mission`")))]
async fn list_revisions(
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
) -> Result<Json<RevisionList>, LibraryError> {
    Ok(Json(RevisionList {
        revisions: api.library.revisions(key(&text)?).await?,
    }))
}

#[utoipa::path(get, path = "/missions/{key}/revisions/{revision}",
    params(("key" = String, Path), ("revision" = u32, Path)),
    responses(
        (status = 200, body = MissionRevision),
        (status = 404, description = "`unknown_mission` or `unknown_revision`"),
    ))]
async fn get_revision(
    State(api): State<LibraryApi>,
    Path((text, revision)): Path<(String, u32)>,
) -> Result<Json<MissionRevision>, LibraryError> {
    Ok(Json(api.library.revision(key(&text)?, revision).await?))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RevertMission {
    /// The revision the screen shows as current.
    pub base_revision: u32,
    /// The revision whose plan to save again.
    pub revision: u32,
}

/// Saves an old revision's plan as the next revision. History is never rewritten.
#[utoipa::path(post, path = "/missions/{key}/revert", params(("key" = String, Path)),
    request_body = RevertMission,
    responses(
        (status = 200, body = Mission),
        (status = 404, description = "`unknown_mission` or `unknown_revision`"),
        (status = 409, description = "`revision_conflict`, with `current_revision`"),
        (status = 422, description = "`invalid_mission`: the old plan fails today's plan check"),
    ))]
async fn revert_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
    Json(body): Json<RevertMission>,
) -> Result<Json<Mission>, LibraryError> {
    let mission = api
        .library
        .revert(key(&text)?, body.base_revision, body.revision, actor)
        .await?;
    Ok(Json(mission))
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ExportQuery {
    #[param(inline)]
    format: FileFormat,
    /// For `qgc`: the lane whose vehicle the file is for. Left out for a plan without lanes.
    lane: Option<String>,
}

/// The mission as a file. `simi` is the plan as stored. `qgc` is the `.plan` one vehicle flies,
/// with the items upload sends and the fences the plan flies under.
#[utoipa::path(get, path = "/missions/{key}/export", params(("key" = String, Path), ExportQuery),
    responses(
        (status = 200, body = MissionFile),
        (status = 404, description = "`unknown_mission`"),
        (status = 422, description = "`invalid_mission` with the lane's `issues` (an unknown or missing lane is `unknown_lane`), or `qgc_no_home`"),
        (status = 503, description = "`fences_unknown`"),
    ))]
async fn export_mission(
    State(api): State<LibraryApi>,
    Path(text): Path<String>,
    Query(query): Query<ExportQuery>,
) -> Result<Json<MissionFile>, LibraryError> {
    let mission = api.library.get(key(&text)?).await?;
    let file = match query.format {
        FileFormat::Simi => MissionFile::Simi(mission.plan),
        FileFormat::Qgc => {
            let fences = api.fences.plan_fences();
            let file =
                qgc::export(&mission.plan, query.lane.as_deref(), &fences).map_err(|error| {
                    match error {
                        ExportError::Issues(issues) => LibraryError::InvalidPlan(issues),
                        ExportError::NoHome => LibraryError::ExportNoHome,
                        ExportError::FencesUnknown => LibraryError::FencesUnknown,
                    }
                })?;
            MissionFile::Qgc(file)
        }
    };
    Ok(Json(file))
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ImportQuery {
    #[param(inline)]
    format: FileFormat,
    /// The mission's name. Needed for `qgc`; for `simi` it replaces the plan's own.
    name: Option<String>,
    /// `null` or left out is the top level.
    folder: Option<String>,
}

/// A mission file's bytes.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
#[expect(dead_code, reason = "only describes the request body")]
struct MissionFileBody(Vec<u8>);

/// Imports a file, the request body as is, as a new mission at revision 1. A name another
/// mission has gets ` (2)`. A QGC file is read exactly or refused; what a plan does not keep
/// (fences, rally points) is counted in `not_imported`.
#[utoipa::path(post, path = "/missions/import", params(ImportQuery),
    request_body(content = inline(MissionFileBody), content_type = "application/octet-stream",
        description = "A Simi plan (.json) or a QGC .plan file"),
    responses(
        (status = 200, body = Imported),
        (status = 413, description = "`import_too_large`, with `max_bytes`"),
        (status = 422, description = "An `import_` or `qgc_` code naming what the file got wrong, or `invalid_mission` with the plan's `issues`"),
    ))]
async fn import_mission(
    actor: Actor,
    State(api): State<LibraryApi>,
    Query(query): Query<ImportQuery>,
    body: Body,
) -> Result<Json<Imported>, LibraryError> {
    let bytes = axum::body::to_bytes(body, MAX_IMPORT_BYTES)
        .await
        .map_err(|_| LibraryError::Import(ImportError::TooLarge))?;
    let request = ImportRequest {
        format: query.format,
        bytes: bytes.to_vec(),
        name: query.name,
        folder: query.folder,
    };
    Ok(Json(api.library.import(request, actor).await?))
}

impl DomainError for LibraryError {
    fn code(&self) -> &'static str {
        match self {
            LibraryError::UnknownMission => "unknown_mission",
            LibraryError::UnknownRevision => "unknown_revision",
            LibraryError::RevisionConflict { .. } => "revision_conflict",
            LibraryError::InvalidPlan(_) => "invalid_mission",
            LibraryError::InvalidName => "invalid_mission_name",
            LibraryError::InvalidFolder => "invalid_folder",
            LibraryError::ExportNoHome => "qgc_no_home",
            LibraryError::FencesUnknown => "fences_unknown",
            LibraryError::Storage => "storage_unavailable",
            LibraryError::Import(error) => match error {
                ImportError::TooLarge => "import_too_large",
                ImportError::NotJson { .. } => "import_not_json",
                ImportError::PlanInvalid { .. } => "import_plan_invalid",
                ImportError::NameRequired => "import_name_required",
                ImportError::Qgc(error) => match error {
                    QgcError::NotAPlan => "qgc_not_a_plan",
                    QgcError::VersionUnsupported { .. } => "qgc_version_unsupported",
                    QgcError::Malformed { .. } => "qgc_malformed",
                    QgcError::TooManyItems { .. } => "qgc_too_many_items",
                    QgcError::ComplexItem { .. } => "qgc_complex_item",
                    QgcError::CommandUnsupported { .. } => "qgc_command_unsupported",
                    QgcError::FrameUnsupported { .. } => "qgc_frame_unsupported",
                    QgcError::AutoContinueOff { .. } => "qgc_auto_continue_off",
                    QgcError::DuplicateJumpId { .. } => "qgc_duplicate_jump_id",
                    QgcError::JumpTargetMissing { .. } => "qgc_jump_target_missing",
                    QgcError::ValueMissing { .. } => "qgc_value_missing",
                    QgcError::NotRepresentable { .. } => "qgc_not_representable",
                },
            },
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            LibraryError::UnknownMission | LibraryError::UnknownRevision => StatusCode::NOT_FOUND,
            LibraryError::RevisionConflict { .. } => StatusCode::CONFLICT,
            LibraryError::Import(ImportError::TooLarge) => StatusCode::PAYLOAD_TOO_LARGE,
            LibraryError::InvalidPlan(_)
            | LibraryError::InvalidName
            | LibraryError::InvalidFolder
            | LibraryError::ExportNoHome
            | LibraryError::Import(_) => StatusCode::UNPROCESSABLE_ENTITY,
            LibraryError::FencesUnknown | LibraryError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |name: &str, value: serde_json::Value| {
            params.insert(name.to_owned(), value);
        };
        match self {
            LibraryError::RevisionConflict { current } => {
                put("current_revision", (*current).into());
            }
            LibraryError::InvalidPlan(issues) => {
                put("issues", serde_json::to_value(issues).unwrap_or_default());
            }
            LibraryError::Import(ImportError::TooLarge) => {
                put("max_bytes", MAX_IMPORT_BYTES.into());
            }
            LibraryError::Import(ImportError::NotJson { line, column }) => {
                put("line", (*line).into());
                put("column", (*column).into());
            }
            LibraryError::Import(ImportError::PlanInvalid { detail }) => {
                put("detail", detail.as_str().into());
            }
            LibraryError::Import(ImportError::Qgc(error)) => qgc_params(error, &mut put),
            _ => {}
        }
        params
    }

    /// The old library's refusals. `not_installed` and `storage_disabled` were its database-less
    /// modes, gone with SQLite always there (MIS-18); `mission_key_taken` cannot happen with
    /// server-made keys; `nothing_to_update` cannot be sent, as a move names its folder.
    fn situations() -> &'static [&'static str] {
        &[
            "mission_library_delete_mission_unknown_mission",
            "mission_library_invalid_mission",
            "mission_library_mission_key_taken",
            "mission_library_require_store_not_installed",
            "mission_library_require_store_storage_disabled",
            "mission_library_revise_mission_unknown_mission",
            "mission_library_storage_unavailable",
            "mission_library_update_mission_nothing_to_update",
            "mission_library_update_mission_unknown_mission",
            "mission_library_update_mission_unknown_mission_2",
            "errors_mission_invalid_input",
            // Answered as `invalid_mission` with the plan's issues.
            "errors_mission_unknown_required_step",
            "errors_mission_unsupported_command",
            "errors_mission_unsupported_frame",
            "errors_mission_validation_failed",
        ]
    }
}

fn qgc_params(error: &QgcError, put: &mut impl FnMut(&str, serde_json::Value)) {
    match error {
        QgcError::NotAPlan => {}
        QgcError::VersionUnsupported { file, mission } => {
            put("version", (*file).into());
            put("mission_version", (*mission).into());
        }
        QgcError::Malformed { item, detail } => {
            if let Some(item) = item {
                put("item", (*item).into());
            }
            put("detail", detail.as_str().into());
        }
        QgcError::TooManyItems { count, max } => {
            put("count", (*count).into());
            put("max", (*max).into());
        }
        QgcError::ComplexItem { item } | QgcError::AutoContinueOff { item } => {
            put("item", (*item).into());
        }
        QgcError::CommandUnsupported { item, command } => {
            put("item", (*item).into());
            put("command", (*command).into());
        }
        QgcError::FrameUnsupported { item, frame } => {
            put("item", (*item).into());
            put("frame", (*frame).into());
        }
        QgcError::DuplicateJumpId { item, id } => {
            put("item", (*item).into());
            put("do_jump_id", (*id).into());
        }
        QgcError::JumpTargetMissing { item, target } => {
            put("item", (*item).into());
            put("target", (*target).into());
        }
        QgcError::ValueMissing { item, param } => {
            put("item", (*item).into());
            put("param", (*param).into());
        }
        QgcError::NotRepresentable { item, field } => {
            put("item", (*item).into());
            put("field", (*field).into());
        }
    }
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for LibraryError {}

impl IntoResponse for LibraryError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
