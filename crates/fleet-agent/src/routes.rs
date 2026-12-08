use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes,
};
use utoipa::ToSchema;

use crate::client::unix_now_ms;
use crate::diagnostics::{Diagnostics, read_diagnostics};
use crate::identity_alert::{AcknowledgeAlert, AlertCode, IdentityAlert, IdentityAlerts};
use crate::probe::{AgentIdentity, ProbeError, parse_address, probe_each, resolve};
use crate::{FleetAgent, PairedDevice};

const ACKNOWLEDGE_ALERT: EventKind = EventKind::setting("ops.identity_alert.ack");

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

/// `GET /vehicles/{sysid}/diagnostics` and the identity alert, for `/api/ops/v1`.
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
        .route(
            simi_http::handler!(identity_alert),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(acknowledge_identity_alert),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(ACKNOWLEDGE_ALERT),
                assistant: AssistantClass::Forbidden,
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
    let (_, paired) = paired_device(&agent, sysid).await?;
    Ok(Json(read_diagnostics(&agent.client(paired.agent)).await))
}

async fn paired_device(
    agent: &FleetAgent,
    sysid: u8,
) -> Result<(Sysid, PairedDevice), FleetAgentError> {
    let not_paired = FleetAgentError::DeviceNotPaired { sysid };
    let id = Sysid::new(sysid).ok_or(not_paired)?;
    let paired = agent.agents.paired_device(id).await.ok_or(not_paired)?;
    Ok((id, paired))
}

fn alerts_of(agent: &FleetAgent, sysid: u8, paired: &PairedDevice) -> IdentityAlerts {
    let device_id = paired.agent.device.device_id();
    let key_change = paired.key_change.as_ref().map(|change| IdentityAlert {
        code: AlertCode::EncryptionKeyChanged,
        first_seen_at: change.at,
        last_seen_at: change.at,
        epoch: Some(change.epoch),
        acknowledged: change.acknowledged.clone(),
    });
    IdentityAlerts {
        sysid,
        device_id: device_id.to_owned(),
        alerts: agent
            .alerts
            .alert(device_id)
            .into_iter()
            .chain(key_change)
            .collect(),
    }
}

/// What makes the paired device's identity doubtful now: a response signature that failed, or an
/// encryption key a re-pairing replaced. An empty list means neither.
#[utoipa::path(get, path = "/vehicles/{sysid}/identity-alert",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = IdentityAlerts)))]
async fn identity_alert(
    State(agent): State<FleetAgent>,
    Path(sysid): Path<u8>,
) -> Result<Json<IdentityAlerts>, FleetAgentError> {
    let (_, paired) = paired_device(&agent, sysid).await?;
    Ok(Json(alerts_of(&agent, sysid, &paired)))
}

/// Records that an admin saw the alert. The alert stays until its cause goes away, and nothing about
/// authentication changes: no key is pinned and no unverified response is trusted.
#[utoipa::path(post, path = "/vehicles/{sysid}/identity-alert/ack",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = AcknowledgeAlert,
    responses((status = 200, body = IdentityAlerts)))]
async fn acknowledge_identity_alert(
    actor: Actor,
    State(agent): State<FleetAgent>,
    Path(sysid): Path<u8>,
    Json(request): Json<AcknowledgeAlert>,
) -> Result<Json<IdentityAlerts>, FleetAgentError> {
    let (id, paired) = paired_device(&agent, sysid).await?;
    let by = match actor {
        Actor::User { username, .. } => username,
        Actor::Service { name, .. } => name,
    };
    let found = match request.code {
        AlertCode::ResponseAuthenticationFailed => agent
            .alerts
            .acknowledge(paired.agent.device.device_id(), &by, unix_now_ms())
            .is_some(),
        AlertCode::EncryptionKeyChanged => agent
            .agents
            .acknowledge_key_change(id, by)
            .await
            .map_err(|_| FleetAgentError::RegistryUnavailable)?,
    };
    if !found {
        return Err(FleetAgentError::NoIdentityAlert {
            sysid,
            code: request.code,
        });
    }
    let (_, paired) = paired_device(&agent, sysid).await?;
    Ok(Json(alerts_of(&agent, sysid, &paired)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetAgentError {
    /// No device is paired for this sysid, so there is no agent to ask.
    DeviceNotPaired {
        sysid: u8,
    },
    /// The probe address is not a host, `host:port`, or IP address.
    InvalidAddress,
    /// The paired device has no open alert with this code.
    NoIdentityAlert {
        sysid: u8,
        code: AlertCode,
    },
    RegistryUnavailable,
}

impl DomainError for FleetAgentError {
    fn code(&self) -> &'static str {
        match self {
            Self::DeviceNotPaired { .. } => "device_not_paired",
            Self::InvalidAddress => "invalid_address",
            Self::NoIdentityAlert { .. } => "no_identity_alert",
            Self::RegistryUnavailable => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::DeviceNotPaired { .. } | Self::NoIdentityAlert { .. } => StatusCode::CONFLICT,
            Self::InvalidAddress => StatusCode::UNPROCESSABLE_ENTITY,
            Self::RegistryUnavailable => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            Self::DeviceNotPaired { sysid } => {
                params.insert("sysid".to_owned(), (*sysid).into());
            }
            Self::NoIdentityAlert { sysid, code } => {
                params.insert("sysid".to_owned(), (*sysid).into());
                let code = serde_json::to_value(code).expect("a code serializes");
                params.insert("alert".to_owned(), code);
            }
            Self::InvalidAddress | Self::RegistryUnavailable => {}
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
