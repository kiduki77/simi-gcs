//! Drone software over the air (spec DEP-20 to DEP-22, PLT-30): the `software` job kind on the
//! deploy engine, the release library, the trusted keys and the compatibility table. The kind
//! reaches each vehicle's agent through its paired companion. Software facts come from the
//! capability cache the model registry fills, and a start or a commit asks the vehicles again.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fleet_agent::{FleetAgent, PairedAgent};
use fleet_deploy::kinds::ai_model::FactsUnavailable;
use fleet_deploy::kinds::software::{
    AgentReply, NoAnswer, Seams, SoftwareAgent, SoftwareFacts, SoftwareKind, SoftwareObserved,
    SoftwareParts, SoftwareUpdates, SoftwareVehicle, agent_http,
};
use fleet_deploy::{BoxFuture, Engine, JobKindSpec, Transfer, TransferTarget};
use fleet_models::{Asked, Observed, VehicleKind};
use fleet_registry::Registry;
use ops_api::{ArmedGuard, Sysid};
use simi_store::Store;

use crate::assembly::models::{Registered, RegistryFacts};

/// The pause between two reads of a vehicle's software job (design §6).
const POLL_EVERY: Duration = Duration::from_secs(2);
/// A start's fresh ask, per vehicle and overall (old `UNSEEN_REFRESH_TIMEOUT_S`).
const START_ASK_EACH: Duration = Duration::from_secs(3);
const START_ASK_OVERALL: Duration = Duration::from_secs(10);
/// After a commit the companion's units restart, so an unanswered ask is repeated this often, for
/// this long (design §6).
const RECHECK_EVERY: Duration = Duration::from_secs(10);
const RECHECK_FOR: Duration = Duration::from_secs(120);

/// Each vehicle's software deploy agent, through its paired companion.
struct CompanionAgents {
    registry: Registry,
    agent: FleetAgent,
}

impl CompanionAgents {
    fn paired(&self, sysid: Sysid) -> Result<PairedAgent, NoAnswer> {
        let device = self.registry.paired_device(sysid).ok_or(NoAnswer)?;
        PairedAgent::parse(&device.address, &device.public_key).ok_or(NoAnswer)
    }

    async fn request(
        &self,
        sysid: Sysid,
        post: Option<Vec<u8>>,
        path: &str,
    ) -> Result<AgentReply, NoAnswer> {
        let client = self.agent.client(self.paired(sysid)?);
        let answer = match post {
            Some(body) => client.post_json(path, body).await,
            None => client.get(path).await,
        }
        .map_err(|error| {
            tracing::debug!(%error, sysid = sysid.get(), path, "agent software request not answered");
            NoAnswer
        })?;
        Ok(AgentReply {
            status: answer.status(),
            body: answer.into_bytes(),
        })
    }
}

impl SoftwareAgent for CompanionAgents {
    fn submit(&self, sysid: Sysid, body: Vec<u8>) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        Box::pin(async move {
            self.request(sysid, Some(body), agent_http::submit_path())
                .await
        })
    }

    fn jobs(&self, sysid: Sysid) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        Box::pin(async move { self.request(sysid, None, agent_http::jobs_path()).await })
    }

    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<AgentReply, NoAnswer>> {
        Box::pin(async move {
            self.request(sysid, Some(Vec::new()), &agent_http::cancel_path(&job_id))
                .await
        })
    }
}

/// A registered vehicle as the software kind sees it. `unanswered` is set when it was just asked
/// and gave no answer.
fn software_vehicle(registered: Registered, unanswered: bool) -> Option<SoftwareVehicle> {
    let Registered {
        vehicle,
        companion,
        software,
    } = registered;
    let agent = companion.map(|(_, agent)| agent);
    let transfer = match vehicle.origin {
        VehicleKind::Real => TransferTarget::Real,
        // A sim vehicle's companion runs on the sim PC its agent listens on.
        VehicleKind::Sim => TransferTarget::Sim {
            host: agent
                .as_ref()
                .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |agent| agent.address.ip()),
        },
    };
    let observed = match vehicle.observed {
        _ if unanswered => SoftwareObserved::Unanswered,
        Observed::NoCompanion | Observed::Never => SoftwareObserved::Unanswered,
        Observed::AgentTooOld { at_ms, .. } => SoftwareObserved::TooOld { at_ms },
        Observed::Unreadable { at_ms, .. } => SoftwareObserved::Unreadable { at_ms },
        Observed::Seen { at_ms, .. } => match software {
            Some(report) => SoftwareObserved::Seen { report, at_ms },
            None => SoftwareObserved::Unreadable { at_ms },
        },
    };
    Some(SoftwareVehicle {
        sysid: Sysid::new(vehicle.sysid)?,
        name: vehicle.name,
        transfer,
        paired: agent.is_some(),
        observed,
    })
}

fn reached(asked: Option<Asked>) -> bool {
    !matches!(
        asked,
        Some(Asked::Unreachable | Asked::TimedOut | Asked::NotAsked)
    )
}

/// The registry and the capability reports the model registry caches.
struct RegistrySoftwareFacts {
    facts: Arc<RegistryFacts>,
}

impl RegistrySoftwareFacts {
    /// Asks `sysid` until it answers, every [`RECHECK_EVERY`] for [`RECHECK_FOR`].
    async fn recheck(facts: Arc<RegistryFacts>, sysid: u8) {
        let asks = RECHECK_FOR.as_secs() / RECHECK_EVERY.as_secs() + 1;
        for ask in 1..=asks {
            let answered = facts
                .refresh_where(|id| id == sysid, START_ASK_EACH, START_ASK_EACH)
                .await
                .into_iter()
                .any(|(registered, asked)| registered.vehicle.sysid == sysid && reached(asked));
            if answered {
                return;
            }
            if ask < asks {
                tokio::time::sleep(RECHECK_EVERY).await;
            }
        }
        tracing::info!(sysid, "vehicle did not answer after its software commit");
    }
}

impl SoftwareFacts for RegistrySoftwareFacts {
    fn cached(&self) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>> {
        let vehicles = self
            .facts
            .registered()
            .into_iter()
            .filter_map(|registered| software_vehicle(registered, false))
            .collect();
        Box::pin(async move { Ok(vehicles) })
    }

    fn ask(
        &self,
        sysids: Vec<Sysid>,
    ) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>> {
        Box::pin(async move {
            let wanted: Vec<u8> = sysids.iter().map(|sysid| sysid.get()).collect();
            Ok(self
                .facts
                .refresh_where(
                    |sysid| wanted.contains(&sysid),
                    START_ASK_EACH,
                    START_ASK_OVERALL,
                )
                .await
                .into_iter()
                .filter_map(|(registered, asked)| software_vehicle(registered, !reached(asked)))
                .collect())
        })
    }

    fn changed(&self, sysid: Sysid) {
        tokio::spawn(Self::recheck(self.facts.clone(), sysid.get()));
    }
}

/// Facts for a GCS that serves no request, such as when it writes its OpenAPI document.
struct NoFacts;

impl SoftwareFacts for NoFacts {
    fn cached(&self) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>> {
        Box::pin(async { Err(FactsUnavailable) })
    }

    fn ask(&self, _: Vec<Sysid>) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>> {
        Box::pin(async { Err(FactsUnavailable) })
    }

    fn changed(&self, _: Sysid) {}
}

/// What the `software` kind and the software routes share.
pub struct SoftwareDeploy {
    registry: Registry,
    facts: Arc<dyn SoftwareFacts>,
    dir: PathBuf,
}

impl SoftwareDeploy {
    /// `var` is the GCS's `var/`. `facts` is the cache the model registry fills; `None` serves no
    /// vehicle.
    pub fn new(registry: Registry, facts: Option<Arc<RegistryFacts>>, var: &Path) -> Self {
        let facts: Arc<dyn SoftwareFacts> = match facts {
            Some(facts) => Arc::new(RegistrySoftwareFacts { facts }),
            None => Arc::new(NoFacts),
        };
        SoftwareDeploy {
            registry,
            facts,
            dir: var.join("drone-releases"),
        }
    }

    /// The `software` job kind for the deploy engine.
    pub fn kind(&self, agent: FleetAgent) -> Arc<dyn JobKindSpec> {
        Arc::new(SoftwareKind::new(
            Arc::new(CompanionAgents {
                registry: self.registry.clone(),
                agent,
            }),
            self.facts.clone(),
            POLL_EVERY,
        ))
    }

    /// The release library and the software start on `engine`, which runs [`Self::kind`].
    pub async fn open(
        &self,
        store: Store,
        engine: Engine,
        guard: ArmedGuard,
        transfer: Transfer,
    ) -> Result<SoftwareUpdates, std::io::Error> {
        SoftwareUpdates::open(SoftwareParts {
            store,
            engine,
            guard,
            transfer,
            facts: self.facts.clone(),
            dir: self.dir.clone(),
            seams: Seams::default(),
        })
        .await
    }
}

#[cfg(test)]
#[path = "software_tests.rs"]
mod tests;
