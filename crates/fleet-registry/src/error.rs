use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError};
use simi_store::StoreError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// Not 1..=250. 0 is broadcast and 251..=255 are kept for ground stations and companions.
    InvalidSysid,
    InvalidName,
    /// Another vehicle has this name, ignoring case.
    NameTaken,
    /// Registering a sysid needs a name.
    NameRequired,
    NotesTooLong,
    Storage,
}

impl DomainError for RegistryError {
    fn code(&self) -> &'static str {
        match self {
            RegistryError::InvalidSysid => "invalid_sysid",
            RegistryError::InvalidName => "invalid_vehicle_name",
            RegistryError::NameTaken => "vehicle_name_taken",
            RegistryError::NameRequired => "vehicle_name_required",
            RegistryError::NotesTooLong => "vehicle_notes_too_long",
            RegistryError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RegistryError::InvalidSysid
            | RegistryError::InvalidName
            | RegistryError::NameRequired
            | RegistryError::NotesTooLong => StatusCode::UNPROCESSABLE_ENTITY,
            RegistryError::NameTaken => StatusCode::CONFLICT,
            RegistryError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl From<StoreError> for RegistryError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "vehicle registry store failed");
        RegistryError::Storage
    }
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RegistryError {}

impl IntoResponse for RegistryError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
