//! The model registry's ports. Vehicle capability facts come from the registry and each paired
//! companion's `/api/v1/capabilities`, signer trust from the Studio pairings in `accounts`, and
//! open deploy jobs from the deploy tables.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use accounts::Accounts;
use fleet_agent::{FleetAgent, PairedAgent};
use fleet_deploy::kinds::software::SoftwareReport;
use fleet_models::{
    Asked, CertificateFingerprint, ModelDeployments, Observed, OpenJob, PortUnavailable, Ports,
    RecordSigners, Refreshed, SignerTrust, VehicleAi, VehicleFacts, VehicleKind,
};
use fleet_registry::{Registry, RegistryOrigin};
use futures_util::StreamExt as _;
use simi_http::BoxFuture;
use simi_store::Store;
use tokio::time::Instant;

const CAPABILITIES_PATH: &str = "/api/v1/capabilities";
/// Asks running at once in one refresh.
const MAX_ASKS_AT_ONCE: usize = 32;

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
    fn capabilities(&self, agent: PairedAgent) -> BoxFuture<'_, CapabilityAnswer> {
        Box::pin(async move {
            match self.0.client(agent).get(CAPABILITIES_PATH).await {
                Ok(answer) => CapabilityAnswer::Answered {
                    status: answer.status(),
                    body: answer.into_bytes(),
                },
                Err(error) => {
                    tracing::debug!(%error, "capabilities not answered");
                    CapabilityAnswer::Unreachable
                }
            }
        })
    }
}

/// A report as it arrived. `observed` carries a zero age; reads age it from `at`.
struct Cached {
    device_id: String,
    observed: Observed,
    /// The software fields of the same answer, when it was a report.
    software: Option<SoftwareReport>,
    at: Instant,
}

/// One registered vehicle as a read of the registry sees it.
pub(crate) struct Registered {
    pub(crate) vehicle: VehicleAi,
    /// The paired companion to ask, with its device id. `None` when there is none, or when the
    /// stored device cannot be asked (then `vehicle.observed` says so).
    pub(crate) companion: Option<(String, PairedAgent)>,
    /// The software fields of the cached report.
    pub(crate) software: Option<SoftwareReport>,
}

/// Registered vehicles and the last capability report of each, cached in memory per
/// `(sysid, device_id)`.
pub struct RegistryFacts {
    registry: Registry,
    agents: Arc<dyn CapabilityAgents>,
    cache: Mutex<HashMap<u8, Cached>>,
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn aged(observed: &Observed, age: Duration) -> Observed {
    match observed.clone() {
        Observed::AgentTooOld { at_ms, .. } => Observed::AgentTooOld { at_ms, age },
        Observed::Unreadable { at_ms, .. } => Observed::Unreadable { at_ms, age },
        Observed::Seen { report, at_ms, .. } => Observed::Seen { report, at_ms, age },
        other @ (Observed::NoCompanion | Observed::Never) => other,
    }
}

/// The software fields of an answer that is a report.
fn software_from(answer: &CapabilityAnswer) -> Option<SoftwareReport> {
    match answer {
        CapabilityAnswer::Answered { status: 200, body } => SoftwareReport::from_capabilities(body),
        _ => None,
    }
}

/// What an answer says about the vehicle, as it arrived.
fn observed_from(answer: &CapabilityAnswer, at_ms: i64) -> Option<Observed> {
    let CapabilityAnswer::Answered { status, body } = answer else {
        return None;
    };
    let age = Duration::ZERO;
    Some(match (*status, serde_json::from_slice(body)) {
        (404, _) => Observed::AgentTooOld { at_ms, age },
        (200, Ok(report)) => Observed::Seen { report, at_ms, age },
        _ => Observed::Unreadable { at_ms, age },
    })
}

#[derive(Clone)]
enum Outcome {
    NotAsked,
    /// Started and not answered (yet).
    TimedOut,
    Answered {
        answer: CapabilityAnswer,
        at_ms: i64,
        at: Instant,
    },
}

impl RegistryFacts {
    pub fn new(registry: Registry, agents: Arc<dyn CapabilityAgents>) -> RegistryFacts {
        RegistryFacts {
            registry,
            agents,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Every registered vehicle with what is known of it now. A cached report of another device
    /// is dropped.
    pub(crate) fn registered(&self) -> Vec<Registered> {
        let vehicles = self.registry.vehicles();
        let mut cache = self.cache.lock().expect("facts cache lock");
        vehicles
            .values()
            .map(|registered| {
                let sysid = registered.sysid;
                let mut vehicle = VehicleAi {
                    sysid: sysid.get(),
                    name: Some(registered.name.as_str().to_owned()),
                    origin: match registered.origin {
                        RegistryOrigin::Real => VehicleKind::Real,
                        RegistryOrigin::Sim { .. } => VehicleKind::Sim,
                    },
                    observed: Observed::NoCompanion,
                };
                let Some(device) = self.registry.paired_device(sysid) else {
                    cache.remove(&sysid.get());
                    return Registered {
                        vehicle,
                        companion: None,
                        software: None,
                    };
                };
                if cache
                    .get(&sysid.get())
                    .is_some_and(|cached| cached.device_id != device.device_id)
                {
                    cache.remove(&sysid.get());
                }
                let Some(agent) = PairedAgent::parse(&device.address, &device.public_key) else {
                    vehicle.observed = Observed::Unreadable {
                        at_ms: wall_ms(),
                        age: Duration::ZERO,
                    };
                    return Registered {
                        vehicle,
                        companion: None,
                        software: None,
                    };
                };
                let cached = cache.get(&sysid.get());
                vehicle.observed = cached.map_or(Observed::Never, |cached| {
                    aged(&cached.observed, cached.at.elapsed())
                });
                Registered {
                    vehicle,
                    software: cached.and_then(|cached| cached.software.clone()),
                    companion: Some((device.device_id, agent)),
                }
            })
            .collect()
    }

    /// Asks each companion, in sysid order, at most 32 at once, each within `per_vehicle` and
    /// none started or waited on after `overall`.
    async fn ask(
        &self,
        agents: &[(usize, PairedAgent)],
        per_vehicle: Duration,
        overall: Duration,
    ) -> Vec<Outcome> {
        let deadline = Instant::now() + overall;
        let outcomes = Mutex::new(vec![Outcome::NotAsked; agents.len()]);
        let set = |at: usize, outcome: Outcome| {
            outcomes.lock().expect("refresh outcome lock")[at] = outcome;
        };
        let asks = futures_util::stream::iter(agents.iter().cloned().enumerate())
            .map(|(at, (_, agent))| {
                let set = &set;
                async move {
                    if Instant::now() >= deadline {
                        return;
                    }
                    set(at, Outcome::TimedOut);
                    let limit = deadline.min(Instant::now() + per_vehicle);
                    let call = self.agents.capabilities(agent);
                    if let Ok(answer) = tokio::time::timeout_at(limit, call).await {
                        set(
                            at,
                            Outcome::Answered {
                                answer,
                                at_ms: wall_ms(),
                                at: Instant::now(),
                            },
                        );
                    }
                }
            })
            .buffer_unordered(MAX_ASKS_AT_ONCE)
            .for_each(|()| async {});
        let _ = tokio::time::timeout_at(deadline, asks).await;
        outcomes.into_inner().expect("refresh outcome lock")
    }

    /// Asks the companions of the registered vehicles `wanted` picks, then reads every
    /// registered vehicle. Each row carries how its ask went: `None` for a vehicle with no
    /// companion, and for one not wanted.
    pub(crate) async fn refresh_where(
        &self,
        wanted: impl Fn(u8) -> bool,
        per_vehicle: Duration,
        overall: Duration,
    ) -> Vec<(Registered, Option<Asked>)> {
        let registered = self.registered();
        let agents: Vec<(usize, PairedAgent)> = registered
            .iter()
            .enumerate()
            .filter(|(_, registered)| wanted(registered.vehicle.sysid))
            .filter_map(|(at, registered)| {
                registered
                    .companion
                    .as_ref()
                    .map(|(_, agent)| (at, agent.clone()))
            })
            .collect();
        let outcomes = self.ask(&agents, per_vehicle, overall).await;
        let mut asked: Vec<Option<Asked>> = registered
            .iter()
            .map(|registered| match registered.vehicle.observed {
                Observed::NoCompanion => None,
                _ if !wanted(registered.vehicle.sysid) => None,
                _ => Some(Asked::Unreachable),
            })
            .collect();
        {
            let mut cache = self.cache.lock().expect("facts cache lock");
            for ((at, _), outcome) in agents.iter().zip(outcomes) {
                asked[*at] = Some(match outcome {
                    Outcome::NotAsked => Asked::NotAsked,
                    Outcome::TimedOut => Asked::TimedOut,
                    Outcome::Answered {
                        answer,
                        at_ms,
                        at: arrived,
                    } => match observed_from(&answer, at_ms) {
                        None => Asked::Unreachable,
                        Some(observed) => {
                            let (device_id, _) = registered[*at]
                                .companion
                                .as_ref()
                                .expect("only companions are asked");
                            cache.insert(
                                registered[*at].vehicle.sysid,
                                Cached {
                                    device_id: device_id.clone(),
                                    observed,
                                    software: software_from(&answer),
                                    at: arrived,
                                },
                            );
                            Asked::Reached
                        }
                    },
                });
            }
        }
        self.registered().into_iter().zip(asked).collect()
    }
}

impl VehicleFacts for RegistryFacts {
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
        let vehicles = self
            .registered()
            .into_iter()
            .map(|registered| registered.vehicle)
            .collect();
        Box::pin(async move { Ok(vehicles) })
    }

    fn refresh(
        &self,
        per_vehicle: Duration,
        overall: Duration,
    ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>> {
        Box::pin(async move {
            Ok(self
                .refresh_where(|_| true, per_vehicle, overall)
                .await
                .into_iter()
                .map(|(registered, asked)| (registered.vehicle, asked))
                .collect())
        })
    }
}

/// A certificate is trusted while a live Studio service token pins its fingerprint.
pub struct StudioSigners(pub Accounts);

impl RecordSigners for StudioSigners {
    fn trust(
        &self,
        fingerprint: CertificateFingerprint,
    ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>> {
        Box::pin(async move {
            match self.0.live_studio(&fingerprint.to_string()).await {
                Ok(Some(name)) => Ok(SignerTrust::Trusted { name }),
                Ok(None) => Ok(SignerTrust::Untrusted),
                Err(error) => {
                    tracing::error!(?error, "Studio pairings could not be read");
                    Err(PortUnavailable)
                }
            }
        })
    }
}

pub struct DeployJobs(pub Store);

impl ModelDeployments for DeployJobs {
    fn open_jobs(&self, sha256: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>> {
        Box::pin(async move {
            let jobs = fleet_deploy::open_jobs_with_artifact(&self.0, &sha256)
                .await
                .map_err(|error| {
                    tracing::error!(%error, "open deploy jobs could not be read");
                    PortUnavailable
                })?;
            Ok(jobs
                .into_iter()
                .map(|(job, rollout, sysid)| OpenJob {
                    job_id: job.as_str().to_owned(),
                    rollout_id: rollout.as_str().to_owned(),
                    sysid: sysid.get(),
                })
                .collect())
        })
    }
}

/// The capability cache the model registry fills and the deploy wizard reads.
pub fn registry_facts(registry: Registry, agent: FleetAgent) -> Arc<RegistryFacts> {
    Arc::new(RegistryFacts::new(
        registry,
        Arc::new(AgentCapabilities(agent)),
    ))
}

pub fn ports(facts: Arc<RegistryFacts>, accounts: Accounts, store: Store) -> Ports {
    Ports {
        facts,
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
pub(crate) mod tests;
