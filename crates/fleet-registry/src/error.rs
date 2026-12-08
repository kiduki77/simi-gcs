use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError, Params};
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
    /// A hardware text field is over 100 characters or holds control characters.
    InvalidHardware,
    /// Not an `ip:port` address, as the probe reports it.
    InvalidAddress,
    InvalidDeviceId,
    /// The pairing code is not 10 Crockford base32 characters.
    PairingCodeInvalid,
    AgentUnreachable,
    /// Something answered at the address, but not as a drone agent.
    NotAnAgent,
    /// The agent at the address is another device than the one asked for.
    DeviceChanged {
        found: String,
    },
    ContractIncompatible {
        agent: u32,
        gcs: u32,
    },
    /// `dxsky pair` is not running on the drone.
    PairingNotOpen,
    /// The drone says the code does not match.
    PairingCodeWrong {
        attempts_left: Option<u32>,
    },
    PairingExpired,
    /// Too many attempts at this offer.
    PairingLocked {
        retry_after_s: Option<u32>,
    },
    /// The drone has no encryption key; restarting its agent makes one.
    EncryptionKeyUnavailable,
    /// The drone's clock and this PC's are more than two minutes apart.
    ClockSkew,
    /// The drone refused the claim for a reason this GCS does not know.
    PairingRefused {
        status: u16,
    },
    /// The answer did not prove the device first contact saw, or a stored key would go back to an
    /// older epoch: a relay or an impostor, not a typo. Nothing was stored.
    DeviceIdentityMismatch,
    /// The agent cannot receive sealed secrets. Update the drone's software.
    AgentTooOld,
    /// Neither the request nor the drone names a sysid.
    SysidRequired,
    /// The drone flies as `declared`, so registering it as `requested` would not match its link.
    SysidMismatch {
        declared: u8,
        requested: u8,
    },
    /// Another paired device holds this sysid.
    SysidTaken {
        sysid: u8,
        device_id: String,
    },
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
            RegistryError::InvalidHardware => "invalid_hardware",
            RegistryError::InvalidAddress => "invalid_address",
            RegistryError::InvalidDeviceId => "invalid_device_id",
            RegistryError::PairingCodeInvalid => "pairing_code_invalid",
            RegistryError::AgentUnreachable => "agent_unreachable",
            RegistryError::NotAnAgent => "not_an_agent",
            RegistryError::DeviceChanged { .. } => "device_changed",
            RegistryError::ContractIncompatible { .. } => "contract_incompatible",
            RegistryError::PairingNotOpen => "pairing_not_open",
            RegistryError::PairingCodeWrong { .. } => "pairing_code_wrong",
            RegistryError::PairingExpired => "pairing_expired",
            RegistryError::PairingLocked { .. } => "pairing_locked",
            RegistryError::EncryptionKeyUnavailable => "encryption_key_unavailable",
            RegistryError::ClockSkew => "clock_skew",
            RegistryError::PairingRefused { .. } => "pairing_refused",
            RegistryError::DeviceIdentityMismatch => "device_identity_mismatch",
            RegistryError::AgentTooOld => "agent_too_old",
            RegistryError::SysidRequired => "sysid_required",
            RegistryError::SysidMismatch { .. } => "sysid_mismatch",
            RegistryError::SysidTaken { .. } => "sysid_taken",
            RegistryError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RegistryError::InvalidSysid
            | RegistryError::InvalidName
            | RegistryError::NameRequired
            | RegistryError::NotesTooLong
            | RegistryError::InvalidHardware
            | RegistryError::InvalidAddress
            | RegistryError::InvalidDeviceId
            | RegistryError::PairingCodeInvalid
            | RegistryError::PairingCodeWrong { .. }
            | RegistryError::ContractIncompatible { .. }
            | RegistryError::DeviceIdentityMismatch
            | RegistryError::AgentTooOld
            | RegistryError::SysidRequired => StatusCode::UNPROCESSABLE_ENTITY,
            RegistryError::NameTaken
            | RegistryError::DeviceChanged { .. }
            | RegistryError::PairingNotOpen
            | RegistryError::PairingExpired
            | RegistryError::EncryptionKeyUnavailable
            | RegistryError::ClockSkew
            | RegistryError::SysidMismatch { .. }
            | RegistryError::SysidTaken { .. } => StatusCode::CONFLICT,
            RegistryError::PairingLocked { .. } => StatusCode::TOO_MANY_REQUESTS,
            RegistryError::AgentUnreachable
            | RegistryError::NotAnAgent
            | RegistryError::PairingRefused { .. } => StatusCode::BAD_GATEWAY,
            RegistryError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |name: &str, value: serde_json::Value| {
            params.insert(name.to_owned(), value);
        };
        match self {
            RegistryError::DeviceChanged { found } => put("found_device_id", found.as_str().into()),
            RegistryError::ContractIncompatible { agent, gcs } => {
                put("agent", (*agent).into());
                put("gcs", (*gcs).into());
            }
            RegistryError::PairingCodeWrong {
                attempts_left: Some(left),
            } => put("attempts_left", (*left).into()),
            RegistryError::PairingLocked {
                retry_after_s: Some(seconds),
            } => put("retry_after_s", (*seconds).into()),
            RegistryError::PairingRefused { status } => put("status", (*status).into()),
            RegistryError::SysidMismatch {
                declared,
                requested,
            } => {
                put("declared", (*declared).into());
                put("requested", (*requested).into());
            }
            RegistryError::SysidTaken { sysid, device_id } => {
                put("sysid", (*sysid).into());
                put("device_id", device_id.as_str().into());
            }
            _ => {}
        }
        params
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
