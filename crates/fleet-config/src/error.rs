use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use simi_http::{ApiError, DomainError, Params};
use simi_store::StoreError;

use crate::SiteProfileId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    /// `field` is missing, too long, or malformed.
    InvalidSiteProfile {
        field: &'static str,
    },
    SiteProfileNameTaken,
    SiteProfileNotFound,
    /// Vehicles work at this site. Deleting it must say where they go.
    SiteProfileInUse {
        vehicles: Vec<u8>,
    },
    InvalidRtkProfile {
        field: &'static str,
    },
    RtkProfileNameTaken,
    RtkProfileNotFound,
    /// Sites use this RTK profile. Deleting it must confirm that they lose it.
    RtkProfileInUse {
        sites: Vec<SiteProfileId>,
    },
    /// The caster host or port changes while the stored password is kept.
    PasswordRequiredForNewHost,
    /// Not 1..=250.
    InvalidSysid,
    Internal,
}

impl DomainError for ProfileError {
    fn code(&self) -> &'static str {
        match self {
            ProfileError::InvalidSiteProfile { .. } => "invalid_site_profile",
            ProfileError::SiteProfileNameTaken => "site_profile_name_taken",
            ProfileError::SiteProfileNotFound => "site_profile_not_found",
            ProfileError::SiteProfileInUse { .. } => "site_profile_in_use",
            ProfileError::InvalidRtkProfile { .. } => "invalid_rtk_profile",
            ProfileError::RtkProfileNameTaken => "rtk_profile_name_taken",
            ProfileError::RtkProfileNotFound => "rtk_profile_not_found",
            ProfileError::RtkProfileInUse { .. } => "rtk_profile_in_use",
            ProfileError::PasswordRequiredForNewHost => "password_required_for_new_host",
            ProfileError::InvalidSysid => "invalid_sysid",
            ProfileError::Internal => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ProfileError::InvalidSiteProfile { .. }
            | ProfileError::InvalidRtkProfile { .. }
            | ProfileError::PasswordRequiredForNewHost
            | ProfileError::InvalidSysid => StatusCode::UNPROCESSABLE_ENTITY,
            ProfileError::SiteProfileNameTaken
            | ProfileError::SiteProfileInUse { .. }
            | ProfileError::RtkProfileNameTaken
            | ProfileError::RtkProfileInUse { .. } => StatusCode::CONFLICT,
            ProfileError::SiteProfileNotFound | ProfileError::RtkProfileNotFound => {
                StatusCode::NOT_FOUND
            }
            ProfileError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let params = match self {
            ProfileError::InvalidSiteProfile { field }
            | ProfileError::InvalidRtkProfile { field } => json!({ "field": field }),
            ProfileError::SiteProfileInUse { vehicles } => json!({ "vehicles": vehicles }),
            ProfileError::RtkProfileInUse { sites } => json!({ "sites": sites }),
            _ => return Params::new(),
        };
        match params {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl From<StoreError> for ProfileError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "profile store failed");
        ProfileError::Internal
    }
}

impl From<simi_store::rusqlite::Error> for ProfileError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        ProfileError::from(StoreError::from(error))
    }
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ProfileError {}

impl IntoResponse for ProfileError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
