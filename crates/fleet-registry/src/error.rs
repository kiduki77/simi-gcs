use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use catalog_api::PartKind;
use design_api::{DESIGN_VERSION, DesignError, DesignId, MAX_DESIGN_BYTES};
use ops_api::{Blocker, Confirmation};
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
    VehicleNotRegistered,
    /// No imported design has this digest.
    DesignNotFound,
    /// A design digest that is not 64 lowercase hex digits.
    InvalidContentHash,
    /// The design file is over [`MAX_DESIGN_BYTES`].
    DesignTooLarge,
    /// The file is a design of a version this GCS cannot read.
    DesignVersionUnsupported(u64),
    /// The file is not a valid design. Nothing was stored.
    DesignInvalid(DesignError),
    /// The registry has another file for this design revision. A revision is immutable, so
    /// a changed design comes as a new revision.
    DesignRevisionConflict {
        design: DesignId,
        revision: u32,
    },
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
    /// A stored device's id differs from the requested one only in case. Windows would give both
    /// one archive directory. Nothing changed.
    DeviceIdCaseVariant {
        device_id: String,
    },
    /// Another paired device holds this sysid.
    SysidTaken {
        sysid: u8,
        device_id: String,
    },
    /// The request differs from what the device's enrollment already holds: a pending claim made
    /// with another code or address, or a registered vehicle's name or hardware, which change
    /// through `PATCH /vehicles/{sysid}`. Nothing changed.
    EnrollmentConflict {
        fields: Vec<ConflictField>,
    },
    PayloadUnitNotFound,
    /// The catalog has no such part revision.
    PartNotFound,
    /// Only cameras, gimbals, gimbal cameras and misc payloads mount on a station.
    NotAPayloadPart(PartKind),
    CatalogUnavailable,
    InvalidSerial,
    /// Another unit in use has this part and serial.
    SerialTaken,
    PayloadNotesTooLong,
    /// The unit is on a vehicle. Unmount it first.
    PayloadUnitMounted {
        sysid: u8,
        station: String,
    },
    /// The vehicle has no such station: not in its design, or not one of the two defaults
    /// when it has none.
    StationNotOffered,
    /// A payload's MAVLink component id is 1 to 255.
    InvalidComponent,
    MountNotFound,
    /// Not an RFC 3339 time.
    InvalidTime,
    /// This GCS never paired a device with this id.
    DeviceNotFound,
    /// Appendix B refuses the vehicle: armed, or live but last seen disarmed too long ago.
    /// Nothing changed.
    MaintenanceBlocked(Vec<Blocker>),
    /// A sim vehicle may not take a sysid that has a registry row.
    SimSysidRegistered {
        sysid: u8,
    },
    /// A sim companion may not be a device this GCS paired before.
    SimDeviceKnown {
        device_id: String,
    },
    /// A sim vehicle holds the sysid or the device id. A real drone enrolls only once the Studio
    /// detaches it.
    SimVehicle {
        sysid: u8,
    },
    /// Unpairing or deleting a sim vehicle is the Studio's detach, never a registry write.
    SimVehicleUseDetach {
        sysid: u8,
    },
    /// The vehicle has no live link or was never seen, so the GCS cannot tell whether it flies.
    /// Send again with the vehicle's name. Nothing changed.
    ConfirmRequired(Confirmation),
    TeamNotFound,
    /// Empty after trimming, over 100 characters, or with control characters.
    InvalidTeamName,
    /// Another team has this name, ignoring case.
    TeamNameTaken,
    /// These sysids are not registered vehicles.
    TeamMemberNotRegistered(Vec<u8>),
    /// The request lists this sysid more than once.
    DuplicateTeamMember(u8),
    Storage,
}

/// A request field that disagrees with an enrollment in progress or done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictField {
    PairingCode,
    Address,
    Name,
    Hardware,
}

impl ConflictField {
    fn as_str(self) -> &'static str {
        match self {
            ConflictField::PairingCode => "pairing_code",
            ConflictField::Address => "address",
            ConflictField::Name => "name",
            ConflictField::Hardware => "hardware",
        }
    }
}

impl DomainError for RegistryError {
    fn code(&self) -> &'static str {
        match self {
            RegistryError::InvalidSysid => "invalid_sysid",
            RegistryError::InvalidName => "invalid_vehicle_name",
            RegistryError::NameTaken => "vehicle_name_taken",
            RegistryError::NameRequired => "vehicle_name_required",
            RegistryError::NotesTooLong => "vehicle_notes_too_long",
            RegistryError::VehicleNotRegistered => "vehicle_not_registered",
            RegistryError::DesignNotFound => "design_not_found",
            RegistryError::InvalidContentHash => "invalid_content_hash",
            RegistryError::DesignTooLarge => "design_too_large",
            RegistryError::DesignVersionUnsupported(_) => "design_version_unsupported",
            RegistryError::DesignInvalid(_) => "design_invalid",
            RegistryError::DesignRevisionConflict { .. } => "design_revision_conflict",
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
            RegistryError::DeviceIdCaseVariant { .. } => "device_id_case_variant",
            RegistryError::EnrollmentConflict { .. } => "enrollment_conflict",
            RegistryError::PayloadUnitNotFound => "payload_unit_not_found",
            RegistryError::PartNotFound => "part_not_found",
            RegistryError::NotAPayloadPart(_) => "not_a_payload_part",
            RegistryError::CatalogUnavailable => "catalog_unavailable",
            RegistryError::InvalidSerial => "invalid_serial",
            RegistryError::SerialTaken => "serial_taken",
            RegistryError::PayloadNotesTooLong => "payload_notes_too_long",
            RegistryError::PayloadUnitMounted { .. } => "payload_unit_mounted",
            RegistryError::StationNotOffered => "station_not_offered",
            RegistryError::InvalidComponent => "invalid_component",
            RegistryError::MountNotFound => "mount_not_found",
            RegistryError::InvalidTime => "invalid_time",
            RegistryError::DeviceNotFound => "device_not_found",
            RegistryError::MaintenanceBlocked(_) => "maintenance_blocked",
            RegistryError::SimSysidRegistered { .. } => "sim_sysid_registered",
            RegistryError::SimDeviceKnown { .. } => "sim_device_known",
            RegistryError::SimVehicle { .. } => "sim_vehicle",
            RegistryError::SimVehicleUseDetach { .. } => "sim_vehicle_use_detach",
            RegistryError::ConfirmRequired(_) => "confirm_required",
            RegistryError::TeamNotFound => "team_not_found",
            RegistryError::InvalidTeamName => "invalid_team_name",
            RegistryError::TeamNameTaken => "team_name_taken",
            RegistryError::TeamMemberNotRegistered(_) => "team_member_not_registered",
            RegistryError::DuplicateTeamMember(_) => "duplicate_team_member",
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
            | RegistryError::SysidRequired
            | RegistryError::InvalidContentHash
            | RegistryError::DesignVersionUnsupported(_)
            | RegistryError::DesignInvalid(_)
            | RegistryError::PartNotFound
            | RegistryError::NotAPayloadPart(_)
            | RegistryError::InvalidSerial
            | RegistryError::PayloadNotesTooLong
            | RegistryError::StationNotOffered
            | RegistryError::InvalidComponent
            | RegistryError::InvalidTeamName
            | RegistryError::TeamMemberNotRegistered(_)
            | RegistryError::DuplicateTeamMember(_) => StatusCode::UNPROCESSABLE_ENTITY,
            RegistryError::InvalidTime => StatusCode::BAD_REQUEST,
            RegistryError::VehicleNotRegistered
            | RegistryError::DesignNotFound
            | RegistryError::PayloadUnitNotFound
            | RegistryError::MountNotFound
            | RegistryError::DeviceNotFound
            | RegistryError::TeamNotFound => StatusCode::NOT_FOUND,
            RegistryError::CatalogUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            RegistryError::DesignTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            RegistryError::NameTaken
            | RegistryError::DesignRevisionConflict { .. }
            | RegistryError::DeviceChanged { .. }
            | RegistryError::PairingNotOpen
            | RegistryError::PairingExpired
            | RegistryError::EncryptionKeyUnavailable
            | RegistryError::ClockSkew
            | RegistryError::SysidMismatch { .. }
            | RegistryError::SysidTaken { .. }
            | RegistryError::DeviceIdCaseVariant { .. }
            | RegistryError::EnrollmentConflict { .. }
            | RegistryError::SerialTaken
            | RegistryError::PayloadUnitMounted { .. }
            | RegistryError::TeamNameTaken
            | RegistryError::MaintenanceBlocked(_)
            | RegistryError::SimSysidRegistered { .. }
            | RegistryError::SimDeviceKnown { .. }
            | RegistryError::SimVehicle { .. }
            | RegistryError::SimVehicleUseDetach { .. }
            | RegistryError::ConfirmRequired(_) => StatusCode::CONFLICT,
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
            RegistryError::SimSysidRegistered { sysid }
            | RegistryError::SimVehicle { sysid }
            | RegistryError::SimVehicleUseDetach { sysid } => put("sysid", (*sysid).into()),
            RegistryError::SimDeviceKnown { device_id }
            | RegistryError::DeviceIdCaseVariant { device_id } => {
                put("device_id", device_id.as_str().into());
            }
            RegistryError::EnrollmentConflict { fields } => put(
                "fields",
                fields.iter().map(|field| field.as_str()).collect(),
            ),
            RegistryError::DesignTooLarge => put("max_bytes", MAX_DESIGN_BYTES.into()),
            RegistryError::DesignVersionUnsupported(version) => {
                put("version", (*version).into());
                put("supported", DESIGN_VERSION.into());
            }
            RegistryError::DesignInvalid(error) => {
                put("problem", error.code().into());
                if let DesignError::Invalid(problem) = error
                    && let Some(at) = problem.at()
                {
                    put("at", at.into());
                }
            }
            RegistryError::DesignRevisionConflict { design, revision } => {
                put("design", design.as_str().into());
                put("revision", (*revision).into());
            }
            RegistryError::NotAPayloadPart(kind) => {
                put("kind", serde_json::to_value(kind).unwrap_or_default());
            }
            RegistryError::PayloadUnitMounted { sysid, station } => {
                put("sysid", (*sysid).into());
                put("station", station.as_str().into());
            }
            RegistryError::MaintenanceBlocked(blockers) => put(
                "blockers",
                blockers
                    .iter()
                    .map(|blocker| {
                        serde_json::json!({
                            "sysid": blocker.sysid.get(),
                            "reason": blocker.reason.as_str(),
                        })
                    })
                    .collect(),
            ),
            RegistryError::TeamMemberNotRegistered(sysids) => {
                put("sysids", sysids.iter().copied().collect());
            }
            RegistryError::DuplicateTeamMember(sysid) => put("sysid", (*sysid).into()),
            RegistryError::ConfirmRequired(asked) => {
                put("vehicle_name", asked.vehicle_name.as_str().into());
                put("reason", asked.reason.as_str().into());
            }
            _ => {}
        }
        params
    }

    /// The old spec router's `spec-version` routes (FLT-16 design link), the payload registry's
    /// refusals, and the team refusals. The old server's other spec situations belong to Studio,
    /// which edits designs.
    fn situations() -> &'static [&'static str] {
        &[
            "postgres_vehicle_spec_store_assign_version_vehicle_spec_version_not_found",
            "vehicle_spec_registry_vehicle_spec_unknown_vehicle",
            "vehicle_spec_registry_vehicle_spec_vehicle_spec_version_not_found",
            "vehicle_spec_registry_vehicle_spec_storage_unavailable",
            "payload_registry_delete_unit_unknown_payload_unit",
            "payload_registry_update_unit_unknown_payload_unit",
            "payload_registry_unmount_payload_station_empty",
            "payload_registry_invalid_payload",
            "payload_registry_unknown_vehicle",
            "vehicle_teams_invalid_team",
            "vehicle_teams_team_name_taken",
            "vehicle_teams_unknown_team",
            "vehicle_teams_team_json_unknown_team",
            "vehicle_teams_unknown_vehicle",
            "vehicle_teams_set_members_unknown_vehicle",
            "payload_registry_storage_unavailable",
            "postgres_vehicle_device_store_encryption_key_refusal_encryption_key_rollback",
            "postgres_vehicle_device_store_encryption_key_refusal_encryption_key_rollback_2",
            "postgres_vehicle_device_store_write_failure_invalid_device",
            "vehicle_enrollment_agent_too_old",
            "vehicle_enrollment_agent_unreachable",
            "vehicle_enrollment_device_changed_on_host",
            "vehicle_enrollment_device_identity_mismatch",
            "vehicle_enrollment_device_not_paired",
            "vehicle_enrollment_enroll_invalid_sysid",
            "vehicle_enrollment_enroll_storage_unavailable",
            "vehicle_enrollment_enroll_vehicle_identity_conflict",
            "vehicle_enrollment_gcs_identity_missing",
            "vehicle_enrollment_invalid_sysid",
            "vehicle_enrollment_pairing_code_invalid",
            "vehicle_enrollment_pairing_failed",
            "vehicle_enrollment_pairing_not_open",
            "vehicle_enrollment_storage_unavailable",
            "vehicle_enrollment_sysid_exhausted",
            "vehicle_enrollment_sysid_required",
            "vehicle_enrollment_sysid_taken",
            "vehicle_enrollment_sysid_unconfirmed",
            "vehicle_enrollment_vehicle_identity_conflict",
            "vehicle_registry_delete_vehicle_unknown_vehicle",
            "vehicle_registry_invalid_vehicle",
            "vehicle_registry_require_store_storage_unavailable",
            "vehicle_registry_storage_unavailable",
            "vehicle_registry_upsert_vehicle_invalid_sysid",
            "vehicle_teams_storage_unavailable",
        ]
    }
}

impl From<DesignError> for RegistryError {
    fn from(error: DesignError) -> Self {
        match error {
            DesignError::TooLarge => RegistryError::DesignTooLarge,
            DesignError::UnsupportedVersion(version) => {
                RegistryError::DesignVersionUnsupported(version)
            }
            error => RegistryError::DesignInvalid(error),
        }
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
