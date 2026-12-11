//! The deploy gate: the only way to a model's bytes.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "G5-22 scaffold: FleetModels::presence builds these"
    )
)]

use std::path::PathBuf;

use simi_wire::ai::ApprovalState;

use crate::approval::{EvidenceVerdict, Lifecycle};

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
    ModelRevoked { revoked_at_ms: i64 },
    ModelArchived,
    ApprovalRequired,
    SignerTrustUnavailable,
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
pub(crate) fn deploy_gate(
    _presence: &Presence,
    _target: Target,
) -> Result<ApprovalState, GateError> {
    todo!("G5-22: deploy_gate")
}

#[cfg(test)]
mod tests;
