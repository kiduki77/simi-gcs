//! `POST /reshoot-requests`, `GET /reshoot-requests/{id}/plan`,
//! `POST /reshoot-requests/{id}/approve` and `POST /reshoot-requests/{id}/reject` under
//! `/api/ops/v1`, all for a logged-in operator. A service token, the paired Studio's included,
//! is refused: Studio's requests come in through [`ReshootIntake`] in process.

use std::collections::HashSet;
use std::future::Future;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::{Permit, Sysid};
use serde::Deserialize;
use simi_http::{Actor, ApiError, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::ToSchema;
use world_api::ReshootRequestId;
use world_api::reshoot::{MAX_REQUEST_BYTES, ReshootRequest, TargetId, parse};

use super::{
    Approve, Intake, MAX_NOTE_CHARS, ReshootApproval, ReshootDecisions, ReshootError,
    ReshootIntake, ReshootPlan,
};
use crate::upload::http::UploadPermit;

#[derive(Clone)]
struct Reshoots {
    intake: ReshootIntake,
    decisions: ReshootDecisions,
}

/// A file posted here goes through the same intake as the in-process callers.
pub fn routes(intake: ReshootIntake, decisions: ReshootDecisions) -> Routes {
    let operator = |audit| RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit,
        assistant: AssistantClass::Forbidden,
    };
    let decision =
        Audit::NotAudited("audited in the decision's own transaction with the request and sysid");
    Routes::new()
        .route(
            simi_http::handler!(post_reshoot_request),
            operator(Audit::NotAudited(
                "a proposal: the row keeps who sent it, and only the decision is audited",
            )),
        )
        .route(
            simi_http::handler!(plan_reshoot_request),
            operator(Audit::NotAudited(
                "read only, but for received becoming planned",
            )),
        )
        .route(
            simi_http::handler!(approve_reshoot_request),
            operator(decision),
        )
        .route(
            simi_http::handler!(reject_reshoot_request),
            operator(decision),
        )
        .with_state(Reshoots { intake, decisions })
}

/// Runs `work` to its end even when the caller goes away, so a row and its audit are never cut.
async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    match tokio::spawn(work).await {
        Ok(done) => done,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

fn request_id(text: &str) -> Result<ReshootRequestId, ReshootError> {
    text.parse().map_err(|_| ReshootError::UnknownRequest)
}

/// Takes a reshoot request file in and plans it. 201 when new, 200 when the same request was
/// already stored. `plan` is `null` while the fences or the altitude limit are unknown, or once
/// the request is decided.
#[utoipa::path(post, path = "/reshoot-requests", request_body = ReshootRequest,
    responses(
        (status = 201, body = Intake),
        (status = 200, body = Intake),
        (status = 409, description = "`reshoot_request_conflict` with `id`"),
        (status = 413, description = "`reshoot_request_too_large` with `max_bytes`"),
        (status = 422, description = "`invalid_reshoot_request` with `field` and `reason`"),
    ))]
async fn post_reshoot_request(
    actor: Actor,
    State(api): State<Reshoots>,
    body: Bytes,
) -> Result<(StatusCode, Json<Intake>), ApiError> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err(ReshootError::TooLarge.into());
    }
    let request = parse(&body).map_err(ReshootError::InvalidRequest)?;
    let (intake, fresh) = detached(async move { api.intake.file(request, actor).await })
        .await
        .map_err(ReshootError::from)?;
    let status = if fresh {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(intake)))
}

/// A fresh plan of an undecided request, judged against what is known now. A `received`
/// request becomes `planned`.
#[utoipa::path(get, path = "/reshoot-requests/{id}/plan", params(("id" = String, Path)),
    responses(
        (status = 200, body = ReshootPlan),
        (status = 404, description = "`unknown_reshoot_request`"),
        (status = 409, description = "`reshoot_already_decided` with `status`"),
        (status = 503, description = "`fences_unknown` or `altitude_limit_unknown`"),
    ))]
async fn plan_reshoot_request(
    State(api): State<Reshoots>,
    Path(id): Path<String>,
) -> Result<Json<ReshootPlan>, ApiError> {
    let id = request_id(&id)?;
    Ok(Json(
        detached(async move { api.decisions.plan(id).await }).await?,
    ))
}

/// What the operator approves. There is no airspace field: a target dropped for airspace never
/// comes back through an approval.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApproveBody {
    /// The one vehicle the mission may upload to, 1 to 250.
    pub sysid: i64,
    /// Kept targets, each once, flown in request order.
    pub accepted: Vec<String>,
    /// Needed when an accepted target is above the altitude limit.
    #[serde(default)]
    pub altitude_permit: Option<UploadPermit>,
    /// At most 500 characters.
    #[serde(default)]
    pub note: Option<String>,
}

/// Plans the accepted targets again and stores their mission in the library with the approval,
/// for one vehicle. Only that revision uploads, only to that vehicle.
#[utoipa::path(post, path = "/reshoot-requests/{id}/approve", params(("id" = String, Path)),
    request_body = ApproveBody,
    responses(
        (status = 200, body = ReshootApproval),
        (status = 409, description = "`reshoot_target_not_kept` with `targets`, \
            `altitude_permit_required` with `targets` and `limit_m`, `reshoot_already_decided` \
            or `reshoot_not_planned` with `status`"),
        (status = 422, description = "`invalid_approval` with `field` and `reason`, or \
            `invalid_permit`"),
        (status = 503, description = "`fences_unknown` or `altitude_limit_unknown`"),
    ))]
async fn approve_reshoot_request(
    actor: Actor,
    State(api): State<Reshoots>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<ReshootApproval>, ApiError> {
    let approve = approve_body(&body)?;
    let id = request_id(&id)?;
    let approval = detached(async move { api.decisions.approve(id, approve, actor).await }).await?;
    Ok(Json(approval))
}

fn approve_body(body: &[u8]) -> Result<Approve, ReshootError> {
    let invalid = |field: &'static str, reason: &str| ReshootError::InvalidApproval {
        field,
        reason: reason.to_owned(),
    };
    let body: ApproveBody =
        serde_json::from_slice(body).map_err(|error| invalid("body", &error.to_string()))?;
    let sysid = u8::try_from(body.sysid)
        .ok()
        .filter(|sysid| (1..=250).contains(sysid))
        .and_then(Sysid::new)
        .ok_or_else(|| invalid("sysid", "out_of_range"))?;
    if body.accepted.is_empty() {
        return Err(invalid("accepted", "empty"));
    }
    let mut seen = HashSet::new();
    if let Some(twice) = body.accepted.iter().find(|id| !seen.insert(id.as_str())) {
        return Err(invalid("accepted", &format!("duplicate {twice}")));
    }
    let accepted = body
        .accepted
        .into_iter()
        .map(|id| serde_json::from_value::<TargetId>(serde_json::Value::String(id)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("accepted", "invalid_id"))?;
    let altitude_permit = body
        .altitude_permit
        .map(|given| {
            Permit::new(&given.number, given.note.as_deref()).map_err(|error| {
                ReshootError::InvalidPermit {
                    field: match error.field {
                        "number" => "altitude_permit.number",
                        _ => "altitude_permit.note",
                    },
                    reason: error.reason,
                }
            })
        })
        .transpose()?;
    Ok(Approve {
        sysid,
        accepted,
        altitude_permit,
        note: note(body.note).map_err(|reason| ReshootError::InvalidApproval {
            field: "note",
            reason,
        })?,
    })
}

/// `None` when blank; trimmed, at most [`MAX_NOTE_CHARS`].
fn note(note: Option<String>) -> Result<Option<String>, String> {
    let Some(note) = note.map(|note| note.trim().to_owned()) else {
        return Ok(None);
    };
    if note.is_empty() {
        return Ok(None);
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err("too_long".to_owned());
    }
    Ok(Some(note))
}

#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RejectBody {
    /// At most 500 characters.
    #[serde(default)]
    pub note: Option<String>,
}

/// Rejects a planned request. Nothing is stored in the library.
#[utoipa::path(post, path = "/reshoot-requests/{id}/reject", params(("id" = String, Path)),
    request_body = RejectBody,
    responses(
        (status = 200, body = Intake),
        (status = 409, description = "`reshoot_already_decided` or `reshoot_not_planned` with \
            `status`"),
        (status = 422, description = "`invalid_rejection` with `field` and `reason`"),
    ))]
async fn reject_reshoot_request(
    actor: Actor,
    State(api): State<Reshoots>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Intake>, ApiError> {
    let invalid =
        |field: &'static str, reason: String| ReshootError::InvalidRejection { field, reason };
    let body: RejectBody = if body.is_empty() {
        RejectBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|error| invalid("body", error.to_string()))?
    };
    let note = note(body.note).map_err(|reason| invalid("note", reason))?;
    let id = request_id(&id)?;
    Ok(Json(
        detached(async move { api.decisions.reject(id, note, actor).await }).await?,
    ))
}
