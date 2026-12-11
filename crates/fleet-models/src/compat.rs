//! Whether a vehicle can run a model, judged from its last capability report. Computed per
//! request, never stored.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use simi_wire::ai::{CapabilityReport, Slot};
use utoipa::ToSchema;

use crate::archive::{ASK_ALL, ASK_EACH};
use crate::error::ModelsError;
use crate::ports::{Asked, Observed, VehicleAi, VehicleKind};
use crate::{FleetModels, Model};

/// A judged row before the HTTP shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub verdict: CompatibilityVerdict,
    /// The report is older than 60 s.
    pub stale: bool,
    /// `available` or `build_required` from a report at most 60 s old.
    pub deployable_now: bool,
}

/// A report older than this is stale.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(60);

const TENSORRT: &str = "tensorrt";
const ONNXRUNTIME: &str = "onnxruntime";

/// Table F, first match wins. Pure.
pub fn judge(model: &Model, observed: &Observed) -> Judged {
    let verdict = verdict(model, observed);
    let stale = observed_age(observed).is_some_and(|age| age > STALE_AFTER);
    let deployable_now = !stale
        && matches!(
            verdict,
            CompatibilityVerdict::Available { .. } | CompatibilityVerdict::BuildRequired { .. }
        );
    Judged {
        verdict,
        stale,
        deployable_now,
    }
}

pub(crate) fn observed_age(observed: &Observed) -> Option<Duration> {
    match observed {
        Observed::NoCompanion | Observed::Never => None,
        Observed::AgentTooOld { age, .. }
        | Observed::Unreadable { age, .. }
        | Observed::Seen { age, .. } => Some(*age),
    }
}

pub(crate) fn observed_at_ms(observed: &Observed) -> Option<i64> {
    match observed {
        Observed::NoCompanion | Observed::Never => None,
        Observed::AgentTooOld { at_ms, .. }
        | Observed::Unreadable { at_ms, .. }
        | Observed::Seen { at_ms, .. } => Some(*at_ms),
    }
}

/// The slot of a workload that holds these bytes, `active` before `previous` before `staging`.
pub(crate) fn holding_slot(
    report: &CapabilityReport,
    sha256: &str,
) -> Option<(Held, Option<String>)> {
    let ai = report.ai.as_ref()?;
    let holds = |slot: &Option<Slot>| {
        slot.as_ref()
            .filter(|slot| slot.blob_sha256.as_deref() == Some(sha256))
            .map(|slot| slot.backend.clone())
    };
    let workloads = || ai.workloads.values();
    workloads()
        .find_map(|w| holds(&w.slots.active).map(|backend| (Held::Active, backend)))
        .or_else(|| {
            workloads()
                .find_map(|w| holds(&w.slots.previous).map(|backend| (Held::Previous, backend)))
        })
        .or_else(|| {
            workloads()
                .find_map(|w| holds(&w.slots.staging).map(|backend| (Held::Staging, backend)))
        })
}

/// What a vehicle's last facts say about one model's bytes on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holding {
    /// No paired companion: it cannot hold a model from this GCS.
    NoCompanion,
    /// No usable facts: never reached, an agent without the route, an unreadable answer, or a
    /// report whose AI block is missing or of another schema major.
    Unknown,
    Held(Held),
    NotHeld,
}

/// Delete and usage read the facts the way the judge does: a report that says nothing usable
/// about AI slots is unknown, never "not holding".
pub(crate) fn holding(observed: &Observed, sha256: &str) -> Holding {
    match observed {
        Observed::NoCompanion => Holding::NoCompanion,
        Observed::Never | Observed::AgentTooOld { .. } | Observed::Unreadable { .. } => {
            Holding::Unknown
        }
        Observed::Seen { report, .. } => match &report.ai {
            Some(ai) if ai.understood() => match holding_slot(report, sha256) {
                Some((held, _)) => Holding::Held(held),
                None => Holding::NotHeld,
            },
            _ => Holding::Unknown,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    Active,
    Previous,
    Staging,
}

fn verdict(model: &Model, observed: &Observed) -> CompatibilityVerdict {
    use CompatibilityUnknownReason as U;
    let unknown = |reason| CompatibilityVerdict::Unknown { reason };
    let report = match observed {
        Observed::NoCompanion => return unknown(U::NoCompanion),
        Observed::Never => return unknown(U::NeverObserved),
        Observed::AgentTooOld { .. } => return unknown(U::AgentTooOld),
        Observed::Unreadable { .. } => return unknown(U::FactsUnreadable),
        Observed::Seen { report, .. } => report,
    };
    let Some(ai) = report.ai.as_ref() else {
        return unknown(U::CapabilityUnknown);
    };
    if !ai.understood() {
        return unknown(U::AiSchemaUnsupported);
    }
    if let Some((held, backend)) = holding_slot(report, &model.sha256) {
        return match held {
            Held::Active => CompatibilityVerdict::Active { backend },
            Held::Previous => CompatibilityVerdict::Installed {
                slot: CompatibilitySlot::Previous,
                backend,
            },
            Held::Staging => CompatibilityVerdict::Installed {
                slot: CompatibilitySlot::Staging,
                backend,
            },
        };
    }
    if !model.drone_runtime_supported {
        return CompatibilityVerdict::Unavailable {
            reason: CompatibilityUnavailableReason::FormatUnsupported,
        };
    }
    let Some(backends) = ai.backends.as_ref() else {
        return unknown(U::BackendsUnknown);
    };
    if backends.is_empty() {
        return CompatibilityVerdict::SetupRequired {
            reason: CompatibilitySetupReason::NoAiBackend,
        };
    }
    let has = |name: &str| backends.iter().any(|backend| backend.name == name);
    let (tensorrt, onnxruntime) = (has(TENSORRT), has(ONNXRUNTIME));
    if !tensorrt && !onnxruntime {
        return CompatibilityVerdict::Unavailable {
            reason: CompatibilityUnavailableReason::BackendUnsupported,
        };
    }
    let free_mb = ai.storage.as_ref().and_then(|storage| storage.free_mb);
    if free_mb.is_some_and(|free_mb| free_mb.saturating_mul(1024 * 1024) < model.size) {
        return CompatibilityVerdict::SetupRequired {
            reason: CompatibilitySetupReason::InsufficientStorage,
        };
    }
    if tensorrt {
        let engine = ai
            .engine_cache
            .iter()
            .any(|entry| entry.blob_sha256 == model.sha256);
        if !engine {
            return CompatibilityVerdict::BuildRequired {
                backend: TENSORRT.to_owned(),
                alternative: onnxruntime.then(|| ONNXRUNTIME.to_owned()),
            };
        }
        return CompatibilityVerdict::Available {
            backend: TENSORRT.to_owned(),
        };
    }
    CompatibilityVerdict::Available {
        backend: ONNXRUNTIME.to_owned(),
    }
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

impl From<Asked> for CompatibilityAsked {
    fn from(asked: Asked) -> Self {
        match asked {
            Asked::Reached => CompatibilityAsked::Reached,
            Asked::Unreachable => CompatibilityAsked::Unreachable,
            Asked::TimedOut => CompatibilityAsked::TimedOut,
            Asked::NotAsked => CompatibilityAsked::NotAsked,
        }
    }
}

/// A fan-out that finished this recently answers a new refresh.
const REUSE_REFRESH: Duration = Duration::from_secs(2);

fn row(model: &Model, vehicle: &VehicleAi, asked: Option<Asked>) -> CompatibilityRow {
    let judged = judge(model, &vehicle.observed);
    let reported_simulated = match &vehicle.observed {
        Observed::Seen { report, .. } => report.ai.as_ref().and_then(|ai| ai.simulated),
        _ => None,
    };
    CompatibilityRow {
        sysid: vehicle.sysid,
        name: vehicle.name.clone(),
        origin: match vehicle.origin {
            VehicleKind::Real => CompatibilityVehicleKind::Real,
            VehicleKind::Sim => CompatibilityVehicleKind::Sim,
        },
        reported_simulated,
        observed_at_ms: observed_at_ms(&vehicle.observed),
        stale: judged.stale,
        asked: asked.map(CompatibilityAsked::from),
        verdict: judged.verdict,
        deployable_now: judged.deployable_now,
    }
}

fn report(model: &Model, vehicles: &[(VehicleAi, Option<Asked>)]) -> CompatibilityReport {
    let mut rows: Vec<CompatibilityRow> = vehicles
        .iter()
        .map(|(vehicle, asked)| row(model, vehicle, *asked))
        .collect();
    rows.sort_by_key(|row| row.sysid);
    let mut counts = CompatibilityCounts::default();
    for row in &rows {
        counts.total += 1;
        let state = match row.verdict {
            CompatibilityVerdict::Active { .. } => &mut counts.active,
            CompatibilityVerdict::Installed { .. } => &mut counts.installed,
            CompatibilityVerdict::Available { .. } => &mut counts.available,
            CompatibilityVerdict::BuildRequired { .. } => &mut counts.build_required,
            CompatibilityVerdict::SetupRequired { .. } => &mut counts.setup_required,
            CompatibilityVerdict::Unavailable { .. } => &mut counts.unavailable,
            CompatibilityVerdict::Unknown { .. } => &mut counts.unknown,
        };
        *state += 1;
        counts.deployable_now += u32::from(row.deployable_now);
        counts.stale += u32::from(row.stale);
    }
    CompatibilityReport {
        sha256: model.sha256.clone(),
        rows,
        counts,
    }
}

impl FleetModels {
    async fn model(&self, sha256: &str) -> Result<Model, ModelsError> {
        self.get(sha256).await?.ok_or(ModelsError::UnknownModel)
    }

    pub(crate) async fn compatibility(
        &self,
        sha256: &str,
    ) -> Result<CompatibilityReport, ModelsError> {
        let model = self.model(sha256).await?;
        let vehicles = self
            .inner
            .ports
            .facts
            .known()
            .await
            .map_err(|_| ModelsError::VehicleFactsUnavailable)?;
        let vehicles: Vec<(VehicleAi, Option<Asked>)> = vehicles
            .into_iter()
            .map(|vehicle| (vehicle, None))
            .collect();
        Ok(report(&model, &vehicles))
    }

    /// One fan-out at a time. A caller that waited for a running one, or comes within 2 s of
    /// the last, gets its answer.
    pub(crate) async fn refresh_compatibility(
        &self,
        sha256: &str,
    ) -> Result<CompatibilityReport, ModelsError> {
        let model = self.model(sha256).await?;
        let mut last = self.inner.refreshed.lock().await;
        let fresh = last
            .as_ref()
            .filter(|(at, _)| at.elapsed() < REUSE_REFRESH)
            .map(|(_, rows)| rows.clone());
        let rows = match fresh {
            Some(rows) => rows,
            None => {
                let rows = self
                    .inner
                    .ports
                    .facts
                    .refresh(ASK_EACH, ASK_ALL)
                    .await
                    .map_err(|_| ModelsError::VehicleFactsUnavailable)?;
                *last = Some((tokio::time::Instant::now(), rows.clone()));
                rows
            }
        };
        drop(last);
        Ok(report(&model, &rows))
    }
}

#[cfg(test)]
mod tests;
