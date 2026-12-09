use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError, Params};
use simi_store::StoreError;

use crate::settings::ProviderId;

#[derive(Debug)]
pub enum AssistantError {
    /// No conversation by that id belongs to the caller.
    ConversationNotFound,
    /// No provider is both turned on and ready for the task.
    NoProvider,
    /// The chosen provider did not answer.
    Unreachable(ProviderId),
    RateLimited(ProviderId),
    /// The provider's answer was not an answer.
    OutputRejected(ProviderId),
    /// The turn ran past its time limit.
    TurnTimeout(ProviderId),
    /// An API key that is empty or too long.
    InvalidProviderKey,
    UnknownProvider,
    /// The MCP endpoint answers only this PC.
    LocalOnly,
    /// The MCP endpoint never answers a browser page.
    BrowserRefused,
    /// A tool call found the operator's session ended (logout, expiry, or a role change), so the
    /// conversation is closed.
    SessionEnded,
    Storage,
}

impl AssistantError {
    fn provider(&self) -> Option<ProviderId> {
        match self {
            AssistantError::Unreachable(provider)
            | AssistantError::RateLimited(provider)
            | AssistantError::OutputRejected(provider)
            | AssistantError::TurnTimeout(provider) => Some(*provider),
            _ => None,
        }
    }
}

impl DomainError for AssistantError {
    fn code(&self) -> &'static str {
        match self {
            AssistantError::ConversationNotFound => "assistant_conversation_not_found",
            AssistantError::NoProvider => "assistant_no_provider",
            AssistantError::Unreachable(_) => "assistant_unreachable",
            AssistantError::RateLimited(_) => "assistant_rate_limited",
            AssistantError::OutputRejected(_) => "assistant_output_rejected",
            AssistantError::TurnTimeout(_) => "assistant_turn_timeout",
            AssistantError::InvalidProviderKey => "invalid_provider_key",
            AssistantError::UnknownProvider => "unknown_assistant_provider",
            AssistantError::LocalOnly => "local_only",
            AssistantError::BrowserRefused => "browser_refused",
            AssistantError::SessionEnded => "assistant_session_ended",
            AssistantError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            AssistantError::ConversationNotFound | AssistantError::UnknownProvider => {
                StatusCode::NOT_FOUND
            }
            AssistantError::NoProvider | AssistantError::Unreachable(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            AssistantError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            AssistantError::OutputRejected(_) => StatusCode::BAD_GATEWAY,
            AssistantError::TurnTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            AssistantError::InvalidProviderKey => StatusCode::UNPROCESSABLE_ENTITY,
            AssistantError::LocalOnly | AssistantError::BrowserRefused => StatusCode::FORBIDDEN,
            AssistantError::SessionEnded => StatusCode::UNAUTHORIZED,
            AssistantError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Some(provider) = self.provider() {
            params.insert("provider".to_owned(), provider.as_str().into());
        }
        params
    }

    /// The turn and provider rows. Speech is G7-05's; a stored setting that does not parse
    /// (`invalid_config`) cannot happen, since settings live in typed columns now.
    fn situations() -> &'static [&'static str] {
        &[
            "assistant_post_turn_assistant_conversation_not_found",
            "assistant_post_turn_assistant_no_provider",
            "assistant_turns_run_session_assistant_output_rejected",
            "claude_code_session_call_assistant_output_rejected",
            "claude_code_session_turn_assistant_output_rejected",
            "codex_session_turn_assistant_output_rejected",
            "claude_code_session_error_of_assistant_rate_limited",
            "codex_session_error_of_assistant_rate_limited",
            "model_sessions_enter_assistant_rate_limited",
            "claude_code_session_error_of_assistant_unreachable",
            "claude_code_session_once_assistant_unreachable",
            "claude_code_session_turn_assistant_unreachable",
            "codex_session_error_of_assistant_unreachable",
            "codex_session_turn_assistant_unreachable",
            "desktop_shell_cli_host_bridge_error_assistant_unreachable",
            "local_cli_host_not_installed_assistant_unreachable",
        ]
    }
}

impl From<StoreError> for AssistantError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "assistant store failed");
        AssistantError::Storage
    }
}

impl std::fmt::Display for AssistantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl IntoResponse for AssistantError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
