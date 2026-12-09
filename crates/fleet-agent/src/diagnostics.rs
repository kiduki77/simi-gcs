//! A paired agent's own account of itself (`adapters/http_vehicle_diagnostics.py`): what it observes
//! (`GET /api/v1/health`) apart from what it declares it can do (`GET /api/v1/capabilities`). Both are
//! signed requests with verified responses. A read that fails carries a closed reason and never the
//! device's text.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_wire::signing::VerifiedBody;
use utoipa::ToSchema;

use crate::client::{AgentClient, AgentError};

pub const HEALTH_PATH: &str = "/api/v1/health";
pub const CAPABILITIES_PATH: &str = "/api/v1/capabilities";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Diagnostics {
    pub device_id: String,
    /// When the GCS asked, in Unix milliseconds.
    pub observed_at_unix_ms: u64,
    pub health: HealthReading,
    pub declarations: DeclarationsReading,
}

/// Observed values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HealthReading {
    Observed { report: AgentHealth },
    Unavailable { reason: ReadFailure },
}

/// Declared values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeclarationsReading {
    Declared { declarations: Declarations },
    Unavailable { reason: ReadFailure },
}

/// Why one read gave nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ReadFailure {
    Unreachable,
    /// The server at the paired address did not prove the paired key.
    TlsPinMismatch,
    /// The answer was not signed by the paired key.
    ResponseSignatureInvalid,
    /// The agent answered with this status, signed.
    Refused {
        status: u16,
    },
    /// The answer was signed but is not the document this GCS reads.
    Unreadable,
}

/// `dxsky_agent.models.HealthReport`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AgentHealth {
    /// The worst subsystem status.
    pub status: HealthStatus,
    pub agent_version: String,
    pub disk: DiskHealth,
    pub services: Vec<ServiceHealth>,
    #[serde(default)]
    pub subsystems: Vec<SubsystemHealth>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    Degraded,
    Failed,
    Unknown,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DiskHealth {
    pub sortie_root: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub floor_bytes: u64,
    /// False means the next flight will not be recorded.
    pub accepting_sorties: bool,
    pub sorties: u64,
    pub unreleased_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServiceHealth {
    pub unit: String,
    pub active: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SubsystemHealth {
    pub name: String,
    pub status: HealthStatus,
    pub reason: String,
    /// The subsystem this one waits on, which is the one at fault.
    pub blocked_by: Option<String>,
    /// Seconds since the unit last published. Null when it has not this boot.
    pub age_s: Option<f64>,
    /// What the unit published, as published.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub facts: Map<String, Value>,
}

/// `GET /api/v1/capabilities`: its headline fields, and the whole document as declared.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Declarations {
    pub agent_version: String,
    pub software_version: Option<String>,
    pub build_sha: Option<String>,
    /// Wire rule versions. Null from an agent older than the block.
    pub contracts: Option<BTreeMap<String, i64>>,
    #[schema(value_type = Object)]
    pub document: Value,
}

#[derive(Deserialize)]
struct Headline {
    agent_version: String,
    software_version: Option<String>,
    build_sha: Option<String>,
    contracts: Option<BTreeMap<String, i64>>,
}

/// Reads both documents at once. Never fails as a whole: each half says why it is missing.
pub async fn read_diagnostics(client: &AgentClient) -> Diagnostics {
    let observed_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default();
    let (health, capabilities) =
        tokio::join!(client.get(HEALTH_PATH), client.get(CAPABILITIES_PATH));
    let device_id = client.agent().device.device_id();
    let health = match read::<AgentHealth>(device_id, HEALTH_PATH, health) {
        Ok(report) => HealthReading::Observed { report },
        Err(reason) => HealthReading::Unavailable { reason },
    };
    let declarations = match read::<Value>(device_id, CAPABILITIES_PATH, capabilities)
        .and_then(|document| declarations(device_id, document))
    {
        Ok(declarations) => DeclarationsReading::Declared { declarations },
        Err(reason) => DeclarationsReading::Unavailable { reason },
    };
    Diagnostics {
        device_id: device_id.to_owned(),
        observed_at_unix_ms,
        health,
        declarations,
    }
}

fn read<T: DeserializeOwned>(
    device_id: &str,
    path: &str,
    response: Result<VerifiedBody, AgentError>,
) -> Result<T, ReadFailure> {
    let body = response.map_err(|error| {
        tracing::warn!(device_id, path, %error, "diagnostic read failed");
        match error {
            AgentError::Unreachable(_) => ReadFailure::Unreachable,
            AgentError::TlsPinMismatch(_) => ReadFailure::TlsPinMismatch,
            AgentError::ResponseSignatureInvalid(_) => ReadFailure::ResponseSignatureInvalid,
            AgentError::Tls(_)
            | AgentError::Protocol(_)
            | AgentError::Unsignable(_)
            | AgentError::ResponseTooLarge { .. } => ReadFailure::Unreadable,
        }
    })?;
    if body.status() != 200 {
        tracing::warn!(device_id, path, status = body.status(), "agent refused");
        return Err(ReadFailure::Refused {
            status: body.status(),
        });
    }
    body.json()
        .map_err(|error| unreadable(device_id, path, &error))
}

/// serde_json's message quotes the device's values, so only where and what kind of fault is logged.
fn unreadable(device_id: &str, path: &str, error: &serde_json::Error) -> ReadFailure {
    tracing::warn!(
        device_id,
        path,
        category = ?error.classify(),
        line = error.line(),
        column = error.column(),
        "agent document unreadable"
    );
    ReadFailure::Unreadable
}

fn declarations(device_id: &str, document: Value) -> Result<Declarations, ReadFailure> {
    let headline = Headline::deserialize(&document)
        .map_err(|error| unreadable(device_id, CAPABILITIES_PATH, &error))?;
    Ok(Declarations {
        agent_version: headline.agent_version,
        software_version: headline.software_version,
        build_sha: headline.build_sha,
        contracts: headline.contracts,
        document,
    })
}
