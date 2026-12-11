//! `simi-model-validation` v1: a Studio's simulation results for one model's bytes, signed with
//! the Studio's pairing certificate key.

use std::fmt;

use serde::{Deserialize, Serialize};

pub const FORMAT: &str = "simi-model-validation";
pub const VERSION: u32 = 1;
pub const DOMAIN: &[u8] = b"simi-model-validation-v1\0";
pub const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CERTIFICATE_BYTES: usize = 16 * 1024;
pub const MAX_RECORDS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelValidation {
    pub version: u32,
    pub model: ModelSubject,
    pub studio: StudioRun,
    pub produced_at_ms: i64,
    pub fidelity: Vec<FidelityAxis>,
    pub records: Vec<ValidationEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSubject {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StudioRun {
    pub instance_id: String,
    pub name: String,
    pub software_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FidelityAxis {
    pub axis: String,
    pub level: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationEntry {
    pub id: String,
    pub metric: String,
    pub value: Option<f64>,
    pub unit: Option<String>,
    pub criteria: CriteriaRef,
    pub status: RecordStatus,
    pub conditions: Vec<Condition>,
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriteriaRef {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordStatus {
    Pass,
    Fail,
    NoReferenceData,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileVerdict {
    Pass,
    Fail,
    Inconclusive,
}

/// sha256 of a certificate's DER. `Display` is lowercase hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CertificateFingerprint(pub [u8; 32]);

/// sha256(DOMAIN ‖ decoded payload bytes). Two copies of one signed payload share it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PayloadDigest(pub [u8; 32]);

fn hex(bytes: &[u8; 32], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

impl fmt::Display for CertificateFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(&self.0, f)
    }
}

impl fmt::Display for PayloadDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(&self.0, f)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedValidation {
    pub payload: ModelValidation,
    pub verdict: FileVerdict,
    pub signer_fingerprint: CertificateFingerprint,
    pub payload_sha256: PayloadDigest,
    /// sha256 of the raw file bytes, lowercase hex. Display only.
    pub file_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    NotJson,
    UnknownField,
    MissingField,
    BadBase64,
    BadSignatureLength,
    CertificateTooLarge,
    EmptyRecords,
    TooManyRecords,
    BadModelSha256,
    TextTooLong,
    VersionMismatch,
}

impl InvalidReason {
    pub fn as_str(self) -> &'static str {
        match self {
            InvalidReason::NotJson => "not_json",
            InvalidReason::UnknownField => "unknown_field",
            InvalidReason::MissingField => "missing_field",
            InvalidReason::BadBase64 => "bad_base64",
            InvalidReason::BadSignatureLength => "bad_signature_length",
            InvalidReason::CertificateTooLarge => "certificate_too_large",
            InvalidReason::EmptyRecords => "empty_records",
            InvalidReason::TooManyRecords => "too_many_records",
            InvalidReason::BadModelSha256 => "bad_model_sha256",
            InvalidReason::TextTooLong => "text_too_long",
            InvalidReason::VersionMismatch => "version_mismatch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    TooLarge,
    Invalid { reason: InvalidReason },
    NotThisFormat,
    UnsupportedVersion { version: u32 },
    InvalidCertificate,
    SignatureInvalid,
}

/// Checks, in this order: size, envelope, format, version, base64, certificate size,
/// certificate, signature, then the payload and its limits. Whether the signer is trusted is
/// the caller's question.
pub fn verify(_file: &[u8]) -> Result<VerifiedValidation, RecordError> {
    todo!("G5-22: record_api::model_validation::verify")
}

/// For Studio and tests. `sign` is called once with DOMAIN ‖ payload bytes.
pub fn sign(
    _payload: &ModelValidation,
    _certificate_der: &[u8],
    _sign: impl FnOnce(&[u8]) -> [u8; 64],
) -> Vec<u8> {
    todo!("G5-22: record_api::model_validation::sign")
}
