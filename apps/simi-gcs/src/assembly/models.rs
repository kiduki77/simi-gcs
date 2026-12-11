//! The model registry's ports. Vehicle capability facts come from the registry and each paired
//! companion's `/api/v1/capabilities`, signer trust from the Studio pairings in `accounts`, and
//! open deploy jobs from the deploy tables.
#![expect(dead_code, reason = "G5-22 scaffold: the adapter bodies read these")]

use std::sync::Arc;
use std::time::Duration;

use accounts::Accounts;
use fleet_agent::{FleetAgent, PairedAgent};
use fleet_models::{
    CertificateFingerprint, ModelDeployments, OpenJob, PortUnavailable, Ports, RecordSigners,
    Refreshed, SignerTrust, VehicleAi, VehicleFacts,
};
use fleet_registry::Registry;
use simi_http::BoxFuture;
use simi_store::Store;

/// What a companion answered on `GET /api/v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityAnswer {
    Answered {
        status: u16,
        body: Vec<u8>,
    },
    /// No connection, refused, or the exchange failed before an answer.
    Unreachable,
}

/// One capability ask per paired companion. The production impl goes through the agent's
/// signed, pinned client; tests put fake agents here.
pub trait CapabilityAgents: Send + Sync {
    fn capabilities(&self, agent: PairedAgent) -> BoxFuture<'_, CapabilityAnswer>;
}

pub struct AgentCapabilities(pub FleetAgent);

impl CapabilityAgents for AgentCapabilities {
    fn capabilities(&self, _agent: PairedAgent) -> BoxFuture<'_, CapabilityAnswer> {
        todo!("G5-22: AgentCapabilities::capabilities")
    }
}

/// Registered vehicles and the last capability report of each, cached in memory per
/// `(sysid, device_id)`.
pub struct RegistryFacts {
    registry: Registry,
    agents: Arc<dyn CapabilityAgents>,
}

impl RegistryFacts {
    pub fn new(registry: Registry, agents: Arc<dyn CapabilityAgents>) -> RegistryFacts {
        RegistryFacts { registry, agents }
    }
}

impl VehicleFacts for RegistryFacts {
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
        let _ = (&self.registry, &self.agents);
        todo!("G5-22: RegistryFacts::known")
    }

    fn refresh(
        &self,
        _per_vehicle: Duration,
        _overall: Duration,
    ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>> {
        todo!("G5-22: RegistryFacts::refresh")
    }
}

/// A certificate is trusted while a live Studio service token pins its fingerprint.
pub struct StudioSigners(pub Accounts);

impl RecordSigners for StudioSigners {
    fn trust(
        &self,
        _fingerprint: CertificateFingerprint,
    ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>> {
        todo!("G5-22: StudioSigners::trust")
    }
}

pub struct DeployJobs(pub Store);

impl ModelDeployments for DeployJobs {
    fn open_jobs(&self, _sha256: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>> {
        todo!("G5-22: DeployJobs::open_jobs")
    }
}

pub fn ports(registry: Registry, agent: FleetAgent, accounts: Accounts, store: Store) -> Ports {
    Ports {
        facts: Arc::new(RegistryFacts::new(
            registry,
            Arc::new(AgentCapabilities(agent)),
        )),
        signers: Arc::new(StudioSigners(accounts)),
        deployments: Arc::new(DeployJobs(store)),
    }
}

/// Ports for a path that serves no request, such as writing the OpenAPI document.
pub fn unavailable_ports() -> Ports {
    struct Unavailable;
    impl VehicleFacts for Unavailable {
        fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
            Box::pin(async { Err(PortUnavailable) })
        }
        fn refresh(
            &self,
            _: Duration,
            _: Duration,
        ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>> {
            Box::pin(async { Err(PortUnavailable) })
        }
    }
    impl RecordSigners for Unavailable {
        fn trust(
            &self,
            _: CertificateFingerprint,
        ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>> {
            Box::pin(async { Err(PortUnavailable) })
        }
    }
    impl ModelDeployments for Unavailable {
        fn open_jobs(&self, _: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>> {
            Box::pin(async { Err(PortUnavailable) })
        }
    }
    let unavailable = Arc::new(Unavailable);
    Ports {
        facts: unavailable.clone(),
        signers: unavailable.clone(),
        deployments: unavailable,
    }
}

#[cfg(test)]
mod tests;
