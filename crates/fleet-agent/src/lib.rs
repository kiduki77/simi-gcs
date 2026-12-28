//! The GCS's side of the drone companion agent: the signed, pinned client, the probe before pairing,
//! pairing itself, enrollment candidates, device identity alerts, the agent's own diagnostics, the
//! shared collect stream, the camera's recent captures, the sorties a vehicle holds, and companion
//! provisioning.
//!
//! The GCS talks to a device only over TLS pinned to the key it paired with ([`AgentClient`]). The
//! exceptions are the probe and the first step of pairing, which go through
//! `simi_identity::first_contact` and read the identity document alone.

pub mod captures;
mod client;
pub mod collect_hub;
pub mod diagnostics;
pub mod discovery;
pub mod identity_alert;
pub mod pairing;
pub mod probe;
pub mod provisioning;
mod routes;
pub mod sorties;

use std::path::Path;
use std::sync::Arc;

use std::net::SocketAddr;

use ops_api::Sysid;
use serde::Deserialize;
use simi_http::{BoxFuture, Routes};
use simi_identity::first_contact::IDENTITY_PATH;
use simi_identity::{GcsIdentity, IdentityError, KeyOrigin};

pub use client::{AgentClient, AgentError, AgentWebSocket, PairedAgent, StreamedBody, TIMEOUT};
use collect_hub::{AgentUpstream, CollectHub, HubTimings};
use identity_alert::{Acknowledgement, ResponseAuthentication};
use pairing::{PairError, Paired};
pub use routes::{FleetAgentError, ProbeReport, ProbeRequest, ProbeResult};
/// The onboard detection messages an agent streams, for the assembly's detection stream.
pub use simi_wire::detection;

/// Where a paired agent forgets its GCS. Signed, like every request but the claim.
pub const UNPAIR_PATH: &str = "/api/v1/pairing";

/// The paired devices as the registry keeps them. The assembly answers from the registry.
pub trait PairedAgents: Send + Sync + 'static {
    /// The device paired for `sysid`.
    fn paired_device(&self, sysid: Sysid) -> BoxFuture<'_, Option<PairedDevice>>;
    /// Marks the recorded encryption key change of the device paired for `sysid` seen by `by`.
    /// `Ok(false)` when none is recorded.
    fn acknowledge_key_change(
        &self,
        sysid: Sysid,
        by: String,
    ) -> BoxFuture<'_, Result<bool, RegistryUnavailable>>;
}

/// A paired device and what the registry recorded about its keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDevice {
    pub agent: PairedAgent,
    pub key_change: Option<KeyChange>,
}

/// A re-pairing replaced the device's encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    pub epoch: u64,
    /// Unix milliseconds.
    pub at: i64,
    pub acknowledged: Option<Acknowledgement>,
}

/// The registry could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryUnavailable;

/// The GCS identity and the paired devices. Cheap to clone.
#[derive(Clone)]
pub struct FleetAgent {
    gcs: Arc<GcsIdentity>,
    agents: Arc<dyn PairedAgents>,
    alerts: Arc<ResponseAuthentication>,
    hub: CollectHub,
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
        let (gcs, alerts) = (Arc::new(gcs), Arc::<ResponseAuthentication>::default());
        let upstream = AgentUpstream {
            gcs: Arc::clone(&gcs),
            agents: Arc::clone(&agents),
            alerts: Arc::clone(&alerts),
        };
        Ok(FleetAgent {
            gcs,
            agents,
            alerts,
            hub: CollectHub::new(Arc::new(upstream), HubTimings::default()),
        })
    }

    /// A client to a paired device. Each response that fails its signature raises the device's
    /// identity alert, and each that verifies clears it.
    pub fn client(&self, agent: PairedAgent) -> AgentClient {
        AgentClient::new(Arc::clone(&self.gcs), agent).reporting_to(Arc::clone(&self.alerts))
    }

    /// Claims the agent at `address`, which must be `device_id`, with the operator's pairing code.
    pub async fn pair(
        &self,
        address: SocketAddr,
        device_id: &str,
        code: &str,
    ) -> Result<Paired, PairError> {
        pairing::pair(&self.gcs, address, device_id, code).await
    }

    /// Whether the agent, asked over its pin with a signed request, says it is paired with this
    /// GCS. The agent names its paired GCS only to that GCS's signature.
    pub async fn paired_with_us(&self, agent: PairedAgent) -> bool {
        #[derive(Deserialize)]
        struct Identity {
            paired: bool,
            paired_gcs_id: Option<String>,
        }
        let Ok(answer) = self.client(agent).get(IDENTITY_PATH).await else {
            return false;
        };
        answer.status() == 200
            && answer.json::<Identity>().is_ok_and(|identity| {
                identity.paired && identity.paired_gcs_id.as_deref() == Some(self.gcs.gcs_id())
            })
    }

    /// Asks the paired agent to forget this GCS (`DELETE /api/v1/pairing`) and answers whether it
    /// was still paired. Only a `200` the device signed counts as done. Gives up after [`TIMEOUT`].
    pub async fn unpair(&self, agent: PairedAgent) -> Result<bool, AgentError> {
        #[derive(Deserialize)]
        struct Unpaired {
            unpaired: bool,
            was_paired: bool,
        }
        let answer = self.client(agent).delete(UNPAIR_PATH).await?;
        if answer.status() != 200 {
            return Err(AgentError::Protocol(format!(
                "unpair answered {}",
                answer.status()
            )));
        }
        match answer.json::<Unpaired>() {
            Ok(Unpaired {
                unpaired: true,
                was_paired,
            }) => Ok(was_paired),
            _ => Err(AgentError::Protocol("unpair answer unreadable".to_owned())),
        }
    }

    /// The routes to nest under `/api/fleet/v1`.
    pub fn fleet_routes(&self) -> Routes {
        routes::fleet_routes(self.clone())
    }

    /// The provisioning preview, to nest under `/api/fleet/v1`. `guard` refuses it as appendix B
    /// `CompanionProvisioning` does.
    pub fn provisioning_routes(&self, guard: ops_api::ArmedGuard) -> Routes {
        routes::provisioning_routes(self.clone(), guard)
    }

    /// The routes to nest under `/api/ops/v1`.
    pub fn ops_routes(&self) -> Routes {
        routes::ops_routes(self.clone())
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![
        simi_http::situations_of::<crate::captures::CaptureError>(),
        simi_http::situations_of::<crate::provisioning::ProvisioningError>(),
        simi_http::situations_of::<crate::routes::FleetAgentError>(),
    ]
}
