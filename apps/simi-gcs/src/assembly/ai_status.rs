//! The vehicle AI status's port (DEP-16 to DEP-19): registered vehicles with the capability reports
//! the model registry caches, and each paired agent's AI switch and log routes. The poller keeps
//! the reports fresh.

use std::sync::Arc;
use std::time::Duration;

use fleet_agent::{AgentError, FleetAgent, PairedAgent};
use fleet_deploy::BoxFuture;
use fleet_deploy::ai_vehicles::{
    AgentCallError, AiControlRequest, AiControlResponse, AiLogsQuery, AiLogsResponse, AiObserved,
    AiVehicle, AiVehiclePort, AiVehicles, Asked, POLL_EVERY, Refreshed, agent_http,
};
use fleet_deploy::kinds::ai_model::FactsUnavailable;
use fleet_models::Observed;
use fleet_registry::Registry;
use ops_api::Sysid;

use crate::assembly::models::RegistryFacts;

/// One agent's answer to a report ask.
const ASK_EACH: Duration = Duration::from_secs(3);
/// A poll of the whole fleet.
const ASK_ALL: Duration = Duration::from_secs(8);

pub struct RegistryAiVehicles {
    pub facts: Arc<RegistryFacts>,
    pub registry: Registry,
    pub agent: FleetAgent,
}

fn observed(observed: Observed) -> AiObserved {
    match observed {
        Observed::NoCompanion => AiObserved::NoCompanion,
        Observed::Never => AiObserved::Never,
        Observed::AgentTooOld { at_ms, age } => AiObserved::AgentTooOld { at_ms, age },
        Observed::Unreadable { at_ms, age } => AiObserved::Unreadable { at_ms, age },
        Observed::Seen { report, at_ms, age } => AiObserved::Seen { report, at_ms, age },
    }
}

fn asked(asked: fleet_models::Asked) -> Asked {
    match asked {
        fleet_models::Asked::Reached => Asked::Reached,
        fleet_models::Asked::Unreachable => Asked::Unreachable,
        fleet_models::Asked::TimedOut => Asked::TimedOut,
        fleet_models::Asked::NotAsked => Asked::NotAsked,
    }
}

fn vehicle(vehicle: fleet_models::VehicleAi) -> Option<AiVehicle> {
    Some(AiVehicle {
        sysid: Sysid::new(vehicle.sysid)?,
        name: vehicle.name,
        observed: observed(vehicle.observed),
    })
}

fn call_error(error: &AgentError) -> AgentCallError {
    match error {
        AgentError::Unreachable(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            AgentCallError::TimedOut
        }
        AgentError::Unreachable(_) => AgentCallError::Unreachable,
        _ => AgentCallError::Unreadable,
    }
}

impl RegistryAiVehicles {
    fn paired(&self, sysid: Sysid) -> Result<PairedAgent, AgentCallError> {
        let device = self
            .registry
            .paired_device(sysid)
            .ok_or(AgentCallError::NotPaired)?;
        PairedAgent::parse(&device.address, &device.public_key).ok_or(AgentCallError::NotPaired)
    }
}

impl AiVehiclePort for RegistryAiVehicles {
    fn vehicles(&self) -> BoxFuture<'_, Result<Vec<AiVehicle>, FactsUnavailable>> {
        let vehicles = self
            .facts
            .registered()
            .into_iter()
            .filter_map(|registered| vehicle(registered.vehicle))
            .collect();
        Box::pin(async move { Ok(vehicles) })
    }

    fn refresh(&self, only: Option<Sysid>) -> BoxFuture<'_, Result<Refreshed, FactsUnavailable>> {
        Box::pin(async move {
            let overall = if only.is_some() { ASK_EACH } else { ASK_ALL };
            Ok(self
                .facts
                .refresh_where(
                    |id| only.is_none_or(|only| only.get() == id),
                    ASK_EACH,
                    overall,
                )
                .await
                .into_iter()
                .filter_map(|(registered, outcome)| {
                    Some((vehicle(registered.vehicle)?, outcome.map(asked)))
                })
                .collect())
        })
    }

    fn set_enabled(
        &self,
        sysid: Sysid,
        workload: String,
        request: AiControlRequest,
    ) -> BoxFuture<'_, Result<AiControlResponse, AgentCallError>> {
        Box::pin(async move {
            let answer = self
                .agent
                .client(self.paired(sysid)?)
                .put_json(
                    &agent_http::control_path(&workload),
                    agent_http::control_body(&request),
                )
                .await
                .map_err(|error| call_error(&error))?;
            agent_http::control_answer(answer.status(), &answer.into_bytes())
        })
    }

    fn logs(
        &self,
        sysid: Sysid,
        query: AiLogsQuery,
    ) -> BoxFuture<'_, Result<AiLogsResponse, AgentCallError>> {
        Box::pin(async move {
            let answer = self
                .agent
                .client(self.paired(sysid)?)
                .get(&agent_http::logs_path(&query))
                .await
                .map_err(|error| call_error(&error))?;
            agent_http::logs_answer(answer.status(), &answer.into_bytes())
        })
    }
}

/// Serves no vehicle: there is no capability cache.
pub struct NoAiFacts;

impl AiVehiclePort for NoAiFacts {
    fn vehicles(&self) -> BoxFuture<'_, Result<Vec<AiVehicle>, FactsUnavailable>> {
        Box::pin(async { Err(FactsUnavailable) })
    }

    fn refresh(&self, _: Option<Sysid>) -> BoxFuture<'_, Result<Refreshed, FactsUnavailable>> {
        Box::pin(async { Err(FactsUnavailable) })
    }

    fn set_enabled(
        &self,
        _: Sysid,
        _: String,
        _: AiControlRequest,
    ) -> BoxFuture<'_, Result<AiControlResponse, AgentCallError>> {
        Box::pin(async { Err(AgentCallError::NotPaired) })
    }

    fn logs(
        &self,
        _: Sysid,
        _: AiLogsQuery,
    ) -> BoxFuture<'_, Result<AiLogsResponse, AgentCallError>> {
        Box::pin(async { Err(AgentCallError::NotPaired) })
    }
}

/// Asks every paired agent every [`POLL_EVERY`] while the GCS runs.
pub fn start_poller(vehicles: AiVehicles) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(POLL_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            vehicles.poll_once().await;
        }
    });
}
