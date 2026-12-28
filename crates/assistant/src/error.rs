use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError, Params};
use simi_store::StoreError;

use crate::cards::{CardState, StaleReason};
use crate::report::{ReportUnavailable, SortieRefusal};
use crate::settings::ProviderId;
use crate::voice::{TextRejection, VoiceMissing, WavRejection};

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
    /// A turn carried an image, and the caller's own preferences did not read as consenting to
    /// send it to an external provider. Nothing reached a provider.
    ImageConsentRequired,
    /// A tool call found the operator's session ended (logout, expiry, or a role change), so the
    /// conversation is closed.
    SessionEnded,
    /// No card by that id belongs to the caller.
    CardNotFound,
    /// The card was approved at or after its expiry. Nothing was sent.
    CardExpired,
    /// The card already ran, is running, or can no longer run.
    CardNotPending(CardState),
    /// A basis value changed or could not be read. Nothing was sent.
    CardStale {
        source_id: String,
        path: String,
        reason: StaleReason,
    },
    /// The tool of one of the card's requests is no longer a card tool for the same route.
    /// Nothing was sent.
    CardRouteUnavailable(String),
    Storage,
    /// The card's task panicked; the card ended `interrupted`.
    Internal,
    /// A transcribe body over the byte cap, or more than 30 s of audio.
    SpeechAudioTooLarge,
    SpeechAudioInvalid(WavRejection),
    /// One request runs and one waits on this speech route already.
    SpeechBusy,
    /// The model files are not all under the model directory.
    SpeechModelMissing,
    /// The model did not load, or it failed on this recording.
    SpeechModelFailed,
    SpeechTextInvalid(TextRejection),
    SpeechVoiceMissing(VoiceMissing),
    /// The voice failed or ran past its deadline.
    SpeechSynthesisFailed,
    /// A flight report could not read the sortie.
    FlightReportUnavailable(ReportUnavailable),
    /// The sortie view refused the report's read; its status and code pass on.
    SortieRefused(SortieRefusal),
    /// A read of the report answered 403.
    Forbidden,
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
            AssistantError::ImageConsentRequired => "external_image_consent_required",
            AssistantError::SessionEnded => "assistant_session_ended",
            AssistantError::CardNotFound => "card_not_found",
            AssistantError::CardExpired => "card_expired",
            AssistantError::CardNotPending(_) => "card_not_pending",
            AssistantError::CardStale { .. } => "card_stale",
            AssistantError::CardRouteUnavailable(_) => "card_route_unavailable",
            AssistantError::Storage | AssistantError::Internal => "internal_error",
            AssistantError::SpeechAudioTooLarge => "speech_audio_too_large",
            AssistantError::SpeechAudioInvalid(_) => "speech_audio_invalid",
            AssistantError::SpeechBusy => "speech_busy",
            AssistantError::SpeechModelMissing => "speech_model_missing",
            AssistantError::SpeechModelFailed => "speech_model_failed",
            AssistantError::SpeechTextInvalid(_) => "speech_text_invalid",
            AssistantError::SpeechVoiceMissing(_) => "speech_voice_missing",
            AssistantError::SpeechSynthesisFailed => "speech_synthesis_failed",
            AssistantError::FlightReportUnavailable(_) => "flight_report_unavailable",
            AssistantError::SortieRefused(refusal) => refusal.code(),
            AssistantError::Forbidden => "forbidden",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            AssistantError::ConversationNotFound
            | AssistantError::UnknownProvider
            | AssistantError::CardNotFound => StatusCode::NOT_FOUND,
            AssistantError::CardExpired
            | AssistantError::CardNotPending(_)
            | AssistantError::CardStale { .. }
            | AssistantError::CardRouteUnavailable(_) => StatusCode::CONFLICT,
            AssistantError::NoProvider
            | AssistantError::Unreachable(_)
            | AssistantError::SpeechModelMissing
            | AssistantError::SpeechModelFailed
            | AssistantError::SpeechVoiceMissing(_)
            | AssistantError::SpeechSynthesisFailed
            | AssistantError::FlightReportUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            AssistantError::SortieRefused(refusal) => refusal.status(),
            AssistantError::RateLimited(_) | AssistantError::SpeechBusy => {
                StatusCode::TOO_MANY_REQUESTS
            }
            AssistantError::SpeechAudioTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            AssistantError::SpeechAudioInvalid(_) | AssistantError::SpeechTextInvalid(_) => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            AssistantError::OutputRejected(_) => StatusCode::BAD_GATEWAY,
            AssistantError::TurnTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            AssistantError::InvalidProviderKey => StatusCode::UNPROCESSABLE_ENTITY,
            AssistantError::LocalOnly
            | AssistantError::BrowserRefused
            | AssistantError::ImageConsentRequired
            | AssistantError::Forbidden => StatusCode::FORBIDDEN,
            AssistantError::SessionEnded => StatusCode::UNAUTHORIZED,
            AssistantError::Storage | AssistantError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Some(provider) = self.provider() {
            params.insert("provider".to_owned(), provider.as_str().into());
        }
        match self {
            AssistantError::CardNotPending(state) => {
                params.insert("state".to_owned(), state.as_str().into());
            }
            AssistantError::CardStale {
                source_id,
                path,
                reason,
            } => {
                params.insert("source_id".to_owned(), source_id.as_str().into());
                params.insert("path".to_owned(), path.as_str().into());
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            AssistantError::CardRouteUnavailable(tool) => {
                params.insert("tool".to_owned(), tool.as_str().into());
            }
            AssistantError::SpeechAudioInvalid(reason) => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            AssistantError::SpeechTextInvalid(reason) => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            AssistantError::SpeechVoiceMissing(reason) => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            AssistantError::FlightReportUnavailable(reason) => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            _ => {}
        }
        params
    }

    /// The turn, provider and transcription rows. A stored setting that does not parse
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
            "assistant_post_transcription_speech_audio_invalid",
            "assistant_post_transcription_speech_audio_invalid_2",
            "assistant_post_transcription_speech_audio_too_large",
            "assistant_post_transcription_speech_busy",
            "assistant_post_transcription_speech_model_failed",
            "assistant_post_transcription_speech_model_missing",
            "assistant_put_settings_invalid_config",
            "assistant_put_settings_invalid_config_2",
            "claude_code_session_error_of_assistant_unreachable_2",
            "claude_code_session_once_assistant_unreachable_2",
            "claude_code_session_turn_assistant_unreachable_2",
            "claude_code_session_turn_assistant_unreachable_3",
            "codex_session_check_isolation_assistant_unreachable",
            "codex_session_error_of_assistant_unreachable_2",
            "codex_session_error_of_assistant_unreachable_3",
            "codex_session_isolation_failed_assistant_unreachable",
            "codex_session_start_assistant_unreachable",
            "codex_session_turn_assistant_unreachable_2",
            "desktop_shell_cli_host_first_assistant_unreachable",
            "desktop_shell_cli_host_refused_error_assistant_unreachable",
            "desktop_shell_cli_host_refused_error_assistant_unreachable_2",
            "desktop_shell_cli_host_refused_error_assistant_unreachable_3",
            "local_cli_host_cli_error_assistant_unreachable",
            "local_cli_host_pinned_catalog_assistant_unreachable",
            "local_cli_host_prepare_codex_assistant_unreachable",
            "local_cli_host_prepare_codex_assistant_unreachable_2",
            "fleet_survey_assistant_assistant_image_not_allowed",
            "fleet_survey_assistant_assistant_not_local",
            "fleet_survey_assistant_assistant_output_rejected",
            "fleet_survey_assistant_assistant_rate_limited",
            "fleet_survey_assistant_assistant_unreachable",
            "fleet_survey_put_assistant_settings_invalid_config",
            "fleet_survey_put_assistant_settings_invalid_config_2",
            "fleet_survey_snapshot_for_assistant_image_not_allowed",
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
