use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use catalog_api::CatalogUnavailable;
use simi_http::{ApiError, DomainError};
use simi_store::StoreError;

use crate::bundle::BundleError;

/// Every refusal the catalog routes make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogError {
    PartNotFound,
    /// The part exists and has no photo.
    PhotoNotFound,
    /// The catalog tables could not be read.
    StorageUnavailable,
}

impl DomainError for CatalogError {
    fn code(&self) -> &'static str {
        match self {
            CatalogError::PartNotFound => "part_not_found",
            CatalogError::PhotoNotFound => "part_photo_not_found",
            CatalogError::StorageUnavailable => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            CatalogError::PartNotFound | CatalogError::PhotoNotFound => StatusCode::NOT_FOUND,
            CatalogError::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// The rows for reading parts and photos. Writing parts and uploading
    /// photos are Studio's (simi-studio plan); snapshot import is G5-02's.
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
    #[error("catalog storage failed: {0}")]
    Storage(#[from] StoreError),
}

impl From<simi_store::rusqlite::Error> for SeedError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        SeedError::Storage(StoreError::from(error))
    }
}
