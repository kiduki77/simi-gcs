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

/// Why a config preview, approval, or push was refused (spec FLT-21, FLT-22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigPushError {
    /// Not 1..=250.
    InvalidSysid,
    DeviceNotPaired,
    AgentUnreachable,
    /// The agent answered something the GCS does not read.
    AgentInvalidResponse,
    /// Nothing to push.
    ConfigInSync,
    PushDisabled,
    LocalSetupRequired,
    /// The GCS and the vehicle hash the vehicle's document differently.
    ConfigDigestMismatch,
    DesiredInvalid {
        field: String,
    },
    /// A simulator container does not take changes to these paths.
    ContainerUnsupported {
        paths: Vec<String>,
    },
    SecretMissing {
        references: Vec<String>,
    },
    /// The document, the device, or a secret changed since the preview.
    PreviewStale,
    /// An operator's push needs an admin's approval of this document.
    ConfigApprovalRequired,
    /// The document changed since the preview being approved.
    ApprovalStale,
    /// Appendix B `ConfigPush`: the push changes paths outside `ai.` and `payload.camera.` and the
    /// vehicle is armed or its state is not known.
    VehicleArmed {
        reason: crate::push::GuardReason,
    },
    PushInFlight,
    Internal,
}

impl DomainError for ConfigPushError {
    fn code(&self) -> &'static str {
        match self {
            ConfigPushError::InvalidSysid => "invalid_sysid",
            ConfigPushError::DeviceNotPaired => "device_not_paired",
            ConfigPushError::AgentUnreachable => "agent_unreachable",
            ConfigPushError::AgentInvalidResponse => "agent_invalid_response",
            ConfigPushError::ConfigInSync => "config_in_sync",
            ConfigPushError::PushDisabled => "push_disabled",
            ConfigPushError::LocalSetupRequired => "local_setup_required",
            ConfigPushError::ConfigDigestMismatch => "config_digest_mismatch",
            ConfigPushError::DesiredInvalid { .. } => "desired_invalid",
            ConfigPushError::ContainerUnsupported { .. } => "unsupported_container_config",
            ConfigPushError::SecretMissing { .. } => "secret_missing",
            ConfigPushError::PreviewStale => "preview_stale",
            ConfigPushError::ConfigApprovalRequired => "config_approval_required",
            ConfigPushError::ApprovalStale => "approval_stale",
            ConfigPushError::VehicleArmed { .. } => "vehicle_armed",
            ConfigPushError::PushInFlight => "push_in_flight",
            ConfigPushError::Internal => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ConfigPushError::InvalidSysid
            | ConfigPushError::DesiredInvalid { .. }
            | ConfigPushError::ContainerUnsupported { .. }
            | ConfigPushError::SecretMissing { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            ConfigPushError::DeviceNotPaired => StatusCode::NOT_FOUND,
            ConfigPushError::AgentUnreachable | ConfigPushError::AgentInvalidResponse => {
                StatusCode::BAD_GATEWAY
            }
            ConfigPushError::ConfigApprovalRequired => StatusCode::FORBIDDEN,
            ConfigPushError::ConfigInSync
            | ConfigPushError::PushDisabled
            | ConfigPushError::LocalSetupRequired
            | ConfigPushError::ConfigDigestMismatch
            | ConfigPushError::PreviewStale
            | ConfigPushError::ApprovalStale
            | ConfigPushError::VehicleArmed { .. }
            | ConfigPushError::PushInFlight => StatusCode::CONFLICT,
            ConfigPushError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let params = match self {
            ConfigPushError::DesiredInvalid { field } => json!({ "field": field }),
            ConfigPushError::ContainerUnsupported { paths } => json!({ "paths": paths }),
            ConfigPushError::SecretMissing { references } => json!({ "references": references }),
            ConfigPushError::VehicleArmed { reason } => json!({ "reason": reason }),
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

impl From<StoreError> for ConfigPushError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "config store failed");
        ConfigPushError::Internal
    }
}

impl From<simi_store::rusqlite::Error> for ConfigPushError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        ConfigPushError::from(StoreError::from(error))
    }
}

impl From<ProfileError> for ConfigPushError {
    fn from(error: ProfileError) -> Self {
        tracing::error!(%error, "profiles failed during a config preview");
        ConfigPushError::Internal
    }
}

impl std::fmt::Display for ConfigPushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ConfigPushError {}

impl IntoResponse for ConfigPushError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
