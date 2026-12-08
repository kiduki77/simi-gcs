use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, DomainError};
use simi_store::StoreError;

#[derive(Debug)]
pub enum ModelsError {
    UnknownModel,
    /// The extension names no known format.
    UnsupportedFile,
    /// The first bytes do not match the format the extension names.
    FormatMismatch,
    UploadTooLarge,
    /// Not `multipart/form-data` with one `file` part.
    BadUpload,
    Storage,
}

impl DomainError for ModelsError {
    fn code(&self) -> &'static str {
        match self {
            ModelsError::UnknownModel => "unknown_model",
            ModelsError::UnsupportedFile => "unsupported_model_file",
            ModelsError::FormatMismatch => "model_format_mismatch",
            ModelsError::UploadTooLarge => "payload_too_large",
            ModelsError::BadUpload => "bad_request",
            ModelsError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ModelsError::UnknownModel => StatusCode::NOT_FOUND,
            ModelsError::UnsupportedFile | ModelsError::FormatMismatch => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            ModelsError::UploadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ModelsError::BadUpload => StatusCode::BAD_REQUEST,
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
