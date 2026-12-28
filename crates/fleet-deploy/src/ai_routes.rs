//! `/api/fleet/v1/ai/status`, `/vehicles/{sysid}/ai` with its log tail, and the AI switch
//! `/vehicles/{sysid}/ai/enable|disable` (DEP-16 to DEP-19).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ops_api::Sysid;
use serde::Deserialize;
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes, record_audit,
};
use utoipa::{IntoParams, ToSchema};

use crate::ai_status::DEFAULT_WORKLOAD;
use crate::ai_vehicles::{
    AiControlView, AiLogs, AiSwitch, AiVehicleError, AiVehicles, FleetAiStatusPage, VehicleAiView,
};
use crate::routes::{AUDITED_IN_TRANSACTION, audit_by};

const ENABLE: EventKind = EventKind::setting("fleet.ai.enable");
const DISABLE: EventKind = EventKind::setting("fleet.ai.disable");

pub fn routes(vehicles: AiVehicles) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    let switch = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited(AUDITED_IN_TRANSACTION),
        assistant: AssistantClass::Proposal,
    };
    Routes::new()
        .route(simi_http::handler!(ai_status), read)
        .route(simi_http::handler!(vehicle_ai), read)
        .route(simi_http::handler!(vehicle_ai_logs), read)
        .route(simi_http::handler!(enable_ai), switch)
        .route(simi_http::handler!(disable_ai), switch)
        .with_state(vehicles)
}

impl DomainError for AiVehicleError {
    fn code(&self) -> &'static str {
        match self {
            Self::UnknownVehicle => "unknown_vehicle",
            Self::NotPaired => "not_paired",
            Self::AgentTooOld => "agent_too_old",
            Self::AgentUnreachable => "agent_unreachable",
            Self::AgentTimeout => "agent_timeout",
            Self::AgentRefused { .. } => "agent_refused",
            Self::InvalidReason => "invalid_control_request",
            Self::InvalidLogsRequest => "invalid_logs_request",
            Self::FactsUnavailable => "vehicle_facts_unavailable",
            Self::Storage => "deploy_storage_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::UnknownVehicle => StatusCode::NOT_FOUND,
            Self::NotPaired | Self::AgentTooOld => StatusCode::CONFLICT,
            Self::AgentUnreachable | Self::AgentRefused { .. } => StatusCode::BAD_GATEWAY,
            Self::AgentTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::InvalidReason | Self::InvalidLogsRequest => StatusCode::UNPROCESSABLE_ENTITY,
            Self::FactsUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        if let Self::AgentRefused { code: Some(code) } = self {
            params.insert("agent_code".to_owned(), serde_json::json!(code));
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_fleet_status_agent_too_old",
            "ai_fleet_status_agent_unreachable",
            "ai_fleet_status_check_sysid_unknown_vehicle",
            "ai_fleet_status_invalid_control_request",
            "ai_fleet_status_not_paired",
            "ai_fleet_status_unknown_vehicle",
            "vehicle_ai_control_set_enabled_invalid_control_request",
            "vehicle_ai_control_set_enabled_not_paired",
            "vehicle_ai_control_set_enabled_timeout",
            "ai_deploy_agent_response_forged",
            "ai_deploy_agent_too_old",
            "ai_deploy_agent_unreachable",
            "ai_deploy_rollback_unknown_vehicle",
            "ai_fleet_status_storage_unavailable",
            "ai_deployment_service_after_command_agent_rejected",
            "ai_deployment_service_rollback_agent_rejected",
            "ai_deployment_service_rollback_not_paired",
            "ai_deployment_service_rollback_unknown_workload",
            "ai_models_get_vehicle_ai_no_ai_observation",
            "ai_models_get_vehicle_ai_unknown_vehicle",
            "http_companion_provisioning_ai_logs_companion_unreachable",
            "http_companion_provisioning_ai_logs_companion_unreachable_2",
            "http_companion_provisioning_set_ai_enabled_companion_unreachable",
            "http_companion_provisioning_set_ai_enabled_companion_unreachable_2",
        ]
    }
}

fn sysid_of(sysid: u8) -> Result<Sysid, ApiError> {
    Sysid::new(sysid).ok_or_else(|| AiVehicleError::UnknownVehicle.into())
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct WorkloadQuery {
    /// `camera.detection` when absent.
    workload: Option<String>,
}

/// Every registered vehicle's AI status for one workload, most urgent first, with the counts per
/// group the sidebar shows. Reads the reports the GCS polls every 10 s; it asks no vehicle.
#[utoipa::path(get, path = "/ai/status", params(WorkloadQuery),
    responses((status = 200, body = FleetAiStatusPage)))]
async fn ai_status(
    State(vehicles): State<AiVehicles>,
    Query(query): Query<WorkloadQuery>,
) -> Result<Json<FleetAiStatusPage>, ApiError> {
    let workload = query
        .workload
        .unwrap_or_else(|| DEFAULT_WORKLOAD.to_owned());
    Ok(Json(vehicles.fleet(&workload).await?))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct VehicleAiQuery {
    /// `camera.detection` when absent.
    workload: Option<String>,
    /// Ask the vehicle's agent now, at most 3 s, and say how that went in `refreshed`.
    #[serde(default)]
    refresh: bool,
}

/// One vehicle's AI: its status and why, the report it was judged from, the operator's switch,
/// and its newest jobs, all read at one moment.
#[utoipa::path(get, path = "/vehicles/{sysid}/ai",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), VehicleAiQuery),
    responses((status = 200, body = VehicleAiView)))]
async fn vehicle_ai(
    State(vehicles): State<AiVehicles>,
    Path(sysid): Path<u8>,
    Query(query): Query<VehicleAiQuery>,
) -> Result<Json<VehicleAiView>, ApiError> {
    let workload = query
        .workload
        .unwrap_or_else(|| DEFAULT_WORKLOAD.to_owned());
    Ok(Json(
        vehicles
            .vehicle(sysid_of(sysid)?, &workload, query.refresh)
            .await?,
    ))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct LogsQuery {
    /// `camera.detection` when absent.
    workload: Option<String>,
    /// 1 to 500, 200 when absent.
    #[param(minimum = 1, maximum = 500)]
    lines: Option<u16>,
}

/// The last lines of the vehicle's AI runtime log, from its agent. 409 `agent_too_old` when the
/// agent does not offer logs; 502 `agent_unreachable` or 504 `agent_timeout` when it does not
/// answer within 5 s.
#[utoipa::path(get, path = "/vehicles/{sysid}/ai/logs",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), LogsQuery),
    responses((status = 200, body = AiLogs)))]
async fn vehicle_ai_logs(
    State(vehicles): State<AiVehicles>,
    Path(sysid): Path<u8>,
    Query(query): Query<LogsQuery>,
) -> Result<Json<AiLogs>, ApiError> {
    let workload = query
        .workload
        .unwrap_or_else(|| DEFAULT_WORKLOAD.to_owned());
    let lines = query.lines.unwrap_or(simi_wire::ai::AI_LOGS_DEFAULT_LINES);
    Ok(Json(
        vehicles.logs(sysid_of(sysid)?, workload, lines).await?,
    ))
}

/// Why the operator switches AI. Allowed in flight: it stops or starts inference only.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AiSwitchRequest {
    /// At most 200 characters once trimmed, without line breaks.
    pub reason: Option<String>,
    /// `camera.detection` when absent.
    pub workload: Option<String>,
}

async fn switch(
    actor: Actor,
    vehicles: AiVehicles,
    sysid: u8,
    request: AiSwitchRequest,
    enabled: bool,
) -> Result<Json<AiControlView>, ApiError> {
    let sysid = sysid_of(sysid)?;
    let (actor_id, actor_name) = match &actor {
        Actor::User { id, username, .. } => (format!("user-{id}"), username.clone()),
        Actor::Service { name, .. } => (format!("service-{name}"), name.clone()),
    };
    let actor_id = actor_id.chars().take(simi_wire::ai::ACTOR_ID_MAX).collect();
    let action = if enabled { "enable" } else { "disable" };
    let by = audit_by(actor, &format!("/vehicles/{}/ai/{action}", sysid.get()));
    let kind = if enabled { ENABLE } else { DISABLE };
    let switch = AiSwitch {
        sysid,
        workload: request
            .workload
            .unwrap_or_else(|| DEFAULT_WORKLOAD.to_owned()),
        enabled,
        reason: request.reason,
        actor_id,
        actor_name,
    };
    let view = vehicles
        .set_enabled(switch, move |tx, params| {
            record_audit(tx, &by.actor, kind, &by.target, params)
        })
        .await?;
    Ok(Json(view))
}

/// Turns the vehicle's onboard inference on. The answer says whether the vehicle took it
/// (`delivery_state`) and whether its environment still forces AI off (`forced_by_env`). A
/// vehicle not reached keeps the record with `delivery_state: failed`.
#[utoipa::path(post, path = "/vehicles/{sysid}/ai/enable",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = AiSwitchRequest,
    responses((status = 200, body = AiControlView)))]
async fn enable_ai(
    actor: Actor,
    State(vehicles): State<AiVehicles>,
    Path(sysid): Path<u8>,
    Json(request): Json<AiSwitchRequest>,
) -> Result<Json<AiControlView>, ApiError> {
    switch(actor, vehicles, sysid, request, true).await
}

/// Turns the vehicle's onboard inference off, in flight too. As enable otherwise.
#[utoipa::path(post, path = "/vehicles/{sysid}/ai/disable",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = AiSwitchRequest,
    responses((status = 200, body = AiControlView)))]
async fn disable_ai(
    actor: Actor,
    State(vehicles): State<AiVehicles>,
    Path(sysid): Path<u8>,
    Json(request): Json<AiSwitchRequest>,
) -> Result<Json<AiControlView>, ApiError> {
    switch(actor, vehicles, sysid, request, false).await
}

impl AiVehicles {
    pub fn routes(&self) -> Routes {
        routes(self.clone())
    }
}
