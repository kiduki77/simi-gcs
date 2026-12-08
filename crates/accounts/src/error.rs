use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError, Params};
use simi_store::{ConstraintKind, StoreError};

/// Every refusal the accounts routes and the session check make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Unknown username or wrong password. The two are not told apart.
    InvalidCredentials,
    /// Too many failed logins for this username or from this address.
    /// Answered with a `Retry-After` header as well.
    Locked {
        retry_after_s: u64,
    },
    /// An admin already exists, so `POST /first-admin` is closed.
    FirstAdminExists,
    /// The install token is missing, wrong, or already retired.
    InstallTokenInvalid,
    /// The request carries a session cookie that is unknown, revoked, or
    /// past its idle or absolute lifetime.
    SessionExpired,
    /// The new password is shorter than 8 or longer than 128 characters.
    WeakPassword,
    /// The username is empty, longer than 64 characters, or has control
    /// characters.
    InvalidUsername,
    UsernameTaken,
    /// The `Authorization` header is not one `Bearer` service token, or the
    /// token is unknown, revoked, or expired.
    ServiceTokenInvalid,
    ServiceTokenNotFound,
    /// A live token already has this name.
    ServiceTokenNameTaken,
    /// The name is empty, longer than 64 characters, or has control
    /// characters.
    InvalidServiceTokenName,
    /// The admin who opened the pairing code is gone or no longer an admin.
    IssuerNotAdmin,
    /// The accounts tables could not be read or written.
    StorageUnavailable,
}

impl DomainError for AuthError {
    fn code(&self) -> &'static str {
        match self {
            AuthError::InvalidCredentials => "invalid_credentials",
            AuthError::Locked { .. } => "locked",
            AuthError::FirstAdminExists => "first_admin_exists",
            AuthError::InstallTokenInvalid => "install_token_invalid",
            AuthError::SessionExpired => "session_expired",
            AuthError::WeakPassword => "weak_password",
            AuthError::InvalidUsername => "invalid_username",
            AuthError::UsernameTaken => "username_taken",
            AuthError::ServiceTokenInvalid => "service_token_invalid",
            AuthError::ServiceTokenNotFound => "service_token_not_found",
            AuthError::ServiceTokenNameTaken => "service_token_name_taken",
            AuthError::InvalidServiceTokenName => "invalid_service_token_name",
            AuthError::IssuerNotAdmin => "issuer_not_admin",
            AuthError::StorageUnavailable => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            AuthError::InvalidCredentials
            | AuthError::SessionExpired
            | AuthError::ServiceTokenInvalid => StatusCode::UNAUTHORIZED,
            AuthError::ServiceTokenNotFound => StatusCode::NOT_FOUND,
            AuthError::ServiceTokenNameTaken => StatusCode::CONFLICT,
            AuthError::Locked { .. } => StatusCode::TOO_MANY_REQUESTS,
            AuthError::FirstAdminExists | AuthError::UsernameTaken => StatusCode::CONFLICT,
            AuthError::InstallTokenInvalid | AuthError::IssuerNotAdmin => StatusCode::FORBIDDEN,
            AuthError::WeakPassword
            | AuthError::InvalidUsername
            | AuthError::InvalidServiceTokenName => StatusCode::UNPROCESSABLE_ENTITY,
            AuthError::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let AuthError::Locked { retry_after_s } = self {
            params.insert("retry_after_s".to_owned(), (*retry_after_s).into());
        }
        params
    }

    /// The rows for login, the session check, and the first admin. Signup,
    /// user management, password change, and preferences come with G3.
    fn situations() -> &'static [&'static str] {
        &[
            "auth_invalid_credentials",
            "auth_too_many_attempts",
            "auth_admin_exists",
            // The old server let loopback requests skip the token; the token
            // is now always required, so a missing one is an invalid one.
            "auth_setup_token_required",
            "auth_setup_token_invalid",
            // A request with no cookie at all gets simi-http's
            // `unauthorized`, because `identify` answers `None` for it.
            "auth_dependencies_account_for_session_unauthorized",
            "auth_dependencies_current_account_pending_password_change_unauthorized",
            "auth_dependencies_current_account_pending_password_change_unauthorized_2",
            "auth_weak_password",
            "auth_identifier_taken",
            "auth_storage_unavailable",
            "auth_dependencies_current_account_pending_password_change_storage_unavailable",
            "auth_dependencies_current_account_pending_password_change_storage_unavailable_2",
        ]
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let retry_after = match &self {
            AuthError::Locked { retry_after_s } => Some(*retry_after_s),
            _ => None,
        };
        let mut response = ApiError::from(self).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

impl From<StoreError> for AuthError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Constraint {
                kind: ConstraintKind::Unique,
                ..
            } => AuthError::UsernameTaken,
            error => {
                tracing::error!(%error, "accounts storage failed");
                AuthError::StorageUnavailable
            }
        }
    }
}

impl From<simi_store::rusqlite::Error> for AuthError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        AuthError::from(StoreError::from(error))
    }
}
