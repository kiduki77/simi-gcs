//! The model lifecycle: approval, revocation and archive, and the approval view.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use simi_http::Actor;
use simi_store::Durability;
use simi_store::rusqlite::{self, Row, params};
use utoipa::ToSchema;

use crate::compat::{Held, Holding, STALE_AFTER, holding, observed_age};
use crate::error::ModelsError;
use crate::evidence::{
    EvidenceRow, ModelEvidence, RowSource, TrustMap, evidence_verdict, evidence_views, read_rows,
    relist,
};
use crate::ports::{OpenJob, VehicleAi};
use crate::seams::Point;
use crate::trust::listed_names;
use crate::{FleetModels, Model, actor_name, now_ms, read_model};

/// The stored approval. `Revoked` is reachable only from `Approved`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Approval {
    Pending,
    Approved(ApprovalRecord),
    Revoked {
        approved: ApprovalRecord,
        revocation: Revocation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalRecord {
    pub by: String,
    pub at_ms: i64,
    pub basis: ModelApprovalBasis,
    pub reason: String,
    pub evidence_digest: String,
    pub counted: ModelCountedEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Revocation {
    pub by: String,
    pub at_ms: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Archival {
    pub by: String,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lifecycle {
    pub approval: Approval,
    pub archived: Option<Archival>,
}

/// Evidence as it counts now: a signed record counts only while its signer is trusted, a
/// person-entered record always.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvidenceVerdict {
    None,
    Failing,
    Passing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelLifecycle {
    pub approval: ModelApproval,
    pub archived: Option<ModelArchival>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelApproval {
    Pending,
    Approved {
        approval: ModelApprovalRecord,
    },
    Revoked {
        approval: ModelApprovalRecord,
        revocation: ModelRevocation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelApprovalRecord {
    pub by: String,
    pub at_ms: i64,
    pub basis: ModelApprovalBasis,
    pub reason: String,
    pub counted: ModelCountedEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelApprovalBasis {
    Standard,
    Exception,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelCountedEvidence {
    pub studio: u32,
    pub person: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRevocation {
    pub by: String,
    pub at_ms: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelArchival {
    pub by: String,
    pub at_ms: i64,
}

/// The stage word the drone knows, derived from the lifecycle and the evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelApprovalStage {
    Imported,
    Validated,
    Approved,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelApprovalView {
    pub model: Model,
    pub stage: ModelApprovalStage,
    /// Studio-signed items first, then person-entered ones, newest first within each.
    pub evidence: Vec<ModelEvidence>,
    pub usage: ModelUsage,
    pub options: ModelApprovalOptions,
    /// 64 lowercase hex. Approve must send the token of the view it decided on.
    pub approval_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelApprovalOptions {
    pub can_approve: bool,
    pub can_approve_exception: bool,
    /// The code approve would answer now, when it would refuse.
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelUsage {
    pub active_sysids: Vec<u8>,
    /// Vehicles holding the model in `previous` or `staging`.
    pub installed_sysids: Vec<u8>,
    pub unknown_sysids: Vec<u8>,
    pub stale_sysids: Vec<u8>,
    pub unpaired_sysids: Vec<u8>,
    /// Vehicles running the model while it is revoked.
    pub rollback_recommended: Vec<u8>,
    /// `None` when the deploy jobs could not be read.
    pub open_jobs: Option<Vec<ModelOpenJob>>,
}

/// Vehicles a revoke would touch, from their cached reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RevokeVehicles {
    pub running: Vec<u8>,
    pub installed: Vec<u8>,
    pub unknown: Vec<u8>,
    pub stale: Vec<u8>,
    pub unpaired: Vec<u8>,
}

/// What a revoke of the model would touch, read without changing it. `None` where a port could
/// not be read, never an empty list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRevokePreview {
    pub sha256: String,
    pub stage: ModelApprovalStage,
    /// Why a revoke would be refused now, such as `model_not_approved`.
    pub refusal: Option<String>,
    pub vehicles: Option<RevokeVehicles>,
    pub open_jobs: Option<Vec<ModelOpenJob>>,
    pub rollout_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelOpenJob {
    pub job_id: String,
    pub rollout_id: String,
    pub sysid: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum ModelApproveRequest {
    Standard {
        approval_token: String,
        reason: String,
    },
    Exception {
        approval_token: String,
        reason: String,
        acknowledge_failed_evidence: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelRevokeRequest {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelRevokeResult {
    pub approval: ModelApprovalView,
    pub changed: bool,
}

const MAX_REASON_CHARS: usize = 500;
const MIN_EXCEPTION_REASON_CHARS: usize = 10;

/// Reads the lifecycle columns of `SELECT_MODEL`, starting at `at`.
pub(crate) fn lifecycle_row(row: &Row<'_>, at: usize) -> rusqlite::Result<Lifecycle> {
    let bad = |index: usize, text: String| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, text.into())
    };
    let approval: String = row.get(at)?;
    let approval = match approval.as_str() {
        "pending" => Approval::Pending,
        "approved" => {
            let basis: String = row.get(at + 3)?;
            let record = ApprovalRecord {
                by: row.get(at + 1)?,
                at_ms: row.get(at + 2)?,
                basis: match basis.as_str() {
                    "standard" => ModelApprovalBasis::Standard,
                    "exception" => ModelApprovalBasis::Exception,
                    other => return Err(bad(at + 3, format!("unknown basis {other}"))),
                },
                reason: row.get(at + 4)?,
                evidence_digest: row.get(at + 5)?,
                counted: ModelCountedEvidence {
                    studio: row.get(at + 6)?,
                    person: row.get(at + 7)?,
                },
            };
            let revoked_at: Option<i64> = row.get(at + 11)?;
            match revoked_at {
                Some(at_ms) => Approval::Revoked {
                    approved: record,
                    revocation: Revocation {
                        by: row.get(at + 10)?,
                        at_ms,
                        reason: row.get(at + 12)?,
                    },
                },
                None => Approval::Approved(record),
            }
        }
        other => return Err(bad(at, format!("unknown approval {other}"))),
    };
    let archived_at: Option<i64> = row.get(at + 9)?;
    let archived = match archived_at {
        Some(at_ms) => Some(Archival {
            by: row.get(at + 8)?,
            at_ms,
        }),
        None => None,
    };
    Ok(Lifecycle { approval, archived })
}

impl From<&ApprovalRecord> for ModelApprovalRecord {
    fn from(record: &ApprovalRecord) -> Self {
        ModelApprovalRecord {
            by: record.by.clone(),
            at_ms: record.at_ms,
            basis: record.basis,
            reason: record.reason.clone(),
            counted: record.counted,
        }
    }
}

impl From<&Lifecycle> for ModelLifecycle {
    fn from(lifecycle: &Lifecycle) -> Self {
        ModelLifecycle {
            approval: match &lifecycle.approval {
                Approval::Pending => ModelApproval::Pending,
                Approval::Approved(record) => ModelApproval::Approved {
                    approval: record.into(),
                },
                Approval::Revoked {
                    approved,
                    revocation,
                } => ModelApproval::Revoked {
                    approval: approved.into(),
                    revocation: ModelRevocation {
                        by: revocation.by.clone(),
                        at_ms: revocation.at_ms,
                        reason: revocation.reason.clone(),
                    },
                },
            },
            archived: lifecycle.archived.as_ref().map(|archival| ModelArchival {
                by: archival.by.clone(),
                at_ms: archival.at_ms,
            }),
        }
    }
}

impl Approval {
    fn word(&self) -> &'static str {
        match self {
            Approval::Pending => "pending",
            Approval::Approved(_) => "approved",
            Approval::Revoked { .. } => "revoked",
        }
    }
}

/// What a person can ask of a stored model. Upload of the same bytes lives in `add`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    ImportRecord,
    ApproveStandard,
    ApproveException,
    Revoke,
    Archive,
    Delete,
}

/// The answer of the transition table before evidence is looked at.
#[derive(Debug)]
pub(crate) enum Step {
    /// The action applies. Approve still checks the evidence and the token.
    Proceed,
    /// Already in the state the action asks for: 200 `changed: false`.
    Unchanged,
    Refuse(ModelsError),
}

/// The transition table of the design (section 3), one arm per cell group, no wildcard.
pub(crate) fn transition(lifecycle: &Lifecycle, action: Action) -> Step {
    use Action::{ApproveException, ApproveStandard, Archive, Delete, ImportRecord, Revoke};
    let archived = lifecycle.archived.is_some();
    let revoked = |revocation: &Revocation| {
        Step::Refuse(ModelsError::ModelRevoked {
            revoked_at_ms: revocation.at_ms,
        })
    };
    match (&lifecycle.approval, archived, action) {
        (Approval::Pending, false, ImportRecord | ApproveStandard | ApproveException) => {
            Step::Proceed
        }
        (Approval::Pending, false, Revoke) => Step::Refuse(ModelsError::ModelNotApproved),
        (Approval::Pending, false, Archive) => Step::Proceed,
        (Approval::Pending, false, Delete) => Step::Refuse(ModelsError::ModelNotArchived),
        (Approval::Approved(_), false, ImportRecord) => Step::Proceed,
        (Approval::Approved(_), false, ApproveStandard | ApproveException) => {
            Step::Refuse(ModelsError::AlreadyApproved)
        }
        (Approval::Approved(_), false, Revoke | Archive) => Step::Proceed,
        (Approval::Approved(_), false, Delete) => Step::Refuse(ModelsError::ModelNotArchived),
        (
            Approval::Revoked { revocation, .. },
            false,
            ImportRecord | ApproveStandard | ApproveException,
        ) => revoked(revocation),
        (Approval::Revoked { .. }, false, Revoke) => Step::Unchanged,
        (Approval::Revoked { .. }, false, Archive) => Step::Proceed,
        (Approval::Revoked { .. }, false, Delete) => Step::Refuse(ModelsError::ModelNotArchived),
        (Approval::Pending, true, ImportRecord | ApproveStandard | ApproveException) => {
            Step::Refuse(ModelsError::ModelArchived)
        }
        (Approval::Pending, true, Revoke) => Step::Refuse(ModelsError::ModelNotApproved),
        (Approval::Pending, true, Archive) => Step::Unchanged,
        (Approval::Pending, true, Delete) => Step::Proceed,
        (Approval::Approved(_), true, ImportRecord) => Step::Refuse(ModelsError::ModelArchived),
        (Approval::Approved(_), true, ApproveStandard | ApproveException) => {
            Step::Refuse(ModelsError::AlreadyApproved)
        }
        (Approval::Approved(_), true, Revoke | Delete) => Step::Proceed,
        (Approval::Approved(_), true, Archive) => Step::Unchanged,
        (
            Approval::Revoked { revocation, .. },
            true,
            ImportRecord | ApproveStandard | ApproveException,
        ) => revoked(revocation),
        (Approval::Revoked { .. }, true, Revoke | Archive) => Step::Unchanged,
        (Approval::Revoked { .. }, true, Delete) => Step::Proceed,
    }
}

/// The refusal an approve of `basis` answers for this evidence verdict, if any.
fn evidence_refusal(basis: ModelApprovalBasis, verdict: EvidenceVerdict) -> Option<ModelsError> {
    match (basis, verdict) {
        (_, EvidenceVerdict::None) => Some(ModelsError::ValidationRecordRequired),
        (ModelApprovalBasis::Standard, EvidenceVerdict::Failing) => {
            Some(ModelsError::ApprovalEvidenceFailed)
        }
        (ModelApprovalBasis::Standard, EvidenceVerdict::Passing)
        | (ModelApprovalBasis::Exception, EvidenceVerdict::Failing) => None,
        (ModelApprovalBasis::Exception, EvidenceVerdict::Passing) => {
            Some(ModelsError::ExceptionNotNeeded)
        }
    }
}

fn sorted_rows(rows: &[EvidenceRow], keep: impl Fn(&EvidenceRow) -> bool) -> Vec<&EvidenceRow> {
    let mut sorted: Vec<&EvidenceRow> = rows.iter().filter(|row| keep(row)).collect();
    sorted.sort_by(|a, b| (&a.digest, a.verdict.word()).cmp(&(&b.digest, b.verdict.word())));
    sorted
}

/// Changes whenever the state, the archive flag, an evidence item or whether it counts
/// changes. Approve must send the token of the view it decided on.
pub(crate) fn approval_token(
    sha256: &str,
    lifecycle: &Lifecycle,
    rows: &[EvidenceRow],
    trust: &TrustMap,
) -> String {
    let mut text = format!(
        "simi-model-approval-v1|{sha256}|{}|{}|",
        lifecycle.approval.word(),
        u8::from(lifecycle.archived.is_some())
    );
    for row in sorted_rows(rows, |_| true) {
        text.push_str(&format!(
            "{}:{}:{};",
            row.digest,
            row.verdict.word(),
            u8::from(row.counts(trust))
        ));
    }
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The counting evidence an approval rests on, stored with it.
fn evidence_digest(rows: &[EvidenceRow], trust: &TrustMap) -> String {
    let mut text = "simi-model-evidence-v1|".to_owned();
    for row in sorted_rows(rows, |row| row.counts(trust)) {
        text.push_str(&format!(
            "{}:{}:{};",
            row.source.word(),
            row.digest,
            row.verdict.word()
        ));
    }
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn counted(rows: &[EvidenceRow], trust: &TrustMap) -> ModelCountedEvidence {
    let mut counted = ModelCountedEvidence {
        studio: 0,
        person: 0,
    };
    for row in rows.iter().filter(|row| row.counts(trust)) {
        match row.source {
            RowSource::Studio { .. } => counted.studio += 1,
            RowSource::Person => counted.person += 1,
        }
    }
    counted
}

fn stage(lifecycle: &Lifecycle, verdict: EvidenceVerdict) -> ModelApprovalStage {
    match (&lifecycle.approval, verdict) {
        (Approval::Revoked { .. }, _) => ModelApprovalStage::Revoked,
        (Approval::Approved(_), _) => ModelApprovalStage::Approved,
        (Approval::Pending, EvidenceVerdict::Passing) => ModelApprovalStage::Validated,
        (Approval::Pending, EvidenceVerdict::None | EvidenceVerdict::Failing) => {
            ModelApprovalStage::Imported
        }
    }
}

fn options(lifecycle: &Lifecycle, verdict: EvidenceVerdict) -> ModelApprovalOptions {
    let refusal = |basis| match transition(lifecycle, Action::ApproveStandard) {
        Step::Refuse(error) => Some(error),
        Step::Proceed | Step::Unchanged => evidence_refusal(basis, verdict),
    };
    let standard = refusal(ModelApprovalBasis::Standard);
    let exception = refusal(ModelApprovalBasis::Exception);
    ModelApprovalOptions {
        can_approve: standard.is_none(),
        can_approve_exception: exception.is_none(),
        refusal: standard.map(|error| simi_http::DomainError::code(&error).to_owned()),
    }
}

/// Who runs, holds or might hold a model, from the last capability reports and the open deploy
/// jobs. A port that fails leaves its part unknown.
pub(crate) fn usage(
    sha256: &str,
    revoked: bool,
    vehicles: Option<&[VehicleAi]>,
    jobs: Option<Vec<OpenJob>>,
) -> ModelUsage {
    let mut usage = ModelUsage {
        active_sysids: Vec::new(),
        installed_sysids: Vec::new(),
        unknown_sysids: Vec::new(),
        stale_sysids: Vec::new(),
        unpaired_sysids: Vec::new(),
        rollback_recommended: Vec::new(),
        open_jobs: jobs.map(|jobs| {
            jobs.into_iter()
                .map(|job| ModelOpenJob {
                    job_id: job.job_id,
                    rollout_id: job.rollout_id,
                    sysid: job.sysid,
                })
                .collect()
        }),
    };
    for vehicle in vehicles.unwrap_or_default() {
        let sysid = vehicle.sysid;
        let held = holding(&vehicle.observed, sha256);
        if matches!(held, Holding::Held(_) | Holding::NotHeld)
            && observed_age(&vehicle.observed) > Some(STALE_AFTER)
        {
            usage.stale_sysids.push(sysid);
        }
        match held {
            Holding::NoCompanion => usage.unpaired_sysids.push(sysid),
            Holding::Unknown => usage.unknown_sysids.push(sysid),
            Holding::Held(Held::Active) => {
                usage.active_sysids.push(sysid);
                if revoked {
                    usage.rollback_recommended.push(sysid);
                }
            }
            Holding::Held(Held::Previous | Held::Staging) => usage.installed_sysids.push(sysid),
            Holding::NotHeld => {}
        }
    }
    usage
}

impl ModelUsage {
    /// Every vehicle the usage names as running, holding or maybe holding the model, or as
    /// carried by an open job.
    fn sysids(&self) -> Vec<u8> {
        let mut sysids: Vec<u8> = self
            .active_sysids
            .iter()
            .chain(&self.installed_sysids)
            .chain(&self.unknown_sysids)
            .chain(&self.stale_sysids)
            .copied()
            .chain(self.open_jobs.iter().flatten().map(|job| job.sysid))
            .collect();
        sysids.sort_unstable();
        sysids.dedup();
        sysids
    }
}

fn check_reason(reason: &str, min: usize) -> Result<(), ModelsError> {
    if reason.trim().chars().count() < min || reason.chars().count() > MAX_REASON_CHARS {
        return Err(ModelsError::InvalidApproval { field: "reason" });
    }
    Ok(())
}

/// The committed state of a model after a change, before its view is built.
struct Committed {
    model: Model,
    lifecycle: Lifecycle,
    rows: Vec<EvidenceRow>,
}

impl FleetModels {
    async fn usage_now(&self, sha256: &str, lifecycle: &Lifecycle) -> ModelUsage {
        let vehicles = self.inner.ports.facts.known().await.ok();
        let jobs = self
            .inner
            .ports
            .deployments
            .open_jobs(sha256.to_owned())
            .await
            .ok();
        usage(
            sha256,
            matches!(lifecycle.approval, Approval::Revoked { .. }),
            vehicles.as_deref(),
            jobs,
        )
    }

    async fn build_view(&self, committed: Committed, trust: &TrustMap) -> ModelApprovalView {
        let Committed {
            model,
            lifecycle,
            rows,
        } = committed;
        let verdict = evidence_verdict(&rows, trust);
        let usage = self.usage_now(&model.sha256, &lifecycle).await;
        ModelApprovalView {
            approval_token: approval_token(&model.sha256, &lifecycle, &rows, trust),
            stage: stage(&lifecycle, verdict),
            evidence: evidence_views(&rows, trust),
            options: options(&lifecycle, verdict),
            usage,
            model,
        }
    }

    async fn committed(&self, sha256: &str) -> Result<Committed, ModelsError> {
        let sha = sha256.to_owned();
        self.inner
            .store
            .read(move |conn| {
                let (model, lifecycle) =
                    read_model(conn, &sha)?.ok_or(ModelsError::UnknownModel)?;
                let rows = read_rows(conn, &sha)?;
                Ok::<_, ModelsError>(Committed {
                    model,
                    lifecycle,
                    rows,
                })
            })
            .await
    }

    pub(crate) async fn approval_view(
        &self,
        sha256: &str,
    ) -> Result<ModelApprovalView, ModelsError> {
        let committed = self.committed(sha256).await?;
        let trust = self.gather_trust(&committed.rows).await?;
        Ok(self.build_view(committed, &trust).await)
    }

    /// The approve protocol: trust first, then state, evidence and token re-read and checked
    /// inside the one write that approves.
    pub(crate) async fn approve(
        &self,
        sha256: &str,
        request: ModelApproveRequest,
        actor: &Actor,
    ) -> Result<ModelApprovalView, ModelsError> {
        let (basis, token, reason) = match request {
            ModelApproveRequest::Standard {
                approval_token,
                reason,
            } => {
                check_reason(&reason, 1)?;
                (ModelApprovalBasis::Standard, approval_token, reason)
            }
            ModelApproveRequest::Exception {
                approval_token,
                reason,
                acknowledge_failed_evidence,
            } => {
                check_reason(&reason, MIN_EXCEPTION_REASON_CHARS)?;
                if !acknowledge_failed_evidence {
                    return Err(ModelsError::InvalidApproval {
                        field: "acknowledge_failed_evidence",
                    });
                }
                (ModelApprovalBasis::Exception, approval_token, reason)
            }
        };
        let rows = self.committed(sha256).await?.rows;
        let trust = self.gather_trust(&rows).await?;
        let action = match basis {
            ModelApprovalBasis::Standard => Action::ApproveStandard,
            ModelApprovalBasis::Exception => Action::ApproveException,
        };
        let by = actor_name(actor);
        let at_ms = now_ms();
        let sha = sha256.to_owned();
        let write_trust = trust.clone();
        let committed = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                let mut trust = write_trust;
                let listed = listed_names(tx, trust.keys())?;
                relist(&mut trust, &listed);
                let (_, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::UnknownModel)?;
                if let Step::Refuse(error) = transition(&lifecycle, action) {
                    return Err(error);
                }
                let rows = read_rows(tx, &sha)?;
                let unseen_signer = rows.iter().any(|row| match &row.source {
                    RowSource::Studio {
                        signer_fingerprint, ..
                    } => !trust.contains_key(signer_fingerprint),
                    RowSource::Person => false,
                });
                if unseen_signer {
                    return Err(ModelsError::ApprovalStale);
                }
                if let Some(error) = evidence_refusal(basis, evidence_verdict(&rows, &trust)) {
                    return Err(error);
                }
                if approval_token(&sha, &lifecycle, &rows, &trust) != token {
                    return Err(ModelsError::ApprovalStale);
                }
                let counted = counted(&rows, &trust);
                tx.execute(
                    "UPDATE models SET approval = 'approved', approved_by = ?2, approved_at = ?3, \
                     approval_basis = ?4, approval_reason = ?5, evidence_digest = ?6, \
                     counted_studio = ?7, counted_person = ?8 \
                     WHERE sha256 = ?1 AND approval = 'pending' AND archived_at IS NULL",
                    params![
                        sha,
                        by,
                        at_ms,
                        match basis {
                            ModelApprovalBasis::Standard => "standard",
                            ModelApprovalBasis::Exception => "exception",
                        },
                        reason,
                        evidence_digest(&rows, &trust),
                        counted.studio,
                        counted.person,
                    ],
                )?;
                let (model, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::Storage)?;
                Ok(Committed {
                    model,
                    lifecycle,
                    rows,
                })
            })
            .await?;
        Ok(self.build_view(committed, &trust).await)
    }

    /// What [`Self::revoke`] would touch now, read without changing anything. A port that cannot
    /// be read leaves its part `None`.
    pub(crate) async fn revoke_preview(
        &self,
        sha256: &str,
    ) -> Result<ModelRevokePreview, ModelsError> {
        let committed = self.committed(sha256).await?;
        let trust = self.gather_trust(&committed.rows).await?;
        let lifecycle = &committed.lifecycle;
        let refusal = match transition(lifecycle, Action::Revoke) {
            Step::Refuse(error) => Some(simi_http::DomainError::code(&error).to_owned()),
            Step::Proceed | Step::Unchanged => None,
        };
        let vehicles = self.inner.ports.facts.known().await.ok();
        let jobs = self
            .inner
            .ports
            .deployments
            .open_jobs(sha256.to_owned())
            .await
            .ok();
        let revoked = matches!(lifecycle.approval, Approval::Revoked { .. });
        let known = vehicles.is_some();
        let usage = usage(sha256, revoked, vehicles.as_deref(), jobs);
        let rollout_ids = usage.open_jobs.as_ref().map(|jobs| {
            let mut ids: Vec<String> = Vec::new();
            for job in jobs {
                if !ids.contains(&job.rollout_id) {
                    ids.push(job.rollout_id.clone());
                }
            }
            ids
        });
        Ok(ModelRevokePreview {
            sha256: sha256.to_owned(),
            stage: stage(lifecycle, evidence_verdict(&committed.rows, &trust)),
            refusal,
            vehicles: known.then_some(RevokeVehicles {
                running: usage.active_sysids,
                installed: usage.installed_sysids,
                unknown: usage.unknown_sysids,
                stale: usage.stale_sysids,
                unpaired: usage.unpaired_sysids,
            }),
            open_jobs: usage.open_jobs,
            rollout_ids,
        })
    }

    /// Revokes an approved model. State only: nothing is sent to any vehicle.
    pub(crate) async fn revoke(
        &self,
        sha256: &str,
        reason: &str,
        actor: &Actor,
    ) -> Result<(ModelRevokeResult, Vec<u8>), ModelsError> {
        check_reason(reason, 1)?;
        let rows = self.committed(sha256).await?.rows;
        let trust = self.gather_trust(&rows).await?;
        let by = actor_name(actor);
        let at_ms = now_ms();
        let sha = sha256.to_owned();
        let reason = reason.to_owned();
        let write = self.inner.store.write(Durability::Critical, move |tx| {
            let (_, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::UnknownModel)?;
            let changed = match transition(&lifecycle, Action::Revoke) {
                Step::Refuse(error) => return Err(error),
                Step::Unchanged => false,
                Step::Proceed => {
                    tx.execute(
                        "INSERT INTO model_revocations (sha256, revoked_by, revoked_at, reason) \
                             VALUES (?1, ?2, ?3, ?4)",
                        params![sha, by, at_ms, reason],
                    )?;
                    true
                }
            };
            let (model, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::Storage)?;
            let rows = read_rows(tx, &sha)?;
            Ok::<_, ModelsError>((
                Committed {
                    model,
                    lifecycle,
                    rows,
                },
                changed,
            ))
        });
        // The write and the signal bump run in one task: a client that leaves after the commit
        // must not skip the bump that cuts downloads in flight.
        let models = self.clone();
        let revoked = sha256.to_owned();
        let (committed, changed) = tokio::spawn(async move {
            let written = write.await?;
            models
                .point(Point::RevokeCommitted { sha256: revoked })
                .await;
            models.inner.revocations.send_modify(|bumps| *bumps += 1);
            Ok::<_, ModelsError>(written)
        })
        .await
        .map_err(|_| ModelsError::Storage)??;
        let approval = self.build_view(committed, &trust).await;
        let sysids = approval.usage.sysids();
        Ok((ModelRevokeResult { approval, changed }, sysids))
    }
}
