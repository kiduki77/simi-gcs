//! `simi-model-validation` v1: a Studio's simulation results for one model's bytes, signed with
//! the Studio's pairing certificate key.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
pub fn verify(file: &[u8]) -> Result<VerifiedValidation, RecordError> {
    if file.len() > MAX_FILE_BYTES {
        return Err(RecordError::TooLarge);
    }
    let envelope: Envelope = serde_json::from_slice(file).map_err(|error| json_error(&error))?;
    if envelope.format != FORMAT {
        return Err(RecordError::NotThisFormat);
    }
    if envelope.version != VERSION {
        return Err(RecordError::UnsupportedVersion {
            version: envelope.version,
        });
    }
    let payload = b64_decode(&envelope.payload)?;
    let certificate = b64_decode(&envelope.signer.certificate)?;
    let signature = b64_decode(&envelope.signature)?;
    if signature.len() != 64 {
        return Err(invalid(InvalidReason::BadSignatureLength));
    }
    if certificate.len() > MAX_CERTIFICATE_BYTES {
        return Err(invalid(InvalidReason::CertificateTooLarge));
    }
    let certificate_der = CertificateDer::from(certificate.as_slice());
    let end_entity = webpki::EndEntityCert::try_from(&certificate_der)
        .map_err(|_| RecordError::InvalidCertificate)?;
    let message = [DOMAIN, payload.as_slice()].concat();
    end_entity
        .verify_signature(webpki::aws_lc_rs::ED25519, &message, &signature)
        .map_err(|_| RecordError::SignatureInvalid)?;

    let parsed: ModelValidation =
        serde_json::from_slice(&payload).map_err(|error| json_error(&error))?;
    check_limits(&parsed)?;
    Ok(VerifiedValidation {
        verdict: verdict(&parsed.records),
        payload: parsed,
        signer_fingerprint: CertificateFingerprint(sha256(&certificate)),
        payload_sha256: PayloadDigest(sha256(&message)),
        file_sha256: sha256(file).iter().map(|b| format!("{b:02x}")).collect(),
    })
}

/// For Studio and tests. `sign` is called once with DOMAIN ‖ payload bytes.
pub fn sign(
    payload: &ModelValidation,
    certificate_der: &[u8],
    sign: impl FnOnce(&[u8]) -> [u8; 64],
) -> Vec<u8> {
    let payload_bytes = serde_json::to_vec(payload).expect("a payload always serializes");
    let signature = sign(&[DOMAIN, payload_bytes.as_slice()].concat());
    let envelope = Envelope {
        format: FORMAT.to_owned(),
        version: VERSION,
        payload: URL_SAFE_NO_PAD.encode(&payload_bytes),
        signer: Signer {
            certificate: URL_SAFE_NO_PAD.encode(certificate_der),
        },
        signature: URL_SAFE_NO_PAD.encode(signature),
    };
    let mut file = serde_json::to_vec_pretty(&envelope).expect("an envelope always serializes");
    file.push(b'\n');
    file
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: String,
    version: u32,
    payload: String,
    signer: Signer,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signer {
    certificate: String,
}

fn invalid(reason: InvalidReason) -> RecordError {
    RecordError::Invalid { reason }
}

fn json_error(error: &serde_json::Error) -> RecordError {
    let message = error.to_string();
    let reason = if !error.is_data() {
        InvalidReason::NotJson
    } else if message.starts_with("unknown field") {
        InvalidReason::UnknownField
    } else if message.starts_with("missing field") {
        InvalidReason::MissingField
    } else {
        InvalidReason::NotJson
    };
    invalid(reason)
}

fn b64_decode(text: &str) -> Result<Vec<u8>, RecordError> {
    URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| invalid(InvalidReason::BadBase64))
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn verdict(records: &[ValidationEntry]) -> FileVerdict {
    if records.iter().any(|r| r.status == RecordStatus::Fail) {
        FileVerdict::Fail
    } else if records.iter().all(|r| r.status == RecordStatus::Pass) {
        FileVerdict::Pass
    } else {
        FileVerdict::Inconclusive
    }
}

const MAX_NAME_CHARS: usize = 128;
const MAX_UNIT_CHARS: usize = 32;
const MAX_LIMITATION_CHARS: usize = 1000;
const MAX_LIST: usize = 32;

fn text(value: &str, min: usize, max: usize) -> Result<(), RecordError> {
    let chars = value.chars().count();
    if (min..=max).contains(&chars) {
        Ok(())
    } else {
        Err(invalid(InvalidReason::TextTooLong))
    }
}

fn name(value: &str) -> Result<(), RecordError> {
    text(value, 1, MAX_NAME_CHARS)
}

fn list<T>(items: &[T]) -> Result<(), RecordError> {
    if items.len() > MAX_LIST {
        Err(invalid(InvalidReason::TextTooLong))
    } else {
        Ok(())
    }
}

fn check_limits(payload: &ModelValidation) -> Result<(), RecordError> {
    if payload.version != VERSION {
        return Err(invalid(InvalidReason::VersionMismatch));
    }
    if payload.records.is_empty() {
        return Err(invalid(InvalidReason::EmptyRecords));
    }
    if payload.records.len() > MAX_RECORDS {
        return Err(invalid(InvalidReason::TooManyRecords));
    }
    let sha = &payload.model.sha256;
    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(invalid(InvalidReason::BadModelSha256));
    }
    name(&payload.studio.instance_id)?;
    name(&payload.studio.name)?;
    name(&payload.studio.software_version)?;
    list(&payload.fidelity)?;
    for axis in &payload.fidelity {
        name(&axis.axis)?;
        name(&axis.level)?;
    }
    for record in &payload.records {
        name(&record.id)?;
        name(&record.metric)?;
        if let Some(unit) = &record.unit {
            text(unit, 0, MAX_UNIT_CHARS)?;
        }
        name(&record.criteria.id)?;
        list(&record.conditions)?;
        for condition in &record.conditions {
            name(&condition.name)?;
            name(&condition.value)?;
        }
        list(&record.limitations)?;
        for limitation in &record.limitations {
            text(limitation, 1, MAX_LIMITATION_CHARS)?;
        }
    }
    Ok(())
}
