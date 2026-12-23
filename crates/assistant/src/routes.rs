//! `/api/assistant/v1`. Nothing here is offered to the assistant as a write: a turn, a key, a
//! setting change, or a card's approval is never something it may propose, and the MCP endpoint
//! is not a tool.

use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, EventKind, HttpError, Role, RouteSpec, Routes,
};
use simi_secrets::{Secret, SecretInfo};
use utoipa::ToSchema;

use crate::cards::CardOutcome;
use crate::error::AssistantError;
use crate::report::{FlightReport, FlightReportRequest};
use crate::settings::{AssistantSettings, ProviderId};
use crate::turn::{TurnReply, TurnRequest};
use crate::voice::{SynthesizeRequest, Transcript};
use crate::{Assistant, Caller, ProviderList};

const SETTINGS_UPDATE: EventKind = EventKind::setting("assistant.settings.update");
const KEY_SET: EventKind = EventKind::setting("assistant.provider_key.set");
const KEY_CLEAR: EventKind = EventKind::setting("assistant.provider_key.clear");

pub fn routes(assistant: Assistant) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let speech = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("audio and text stay on this PC and change nothing"),
        assistant: AssistantClass::Forbidden,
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
        .route(
            simi_http::handler!(post_mcp),
            RouteSpec {
                // The turn's bearer credential is checked in the handler; each tool call then
                // passes its own route's gate as the operator.
                auth: Auth::Public,
                audit: Audit::NotAudited("each tool call is audited by its own route"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(post_flight_report),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("reads only; nothing is stored"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(simi_http::handler!(transcribe), speech)
        .route(simi_http::handler!(synthesize), speech)
        .route(
            simi_http::handler!(approve_card),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited(
                    "each request is audited by its own route; the card row keeps the outcome",
                ),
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
    headers: HeaderMap,
    Json(request): Json<TurnRequest>,
) -> Result<Json<TurnReply>, ApiError> {
    let Actor::User { id, role, .. } = actor else {
        return Err(HttpError::Forbidden.into());
    };
    let caller = Caller {
        user_id: id,
        role,
        session: simi_http::session_cookie(&headers).map(|value| Secret::new(value.to_owned())),
    };
    Ok(Json(assistant.turn(caller, request).await?))
}

/// One held sortie's flight report: its detail and judgment read as the caller, and a summary
/// whose numbers are fact cards. Nothing is stored.
#[utoipa::path(post, path = "/flight-reports", request_body = FlightReportRequest,
    responses((status = 200, body = FlightReport)))]
async fn post_flight_report(
    actor: Actor,
    State(assistant): State<Assistant>,
    headers: HeaderMap,
    Json(request): Json<FlightReportRequest>,
) -> Result<Json<FlightReport>, ApiError> {
    let Actor::User { id, role, .. } = actor else {
        return Err(HttpError::Forbidden.into());
    };
    let caller = Caller {
        user_id: id,
        role,
        session: simi_http::session_cookie(&headers).map(|value| Secret::new(value.to_owned())),
    };
    Ok(Json(assistant.flight_report(caller, request).await?))
}

/// Run an approval card the caller drafted: re-read its basis, then send each request through
/// its own route as the caller, in order, at most once. A request that fails stops the card.
#[utoipa::path(post, path = "/cards/{card_id}/approve", params(("card_id" = String, Path)),
    responses((status = 200, body = CardOutcome)))]
async fn approve_card(
    actor: Actor,
    State(assistant): State<Assistant>,
    headers: HeaderMap,
    Path(card_id): Path<String>,
) -> Result<Json<CardOutcome>, ApiError> {
    let id = user_id(&actor)?;
    let session = simi_http::session_cookie(&headers)
        .map(|value| Secret::new(value.to_owned()))
        .ok_or(HttpError::Unauthorized)?;
    Ok(Json(assistant.approve(id, session, &card_id).await?))
}

/// The JSON-RPC body is a short message; tool arguments are a few short values.
const MCP_BODY_LIMIT: usize = 16 * 1024;
/// A browser adds one of these to every POST; a CLI's HTTP client adds none.
const BROWSER_HEADERS: [&str; 3] = ["origin", "sec-fetch-site", "sec-fetch-mode"];

/// The tool server a provider's CLI on this PC calls during a turn (MCP over JSON-RPC 2.0).
/// Loopback only, never from a browser, and only with the running turn's bearer credential.
#[utoipa::path(post, path = "/mcp", request_body = Object,
    responses((status = 200, description = "A JSON-RPC reply", body = Object),
        (status = 202, description = "A notification, no reply")))]
async fn post_mcp(
    State(assistant): State<Assistant>,
    request: Request,
) -> Result<Response, ApiError> {
    let local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(addr)| addr.ip().to_canonical().is_loopback());
    if !local {
        return Err(AssistantError::LocalOnly.into());
    }
    let headers = request.headers();
    if BROWSER_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return Err(AssistantError::BrowserRefused.into());
    }
    let grant = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|credential| assistant.grant(credential.trim()))
        .ok_or(HttpError::Unauthorized)?;
    let body = axum::body::to_bytes(request.into_body(), MCP_BODY_LIMIT)
        .await
        .map_err(|_| HttpError::Status(StatusCode::PAYLOAD_TOO_LARGE))?;
    Ok(match crate::mcp::handle(&assistant, &grant, &body).await {
        Some(reply) => Json(reply).into_response(),
        None => (StatusCode::ACCEPTED, Body::empty()).into_response(),
    })
}

/// A 16 kHz mono PCM16 WAV's bytes.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
#[expect(dead_code, reason = "only describes the body")]
struct Wav(Vec<u8>);

/// The Korean text a short recording says, decoded on this PC. Transcribing changes nothing and
/// starts nothing; the client puts the text into a turn.
#[utoipa::path(post, path = "/speech/transcribe",
    request_body(content = inline(Wav), content_type = "audio/wav",
        description = "At most 30 s of 16 kHz mono PCM16"),
    responses((status = 200, body = Transcript),
        (status = 413, description = "`speech_audio_too_large`"),
        (status = 422, description = "`speech_audio_invalid` with `reason`: `not_wav`, `not_pcm16`, `not_mono`, `not_16khz` or `empty`"),
        (status = 429, description = "`speech_busy`"),
        (status = 503, description = "`speech_model_missing` or `speech_model_failed`")))]
async fn transcribe(
    State(assistant): State<Assistant>,
    body: Body,
) -> Result<Json<Transcript>, AssistantError> {
    let wav = axum::body::to_bytes(body, crate::voice::MAX_WAV_BYTES)
        .await
        .map_err(|_| AssistantError::SpeechAudioTooLarge)?;
    Ok(Json(
        crate::voice::transcribe(assistant.voice(), &wav).await?,
    ))
}

/// Answer text read aloud by a Korean voice installed on this PC, as WAV bytes.
#[utoipa::path(post, path = "/speech/synthesize", request_body = SynthesizeRequest,
    responses((status = 200, description = "The spoken text", content_type = "audio/wav",
            body = inline(Wav)),
        (status = 422, description = "`speech_text_invalid` with `reason`: `empty`, `too_long` or `control_char`"),
        (status = 429, description = "`speech_busy`"),
        (status = 503, description = "`speech_voice_missing` with `reason`: `no_korean_voice`, `unsupported_platform` or `not_connected`; or `speech_synthesis_failed`")))]
async fn synthesize(
    State(assistant): State<Assistant>,
    Json(request): Json<SynthesizeRequest>,
) -> Result<Response, AssistantError> {
    let wav = crate::voice::synthesize(assistant.voice(), &request.text).await?;
    Ok(([(header::CONTENT_TYPE, "audio/wav")], wav).into_response())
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
