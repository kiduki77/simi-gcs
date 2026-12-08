use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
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
            | RegistryError::DesignInvalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            RegistryError::NameTaken | RegistryError::DesignRevisionConflict { .. } => {
                StatusCode::CONFLICT
            }
            RegistryError::VehicleNotRegistered | RegistryError::DesignNotFound => {
                StatusCode::NOT_FOUND
            }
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
            _ => {}
        }
        params
    }

    /// Linking a vehicle to a design the GCS does not have. The old server's other spec
    /// situations belong to Studio, which edits designs.
    fn situations() -> &'static [&'static str] {
        &["postgres_vehicle_spec_store_assign_version_vehicle_spec_version_not_found"]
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
