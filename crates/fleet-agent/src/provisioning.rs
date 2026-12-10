//! Companion provisioning over the paired agent's signed channel (spec FLT-26,
//! `fleet/adapters/http_companion_provisioning.py`, the drone's `routes/provisioning.py`).
//!
//! The agent declares what it can bring up: profile capabilities with the references of its
//! profiles, and services it may restart. The GCS checks an order against that declaration
//! before it asks, so its own list of words never goes stale. Secrets stay in the vehicle's
//! profiles; only references cross the wire.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::BlockReason;
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{ApiError, DomainError, Params};
use simi_wire::signing::VerifiedBody;
use utoipa::ToSchema;

use crate::client::{AgentClient, AgentError};

pub const CAPABILITIES_PATH: &str = "/api/v1/capabilities";
pub const PREVIEW_PATH: &str = "/api/v1/provisioning/preview";
pub const JOBS_PATH: &str = "/api/v1/provisioning/jobs";

/// What to bring up on one companion, in the agent's words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningRequest {
    /// A profile capability the agent offers to one of the profile references it lists for it.
    #[serde(default)]
    pub profile_refs: BTreeMap<String, String>,
    /// Services the agent offers to restart.
    #[serde(default)]
    pub services: Vec<String>,
}

/// What the agent offers, from its capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompanionOffer {
    pub agent_version: Option<String>,
    /// Each profile capability and the references of the profiles the vehicle holds for it.
    #[serde(default)]
    pub profile_refs: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub services: Vec<String>,
}

/// One change the agent plans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProvisioningChange {
    /// `service` or `network`.
    pub kind: String,
    pub capability: String,
    pub reference: String,
    pub summary: String,
}

/// The agent's dry run of a request, beside what it offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProvisioningPreview {
    pub sysid: u8,
    pub offered: CompanionOffer,
    /// The agent can run the request as it stands.
    pub ready: bool,
    pub changes: Vec<ProvisioningChange>,
    /// The agent's reasons it is not ready.
    pub errors: Vec<String>,
    pub reboot_required: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct AgentPreview {
    ready: bool,
    #[serde(default)]
    changes: Vec<ProvisioningChange>,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    reboot_required: bool,
}

/// A provisioning job as the agent reports it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentJob {
    pub job_id: String,
    /// `queued`, `running`, `succeeded` or `failed`.
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Why provisioning gave nothing usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisioningError {
    DeviceNotPaired {
        sysid: u8,
    },
    /// Appendix B: armed, armed state unknown, stale, or link lost.
    NotDisarmed {
        reason: BlockReason,
    },
    /// No connection, or no answer within the client timeout.
    CompanionUnreachable,
    /// The agent did not prove the paired key, or its answer was not signed by it.
    CompanionUnverified,
    /// The agent refused the request.
    CompanionRefused {
        status: u16,
        code: String,
    },
    /// The agent does not offer this profile capability, profile reference, or service.
    CapabilityMissing {
        capability: String,
    },
    /// The agent's answer does not read as one.
    CompanionUnreadable,
    /// The answer was over the size limit, so it was never read or checked against the key.
    CompanionAnswerTooLarge,
    /// The job id is not one the agent hands out.
    InvalidCompanionJob,
}

impl From<AgentError> for ProvisioningError {
    fn from(error: AgentError) -> Self {
        match error {
            AgentError::Unreachable(_) => Self::CompanionUnreachable,
            AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_) => {
                Self::CompanionUnverified
            }
            AgentError::ResponseTooLarge { .. } => Self::CompanionAnswerTooLarge,
            AgentError::Tls(_) | AgentError::Protocol(_) | AgentError::Unsignable(_) => {
                Self::CompanionUnreadable
            }
        }
    }
}

/// What the agent offers to bring up.
pub async fn offered(client: &AgentClient) -> Result<CompanionOffer, ProvisioningError> {
    read(&client.get(CAPABILITIES_PATH).await?)
}

/// Checks `request` against what the agent offers, then asks the agent for its dry run.
pub async fn preview(
    client: &AgentClient,
    sysid: u8,
    request: &ProvisioningRequest,
) -> Result<ProvisioningPreview, ProvisioningError> {
    let offered = offered(client).await?;
    check(&offered, request)?;
    let body = wire_request(sysid, &format!("simi-preview-{sysid}"), request);
    let preview: AgentPreview = read(&client.post_json(PREVIEW_PATH, body).await?)?;
    Ok(ProvisioningPreview {
        sysid,
        offered,
        ready: preview.ready,
        changes: preview.changes,
        errors: preview.errors,
        reboot_required: preview.reboot_required,
    })
}

/// Starts `request` as a job. The agent runs one job per `request_id` and answers the same job
/// when the same request comes again.
pub async fn start(
    client: &AgentClient,
    sysid: u8,
    request_id: &str,
    request: &ProvisioningRequest,
) -> Result<AgentJob, ProvisioningError> {
    check(&offered(client).await?, request)?;
    let body = wire_request(sysid, request_id, request);
    read(&client.post_json(JOBS_PATH, body).await?)
}

pub async fn job(client: &AgentClient, job_id: &str) -> Result<AgentJob, ProvisioningError> {
    if job_id.is_empty() || !job_id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(ProvisioningError::InvalidCompanionJob);
    }
    read(&client.get(&format!("{JOBS_PATH}/{job_id}")).await?)
}

fn check(offered: &CompanionOffer, request: &ProvisioningRequest) -> Result<(), ProvisioningError> {
    for (capability, reference) in &request.profile_refs {
        let held = offered
            .profile_refs
            .get(capability)
            .is_some_and(|refs| refs.contains(reference));
        if !held {
            return Err(ProvisioningError::CapabilityMissing {
                capability: capability.clone(),
            });
        }
    }
    match request
        .services
        .iter()
        .find(|service| !offered.services.contains(service))
    {
        Some(service) => Err(ProvisioningError::CapabilityMissing {
            capability: service.clone(),
        }),
        None => Ok(()),
    }
}

fn wire_request(sysid: u8, request_id: &str, request: &ProvisioningRequest) -> Vec<u8> {
    json!({
        "vehicle_id": sysid,
        "request_id": request_id,
        "profile_refs": request.profile_refs,
        "services": request.services,
    })
    .to_string()
    .into_bytes()
}

/// A `2xx` body as `T`. Any other status is the agent refusing, with its `detail` as the code
/// when that is one word.
fn read<T: for<'de> Deserialize<'de>>(answer: &VerifiedBody) -> Result<T, ProvisioningError> {
    let status = answer.status();
    if !(200..300).contains(&status) {
        #[derive(Deserialize)]
        struct Refusal {
            detail: Option<serde_json::Value>,
        }
        let word = answer
            .json::<Refusal>()
            .ok()
            .and_then(|refusal| refusal.detail)
            .and_then(|detail| detail.as_str().map(str::to_owned))
            .filter(|detail| {
                !detail.is_empty()
                    && detail
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            });
        return Err(ProvisioningError::CompanionRefused {
            status,
            code: word.unwrap_or_else(|| "companion_refused".to_owned()),
        });
    }
    answer
        .json()
        .map_err(|_| ProvisioningError::CompanionUnreadable)
}

impl DomainError for ProvisioningError {
    fn code(&self) -> &'static str {
        match self {
            Self::DeviceNotPaired { .. } => "device_not_paired",
            Self::NotDisarmed {
                reason: BlockReason::Armed,
            } => "vehicle_armed",
            Self::NotDisarmed { .. } => "telemetry_stale",
            Self::CompanionUnreachable => "companion_unreachable",
            Self::CompanionUnverified => "companion_unverified",
            Self::CompanionRefused { .. } => "companion_refused",
            Self::CapabilityMissing { .. } => "capability_missing",
            Self::CompanionUnreadable => "companion_unreadable",
            Self::CompanionAnswerTooLarge => "companion_answer_too_large",
            Self::InvalidCompanionJob => "invalid_companion_job",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::DeviceNotPaired { .. }
            | Self::NotDisarmed { .. }
            | Self::CapabilityMissing { .. }
            | Self::CompanionRefused { .. } => StatusCode::CONFLICT,
            Self::CompanionUnreachable => StatusCode::SERVICE_UNAVAILABLE,
            Self::CompanionUnverified
            | Self::CompanionUnreadable
            | Self::CompanionAnswerTooLarge => StatusCode::BAD_GATEWAY,
            Self::InvalidCompanionJob => StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    fn params(&self) -> Params {
        let params = match self {
            Self::DeviceNotPaired { sysid } => json!({ "sysid": sysid }),
            Self::NotDisarmed { reason } => json!({ "reason": reason.as_str() }),
            Self::CompanionRefused { status, code } => {
                json!({ "status": status, "agent_code": code })
            }
            Self::CapabilityMissing { capability } => json!({ "capability": capability }),
            Self::CompanionUnreachable
            | Self::CompanionUnverified
            | Self::CompanionUnreadable
            | Self::CompanionAnswerTooLarge
            | Self::InvalidCompanionJob => return Params::new(),
        };
        match params {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "companion_provisioning_agent_companion_agent_not_configured",
            "companion_provisioning_refuse_unless_disarmed_telemetry_stale",
            "companion_provisioning_refuse_unless_disarmed_vehicle_armed",
            "http_companion_provisioning_apply_companion_apply_failed",
            "http_companion_provisioning_job_status_companion_unreachable",
            "http_companion_provisioning_job_status_invalid_companion_job",
            "http_companion_provisioning_preview_companion_unreachable",
        ]
    }
}

impl IntoResponse for ProvisioningError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
