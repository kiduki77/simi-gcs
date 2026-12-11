//! Evidence for approval: Studio-signed validation records and person-entered bench or field
//! records. The two never share a shape.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ModelEvidence {
    StudioSimulation {
        id: i64,
        added_by: String,
        added_at_ms: i64,
        /// The signer is trusted now.
        counts: bool,
        signer: ModelEvidenceSigner,
        /// The payload's `studio.name`, as the file claims it.
        claimed_name: String,
        studio: ModelStudioRun,
        produced_at_ms: i64,
        fidelity: Vec<ModelFidelityAxis>,
        verdict: ModelFileVerdict,
        record_counts: ModelRecordCounts,
        file_sha256: String,
    },
    PersonEntered {
        id: i64,
        added_by: String,
        added_at_ms: i64,
        /// Always true.
        counts: bool,
        kind: ModelPersonRecordKind,
        passed: bool,
        summary: String,
        metrics: Vec<ModelMetric>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelEvidenceSigner {
    /// Lowercase hex sha256 of the certificate DER.
    pub fingerprint: String,
    /// The pairing token's name while the pairing is live.
    pub paired_name: Option<String>,
    pub trusted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelStudioRun {
    pub instance_id: String,
    pub name: String,
    pub software_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelFidelityAxis {
    pub axis: String,
    pub level: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelFileVerdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRecordCounts {
    pub pass: u32,
    pub fail: u32,
    pub no_reference_data: u32,
    pub inconclusive: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelPersonRecordKind {
    Bench,
    Field,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelMetric {
    /// 1..=128 characters.
    pub name: String,
    pub value: Option<f64>,
    /// 0..=32 characters.
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelPersonRecordRequest {
    pub kind: ModelPersonRecordKind,
    pub passed: bool,
    /// 1..=2000 characters.
    pub summary: String,
    /// At most 64.
    pub metrics: Vec<ModelMetric>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelEvidenceDetail {
    pub evidence: ModelEvidence,
    /// Every record of a signed file, re-read from the stored file. Empty for person-entered
    /// evidence.
    pub records: Vec<ModelValidationEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelValidationEntry {
    pub id: String,
    pub metric: String,
    pub value: Option<f64>,
    pub unit: Option<String>,
    pub criteria: ModelCriteriaRef,
    pub status: ModelValidationStatus,
    pub conditions: Vec<ModelValidationCondition>,
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelCriteriaRef {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelValidationStatus {
    Pass,
    Fail,
    NoReferenceData,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelValidationCondition {
    pub name: String,
    pub value: String,
}
