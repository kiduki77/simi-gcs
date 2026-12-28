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
    ModelFileMissing,
    ModelFileCorrupt {
        reason: &'static str,
    },
    ModelFileUnreadable {
        reason: &'static str,
    },
    ModelDownloadsBusy,
    ModelStoreUnavailable {
        path: String,
    },
    ModelStoreBusy,
    ModelStoreMoving,
    /// Another model file restore holds the one restore slot.
    ModelRestoreInProgress,
    ModelStoreNotAdoptable {
        unknown_files: Vec<String>,
        unknown_count: usize,
        size_mismatches: Vec<String>,
    },
    InvalidModelStorePath {
        reason: &'static str,
    },
    InsufficientStorage {
        needed_bytes: u64,
        free_bytes: u64,
    },
    InvalidAiThresholds {
        field: &'static str,
    },
    InvalidRecordSigner {
        field: &'static str,
    },
    RecordSignerExists {
        name: String,
    },
    TooManyRecordSigners,
    UnknownRecordSigner,
    Storage,
}

pub const MAX_EVIDENCE_PER_MODEL: u32 = 256;
pub const MAX_SIGNED_BYTES_PER_MODEL: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_DOWNLOADS: usize = 4;
const DOWNLOADS_RETRY_AFTER_S: u32 = 5;
pub(crate) const MAX_RECORD_SIGNERS: i64 = 64;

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
            ModelsError::ModelFileMissing => "model_file_missing",
            ModelsError::ModelFileCorrupt { .. } => "model_file_corrupt",
            ModelsError::ModelFileUnreadable { .. } => "model_file_unreadable",
            ModelsError::ModelDownloadsBusy => "model_downloads_busy",
            ModelsError::ModelStoreUnavailable { .. } => "model_store_unavailable",
            ModelsError::ModelStoreBusy => "model_store_busy",
            ModelsError::ModelStoreMoving => "model_store_moving",
            ModelsError::ModelRestoreInProgress => "model_restore_in_progress",
            ModelsError::ModelStoreNotAdoptable { .. } => "model_store_not_adoptable",
            ModelsError::InvalidModelStorePath { .. } => "invalid_model_store_path",
            ModelsError::InsufficientStorage { .. } => "insufficient_storage",
            ModelsError::InvalidAiThresholds { .. } => "invalid_ai_thresholds",
            ModelsError::InvalidRecordSigner { .. } => "invalid_record_signer",
            ModelsError::RecordSignerExists { .. } => "record_signer_exists",
            ModelsError::TooManyRecordSigners => "too_many_record_signers",
            ModelsError::UnknownRecordSigner => "unknown_record_signer",
            ModelsError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ModelsError::UnknownModel
            | ModelsError::UnknownEvidence
            | ModelsError::ModelFileMissing
            | ModelsError::UnknownRecordSigner => StatusCode::NOT_FOUND,
            ModelsError::UnsupportedFile
            | ModelsError::FormatMismatch
            | ModelsError::InvalidValidationRecord { .. }
            | ModelsError::ValidationRecordUnsupportedVersion { .. }
            | ModelsError::ValidationRecordSignatureInvalid
            | ModelsError::ValidationRecordSignerUntrusted { .. }
            | ModelsError::ValidationRecordSubjectMismatch { .. }
            | ModelsError::InvalidApproval { .. }
            | ModelsError::InvalidPersonRecord { .. }
            | ModelsError::InvalidAcknowledgement
            | ModelsError::InvalidModelStorePath { .. }
            | ModelsError::InvalidAiThresholds { .. }
            | ModelsError::InvalidRecordSigner { .. } => StatusCode::UNPROCESSABLE_ENTITY,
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
            | ModelsError::ValidationRecordsTooLarge
            | ModelsError::ModelStoreBusy
            | ModelsError::ModelStoreMoving
            | ModelsError::ModelRestoreInProgress
            | ModelsError::ModelStoreNotAdoptable { .. }
            | ModelsError::RecordSignerExists { .. }
            | ModelsError::TooManyRecordSigners => StatusCode::CONFLICT,
            ModelsError::InsufficientStorage { .. } => StatusCode::INSUFFICIENT_STORAGE,
            ModelsError::UploadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ModelsError::BadUpload => StatusCode::BAD_REQUEST,
            ModelsError::VehicleFactsUnavailable
            | ModelsError::SignerTrustUnavailable
            | ModelsError::ModelUseUnavailable
            | ModelsError::ModelDownloadsBusy
            | ModelsError::ModelStoreUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            ModelsError::ModelFileCorrupt { .. }
            | ModelsError::ModelFileUnreadable { .. }
            | ModelsError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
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
            ModelsError::InvalidApproval { field }
            | ModelsError::InvalidPersonRecord { field }
            | ModelsError::InvalidAiThresholds { field }
            | ModelsError::InvalidRecordSigner { field } => json!({ "field": field }),
            ModelsError::ModelFileCorrupt { reason }
            | ModelsError::ModelFileUnreadable { reason }
            | ModelsError::InvalidModelStorePath { reason } => json!({ "reason": reason }),
            ModelsError::ModelDownloadsBusy => json!({ "limit": MAX_DOWNLOADS }),
            ModelsError::ModelStoreUnavailable { path } => json!({ "path": path }),
            ModelsError::ModelStoreNotAdoptable {
                unknown_files,
                unknown_count,
                size_mismatches,
            } => json!({
                "unknown_files": { "names": unknown_files, "count": unknown_count },
                "size_mismatches": size_mismatches,
            }),
            ModelsError::InsufficientStorage {
                needed_bytes,
                free_bytes,
            } => json!({ "needed_bytes": needed_bytes, "free_bytes": free_bytes }),
            ModelsError::RecordSignerExists { name } => json!({ "name": name }),
            ModelsError::TooManyRecordSigners => json!({ "limit": MAX_RECORD_SIGNERS }),
            _ => return Params::new(),
        };
        match value {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_model_approval_add_validation_synthetic_pipeline_machine_only",
            "ai_model_approval_add_validation_unknown_model_release",
            "ai_model_approval_already_approved",
            "ai_model_approval_already_invalid",
            "ai_model_approval_already_validated",
            "ai_model_approval_approval_stale",
            "ai_model_approval_approval_state_changed",
            "ai_model_approval_approve_model_unknown_model_release",
            "ai_model_approval_digest_unknown_model_release",
            "ai_model_approval_exception_acknowledgement_required",
            "ai_model_approval_exception_not_needed",
            "ai_model_approval_invalid_approval_basis",
            "ai_model_approval_invalid_model_release",
            "ai_model_approval_invalid_reason",
            "ai_model_approval_release_not_approved",
            "ai_model_approval_release_not_validated",
            "ai_model_approval_release_revoked",
            "ai_model_approval_revoke_model_unknown_model_release",
            "ai_model_approval_revoke_preview_unknown_model_release",
            "ai_model_approval_storage_unavailable",
            "ai_model_approval_view_unknown_model_release",
            "ai_model_families_compatible_vehicles_storage_unavailable",
            "ai_model_families_compatible_vehicles_unknown_model_release",
            "ai_model_families_compatible_vehicles_unknown_model_release_2",
            "ai_model_families_family_unknown_model_family",
            "ai_model_families_model_id_unknown_model_family",
            "ai_models_archive_model_unknown_model_release",
            "ai_models_artifact_cleanup_pending",
            "ai_models_artifact_missing",
            "ai_models_delete_model_release_in_use",
            "ai_models_delete_model_unknown_model_release",
            "ai_models_digest_unknown_model_release",
            "ai_models_download_by_ticket_unknown_download_ticket",
            "ai_models_format_rejection_invalid_model_package",
            "ai_models_gcs_storage_insufficient",
            "ai_models_invalid_model_release",
            "ai_models_model_compatibility_storage_unavailable",
            "ai_models_model_registration_busy",
            "ai_models_model_registration_failed",
            "ai_models_model_store_of_another_db",
            "ai_models_package_download_ticket_artifact_missing",
            "ai_models_release_has_validations",
            "ai_models_release_in_deployment",
            "ai_models_release_unknown_model_release",
            "ai_models_slot_model_registration_busy",
            "ai_models_storage_unavailable",
            "ai_models_unknown_model_release",
            "ai_models_upload_model_model_too_large",
            "ai_settings_config_write_failed",
            "ai_settings_gcs_storage_insufficient",
            "ai_settings_invalid_config",
            "ai_settings_invalid_model_store_path",
            "ai_settings_model_store_move_failed",
            "ai_settings_model_store_unwritable",
            "ai_settings_store_busy",
            // Models carry validation records; their signers replace the trusted keys.
            "ai_settings_invalid_public_key",
            "ai_settings_remove_trusted_key_unknown_trusted_key",
            "ai_settings_trusted_key_exists",
            "ai_settings_unknown_trusted_key",
        ]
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
        let busy = matches!(self, ModelsError::ModelDownloadsBusy);
        let mut response = ApiError::from(self).into_response();
        if busy {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from(DOWNLOADS_RETRY_AFTER_S),
            );
        }
        response
    }
}
