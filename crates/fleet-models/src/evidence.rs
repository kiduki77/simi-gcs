//! Evidence for approval: Studio-signed validation records and person-entered bench or field
//! records. The two never share a shape.

use std::collections::HashMap;

use record_api::model_validation::{
    CertificateFingerprint, FileVerdict, RecordError, RecordStatus, VerifiedValidation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use simi_http::Actor;
use simi_store::Durability;
use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, params};
use utoipa::ToSchema;

use crate::approval::{Action, EvidenceVerdict, Step, transition};
use crate::error::{MAX_EVIDENCE_PER_MODEL, MAX_SIGNED_BYTES_PER_MODEL, ModelsError};
use crate::ports::SignerTrust;
use crate::trust::{SignerStanding, listed_names};
use crate::{FleetModels, Model, actor_name, now_ms, read_model};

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
    /// The record-trust list entry's name while the list holds this fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_name: Option<String>,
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

const MAX_SUMMARY_CHARS: usize = 2000;
const MAX_METRICS: usize = 64;
const MAX_METRIC_NAME_CHARS: usize = 128;
const MAX_UNIT_CHARS: usize = 32;
const PERSON_DIGEST_DOMAIN: &[u8] = b"simi-model-person-record-v1\0";

/// Standing of each signer fingerprint (lowercase hex), gathered for one request.
pub(crate) type TrustMap = HashMap<String, SignerStanding>;

/// One stored evidence item.
#[derive(Debug, Clone)]
pub(crate) struct EvidenceRow {
    pub id: i64,
    pub source: RowSource,
    pub digest: String,
    pub verdict: RowVerdict,
    /// JSON: [`StudioSummary`] or [`PersonSummary`].
    pub summary: String,
    pub added_by: String,
    pub added_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowSource {
    Studio {
        signer_fingerprint: String,
        file_sha256: String,
    },
    Person,
}

impl RowSource {
    pub fn word(&self) -> &'static str {
        match self {
            RowSource::Studio { .. } => "studio_simulation",
            RowSource::Person => "person_entered",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowVerdict {
    Pass,
    Fail,
    Inconclusive,
}

impl RowVerdict {
    pub fn word(self) -> &'static str {
        match self {
            RowVerdict::Pass => "pass",
            RowVerdict::Fail => "fail",
            RowVerdict::Inconclusive => "inconclusive",
        }
    }

    fn parse(word: &str) -> Option<RowVerdict> {
        match word {
            "pass" => Some(RowVerdict::Pass),
            "fail" => Some(RowVerdict::Fail),
            "inconclusive" => Some(RowVerdict::Inconclusive),
            _ => None,
        }
    }
}

impl From<FileVerdict> for RowVerdict {
    fn from(verdict: FileVerdict) -> Self {
        match verdict {
            FileVerdict::Pass => RowVerdict::Pass,
            FileVerdict::Fail => RowVerdict::Fail,
            FileVerdict::Inconclusive => RowVerdict::Inconclusive,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StudioSummary {
    studio: ModelStudioRun,
    produced_at_ms: i64,
    fidelity: Vec<ModelFidelityAxis>,
    record_counts: ModelRecordCounts,
}

#[derive(Serialize, Deserialize)]
struct PersonSummary {
    kind: ModelPersonRecordKind,
    passed: bool,
    summary: String,
    metrics: Vec<ModelMetric>,
}

impl EvidenceRow {
    /// A signed record counts while its signer is trusted; a person-entered one always.
    pub fn counts(&self, trust: &TrustMap) -> bool {
        match &self.source {
            RowSource::Studio {
                signer_fingerprint, ..
            } => trust
                .get(signer_fingerprint)
                .is_some_and(SignerStanding::trusted),
            RowSource::Person => true,
        }
    }

    pub fn view(&self, trust: &TrustMap) -> ModelEvidence {
        let counts = self.counts(trust);
        match &self.source {
            RowSource::Studio {
                signer_fingerprint,
                file_sha256,
            } => {
                let summary: StudioSummary =
                    serde_json::from_str(&self.summary).expect("stored summaries parse");
                let standing = trust.get(signer_fingerprint).cloned().unwrap_or_default();
                ModelEvidence::StudioSimulation {
                    id: self.id,
                    added_by: self.added_by.clone(),
                    added_at_ms: self.added_at,
                    counts,
                    signer: ModelEvidenceSigner {
                        fingerprint: signer_fingerprint.clone(),
                        trusted: standing.trusted(),
                        paired_name: standing.paired,
                        listed_name: standing.listed,
                    },
                    claimed_name: summary.studio.name.clone(),
                    studio: summary.studio,
                    produced_at_ms: summary.produced_at_ms,
                    fidelity: summary.fidelity,
                    verdict: match self.verdict {
                        RowVerdict::Pass => ModelFileVerdict::Pass,
                        RowVerdict::Fail => ModelFileVerdict::Fail,
                        RowVerdict::Inconclusive => ModelFileVerdict::Inconclusive,
                    },
                    record_counts: summary.record_counts,
                    file_sha256: file_sha256.clone(),
                }
            }
            RowSource::Person => {
                let summary: PersonSummary =
                    serde_json::from_str(&self.summary).expect("stored summaries parse");
                ModelEvidence::PersonEntered {
                    id: self.id,
                    added_by: self.added_by.clone(),
                    added_at_ms: self.added_at,
                    counts,
                    kind: summary.kind,
                    passed: summary.passed,
                    summary: summary.summary,
                    metrics: summary.metrics,
                }
            }
        }
    }
}

/// `none` without counting evidence, `passing` when one counting item passes, else `failing`.
pub(crate) fn evidence_verdict(rows: &[EvidenceRow], trust: &TrustMap) -> EvidenceVerdict {
    let mut counting = rows.iter().filter(|row| row.counts(trust)).peekable();
    if counting.peek().is_none() {
        return EvidenceVerdict::None;
    }
    if counting.any(|row| row.verdict == RowVerdict::Pass) {
        EvidenceVerdict::Passing
    } else {
        EvidenceVerdict::Failing
    }
}

/// Studio-signed items first, then person-entered ones, newest first within each.
pub(crate) fn evidence_views(rows: &[EvidenceRow], trust: &TrustMap) -> Vec<ModelEvidence> {
    let mut sorted: Vec<&EvidenceRow> = rows.iter().collect();
    sorted.sort_by_key(|row| {
        (
            matches!(row.source, RowSource::Person),
            std::cmp::Reverse((row.added_at, row.id)),
        )
    });
    sorted.into_iter().map(|row| row.view(trust)).collect()
}

const ROW_COLUMNS: &str =
    "id, source, digest, verdict, signer_fingerprint, file_sha256, summary, added_by, added_at";

fn evidence_row(row: &Row<'_>) -> rusqlite::Result<EvidenceRow> {
    let bad = |at: usize, text: String| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, text.into())
    };
    let source: String = row.get(1)?;
    let source = match source.as_str() {
        "studio_simulation" => RowSource::Studio {
            signer_fingerprint: row.get(4)?,
            file_sha256: row.get(5)?,
        },
        "person_entered" => RowSource::Person,
        other => return Err(bad(1, format!("unknown evidence source {other}"))),
    };
    let verdict: String = row.get(3)?;
    Ok(EvidenceRow {
        id: row.get(0)?,
        source,
        digest: row.get(2)?,
        verdict: RowVerdict::parse(&verdict)
            .ok_or_else(|| bad(3, format!("unknown verdict {verdict}")))?,
        summary: row.get(6)?,
        added_by: row.get(7)?,
        added_at: row.get(8)?,
    })
}

pub(crate) fn read_rows(conn: &Connection, sha256: &str) -> rusqlite::Result<Vec<EvidenceRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM model_evidence WHERE model_sha256 = ?1 ORDER BY id"
    ))?;
    statement
        .query_map([sha256], evidence_row)?
        .collect::<rusqlite::Result<Vec<_>>>()
}

fn row_by_id(
    conn: &Connection,
    sha256: &str,
    id: i64,
) -> rusqlite::Result<Option<(EvidenceRow, Option<Vec<u8>>)>> {
    conn.query_row(
        &format!(
            "SELECT {ROW_COLUMNS}, signed_file FROM model_evidence \
             WHERE model_sha256 = ?1 AND id = ?2"
        ),
        params![sha256, id],
        |row| Ok((evidence_row(row)?, row.get(9)?)),
    )
    .optional()
}

fn record_counts(verified: &VerifiedValidation) -> ModelRecordCounts {
    let mut counts = ModelRecordCounts {
        pass: 0,
        fail: 0,
        no_reference_data: 0,
        inconclusive: 0,
    };
    for record in &verified.payload.records {
        match record.status {
            RecordStatus::Pass => counts.pass += 1,
            RecordStatus::Fail => counts.fail += 1,
            RecordStatus::NoReferenceData => counts.no_reference_data += 1,
            RecordStatus::Inconclusive => counts.inconclusive += 1,
        }
    }
    counts
}

impl From<RecordError> for ModelsError {
    fn from(error: RecordError) -> Self {
        match error {
            RecordError::TooLarge => ModelsError::UploadTooLarge,
            RecordError::Invalid { reason } => ModelsError::InvalidValidationRecord {
                reason: reason.as_str(),
            },
            RecordError::NotThisFormat => ModelsError::InvalidValidationRecord {
                reason: "not_this_format",
            },
            RecordError::InvalidCertificate => ModelsError::InvalidValidationRecord {
                reason: "invalid_certificate",
            },
            RecordError::UnsupportedVersion { version } => {
                ModelsError::ValidationRecordUnsupportedVersion { version }
            }
            RecordError::SignatureInvalid => ModelsError::ValidationRecordSignatureInvalid,
        }
    }
}

fn entry(record: record_api::model_validation::ValidationEntry) -> ModelValidationEntry {
    use record_api::model_validation::RecordStatus as S;
    ModelValidationEntry {
        id: record.id,
        metric: record.metric,
        value: record.value,
        unit: record.unit,
        criteria: ModelCriteriaRef {
            id: record.criteria.id,
            version: record.criteria.version,
        },
        status: match record.status {
            S::Pass => ModelValidationStatus::Pass,
            S::Fail => ModelValidationStatus::Fail,
            S::NoReferenceData => ModelValidationStatus::NoReferenceData,
            S::Inconclusive => ModelValidationStatus::Inconclusive,
        },
        conditions: record
            .conditions
            .into_iter()
            .map(|c| ModelValidationCondition {
                name: c.name,
                value: c.value,
            })
            .collect(),
        limitations: record.limitations,
    }
}

fn check_person_record(request: &ModelPersonRecordRequest) -> Result<(), ModelsError> {
    let chars = |text: &str| text.chars().count();
    if !(1..=MAX_SUMMARY_CHARS).contains(&chars(&request.summary)) {
        return Err(ModelsError::InvalidPersonRecord { field: "summary" });
    }
    let metric_ok = |metric: &ModelMetric| {
        (1..=MAX_METRIC_NAME_CHARS).contains(&chars(&metric.name))
            && metric
                .unit
                .as_deref()
                .is_none_or(|unit| chars(unit) <= MAX_UNIT_CHARS)
            && metric.value.is_none_or(f64::is_finite)
    };
    if request.metrics.len() > MAX_METRICS || !request.metrics.iter().all(metric_ok) {
        return Err(ModelsError::InvalidPersonRecord { field: "metrics" });
    }
    Ok(())
}

/// Refuses evidence for a model that is gone, revoked or archived (the transition table).
fn accepts_evidence(conn: &Connection, sha256: &str) -> Result<Model, ModelsError> {
    let (model, lifecycle) = read_model(conn, sha256)?.ok_or(ModelsError::UnknownModel)?;
    match transition(&lifecycle, Action::ImportRecord) {
        Step::Refuse(error) => Err(error),
        Step::Proceed | Step::Unchanged => Ok(model),
    }
}

fn below_count_cap(tx: &Connection, sha256: &str) -> Result<(), ModelsError> {
    let count: i64 = tx.query_row(
        "SELECT count(*) FROM model_evidence WHERE model_sha256 = ?1",
        [sha256],
        |row| row.get(0),
    )?;
    if count >= i64::from(MAX_EVIDENCE_PER_MODEL) {
        return Err(ModelsError::TooManyValidationRecords);
    }
    Ok(())
}

/// A new evidence item, or the stored one when the same signed payload came before.
pub(crate) struct Imported {
    pub evidence: ModelEvidence,
    pub created: bool,
}

impl FleetModels {
    /// Asks the pairing port about every signer of `rows`, then reads the record-trust list.
    /// A port failure is an error whatever the list holds.
    pub(crate) async fn gather_trust(&self, rows: &[EvidenceRow]) -> Result<TrustMap, ModelsError> {
        let mut trust = TrustMap::new();
        for row in rows {
            if let RowSource::Studio {
                signer_fingerprint, ..
            } = &row.source
            {
                if trust.contains_key(signer_fingerprint) {
                    continue;
                }
                let paired = self
                    .paired_name(parse_fingerprint(signer_fingerprint)?)
                    .await?;
                trust.insert(
                    signer_fingerprint.clone(),
                    SignerStanding {
                        paired,
                        listed: None,
                    },
                );
            }
        }
        if trust.is_empty() {
            return Ok(trust);
        }
        let fingerprints: Vec<String> = trust.keys().cloned().collect();
        let listed = self
            .inner
            .store
            .read(move |conn| Ok::<_, ModelsError>(listed_names(conn, &fingerprints)?))
            .await?;
        relist(&mut trust, &listed);
        Ok(trust)
    }

    async fn paired_name(
        &self,
        fingerprint: CertificateFingerprint,
    ) -> Result<Option<String>, ModelsError> {
        let answer = self
            .inner
            .ports
            .signers
            .trust(fingerprint)
            .await
            .map_err(|_| ModelsError::SignerTrustUnavailable)?;
        Ok(match answer {
            SignerTrust::Trusted { name } => Some(name),
            SignerTrust::Untrusted => None,
        })
    }

    pub(crate) async fn import_record(
        &self,
        sha256: &str,
        file: Vec<u8>,
        actor: &Actor,
    ) -> Result<Imported, ModelsError> {
        let sha = sha256.to_owned();
        let model = self
            .inner
            .store
            .read(move |conn| accepts_evidence(conn, &sha))
            .await?;
        let verified = record_api::model_validation::verify(&file)?;
        let subject = &verified.payload.model;
        if subject.sha256 != model.sha256 || subject.size != model.size {
            return Err(ModelsError::ValidationRecordSubjectMismatch {
                record_sha256: subject.sha256.clone(),
                record_size: subject.size,
                model_sha256: model.sha256,
                model_size: model.size,
            });
        }
        let fingerprint = verified.signer_fingerprint.to_string();
        let paired = self.paired_name(verified.signer_fingerprint).await?;
        let listed = {
            let fingerprint = fingerprint.clone();
            self.inner
                .store
                .read(move |conn| {
                    Ok::<_, ModelsError>(
                        listed_names(conn, std::iter::once(&fingerprint))?.remove(&fingerprint),
                    )
                })
                .await?
        };
        let standing = SignerStanding { paired, listed };
        if !standing.trusted() {
            return Err(ModelsError::ValidationRecordSignerUntrusted {
                signer_fingerprint: fingerprint,
            });
        }
        let list_only = standing.paired.is_none();
        let summary = serde_json::to_string(&StudioSummary {
            studio: ModelStudioRun {
                instance_id: verified.payload.studio.instance_id.clone(),
                name: verified.payload.studio.name.clone(),
                software_version: verified.payload.studio.software_version.clone(),
            },
            produced_at_ms: verified.payload.produced_at_ms,
            fidelity: verified
                .payload
                .fidelity
                .iter()
                .map(|axis| ModelFidelityAxis {
                    axis: axis.axis.clone(),
                    level: axis.level.clone(),
                })
                .collect(),
            record_counts: record_counts(&verified),
        })
        .expect("summaries serialize");
        let digest = verified.payload_sha256.to_string();
        let verdict = RowVerdict::from(verified.verdict);
        let file_sha256 = verified.file_sha256.clone();
        let added_by = author(actor);
        let added_at = now_ms();
        let sha = sha256.to_owned();
        let signer = fingerprint.clone();
        let (row, created) = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                accepts_evidence(tx, &sha)?;
                if list_only && listed_names(tx, std::iter::once(&signer))?.is_empty() {
                    return Err(ModelsError::ValidationRecordSignerUntrusted {
                        signer_fingerprint: signer,
                    });
                }
                let existing: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM model_evidence WHERE model_sha256 = ?1 AND digest = ?2 \
                         AND source = 'studio_simulation'",
                        params![sha, digest],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = existing {
                    let (row, _) = row_by_id(tx, &sha, id)?.ok_or(ModelsError::Storage)?;
                    return Ok::<_, ModelsError>((row, false));
                }
                below_count_cap(tx, &sha)?;
                let stored: i64 = tx.query_row(
                    "SELECT coalesce(sum(signed_bytes), 0) FROM model_evidence \
                     WHERE model_sha256 = ?1",
                    [&sha],
                    |row| row.get(0),
                )?;
                let size = i64::try_from(file.len()).unwrap_or(i64::MAX);
                if stored.saturating_add(size) > MAX_SIGNED_BYTES_PER_MODEL.cast_signed() {
                    return Err(ModelsError::ValidationRecordsTooLarge);
                }
                tx.execute(
                    "INSERT INTO model_evidence (model_sha256, source, digest, verdict, \
                     signer_fingerprint, file_sha256, signed_file, signed_bytes, summary, \
                     added_by, added_at) \
                     VALUES (?1, 'studio_simulation', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        sha,
                        digest,
                        verdict.word(),
                        signer,
                        file_sha256,
                        file,
                        size,
                        summary,
                        added_by,
                        added_at
                    ],
                )?;
                let (row, _) =
                    row_by_id(tx, &sha, tx.last_insert_rowid())?.ok_or(ModelsError::Storage)?;
                Ok((row, true))
            })
            .await?;
        let trust = TrustMap::from([(fingerprint, standing)]);
        Ok(Imported {
            evidence: row.view(&trust),
            created,
        })
    }

    pub(crate) async fn add_person_record(
        &self,
        sha256: &str,
        request: ModelPersonRecordRequest,
        actor: &Actor,
    ) -> Result<ModelEvidence, ModelsError> {
        check_person_record(&request)?;
        let verdict = if request.passed {
            RowVerdict::Pass
        } else {
            RowVerdict::Fail
        };
        let summary = serde_json::to_string(&PersonSummary {
            kind: request.kind,
            passed: request.passed,
            summary: request.summary,
            metrics: request.metrics,
        })
        .expect("summaries serialize");
        let added_by = author(actor);
        let added_at = now_ms();
        let digest = {
            let mut hash = Sha256::new();
            hash.update(PERSON_DIGEST_DOMAIN);
            hash.update(summary.as_bytes());
            hash.update(b"\0");
            hash.update(added_by.as_bytes());
            hash.update(b"\0");
            hash.update(added_at.to_string().as_bytes());
            hex::encode(hash.finalize())
        };
        let sha = sha256.to_owned();
        let row = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                accepts_evidence(tx, &sha)?;
                below_count_cap(tx, &sha)?;
                tx.execute(
                    "INSERT INTO model_evidence (model_sha256, source, digest, verdict, \
                     signed_bytes, summary, added_by, added_at) \
                     VALUES (?1, 'person_entered', ?2, ?3, 0, ?4, ?5, ?6)",
                    params![sha, digest, verdict.word(), summary, added_by, added_at],
                )?;
                let (row, _) =
                    row_by_id(tx, &sha, tx.last_insert_rowid())?.ok_or(ModelsError::Storage)?;
                Ok::<_, ModelsError>(row)
            })
            .await?;
        Ok(row.view(&TrustMap::new()))
    }

    pub(crate) async fn evidence_detail(
        &self,
        sha256: &str,
        id: i64,
    ) -> Result<ModelEvidenceDetail, ModelsError> {
        let sha = sha256.to_owned();
        let found = self
            .inner
            .store
            .read(move |conn| {
                if read_model(conn, &sha)?.is_none() {
                    return Err(ModelsError::UnknownModel);
                }
                row_by_id(conn, &sha, id)?.ok_or(ModelsError::UnknownEvidence)
            })
            .await?;
        let (row, signed_file) = found;
        let trust = self.gather_trust(std::slice::from_ref(&row)).await?;
        let records = match signed_file {
            Some(file) => record_api::model_validation::verify(&file)
                .map_err(|error| {
                    tracing::error!(?error, id, "a stored validation record no longer verifies");
                    ModelsError::Storage
                })?
                .payload
                .records
                .into_iter()
                .map(entry)
                .collect(),
            None => Vec::new(),
        };
        Ok(ModelEvidenceDetail {
            evidence: row.view(&trust),
            records,
        })
    }
}

/// Evidence names its author by the session's username.
fn author(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { .. } => actor_name(actor),
    }
}

/// Replaces each entry's listed name with the list as `listed` holds it.
pub(crate) fn relist(trust: &mut TrustMap, listed: &HashMap<String, String>) {
    for (fingerprint, standing) in trust.iter_mut() {
        standing.listed = listed.get(fingerprint).cloned();
    }
}

fn parse_fingerprint(hex_text: &str) -> Result<CertificateFingerprint, ModelsError> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(hex_text, &mut bytes).map_err(|_| ModelsError::Storage)?;
    Ok(CertificateFingerprint(bytes))
}
