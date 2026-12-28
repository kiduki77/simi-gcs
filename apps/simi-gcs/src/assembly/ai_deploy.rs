//! AI model deploy (spec DEP-10, DEP-11, DEP-14): the `ai_model` and `ai_rollback` job kinds on
//! the deploy engine, the wizard's routes and the rollback route. The kinds reach each vehicle's
//! agent through its paired companion, the model kind asks the model registry's gate, and the
//! wizard judges vehicles from the registry and the capability reports the model registry
//! already cached.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use fleet_agent::collect_hub::HubTimings;
use fleet_agent::{FleetAgent, PairedAgent};
use fleet_deploy::ai_vehicles::{AiVehicleParts, AiVehiclePort, AiVehicles};
use fleet_deploy::kinds::ai_model::{
    AgentAccepted, AgentError, AgentFacts, AiDeployAgent, AiModelKind, AiRolloutParts, AiRollouts,
    ApprovalState, Compatibility, DeployJobStatus, DeployRequest, FactsUnavailable, ModelGate,
    ModelGateError, ModelPackage, ModelTarget, RolloutFacts, RolloutVehicle, agent_http,
};
use fleet_deploy::kinds::ai_rollback::{
    AiRollbackAgent, AiRollbackKind, AiRollbacks, RollbackRequest, RollbackVehicle,
    RollbackVehicles,
};
use fleet_deploy::{BoxFuture, Engine, JobKindSpec, Transfer, TransferTarget};
use fleet_models::{
    CompatibilityVerdict, FleetModels, GateError, Observed, Target, VehicleFacts, VehicleKind,
    judge,
};
use fleet_registry::Registry;
use ops_api::{ArmedGuard, Sysid};
use simi_store::Store;
use tokio::sync::watch;

use crate::assembly::ai_status::{self, NoAiFacts, RegistryAiVehicles};
use crate::assembly::deploy_feed::{VehicleAiBook, vehicle_ai_book};
use crate::assembly::detections::{AgentDetections, Detections};
use crate::assembly::models::RegistryFacts;

/// The pause between two reads of a vehicle's deploy job (design §6).
const POLL_EVERY: Duration = Duration::from_secs(2);

/// Each vehicle's agent, through its paired companion.
struct CompanionAgents {
    registry: Registry,
    agent: FleetAgent,
}

impl CompanionAgents {
    fn paired(&self, sysid: Sysid) -> Result<PairedAgent, AgentError> {
        let device = self
            .registry
            .paired_device(sysid)
            .ok_or(AgentError::Unreachable)?;
        PairedAgent::parse(&device.address, &device.public_key).ok_or(AgentError::Unreachable)
    }

    async fn post(
        &self,
        sysid: Sysid,
        path: &str,
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), AgentError> {
        let answer = self
            .agent
            .client(self.paired(sysid)?)
            .post_json(path, body)
            .await
            .map_err(|error| {
                tracing::debug!(%error, sysid = sysid.get(), "agent deploy request not answered");
                AgentError::Unreachable
            })?;
        Ok((answer.status(), answer.into_bytes()))
    }
}

impl AiDeployAgent for CompanionAgents {
    fn submit(
        &self,
        sysid: Sysid,
        request: DeployRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        Box::pin(async move {
            let body = agent_http::submit_body(&request);
            let (status, body) = self.post(sysid, agent_http::submit_path(), body).await?;
            agent_http::accepted(status, &body)
        })
    }

    fn jobs(
        &self,
        sysid: Sysid,
        workload: String,
    ) -> BoxFuture<'_, Result<Vec<DeployJobStatus>, AgentError>> {
        Box::pin(async move {
            let answer = self
                .agent
                .client(self.paired(sysid)?)
                .get(&agent_http::jobs_path(&workload))
                .await
                .map_err(|error| {
                    tracing::debug!(%error, sysid = sysid.get(), "agent deploy jobs not read");
                    AgentError::Unreachable
                })?;
            agent_http::jobs(answer.status(), answer.bytes())
        })
    }

    fn activate(
        &self,
        sysid: Sysid,
        job_id: String,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        Box::pin(async move {
            let (status, body) = self
                .post(sysid, &agent_http::activate_path(&job_id), Vec::new())
                .await?;
            agent_http::accepted(status, &body)
        })
    }

    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let (status, body) = self
                .post(sysid, &agent_http::cancel_path(&job_id), Vec::new())
                .await?;
            agent_http::canceled(status, &body)
        })
    }
}

impl AiRollbackAgent for CompanionAgents {
    fn rollback(
        &self,
        sysid: Sysid,
        request: RollbackRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        Box::pin(async move {
            let path = agent_http::rollback_path(&request.workload);
            let body = agent_http::rollback_body(&request);
            let (status, body) = self.post(sysid, &path, body).await?;
            agent_http::accepted(status, &body)
        })
    }
}

/// Registered vehicles for the rollback route, with the model slots their cached capability
/// reports name. Reads no vehicle.
struct RegistryRollbackVehicles {
    registry: Registry,
    facts: Option<Arc<RegistryFacts>>,
}

impl RollbackVehicles for RegistryRollbackVehicles {
    fn vehicle(&self, sysid: Sysid, workload: String) -> BoxFuture<'_, Option<RollbackVehicle>> {
        Box::pin(async move {
            if !self.registry.vehicles().contains_key(&sysid) {
                return None;
            }
            let paired = self
                .registry
                .paired_device(sysid)
                .and_then(|device| PairedAgent::parse(&device.address, &device.public_key));
            let known = match &self.facts {
                Some(facts) => facts.known().await.unwrap_or_default(),
                None => Vec::new(),
            };
            let vehicle = known
                .into_iter()
                .find(|vehicle| vehicle.sysid == sysid.get());
            let transfer = match vehicle.as_ref().map(|vehicle| vehicle.origin) {
                Some(VehicleKind::Sim) => TransferTarget::Sim {
                    host: paired
                        .as_ref()
                        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |agent| agent.address.ip()),
                },
                Some(VehicleKind::Real) | None => TransferTarget::Real,
            };
            let slots = vehicle.and_then(|vehicle| match vehicle.observed {
                Observed::Seen { report, .. } => report
                    .ai
                    .and_then(|ai| ai.workloads.get(&workload).map(|state| state.slots.clone())),
                _ => None,
            });
            Some(RollbackVehicle {
                sysid,
                transfer,
                paired: paired.is_some(),
                active: slots
                    .as_ref()
                    .and_then(|slots| slots.active.as_ref())
                    .map(|slot| slot.release_digest.clone()),
                previous: slots
                    .as_ref()
                    .and_then(|slots| slots.previous.as_ref())
                    .map(|slot| slot.release_digest.clone()),
            })
        })
    }
}

/// The rollback route and the stream's per-vehicle AI frames.
pub struct AiControl {
    pub rollbacks: AiRollbacks,
    pub vehicle_ai: watch::Receiver<VehicleAiBook>,
    /// Each vehicle's AI status, log tail and switch (DEP-16 to DEP-19).
    pub vehicles: AiVehicles,
    /// The detection stream with the video card's AI chip (OPS-23).
    pub detections: Detections,
}

/// The model registry's deploy gate.
struct RegistryGate {
    models: FleetModels,
}

fn gate_error(error: GateError) -> ModelGateError {
    match error {
        GateError::UnknownModel => ModelGateError::UnknownModel,
        GateError::ModelRevoked { .. } => ModelGateError::ModelRevoked,
        GateError::ModelArchived => ModelGateError::ModelArchived,
        GateError::ApprovalRequired => ModelGateError::ApprovalRequired,
        GateError::SignerTrustUnavailable => ModelGateError::SignerTrustUnavailable,
        GateError::StoreUnavailable | GateError::Storage => ModelGateError::Storage,
    }
}

impl ModelGate for RegistryGate {
    fn gate(
        &self,
        model_sha256: String,
        target: ModelTarget,
    ) -> BoxFuture<'_, Result<ApprovalState, ModelGateError>> {
        Box::pin(async move {
            let target = match target {
                ModelTarget::Real => Target::Real,
                ModelTarget::Sim => Target::Sim,
            };
            self.models
                .gate(&model_sha256, target)
                .await
                .map(|model| model.approval_state)
                .map_err(gate_error)
        })
    }

    fn package(
        &self,
        model_sha256: String,
    ) -> BoxFuture<'_, Result<Option<ModelPackage>, ModelGateError>> {
        Box::pin(async move {
            let model = self.models.get(&model_sha256).await.map_err(|error| {
                tracing::error!(?error, "model registry unreadable");
                ModelGateError::Storage
            })?;
            let Some(model) = model else {
                return Ok(None);
            };
            // The gate is the only way to a model's bytes. A sim target lets a model that still
            // waits for approval through, so the preview can show each vehicle's own verdict.
            let deployable = self
                .models
                .gate(&model_sha256, Target::Sim)
                .await
                .map_err(gate_error)?;
            Ok(Some(ModelPackage {
                format: model.format.as_str().to_owned(),
                path: deployable.path,
                size: deployable.size,
            }))
        })
    }
}

/// Registered vehicles with the capability reports the model registry cached, judged against
/// the model being previewed. Reads no vehicle.
struct RegistryRolloutFacts {
    registry: Registry,
    facts: Arc<RegistryFacts>,
    models: FleetModels,
}

fn compatibility(verdict: &CompatibilityVerdict) -> Compatibility {
    match verdict {
        CompatibilityVerdict::Active { .. } => Compatibility::Active,
        CompatibilityVerdict::Installed { .. }
        | CompatibilityVerdict::Available { .. }
        | CompatibilityVerdict::Unknown { .. } => Compatibility::Compatible,
        CompatibilityVerdict::BuildRequired { .. } => Compatibility::BuildRequired { est_s: None },
        CompatibilityVerdict::SetupRequired { .. } => Compatibility::Incompatible {
            verdict: "setup_required".to_owned(),
        },
        CompatibilityVerdict::Unavailable { .. } => Compatibility::Incompatible {
            verdict: "unavailable".to_owned(),
        },
    }
}

impl RolloutFacts for RegistryRolloutFacts {
    fn vehicles(
        &self,
        model_sha256: String,
    ) -> BoxFuture<'_, Result<Vec<RolloutVehicle>, FactsUnavailable>> {
        Box::pin(async move {
            let model = self.models.get(&model_sha256).await.map_err(|error| {
                tracing::error!(?error, "model registry unreadable");
                FactsUnavailable
            })?;
            let known = self.facts.known().await.map_err(|_| FactsUnavailable)?;
            Ok(known
                .into_iter()
                .filter_map(|vehicle| {
                    let sysid = Sysid::new(vehicle.sysid)?;
                    let paired = self
                        .registry
                        .paired_device(sysid)
                        .and_then(|device| PairedAgent::parse(&device.address, &device.public_key));
                    let transfer = match vehicle.origin {
                        VehicleKind::Real => TransferTarget::Real,
                        // A sim vehicle's companion runs on the sim PC its agent listens on.
                        VehicleKind::Sim => TransferTarget::Sim {
                            host: paired
                                .as_ref()
                                .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |agent| {
                                    agent.address.ip()
                                }),
                        },
                    };
                    let agent = match &vehicle.observed {
                        Observed::NoCompanion | Observed::Never => AgentFacts::Never,
                        Observed::AgentTooOld { .. } => AgentFacts::TooOld,
                        Observed::Unreadable { .. } => AgentFacts::Unreadable,
                        Observed::Seen { report, .. } => AgentFacts::Seen {
                            report: Box::new(report.clone()),
                            compatibility: model
                                .as_ref()
                                .map_or(Compatibility::Compatible, |model| {
                                    compatibility(&judge(model, &vehicle.observed).verdict)
                                }),
                        },
                    };
                    Some(RolloutVehicle {
                        sysid,
                        name: vehicle.name,
                        transfer,
                        paired: paired.is_some(),
                        agent,
                    })
                })
                .collect())
        })
    }
}

/// Facts for a GCS that serves no request, such as when it writes its OpenAPI document.
struct NoFacts;

impl RolloutFacts for NoFacts {
    fn vehicles(&self, _: String) -> BoxFuture<'_, Result<Vec<RolloutVehicle>, FactsUnavailable>> {
        Box::pin(async { Err(FactsUnavailable) })
    }
}

/// What the `ai_model` kind and the wizard share.
#[derive(Clone)]
pub struct AiDeploy {
    registry: Registry,
    models: FleetModels,
    gate: Arc<RegistryGate>,
    facts: Option<Arc<RegistryFacts>>,
    releases: PathBuf,
}

impl AiDeploy {
    /// `var` is the GCS's `var/`. `facts` is the cache the model registry fills; `None` serves no
    /// preview.
    pub fn new(
        registry: Registry,
        models: FleetModels,
        facts: Option<Arc<RegistryFacts>>,
        var: &std::path::Path,
    ) -> AiDeploy {
        AiDeploy {
            gate: Arc::new(RegistryGate {
                models: models.clone(),
            }),
            registry,
            models,
            facts,
            releases: var.join("deploy-releases"),
        }
    }

    /// The `ai_model` and `ai_rollback` job kinds for the deploy engine.
    pub fn kinds(&self, agent: FleetAgent) -> Vec<Arc<dyn JobKindSpec>> {
        let agents = Arc::new(CompanionAgents {
            registry: self.registry.clone(),
            agent,
        });
        vec![
            Arc::new(AiModelKind::new(
                agents.clone(),
                self.gate.clone(),
                POLL_EVERY,
            )),
            Arc::new(AiRollbackKind::new(agents.clone(), agents, POLL_EVERY)),
        ]
    }

    /// The rollback route on `engine`, which runs [`Self::kinds`], each vehicle's AI frame from
    /// its deploy book, each vehicle's AI status with its poller, and the detection stream.
    /// Without the capability cache no vehicle has frames, slots or a status.
    pub fn control(
        &self,
        engine: Engine,
        store: Store,
        guard: ArmedGuard,
        agent: FleetAgent,
    ) -> AiControl {
        let vehicle_ai = match &self.facts {
            Some(facts) => vehicle_ai_book(engine.subscribe(), facts.clone()),
            None => watch::channel(VehicleAiBook::default()).1,
        };
        // The poller keeps its own cache: a report it caught mid-deploy must not reach the rollout
        // preview, which reads the model registry's cache without asking again.
        let port: Arc<dyn AiVehiclePort> = match &self.facts {
            Some(_) => Arc::new(RegistryAiVehicles {
                facts: crate::assembly::models::registry_facts(
                    self.registry.clone(),
                    agent.clone(),
                ),
                registry: self.registry.clone(),
                agent: agent.clone(),
            }),
            None => Arc::new(NoAiFacts),
        };
        let vehicles = AiVehicles::new(AiVehicleParts {
            store,
            guard: guard.clone(),
            port,
        });
        if self.facts.is_some() {
            ai_status::start_poller(vehicles.clone());
        }
        let detections = Detections::new(
            Arc::new(AgentDetections {
                registry: self.registry.clone(),
                agent,
            }),
            Arc::new(vehicles.clone()),
            HubTimings::default(),
        );
        AiControl {
            rollbacks: AiRollbacks::new(
                engine,
                Arc::new(RegistryRollbackVehicles {
                    registry: self.registry.clone(),
                    facts: self.facts.clone(),
                }),
                guard,
            ),
            vehicle_ai,
            vehicles,
            detections,
        }
    }

    /// The wizard's routes on `engine`, which runs [`Self::kinds`].
    pub fn rollouts(
        &self,
        store: Store,
        engine: Engine,
        guard: ArmedGuard,
        transfer: Transfer,
    ) -> AiRollouts {
        let facts: Arc<dyn RolloutFacts> = match &self.facts {
            Some(facts) => Arc::new(RegistryRolloutFacts {
                registry: self.registry.clone(),
                facts: facts.clone(),
                models: self.models.clone(),
            }),
            None => Arc::new(NoFacts),
        };
        AiRollouts::new(AiRolloutParts {
            store,
            engine,
            guard,
            transfer,
            facts,
            models: self.gate.clone(),
            releases: self.releases.clone(),
        })
    }
}
