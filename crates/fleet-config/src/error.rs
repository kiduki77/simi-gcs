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
    /// No vehicle is registered as the sysid.
    UnknownVehicle,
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
    /// The push changes how the vehicle reaches the GCS and does not say `confirm_link_change`.
    LinkChangeUnconfirmed,
    Internal,
}

impl DomainError for ConfigPushError {
    fn code(&self) -> &'static str {
        match self {
            ConfigPushError::InvalidSysid => "invalid_sysid",
            ConfigPushError::UnknownVehicle => "unknown_vehicle",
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
            ConfigPushError::LinkChangeUnconfirmed => "link_change_unconfirmed",
            ConfigPushError::Internal => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ConfigPushError::InvalidSysid
            | ConfigPushError::DesiredInvalid { .. }
            | ConfigPushError::ContainerUnsupported { .. }
            | ConfigPushError::SecretMissing { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            ConfigPushError::UnknownVehicle | ConfigPushError::DeviceNotPaired => {
                StatusCode::NOT_FOUND
            }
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
            | ConfigPushError::PushInFlight
            | ConfigPushError::LinkChangeUnconfirmed => StatusCode::CONFLICT,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// No preview with this `plan_id`, or it is older than ten minutes.
    PlanExpired,
    /// The vehicles the run would include, or what it would do to them, are not what the
    /// preview showed. `changed` are vehicles still included whose stage or key delivery moved.
    PlanStale {
        added: Vec<u8>,
        removed: Vec<u8>,
        changed: Vec<u8>,
    },
    /// These vehicles would get their key in the clear over a network link and the start did
    /// not acknowledge it (spec A-16).
    PlaintextKeyNotAcknowledged {
        sysids: Vec<u8>,
    },
    /// The preview marks a vehicle `link_change_may_disconnect` and the start did not say
    /// `confirm_link_change`.
    LinkChangeUnconfirmed,
    /// The preview includes no vehicle.
    NothingToRun,
    /// Another run is under way. One runs at a time.
    RunInProgress,
    RunNotFound,
    /// The run already ended.
    RunFinished,
    SiteProfileNotFound,
    RtkProfileNotFound,
    /// A sysid outside 1..=250.
    InvalidSysid,
    /// No vehicle is registered as the sysid.
    UnknownVehicle,
    Internal,
}

impl DomainError for RunError {
    fn code(&self) -> &'static str {
        match self {
            RunError::PlanExpired => "plan_expired",
            RunError::PlanStale { .. } => "plan_stale",
            RunError::PlaintextKeyNotAcknowledged { .. } => "plaintext_key_not_acknowledged",
            RunError::LinkChangeUnconfirmed => "link_change_unconfirmed",
            RunError::NothingToRun => "nothing_to_run",
            RunError::RunInProgress => "run_in_progress",
            RunError::RunNotFound => "unknown_run",
            RunError::RunFinished => "run_finished",
            RunError::SiteProfileNotFound => "site_profile_not_found",
            RunError::RtkProfileNotFound => "rtk_profile_not_found",
            RunError::InvalidSysid => "invalid_sysid",
            RunError::UnknownVehicle => "unknown_vehicle",
            RunError::Internal => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RunError::RunNotFound
            | RunError::UnknownVehicle
            | RunError::SiteProfileNotFound
            | RunError::RtkProfileNotFound => StatusCode::NOT_FOUND,
            RunError::PlanExpired
            | RunError::PlanStale { .. }
            | RunError::LinkChangeUnconfirmed
            | RunError::NothingToRun
            | RunError::RunInProgress
            | RunError::RunFinished => StatusCode::CONFLICT,
            RunError::InvalidSysid | RunError::PlaintextKeyNotAcknowledged { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            RunError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        match self {
            RunError::PlanStale {
                added,
                removed,
                changed,
            } => {
                let mut params = Params::new();
                params.insert("added".to_owned(), json!(added));
                params.insert("removed".to_owned(), json!(removed));
                params.insert("changed".to_owned(), json!(changed));
                params
            }
            RunError::PlaintextKeyNotAcknowledged { sysids } => {
                let mut params = Params::new();
                params.insert("sysids".to_owned(), json!(sysids));
                params
            }
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_config_plan_expired",
            "vehicle_config_plan_stale",
            "vehicle_config_run_finished",
            "vehicle_config_unknown_run",
        ]
    }
}

impl From<StoreError> for RunError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "run store failed");
        RunError::Internal
    }
}

impl From<simi_store::rusqlite::Error> for RunError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        RunError::from(StoreError::from(error))
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for RunError {}

impl IntoResponse for RunError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
