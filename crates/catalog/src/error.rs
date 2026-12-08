use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use catalog_api::{
    CatalogUnavailable, MAX_SNAPSHOT_BYTES, PartId, SNAPSHOT_VERSION, SnapshotError,
    SnapshotPartProblem,
};
use simi_http::{ApiError, DomainError, Params};
use simi_store::StoreError;

use crate::bundle::BundleError;

/// Every refusal the catalog routes make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    PartNotFound,
    /// The part exists and has no photo.
    PhotoNotFound,
    /// The catalog tables could not be read.
    StorageUnavailable,
    /// The snapshot file is over [`MAX_SNAPSHOT_BYTES`].
    SnapshotTooLarge,
    /// The file is a snapshot of a version this GCS cannot read.
    SnapshotVersionUnsupported(u64),
    /// The file is not a valid snapshot. Nothing was imported.
    SnapshotInvalid(SnapshotError),
    /// The snapshot gives a part a kind other than the one the catalog has
    /// for it. Nothing was imported.
    PartKindChanged(PartId),
    /// Another import is running. Nothing was read.
    SnapshotImportBusy,
}

impl From<SnapshotError> for CatalogError {
    fn from(error: SnapshotError) -> Self {
        match error {
            SnapshotError::TooLarge => CatalogError::SnapshotTooLarge,
            SnapshotError::UnsupportedVersion(version) => {
                CatalogError::SnapshotVersionUnsupported(version)
            }
            error => CatalogError::SnapshotInvalid(error),
        }
    }
}

impl DomainError for CatalogError {
    fn code(&self) -> &'static str {
        match self {
            CatalogError::PartNotFound => "part_not_found",
            CatalogError::PhotoNotFound => "part_photo_not_found",
            CatalogError::StorageUnavailable => "storage_unavailable",
            CatalogError::SnapshotTooLarge => "snapshot_too_large",
            CatalogError::SnapshotVersionUnsupported(_) => "snapshot_version_unsupported",
            CatalogError::SnapshotInvalid(_) => "snapshot_invalid",
            CatalogError::PartKindChanged(_) => "part_kind_changed",
            CatalogError::SnapshotImportBusy => "snapshot_import_busy",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            CatalogError::PartNotFound | CatalogError::PhotoNotFound => StatusCode::NOT_FOUND,
            CatalogError::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            CatalogError::SnapshotTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            CatalogError::SnapshotVersionUnsupported(_) | CatalogError::SnapshotInvalid(_) => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            CatalogError::PartKindChanged(_) | CatalogError::SnapshotImportBusy => {
                StatusCode::CONFLICT
            }
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            CatalogError::SnapshotTooLarge => {
                params.insert("max_bytes".to_owned(), MAX_SNAPSHOT_BYTES.into());
            }
            CatalogError::SnapshotVersionUnsupported(version) => {
                params.insert("version".to_owned(), (*version).into());
                params.insert("supported".to_owned(), SNAPSHOT_VERSION.into());
            }
            CatalogError::SnapshotInvalid(error) => {
                params.insert("problem".to_owned(), error.code().into());
                match error {
                    SnapshotError::Photo { sha256, .. } => {
                        params.insert("photo".to_owned(), sha256.to_string().into());
                    }
                    SnapshotError::Part { id, problem } => {
                        params.insert("part".to_owned(), id.as_str().into());
                        if let SnapshotPartProblem::Invalid(invalid) = problem {
                            params.insert("field".to_owned(), invalid.code().into());
                        }
                    }
                    _ => {}
                }
            }
            CatalogError::PartKindChanged(id) => {
                params.insert("part".to_owned(), id.as_str().into());
            }
            CatalogError::PartNotFound
            | CatalogError::PhotoNotFound
            | CatalogError::StorageUnavailable
            | CatalogError::SnapshotImportBusy => {}
        }
        params
    }

    /// The rows for reading parts and photos. Writing parts and uploading
    /// photos are Studio's (simi-studio plan). Snapshot import is new, so
    /// the old error table has no rows for it.
    fn situations() -> &'static [&'static str] {
        &[
            "part_registry_part_part_not_found",
            "part_photos_unknown_part_part_not_found",
            "part_photos_part_photo_not_found",
            // Photo bytes live in their row, so a row without its file
            // cannot happen; a missing photo is a missing row.
            "part_photos_part_photo_file_missing",
            "part_photos_file_response_part_photo_file_missing",
            "part_registry_part_storage_unavailable",
        ]
    }
}

impl IntoResponse for CatalogError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

impl From<CatalogUnavailable> for CatalogError {
    fn from(_: CatalogUnavailable) -> Self {
        CatalogError::StorageUnavailable
    }
}

impl From<StoreError> for CatalogError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "catalog storage failed");
        CatalogError::StorageUnavailable
    }
}

impl From<simi_store::rusqlite::Error> for CatalogError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        CatalogError::from(StoreError::from(error))
    }
}

/// Why the shipped catalog could not be seeded at startup.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("shipped catalog is broken: {0}")]
    Bundle(#[from] BundleError),
    #[error("shipped part {0} has another kind than the catalog has for it")]
    KindChanged(PartId),
    #[error("catalog storage failed: {0}")]
    Storage(#[from] StoreError),
}

impl From<simi_store::rusqlite::Error> for SeedError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        SeedError::Storage(StoreError::from(error))
    }
}
