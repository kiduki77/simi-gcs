//! Whether a vehicle can run a model, judged from its last capability report. Computed per
//! request, never stored.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Model;
use crate::ports::Observed;

/// A judged row before the HTTP shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub verdict: CompatibilityVerdict,
    /// The report is older than 60 s.
    pub stale: bool,
    /// `available` or `build_required` from a report at most 60 s old.
    pub deployable_now: bool,
}

/// Table F, first match wins. Pure.
pub fn judge(_model: &Model, _observed: &Observed) -> Judged {
    todo!("G5-22: compat::judge")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompatibilityReport {
    pub sha256: String,
    pub rows: Vec<CompatibilityRow>,
    pub counts: CompatibilityCounts,
}

/// How many rows have each verdict state, plus how many are deployable now and stale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompatibilityCounts {
    pub total: u32,
    pub active: u32,
    pub installed: u32,
    pub available: u32,
    pub build_required: u32,
    pub setup_required: u32,
    pub unavailable: u32,
    pub unknown: u32,
    pub deployable_now: u32,
    pub stale: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompatibilityRow {
    pub sysid: u8,
    pub name: Option<String>,
    /// From the GCS registry.
    pub origin: CompatibilityVehicleKind,
    /// The agent's own `ai.simulated`. Shown, decides nothing.
    pub reported_simulated: Option<bool>,
    pub observed_at_ms: Option<i64>,
    pub stale: bool,
    /// Only on a refresh answer.
    pub asked: Option<CompatibilityAsked>,
    pub verdict: CompatibilityVerdict,
    pub deployable_now: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityVehicleKind {
    Real,
    Sim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityAsked {
    Reached,
    Unreachable,
    TimedOut,
    NotAsked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CompatibilityVerdict {
    Active {
        backend: Option<String>,
    },
    Installed {
        slot: CompatibilitySlot,
        backend: Option<String>,
    },
    Available {
        backend: String,
    },
    BuildRequired {
        backend: String,
        alternative: Option<String>,
    },
    SetupRequired {
        reason: CompatibilitySetupReason,
    },
    Unavailable {
        reason: CompatibilityUnavailableReason,
    },
    Unknown {
        reason: CompatibilityUnknownReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilitySlot {
    Previous,
    Staging,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilitySetupReason {
    NoAiBackend,
    InsufficientStorage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityUnavailableReason {
    FormatUnsupported,
    BackendUnsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityUnknownReason {
    NeverObserved,
    NoCompanion,
    AgentTooOld,
    FactsUnreadable,
    CapabilityUnknown,
    AiSchemaUnsupported,
    BackendsUnknown,
}

#[cfg(test)]
mod tests;
