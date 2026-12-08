//! The GCS's side of the drone companion agent: the signed, pinned client, the probe before pairing,
//! and the agent's own diagnostics.
//!
//! The GCS talks to a device only over TLS pinned to the key it paired with ([`AgentClient`]). The
//! one exception is the probe, which goes through `simi_identity::first_contact` and reads the
//! identity document alone.

mod client;
pub mod diagnostics;
pub mod probe;
mod routes;

use std::path::Path;
use std::sync::Arc;

use ops_api::Sysid;
use simi_http::{BoxFuture, Routes};
use simi_identity::{GcsIdentity, IdentityError, KeyOrigin};

pub use client::{AgentClient, AgentError, AgentWebSocket, PairedAgent, TIMEOUT};
pub use routes::{FleetAgentError, ProbeReport, ProbeRequest, ProbeResult};

/// Which device is paired for a sysid. The assembly answers it from the registry.
pub trait PairedAgents: Send + Sync + 'static {
    fn paired_agent(&self, sysid: Sysid) -> BoxFuture<'_, Option<PairedAgent>>;
}

/// The GCS identity and the paired devices. Cheap to clone.
#[derive(Clone)]
pub struct FleetAgent {
    gcs: Arc<GcsIdentity>,
    agents: Arc<dyn PairedAgents>,
}

impl FleetAgent {
    /// Loads the GCS identity key at `identity_key`, creating it on first run.
    pub fn open(
        identity_key: &Path,
        agents: Arc<dyn PairedAgents>,
    ) -> Result<FleetAgent, IdentityError> {
        let (gcs, origin) = GcsIdentity::load_or_create(identity_key)?;
        if origin == KeyOrigin::Created {
            tracing::info!(gcs_id = gcs.gcs_id(), path = %identity_key.display(), "GCS identity created");
        }
        Ok(FleetAgent {
            gcs: Arc::new(gcs),
            agents,
        })
    }

    pub fn client(&self, agent: PairedAgent) -> AgentClient {
        AgentClient::new(Arc::clone(&self.gcs), agent)
    }

    /// The routes to nest under `/api/fleet/v1`.
    pub fn fleet_routes(&self) -> Routes {
        routes::fleet_routes(self.clone())
    }

    /// The routes to nest under `/api/ops/v1`.
    pub fn ops_routes(&self) -> Routes {
        routes::ops_routes(self.clone())
    }
}
