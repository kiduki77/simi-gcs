//! Diagnosing an agent by address before it is paired (`routers/vehicle_enrollment.py` probe).
//!
//! No key is known yet, so the probe goes through the single unpinned path there is:
//! [`first_contact::read_identity`], which reads `GET /api/v1/identity` and nothing else. The answer
//! says whether something at the address is a drone agent that proves the key it names, and whether
//! this GCS reads its identity document.

use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};
use simi_identity::PinRefusal;
use simi_identity::first_contact::{self, FirstContactError};
use utoipa::ToSchema;

use crate::client::refused_by_pin;

/// The port `dxsky_agent` listens on unless told otherwise.
pub const DEFAULT_AGENT_PORT: u16 = 8765;
/// The identity document version this GCS reads. A newer agent may say things this GCS would misread.
pub const IDENTITY_SCHEMA_VERSION: u32 = 1;

/// What a drone agent says about itself before pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AgentIdentity {
    pub device_id: String,
    /// The Ed25519 key its TLS handshake proved, in base64url. Pairing pins this key.
    pub public_key: String,
    /// Paired with some GCS, not necessarily this one.
    pub paired: bool,
    /// `dxsky pair` is running on the drone, so a pairing code can be entered now.
    pub pairing_open: bool,
    /// Told only while a pairing offer is open.
    pub agent_version: Option<String>,
}

/// Why the address did not answer as a drone agent this GCS can talk to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeError {
    /// No connection, no answer in time, or the name does not resolve.
    Unreachable,
    /// The server named or presented a key it did not prove: a relay or an impostor.
    TlsPinMismatch,
    /// Something answered, but not as a drone agent.
    NotAnAgent,
    /// The agent's identity document is a version this GCS does not read.
    ContractIncompatible { agent: u32, gcs: u32 },
}

/// Reads the identity of the agent at `address`.
pub async fn probe(address: SocketAddr) -> Result<AgentIdentity, ProbeError> {
    let read = tokio::task::spawn_blocking(move || first_contact::read_identity(address))
        .await
        .map_err(|join| {
            tracing::error!(%address, error = %join, "probe of an unpaired device failed");
            ProbeError::NotAnAgent
        })?;
    let identity = read.map_err(|error| {
        tracing::info!(%address, %error, "probe found no agent");
        ProbeError::of(&error)
    })?;
    if let Some(agent) = identity.schema_version
        && agent > IDENTITY_SCHEMA_VERSION
    {
        return Err(ProbeError::ContractIncompatible {
            agent,
            gcs: IDENTITY_SCHEMA_VERSION,
        });
    }
    Ok(AgentIdentity {
        device_id: identity.device.device_id().to_owned(),
        public_key: identity.device.public_key(),
        paired: identity.paired,
        pairing_open: identity.pairing_open,
        agent_version: identity.agent_version,
    })
}

impl ProbeError {
    pub(crate) fn of(error: &FirstContactError) -> Self {
        match error {
            FirstContactError::Io(_) => Self::Unreachable,
            FirstContactError::NotTheTlsKey => Self::TlsPinMismatch,
            // A certificate without an Ed25519 key is some other TLS server.
            FirstContactError::Tls(tls) if PinRefusal::of(tls).is_some() => Self::NotAnAgent,
            FirstContactError::Tls(tls) if refused_by_pin(tls) => Self::TlsPinMismatch,
            FirstContactError::Tls(_)
            | FirstContactError::Http(_)
            | FirstContactError::Status(_)
            | FirstContactError::Document(_) => Self::NotAnAgent,
        }
    }
}

/// An address as an admin types it: `host`, `host:port`, an IP address, or `[v6]:port`. The port
/// defaults to [`DEFAULT_AGENT_PORT`]. `None` when it is none of these.
pub fn parse_address(text: &str) -> Option<(String, u16)> {
    if let Ok(address) = text.parse::<SocketAddr>() {
        return Some((address.ip().to_string(), address.port()));
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some((ip.to_string(), DEFAULT_AGENT_PORT));
    }
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok().filter(|&port| port != 0)?),
        None => (text, DEFAULT_AGENT_PORT),
    };
    let hostname = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    hostname.then(|| (host.to_owned(), port))
}

/// Every address `host` resolves to, in resolver order. Empty when it does not resolve.
pub async fn resolve(host: &str, port: u16) -> Vec<SocketAddr> {
    tokio::net::lookup_host((host, port))
        .await
        .map(Iterator::collect)
        .unwrap_or_default()
}

/// Probes each address in turn and reports the first one something answers at. When nothing answers
/// anywhere, the first address is reported. `None` when there is no address.
pub async fn probe_each(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> Option<(SocketAddr, Result<AgentIdentity, ProbeError>)> {
    let mut first = None;
    for address in addresses {
        let result = probe(address).await;
        if result != Err(ProbeError::Unreachable) {
            return Some((address, result));
        }
        first.get_or_insert((address, result));
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_as_admins_type_them() {
        let cases = [
            ("192.0.2.7", Some(("192.0.2.7", 8765))),
            ("192.0.2.7:18765", Some(("192.0.2.7", 18765))),
            ("[::1]:9000", Some(("::1", 9000))),
            ("::1", Some(("::1", 8765))),
            ("drone-1.local", Some(("drone-1.local", 8765))),
            ("drone-1.local:80", Some(("drone-1.local", 80))),
            ("", None),
            ("drone:0", None),
            ("drone:port", None),
            ("http://drone", None),
            ("drone 1", None),
        ];
        for (text, expected) in cases {
            let expected = expected.map(|(host, port)| (host.to_owned(), port));
            assert_eq!(parse_address(text), expected, "{text:?}");
        }
    }
}
