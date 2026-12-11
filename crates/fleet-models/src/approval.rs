//! The model lifecycle: approval, revocation and archive, and the approval view.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "G5-22 scaffold: the lifecycle reads build these")
)]

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Model;
use crate::evidence::ModelEvidence;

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
