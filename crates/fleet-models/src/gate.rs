//! The deploy gate: the only way to a model's bytes.

use std::path::PathBuf;

use simi_wire::ai::ApprovalState;

use crate::approval::{Approval, EvidenceVerdict, Lifecycle};

/// Where the bytes go, from the GCS registry's origin of the vehicle, never from its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Real,
    Sim,
}

/// A model the gate let through, with the blob that holds its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployableModel {
    pub sha256: String,
    pub size: u64,
    pub path: PathBuf,
    pub approval_state: ApprovalState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateError {
    UnknownModel,
    ModelRevoked {
        revoked_at_ms: i64,
    },
    ModelArchived,
    ApprovalRequired,
    SignerTrustUnavailable,
    /// The model store is unavailable (missing, foreign, unreadable, unreachable, unwritable
    /// or linked).
    StoreUnavailable,
    Storage,
}

/// What the gate sees for a sha256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Presence {
    Absent,
    Tombstoned {
        revoked_at_ms: i64,
    },
    Live {
        lifecycle: Lifecycle,
        /// Read only when the approval is pending.
        evidence: Option<EvidenceVerdict>,
    },
}

/// Table D: first match wins.
pub(crate) fn deploy_gate(presence: &Presence, target: Target) -> Result<ApprovalState, GateError> {
    let (lifecycle, evidence) = match presence {
        Presence::Absent => return Err(GateError::UnknownModel),
        Presence::Tombstoned { revoked_at_ms } => {
            return Err(GateError::ModelRevoked {
                revoked_at_ms: *revoked_at_ms,
            });
        }
        Presence::Live {
            lifecycle,
            evidence,
        } => (lifecycle, evidence),
    };
    match (&lifecycle.approval, lifecycle.archived.is_some(), target) {
        (Approval::Revoked { revocation, .. }, _, _) => Err(GateError::ModelRevoked {
            revoked_at_ms: revocation.at_ms,
        }),
        (_, true, _) => Err(GateError::ModelArchived),
        (Approval::Approved(_), false, _) => Ok(ApprovalState::Approved),
        (Approval::Pending, false, Target::Real) => Err(GateError::ApprovalRequired),
        (Approval::Pending, false, Target::Sim) => {
            Ok(if *evidence == Some(EvidenceVerdict::Passing) {
                ApprovalState::Validated
            } else {
                ApprovalState::Imported
            })
        }
    }
}

#[cfg(test)]
mod tests;
