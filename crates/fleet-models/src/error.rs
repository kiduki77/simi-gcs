use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError};
use simi_store::StoreError;

/// The registry's refusals. A model the checks refuse is not one of these:
/// its import records the refusal and answers 200.
#[derive(Debug)]
pub enum ModelsError {
    UnknownImport,
    UnknownVersion,
    /// [`crate::CONCURRENT_IMPORTS`] are already being checked.
    ImportBusy,
    /// Neither `.dxmodel` nor `.onnx`.
    UnsupportedFile,
    UploadTooLarge,
    /// The upload sent nothing for [`crate::UploadLimits::idle_timeout`].
    UploadStalled,
    /// The models volume would fall below its reserve.
    InsufficientStorage,
    /// Bare `.onnx` uploads waiting for settings are at their cap.
    DraftsFull,
    /// Not `multipart/form-data` with one `file` part.
    BadUpload,
    /// The import is not in a state that allows this.
    ImportStateConflict,
    VersionExists,
    Storage,
}

impl DomainError for ModelsError {
    fn code(&self) -> &'static str {
        match self {
            ModelsError::UnknownImport => "unknown_import",
            ModelsError::UnknownVersion => "unknown_model_version",
            ModelsError::ImportBusy => "import_busy",
            ModelsError::UnsupportedFile => "unsupported_model_file",
            ModelsError::UploadTooLarge => "payload_too_large",
            ModelsError::UploadStalled => "upload_stalled",
            ModelsError::InsufficientStorage => "insufficient_storage",
            ModelsError::DraftsFull => "model_drafts_full",
            ModelsError::BadUpload => "bad_request",
            ModelsError::ImportStateConflict => "import_state_conflict",
            ModelsError::VersionExists => "model_version_exists",
            ModelsError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ModelsError::UnknownImport | ModelsError::UnknownVersion => StatusCode::NOT_FOUND,
            ModelsError::ImportBusy => StatusCode::TOO_MANY_REQUESTS,
            ModelsError::UnsupportedFile => StatusCode::UNPROCESSABLE_ENTITY,
            ModelsError::UploadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ModelsError::UploadStalled => StatusCode::REQUEST_TIMEOUT,
            ModelsError::InsufficientStorage | ModelsError::DraftsFull => {
                StatusCode::INSUFFICIENT_STORAGE
            }
            ModelsError::BadUpload => StatusCode::BAD_REQUEST,
            ModelsError::ImportStateConflict | ModelsError::VersionExists => StatusCode::CONFLICT,
            ModelsError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl From<StoreError> for ModelsError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "model registry store failed");
        ModelsError::Storage
    }
}

impl std::fmt::Display for ModelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl IntoResponse for ModelsError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
