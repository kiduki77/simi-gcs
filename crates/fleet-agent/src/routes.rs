use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use crate::FleetAgent;
use crate::diagnostics::{Diagnostics, read_diagnostics};
use crate::probe::{AgentIdentity, ProbeError, parse_address, probe_each, resolve};

/// `POST /probe`, for `/api/fleet/v1`.
pub(crate) fn fleet_routes(agent: FleetAgent) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(probe_address),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("read only"),
                // It opens connections to any address it is given.
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(agent)
}

/// `GET /vehicles/{sysid}/diagnostics`, for `/api/ops/v1`.
pub(crate) fn ops_routes(agent: FleetAgent) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(vehicle_diagnostics),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(agent)
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ProbeRequest {
    /// `host`, `host:port`, or an IP address. The port defaults to 8765.
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProbeReport {
    /// The address asked, after name resolution.
    pub address: String,
    pub result: ProbeResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProbeResult {
    Agent(AgentIdentity),
    Failed { error: ProbeError },
}

/// Asks whatever answers at an address whether it is a drone agent, before pairing. A failed probe
/// is a result, not an error: its kind says what to fix.
#[utoipa::path(post, path = "/probe", request_body = ProbeRequest,
    responses((status = 200, body = ProbeReport)))]
async fn probe_address(
    Json(request): Json<ProbeRequest>,
) -> Result<Json<ProbeReport>, FleetAgentError> {
    let (host, port) =
        parse_address(request.address.trim()).ok_or(FleetAgentError::InvalidAddress)?;
    let (address, result) = match probe_each(resolve(&host, port).await).await {
        Some((address, result)) => (address.to_string(), result),
        None => (format!("{host}:{port}"), Err(ProbeError::Unreachable)),
    };
    let result = match result {
        Ok(identity) => ProbeResult::Agent(identity),
        Err(error) => ProbeResult::Failed { error },
    };
    Ok(Json(ProbeReport { address, result }))
}

/// The paired companion agent's health as it observes it, apart from what it declares it can do.
#[utoipa::path(get, path = "/vehicles/{sysid}/diagnostics",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = Diagnostics)))]
async fn vehicle_diagnostics(
    State(agent): State<FleetAgent>,
    Path(sysid): Path<u8>,
) -> Result<Json<Diagnostics>, FleetAgentError> {
    let not_paired = FleetAgentError::DeviceNotPaired { sysid };
    let id = Sysid::new(sysid).ok_or(not_paired)?;
    let paired = agent.agents.paired_agent(id).await.ok_or(not_paired)?;
    Ok(Json(read_diagnostics(&agent.client(paired)).await))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetAgentError {
    /// No device is paired for this sysid, so there is no agent to ask.
    DeviceNotPaired { sysid: u8 },
    /// The probe address is not a host, `host:port`, or IP address.
    InvalidAddress,
}

impl DomainError for FleetAgentError {
    fn code(&self) -> &'static str {
        match self {
            Self::DeviceNotPaired { .. } => "device_not_paired",
            Self::InvalidAddress => "invalid_address",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::DeviceNotPaired { .. } => StatusCode::CONFLICT,
            Self::InvalidAddress => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Self::DeviceNotPaired { sysid } = self {
            params.insert("sysid".to_owned(), (*sysid).into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &["vehicle_diagnostics_diagnostics_device_not_paired"]
    }
}

impl IntoResponse for FleetAgentError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
