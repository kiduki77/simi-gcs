use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use simi_http::{ApiError, DomainError, Params};
use simi_store::StoreError;

use crate::approval::ModelOpenJob;

#[derive(Debug)]
pub enum ModelsError {
    UnknownModel,
    UnknownEvidence,
    /// The extension names no known format.
    UnsupportedFile,
    /// The first bytes do not match the format the extension names.
    FormatMismatch,
    UploadTooLarge,
    /// Not `multipart/form-data` with one `file` part.
    BadUpload,
    ValidationRecordRequired,
    ApprovalEvidenceFailed,
    ExceptionNotNeeded,
    AlreadyApproved,
    ApprovalStale,
    ModelNotApproved,
    ModelRevoked {
        revoked_at_ms: i64,
    },
    ModelArchived,
    ModelNotArchived,
    ModelInUse {
        sysids: Vec<u8>,
    },
    ModelInDeployment {
        jobs: Vec<ModelOpenJob>,
    },
    ModelUseUnknown {
        sysids: Vec<u8>,
    },
    TooManyValidationRecords,
    ValidationRecordsTooLarge,
    InvalidValidationRecord {
        reason: &'static str,
    },
    ValidationRecordUnsupportedVersion {
        version: u32,
    },
    ValidationRecordSignatureInvalid,
    ValidationRecordSignerUntrusted {
        signer_fingerprint: String,
    },
    ValidationRecordSubjectMismatch {
        record_sha256: String,
        record_size: u64,
        model_sha256: String,
        model_size: u64,
    },
    InvalidApproval {
        field: &'static str,
    },
    InvalidPersonRecord {
        field: &'static str,
    },
    InvalidAcknowledgement,
    VehicleFactsUnavailable,
    SignerTrustUnavailable,
    ModelUseUnavailable,
    Storage,
}

pub const MAX_EVIDENCE_PER_MODEL: u32 = 256;
pub const MAX_SIGNED_BYTES_PER_MODEL: u64 = 64 * 1024 * 1024;

impl DomainError for ModelsError {
    fn code(&self) -> &'static str {
        match self {
            ModelsError::UnknownModel => "unknown_model",
            ModelsError::UnknownEvidence => "unknown_evidence",
            ModelsError::UnsupportedFile => "unsupported_model_file",
            ModelsError::FormatMismatch => "model_format_mismatch",
            ModelsError::UploadTooLarge => "payload_too_large",
            ModelsError::BadUpload => "bad_request",
            ModelsError::ValidationRecordRequired => "validation_record_required",
            ModelsError::ApprovalEvidenceFailed => "approval_evidence_failed",
            ModelsError::ExceptionNotNeeded => "exception_not_needed",
            ModelsError::AlreadyApproved => "already_approved",
            ModelsError::ApprovalStale => "approval_stale",
            ModelsError::ModelNotApproved => "model_not_approved",
            ModelsError::ModelRevoked { .. } => "model_revoked",
            ModelsError::ModelArchived => "model_archived",
            ModelsError::ModelNotArchived => "model_not_archived",
            ModelsError::ModelInUse { .. } => "model_in_use",
            ModelsError::ModelInDeployment { .. } => "model_in_deployment",
            ModelsError::ModelUseUnknown { .. } => "model_use_unknown",
            ModelsError::TooManyValidationRecords => "too_many_validation_records",
            ModelsError::ValidationRecordsTooLarge => "validation_records_too_large",
            ModelsError::InvalidValidationRecord { .. } => "invalid_validation_record",
            ModelsError::ValidationRecordUnsupportedVersion { .. } => {
                "validation_record_unsupported_version"
            }
            ModelsError::ValidationRecordSignatureInvalid => "validation_record_signature_invalid",
            ModelsError::ValidationRecordSignerUntrusted { .. } => {
                "validation_record_signer_untrusted"
            }
            ModelsError::ValidationRecordSubjectMismatch { .. } => {
                "validation_record_subject_mismatch"
            }
            ModelsError::InvalidApproval { .. } => "invalid_approval",
            ModelsError::InvalidPersonRecord { .. } => "invalid_person_record",
            ModelsError::InvalidAcknowledgement => "invalid_acknowledgement",
            ModelsError::VehicleFactsUnavailable => "vehicle_facts_unavailable",
            ModelsError::SignerTrustUnavailable => "signer_trust_unavailable",
            ModelsError::ModelUseUnavailable => "model_use_unavailable",
            ModelsError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ModelsError::UnknownModel | ModelsError::UnknownEvidence => StatusCode::NOT_FOUND,
            ModelsError::UnsupportedFile
            | ModelsError::FormatMismatch
            | ModelsError::InvalidValidationRecord { .. }
            | ModelsError::ValidationRecordUnsupportedVersion { .. }
            | ModelsError::ValidationRecordSignatureInvalid
            | ModelsError::ValidationRecordSignerUntrusted { .. }
            | ModelsError::ValidationRecordSubjectMismatch { .. }
            | ModelsError::InvalidApproval { .. }
            | ModelsError::InvalidPersonRecord { .. }
            | ModelsError::InvalidAcknowledgement => StatusCode::UNPROCESSABLE_ENTITY,
            ModelsError::ValidationRecordRequired
            | ModelsError::ApprovalEvidenceFailed
            | ModelsError::ExceptionNotNeeded
            | ModelsError::AlreadyApproved
            | ModelsError::ApprovalStale
            | ModelsError::ModelNotApproved
            | ModelsError::ModelRevoked { .. }
            | ModelsError::ModelArchived
            | ModelsError::ModelNotArchived
            | ModelsError::ModelInUse { .. }
            | ModelsError::ModelInDeployment { .. }
            | ModelsError::ModelUseUnknown { .. }
            | ModelsError::TooManyValidationRecords
            | ModelsError::ValidationRecordsTooLarge => StatusCode::CONFLICT,
            ModelsError::UploadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ModelsError::BadUpload => StatusCode::BAD_REQUEST,
            ModelsError::VehicleFactsUnavailable
            | ModelsError::SignerTrustUnavailable
            | ModelsError::ModelUseUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            ModelsError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            ModelsError::ModelRevoked { revoked_at_ms } => {
                json!({ "revoked_at_ms": revoked_at_ms })
            }
            ModelsError::ModelInUse { sysids } | ModelsError::ModelUseUnknown { sysids } => {
                json!({ "sysids": sysids })
            }
            ModelsError::ModelInDeployment { jobs } => json!({ "jobs": jobs }),
            ModelsError::TooManyValidationRecords => json!({ "limit": MAX_EVIDENCE_PER_MODEL }),
            ModelsError::ValidationRecordsTooLarge => {
                json!({ "limit_bytes": MAX_SIGNED_BYTES_PER_MODEL })
            }
            ModelsError::InvalidValidationRecord { reason } => json!({ "reason": reason }),
            ModelsError::ValidationRecordUnsupportedVersion { version } => {
                json!({ "version": version })
            }
            ModelsError::ValidationRecordSignerUntrusted { signer_fingerprint } => {
                json!({ "signer_fingerprint": signer_fingerprint })
            }
            ModelsError::ValidationRecordSubjectMismatch {
                record_sha256,
                record_size,
                model_sha256,
                model_size,
            } => json!({
                "record_sha256": record_sha256,
                "record_size": record_size,
                "model_sha256": model_sha256,
                "model_size": model_size,
            }),
            ModelsError::InvalidApproval { field } | ModelsError::InvalidPersonRecord { field } => {
                json!({ "field": field })
            }
            _ => return Params::new(),
        };
        match value {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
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

impl From<simi_store::rusqlite::Error> for ModelsError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        ModelsError::from(StoreError::from(error))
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
