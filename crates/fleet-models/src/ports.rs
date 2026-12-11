//! What the registry needs from outside its crate. The assembly answers each port.

use std::sync::Arc;
use std::time::Duration;

use record_api::model_validation::CertificateFingerprint;
use simi_http::BoxFuture;

pub struct Ports {
    pub facts: Arc<dyn VehicleFacts>,
    pub signers: Arc<dyn RecordSigners>,
    pub deployments: Arc<dyn ModelDeployments>,
}

/// A port could not answer. The registry refuses what needs the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortUnavailable;

pub trait VehicleFacts: Send + Sync {
    /// Every registered vehicle with its last capability report. No vehicle I/O.
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>>;
    /// Asks every vehicle with a paired companion now. Each answer within `per_vehicle`, all
    /// within `overall`. Vehicles without a companion come back with `asked: None`.
    fn refresh(
        &self,
        per_vehicle: Duration,
        overall: Duration,
    ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>>;
}

/// Every registered vehicle after a refresh, with how its ask went. `None` for a vehicle with
/// no companion.
pub type Refreshed = Vec<(VehicleAi, Option<Asked>)>;

#[derive(Debug, Clone, PartialEq)]
pub struct VehicleAi {
    pub sysid: u8,
    pub name: Option<String>,
    pub origin: VehicleKind,
    pub observed: Observed,
}

/// Where the GCS registry says a vehicle comes from. An unknown origin is `Real`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VehicleKind {
    Real,
    Sim,
}

/// The last capability report of a vehicle. `age` is measured on a monotonic clock from when
/// the report arrived; `at_ms` is Unix milliseconds, for display only.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "a few hundred vehicles at most, each kept once"
)]
pub enum Observed {
    /// No paired device in the registry.
    NoCompanion,
    /// Paired, never reached since start.
    Never,
    /// Reached, the capabilities route answered 404.
    AgentTooOld { at_ms: i64, age: Duration },
    /// Reached, the body did not parse; or the stored device cannot be asked.
    Unreadable { at_ms: i64, age: Duration },
    Seen {
        report: simi_wire::ai::CapabilityReport,
        at_ms: i64,
        age: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Reached,
    Unreachable,
    TimedOut,
    NotAsked,
}

pub trait RecordSigners: Send + Sync {
    fn trust(
        &self,
        fingerprint: CertificateFingerprint,
    ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignerTrust {
    /// A live pairing pins this certificate. `name` is the pairing token's name.
    Trusted {
        name: String,
    },
    Untrusted,
}

pub trait ModelDeployments: Send + Sync {
    /// Jobs not in a terminal state whose artifacts include this sha256.
    fn open_jobs(&self, sha256: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenJob {
    pub job_id: String,
    pub rollout_id: String,
    pub sysid: u8,
}
