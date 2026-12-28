use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError, Params};
use simi_store::{ConstraintKind, StoreError};

use crate::preferences::{PreferenceFieldError, PreferenceFieldErrors};
use crate::signup::{FieldError, SignupFieldErrors};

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
    /// The account must set a new password before anything else. Every
    /// route but `/me`, `/me/password`, and `/logout` answers this, and a
    /// WebSocket closes with 4403.
    PasswordChangeRequired,
    /// The current password given with a password change is wrong.
    CurrentPasswordIncorrect,
    /// The new password is the current one.
    PasswordUnchanged,
    /// The new password is shorter than 8 or longer than 128 characters.
    WeakPassword,
    /// The username is empty, longer than 64 characters, or has control
    /// characters.
    InvalidUsername,
    UsernameTaken,
    /// The signup form broke a field rule. `params.errors` lists each field
    /// and why ([`SignupFieldErrors`]).
    InvalidSignup(Vec<FieldError>),
    /// A preferences PATCH had bad fields. `params.errors` lists each field
    /// and why ([`PreferenceFieldErrors`]); nothing was saved.
    InvalidPreferences(Vec<PreferenceFieldError>),
    /// The change would leave no admin.
    LastAdmin,
    /// An admin resets their own password with the password change, which
    /// asks for the current one.
    CannotResetSelf,
    UserNotFound,
    SignupRequestNotFound,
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
            AuthError::PasswordChangeRequired => "password_change_required",
            AuthError::CurrentPasswordIncorrect => "current_password_incorrect",
            AuthError::PasswordUnchanged => "password_unchanged",
            AuthError::WeakPassword => "weak_password",
            AuthError::InvalidUsername => "invalid_username",
            AuthError::UsernameTaken => "username_taken",
            AuthError::InvalidSignup(_) => "invalid_signup",
            AuthError::InvalidPreferences(_) => "invalid_preferences",
            AuthError::LastAdmin => "last_admin",
            AuthError::CannotResetSelf => "cannot_reset_self",
            AuthError::UserNotFound => "user_not_found",
            AuthError::SignupRequestNotFound => "signup_request_not_found",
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
            AuthError::FirstAdminExists
            | AuthError::UsernameTaken
            | AuthError::LastAdmin
            | AuthError::CannotResetSelf => StatusCode::CONFLICT,
            AuthError::UserNotFound | AuthError::SignupRequestNotFound => StatusCode::NOT_FOUND,
            AuthError::InstallTokenInvalid
            | AuthError::IssuerNotAdmin
            | AuthError::PasswordChangeRequired => StatusCode::FORBIDDEN,
            AuthError::CurrentPasswordIncorrect => StatusCode::BAD_REQUEST,
            AuthError::WeakPassword
            | AuthError::PasswordUnchanged
            | AuthError::InvalidUsername
            | AuthError::InvalidSignup(_)
            | AuthError::InvalidPreferences(_)
            | AuthError::InvalidServiceTokenName => StatusCode::UNPROCESSABLE_ENTITY,
            AuthError::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            AuthError::Locked { retry_after_s } => {
                params.insert("retry_after_s".to_owned(), (*retry_after_s).into());
            }
            AuthError::InvalidSignup(errors) => {
                params = object(SignupFieldErrors {
                    errors: errors.clone(),
                });
            }
            AuthError::InvalidPreferences(errors) => {
                params = object(PreferenceFieldErrors {
                    errors: errors.clone(),
                });
            }
            _ => {}
        }
        params
    }

    /// The rows for login, the session check, the first admin, signup, user
    /// management, password change, and preferences.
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
            // The seed admin is gone, so "cannot delete admin" and "cannot
            // remove final admin" are one rule, `last_admin`.
            "auth_cannot_delete_admin",
            "auth_cannot_remove_final_admin",
            "auth_cannot_reset_self",
            "auth_unknown_account",
            "auth_dependencies_current_account_password_change_required",
            "auth_current_password_incorrect",
            "auth_password_unchanged",
            "auth_invalid_language",
            "auth_invalid_theme",
            "auth_invalid_start_location",
            // The old `domain` preference is gone, so the key is refused as
            // an unknown one with `validation_error`.
            "auth_invalid_domain",
            "auth_dependencies_current_account_pending_password_change_forbidden",
            "auth_invalid_role",
            "auth_pending_approval",
            "auth_rejected",
        ]
    }
}

fn object(params: impl serde::Serialize) -> Params {
    let serde_json::Value::Object(fields) =
        serde_json::to_value(params).expect("field errors serialize")
    else {
        unreachable!("a struct serializes to an object")
    };
    fields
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
