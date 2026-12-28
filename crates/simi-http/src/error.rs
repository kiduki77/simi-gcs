use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Facts the screen fills into its own sentence for `code`, such as
/// `{"retry_after_s": 30}`.
pub type Params = serde_json::Map<String, serde_json::Value>;

/// A domain's closed set of refusals. Each variant maps to one `code` the
/// screen translates; the server never sends a sentence.
pub trait DomainError {
    /// Snake case, `^[a-z][a-z0-9_]*$`.
    fn code(&self) -> &'static str;
    fn status(&self) -> StatusCode;
    fn params(&self) -> Params {
        Params::new()
    }
    /// The `situation_id`s of `parity/error_semantics/table.tsv` this type
    /// covers. Together the domain types must cover the whole table.
    fn situations() -> &'static [&'static str]
    where
        Self: Sized;
}

/// One error type's claims on `parity/error_semantics/table.tsv`, as the binary lists them with
/// `simi-gcs error-situations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorSituations {
    pub type_name: &'static str,
    pub situations: &'static [&'static str],
}

pub fn situations_of<E: DomainError>() -> ErrorSituations {
    ErrorSituations {
        type_name: std::any::type_name::<E>(),
        situations: E::situations(),
    }
}

/// The body of every error response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ErrorEnvelope {
    pub code: String,
    pub status: u16,
    #[schema(value_type = Object)]
    pub params: Params,
}

/// An error response. Built only from a [`DomainError`], so it always has a
/// code and never prose.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    params: Params,
}

impl ApiError {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn params(&self) -> &Params {
        &self.params
    }
}

impl<E: DomainError> From<E> for ApiError {
    fn from(error: E) -> Self {
        let code = error.code();
        debug_assert!(is_code(code), "error code {code:?} is not snake_case");
        ApiError {
            status: error.status(),
            code,
            params: error.params(),
        }
    }
}

/// Marks a response whose body is already an [`ErrorEnvelope`].
#[derive(Clone, Copy)]
pub(crate) struct Enveloped;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let envelope = ErrorEnvelope {
            code: self.code.to_owned(),
            status: self.status.as_u16(),
            params: self.params,
        };
        let mut response = (self.status, Json(envelope)).into_response();
        response.extensions_mut().insert(Enveloped);
        response
    }
}

/// Refusals the HTTP layer itself makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpError {
    /// A write or WebSocket upgrade came from a page outside the GCS origin.
    OriginMismatch,
    /// A setting write could not record its audit row, so it did not run.
    AuditUnavailable,
    /// The route needs credentials and the request has none.
    Unauthorized,
    /// The credentials do not grant the route's role or scope.
    Forbidden,
    /// A refusal that carries only a status. This crate makes these for an
    /// extractor's plain-text rejection, an unknown path (404), a method the
    /// route does not declare (405), and a handler that panicked (500). The
    /// code comes from the status.
    Status(StatusCode),
}

impl DomainError for HttpError {
    fn code(&self) -> &'static str {
        match self {
            HttpError::OriginMismatch => "origin_mismatch",
            HttpError::AuditUnavailable => "audit_unavailable",
            HttpError::Unauthorized => "unauthorized",
            HttpError::Forbidden => "forbidden",
            HttpError::Status(status) => status_code(*status),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            HttpError::OriginMismatch | HttpError::Forbidden => StatusCode::FORBIDDEN,
            HttpError::AuditUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            HttpError::Unauthorized => StatusCode::UNAUTHORIZED,
            HttpError::Status(status) => *status,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "errors_fallback_codes_bad_gateway",
            "errors_fallback_codes_bad_request",
            "errors_fallback_codes_conflict",
            "errors_fallback_codes_forbidden",
            "errors_fallback_codes_gateway_timeout",
            "errors_fallback_codes_internal_error",
            "errors_fallback_codes_invalid_input",
            "errors_fallback_codes_method_not_allowed",
            "errors_fallback_codes_not_found",
            "errors_fallback_codes_not_implemented",
            "errors_fallback_codes_payload_too_large",
            "errors_fallback_codes_service_unavailable",
            "errors_fallback_codes_too_many_requests",
            "errors_fallback_codes_unauthorized",
            "errors_fallback_codes_unsupported_media_type",
            "errors_internal_error_response_internal_error",
            "errors_validation_error_response_validation_error",
            "operation_audit_audit_audit_storage_unavailable",
            "auth_dependencies_require_admin_forbidden",
            "assistant_post_turn_unauthorized",
            "assistant_user_token_unauthorized",
            "frontend_dist_route_serve_frontend_not_found",
            // A handler that panics answers 500 `internal_error`.
            "errors_command_internal_error",
        ]
    }
}

fn status_code(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        409 => "conflict",
        413 => "payload_too_large",
        415 => "unsupported_media_type",
        // Only extractors answer 422 without a domain code, when the body
        // does not match the operation's schema.
        422 => "validation_error",
        429 => "too_many_requests",
        501 => "not_implemented",
        502 => "bad_gateway",
        503 => "service_unavailable",
        504 => "gateway_timeout",
        _ if status.is_client_error() => "request_failed",
        _ => "internal_error",
    }
}

/// Replaces the body of an error response that did not come from
/// [`ApiError`], such as an axum extractor's plain-text rejection, with the
/// envelope for its status.
pub(crate) fn envelope_stray_error(response: Response) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error())
        || response.extensions().get::<Enveloped>().is_some()
    {
        return response;
    }
    let (parts, _) = response.into_parts();
    let mut enveloped = ApiError::from(HttpError::Status(status)).into_response();
    for (name, value) in &parts.headers {
        if name != axum::http::header::CONTENT_TYPE && name != axum::http::header::CONTENT_LENGTH {
            enveloped.headers_mut().append(name, value.clone());
        }
    }
    enveloped
}

fn is_code(code: &str) -> bool {
    let mut chars = code.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}
