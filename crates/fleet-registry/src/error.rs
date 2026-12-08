use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use catalog_api::PartKind;
use design_api::{DESIGN_VERSION, DesignError, DesignId, MAX_DESIGN_BYTES};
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
    Storage,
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
            RegistryError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RegistryError::InvalidSysid
            | RegistryError::InvalidName
            | RegistryError::NameRequired
            | RegistryError::NotesTooLong
            | RegistryError::InvalidContentHash
            | RegistryError::DesignVersionUnsupported(_)
            | RegistryError::DesignInvalid(_)
            | RegistryError::PartNotFound
            | RegistryError::NotAPayloadPart(_)
            | RegistryError::InvalidSerial
            | RegistryError::PayloadNotesTooLong
            | RegistryError::StationNotOffered
            | RegistryError::InvalidComponent => StatusCode::UNPROCESSABLE_ENTITY,
            RegistryError::InvalidTime => StatusCode::BAD_REQUEST,
            RegistryError::NameTaken
            | RegistryError::DesignRevisionConflict { .. }
            | RegistryError::SerialTaken
            | RegistryError::PayloadUnitMounted { .. } => StatusCode::CONFLICT,
            RegistryError::VehicleNotRegistered
            | RegistryError::DesignNotFound
            | RegistryError::PayloadUnitNotFound
            | RegistryError::MountNotFound => StatusCode::NOT_FOUND,
            RegistryError::CatalogUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            RegistryError::DesignTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            RegistryError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            RegistryError::DesignTooLarge => {
                params.insert("max_bytes".to_owned(), MAX_DESIGN_BYTES.into());
            }
            RegistryError::DesignVersionUnsupported(version) => {
                params.insert("version".to_owned(), (*version).into());
                params.insert("supported".to_owned(), DESIGN_VERSION.into());
            }
            RegistryError::DesignInvalid(error) => {
                params.insert("problem".to_owned(), error.code().into());
                if let DesignError::Invalid(problem) = error
                    && let Some(at) = problem.at()
                {
                    params.insert("at".to_owned(), at.into());
                }
            }
            RegistryError::DesignRevisionConflict { design, revision } => {
                params.insert("design".to_owned(), design.as_str().into());
                params.insert("revision".to_owned(), (*revision).into());
            }
            RegistryError::NotAPayloadPart(kind) => {
                params.insert(
                    "kind".to_owned(),
                    serde_json::to_value(kind).unwrap_or_default(),
                );
            }
            RegistryError::PayloadUnitMounted { sysid, station } => {
                params.insert("sysid".to_owned(), (*sysid).into());
                params.insert("station".to_owned(), station.as_str().into());
            }
            _ => {}
        }
        params
    }

    /// Linking a vehicle to a design the GCS does not have, and the payload registry's
    /// refusals. The old server's other spec situations belong to Studio, which edits designs.
    fn situations() -> &'static [&'static str] {
        &[
            "postgres_vehicle_spec_store_assign_version_vehicle_spec_version_not_found",
            "payload_registry_delete_unit_unknown_payload_unit",
            "payload_registry_update_unit_unknown_payload_unit",
            "payload_registry_unmount_payload_station_empty",
            "payload_registry_invalid_payload",
            "payload_registry_unknown_vehicle",
        ]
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
