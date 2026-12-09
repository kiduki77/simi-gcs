//! `/api/assistant/v1`. Nothing here is offered to the assistant as a write: a turn, a key, or a
//! setting change is never something it may propose.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, EventKind, HttpError, Role, RouteSpec, Routes,
};
use simi_secrets::{Secret, SecretInfo};
use utoipa::ToSchema;

use crate::error::AssistantError;
use crate::settings::{AssistantSettings, ProviderId};
use crate::turn::{TurnReply, TurnRequest};
use crate::{Assistant, ProviderList};

const SETTINGS_UPDATE: EventKind = EventKind::setting("assistant.settings.update");
const KEY_SET: EventKind = EventKind::setting("assistant.provider_key.set");
const KEY_CLEAR: EventKind = EventKind::setting("assistant.provider_key.clear");

pub fn routes(assistant: Assistant) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let admin = |kind| RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(kind),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(
            simi_http::handler!(post_turn),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("a question changes nothing"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(close_conversation),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("forgets the caller's own conversation only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(list_providers), read)
        .route(simi_http::handler!(get_settings), read)
        .route(simi_http::handler!(put_settings), admin(SETTINGS_UPDATE))
        .route(simi_http::handler!(put_key), admin(KEY_SET))
        .route(simi_http::handler!(delete_key), admin(KEY_CLEAR))
        .with_state(assistant)
}

fn user_id(actor: &Actor) -> Result<i64, ApiError> {
    match actor {
        Actor::User { id, .. } => Ok(*id),
        Actor::Service { .. } => Err(HttpError::Forbidden.into()),
    }
}

fn provider_id(text: &str) -> Result<ProviderId, AssistantError> {
    ProviderId::parse(text).ok_or(AssistantError::UnknownProvider)
}

/// Ask the assistant one question.
#[utoipa::path(post, path = "/turns", request_body = TurnRequest,
    responses((status = 200, body = TurnReply)))]
async fn post_turn(
    actor: Actor,
    State(assistant): State<Assistant>,
    Json(request): Json<TurnRequest>,
) -> Result<Json<TurnReply>, ApiError> {
    Ok(Json(assistant.turn(user_id(&actor)?, request).await?))
}

#[utoipa::path(delete, path = "/conversations/{conversation_id}",
    params(("conversation_id" = String, Path)), responses((status = 204)))]
async fn close_conversation(
    actor: Actor,
    State(assistant): State<Assistant>,
    Path(conversation_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    assistant.close_conversation(user_id(&actor)?, &conversation_id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Each provider: on or off, its state on this PC, and whether a key is stored.
#[utoipa::path(get, path = "/providers", responses((status = 200, body = ProviderList)))]
async fn list_providers(
    State(assistant): State<Assistant>,
) -> Result<Json<ProviderList>, AssistantError> {
    Ok(Json(assistant.providers().await?))
}

#[utoipa::path(get, path = "/settings", responses((status = 200, body = AssistantSettings)))]
async fn get_settings(
    State(assistant): State<Assistant>,
) -> Result<Json<AssistantSettings>, AssistantError> {
    Ok(Json(assistant.settings().await?))
}

/// Replace the whole of the settings.
#[utoipa::path(put, path = "/settings", request_body = AssistantSettings,
    responses((status = 200, body = AssistantSettings)))]
async fn put_settings(
    State(assistant): State<Assistant>,
    Json(settings): Json<AssistantSettings>,
) -> Result<Json<AssistantSettings>, AssistantError> {
    Ok(Json(assistant.replace_settings(settings).await?))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ProviderKey {
    #[schema(value_type = String)]
    key: Secret,
}

/// Store an API key for a provider, in place of a login.
#[utoipa::path(put, path = "/providers/{provider}/key", params(("provider" = ProviderId, Path)),
    request_body = ProviderKey, responses((status = 200, body = SecretInfo)))]
async fn put_key(
    State(assistant): State<Assistant>,
    Path(provider): Path<String>,
    Json(body): Json<ProviderKey>,
) -> Result<Json<SecretInfo>, AssistantError> {
    Ok(Json(
        assistant
            .set_key(provider_id(&provider)?, &body.key)
            .await?,
    ))
}

#[utoipa::path(delete, path = "/providers/{provider}/key", params(("provider" = ProviderId, Path)),
    responses((status = 204)))]
async fn delete_key(
    State(assistant): State<Assistant>,
    Path(provider): Path<String>,
) -> Result<StatusCode, AssistantError> {
    assistant.clear_key(provider_id(&provider)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
