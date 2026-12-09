//! Pairing with a drone from the 10-character code its operator reads off it
//! (`adapters/http_device_pairing_client.py` claim).
//!
//! First contact names the key; the claim then goes over TLS pinned to that key. The claim path is
//! public, so the agent takes it whatever the request signature, and signs its answer because one was
//! sent. Nothing from the answer leaves this module unless [`Claim::verify_ack`] accepted it.

use std::net::SocketAddr;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;
use simi_identity::GcsIdentity;
use simi_identity::first_contact::{self, DeviceIdentity};
use simi_identity::pairing::{Claim, ClaimAck, PairingCode, PairingKey};
use simi_wire::signing::{DeviceKey, Nonce};

use crate::client::{AgentClient, AgentError, PairedAgent, unix_now};
use crate::probe::{IDENTITY_SCHEMA_VERSION, ProbeError};

pub const CLAIM_PATH: &str = "/api/v1/pairing/claim";
/// The claim document version this GCS writes and reads.
pub const CLAIM_SCHEMA_VERSION: u32 = 1;

/// A drone whose acknowledgement checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub agent: PairedAgent,
    /// The X25519 key the drone's identity key vouched for, in base64url.
    pub encryption_key: String,
    pub encryption_key_epoch: u64,
    /// The sysid the drone says it flies as. `None` when it declares none.
    pub declared_sysid: Option<u8>,
}

/// Why pairing did not happen. Nothing was stored in any case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairError {
    /// Not 10 Crockford base32 characters.
    InvalidCode,
    Unreachable,
    NotAnAgent,
    /// The agent at the address is a device other than the one asked for.
    OtherDevice {
        found: String,
    },
    ContractIncompatible {
        agent: u32,
        gcs: u32,
    },
    /// `dxsky pair` is not running on the drone.
    NotOpen,
    /// The drone refused the claim.
    Refused(ClaimRefusal),
    /// The answer did not come from the device first contact saw, or did not prove the code: a
    /// relay or an impostor, not a typo.
    IdentityMismatch,
    /// The agent's acknowledgement carries no encryption key, so secrets cannot reach it.
    AgentTooOld,
}

/// What the drone said when it refused a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    /// The code did not match. `attempts_left` is what the offer still allows.
    WrongCode {
        attempts_left: Option<u32>,
    },
    Expired,
    /// Too many attempts. Try again after `retry_after_s`.
    Locked {
        retry_after_s: Option<u32>,
    },
    /// The drone has no encryption key; restarting its agent makes one.
    EncryptionKeyUnavailable,
    /// The drone's clock and this PC's are more than two minutes apart.
    ClockSkew,
    Other {
        status: u16,
    },
}

#[derive(Deserialize)]
struct Ack {
    schema_version: Option<u32>,
    device_id: String,
    device_public_key: String,
    sysid: Option<u8>,
    ack_mac: String,
    signature: String,
    encryption_key: Option<String>,
    encryption_key_epoch: Option<u64>,
    #[serde(default)]
    encryption_key_signature: String,
}

#[derive(Deserialize, Default)]
struct Refusal {
    #[serde(default)]
    detail: RefusalDetail,
}

#[derive(Deserialize, Default)]
struct RefusalDetail {
    code: Option<String>,
    attempts_left: Option<u32>,
    retry_after: Option<u32>,
}

/// Claims the agent at `address`, which must be `device_id`, with the operator's `code`.
pub(crate) async fn pair(
    gcs: &Arc<GcsIdentity>,
    address: SocketAddr,
    device_id: &str,
    code: &str,
) -> Result<Paired, PairError> {
    let code = PairingCode::parse(code).map_err(|_| PairError::InvalidCode)?;
    let identity = tokio::task::spawn_blocking(move || first_contact::read_identity(address))
        .await
        .map_err(|_| PairError::NotAnAgent)?
        .map_err(|error| {
            tracing::info!(%address, %error, "pairing found no agent");
            match ProbeError::of(&error) {
                ProbeError::Unreachable => PairError::Unreachable,
                ProbeError::TlsPinMismatch => PairError::IdentityMismatch,
                ProbeError::NotAnAgent | ProbeError::ContractIncompatible { .. } => {
                    PairError::NotAnAgent
                }
            }
        })?;
    let DeviceIdentity {
        device,
        pairing_salt,
        schema_version,
        ..
    } = identity;
    if device.device_id() != device_id {
        return Err(PairError::OtherDevice {
            found: device.device_id().to_owned(),
        });
    }
    if let Some(agent) = schema_version
        && agent > IDENTITY_SCHEMA_VERSION
    {
        return Err(PairError::ContractIncompatible {
            agent,
            gcs: IDENTITY_SCHEMA_VERSION,
        });
    }
    let salt = pairing_salt.ok_or(PairError::NotOpen)?;
    // scrypt takes tens of milliseconds and 32 MiB; off the async threads.
    let key = tokio::task::spawn_blocking(move || PairingKey::derive(&code, &salt))
        .await
        .map_err(|_| PairError::NotAnAgent)?;
    let claim = Claim::new(gcs, &key, &device, Nonce::generate(), unix_now());
    let body = json!({
        "schema_version": CLAIM_SCHEMA_VERSION,
        "device_id": claim.device_id,
        "gcs_id": claim.gcs_id,
        "gcs_public_key": claim.gcs_public_key,
        "nonce": claim.nonce.as_str(),
        "timestamp": claim.timestamp,
        "gcs_pop": claim.gcs_pop,
        "proof": claim.proof,
    });
    let agent = PairedAgent {
        address,
        device: device.clone(),
    };
    let pinned = AgentClient::new(Arc::clone(gcs), agent.clone());
    let answer = pinned
        .post_json(CLAIM_PATH, body.to_string().into_bytes())
        .await
        .map_err(|error| {
            tracing::warn!(%address, %error, "pairing claim failed");
            match error {
                AgentError::Unreachable(_) => PairError::Unreachable,
                AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_) => {
                    PairError::IdentityMismatch
                }
                AgentError::Tls(_)
                | AgentError::Protocol(_)
                | AgentError::Unsignable(_)
                | AgentError::ResponseTooLarge { .. } => PairError::NotAnAgent,
            }
        })?;
    if answer.status() != 200 {
        return Err(refusal(
            answer.status(),
            &answer.json::<Refusal>().unwrap_or_default(),
        ));
    }
    let ack: Ack = answer.json().map_err(|_| PairError::NotAnAgent)?;
    if let Some(agent) = ack.schema_version
        && agent > CLAIM_SCHEMA_VERSION
    {
        return Err(PairError::ContractIncompatible {
            agent,
            gcs: CLAIM_SCHEMA_VERSION,
        });
    }
    let (Some(encryption_key), Some(encryption_key_epoch)) =
        (ack.encryption_key.as_deref(), ack.encryption_key_epoch)
    else {
        return Err(PairError::AgentTooOld);
    };
    let paired = claim
        .verify_ack(
            &key,
            &ClaimAck {
                device_id: &ack.device_id,
                device_public_key: &ack.device_public_key,
                ack_mac: &ack.ack_mac,
                signature: &ack.signature,
                encryption_key,
                encryption_key_epoch,
                encryption_key_signature: &ack.encryption_key_signature,
            },
        )
        .map_err(|rejected| {
            // Only the log says which check failed; telling the caller tells a forger.
            tracing::error!(%address, %rejected, "pairing acknowledgement rejected, nothing stored");
            PairError::IdentityMismatch
        })?;
    Ok(Paired {
        agent,
        encryption_key: paired.encryption_key.to_b64url(),
        encryption_key_epoch: paired.encryption_key_epoch,
        declared_sysid: ack.sysid.filter(|&sysid| sysid != 0),
    })
}

fn refusal(status: u16, body: &Refusal) -> PairError {
    let detail = &body.detail;
    match (status, detail.code.as_deref()) {
        (404, _) | (_, Some("pairing_not_open")) => PairError::NotOpen,
        (_, Some("wrong_device" | "bad_gcs_key")) => PairError::IdentityMismatch,
        (_, Some("bad_proof")) => PairError::Refused(ClaimRefusal::WrongCode {
            attempts_left: detail.attempts_left,
        }),
        (410, _) | (_, Some("pairing_expired")) => PairError::Refused(ClaimRefusal::Expired),
        (429, _) => PairError::Refused(ClaimRefusal::Locked {
            retry_after_s: detail.retry_after,
        }),
        (_, Some("encryption_key_unavailable")) => {
            PairError::Refused(ClaimRefusal::EncryptionKeyUnavailable)
        }
        (_, Some("stale_timestamp")) => PairError::Refused(ClaimRefusal::ClockSkew),
        _ => PairError::Refused(ClaimRefusal::Other { status }),
    }
}

impl PairedAgent {
    /// A device as the registry stores it: `host:port` and the base64url Ed25519 key. `None` when
    /// either does not parse.
    pub fn parse(address: &str, public_key: &str) -> Option<PairedAgent> {
        Some(PairedAgent {
            address: address.parse().ok()?,
            device: DeviceKey::parse(public_key).ok()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(status: u16, body: serde_json::Value) -> PairError {
        refusal(status, &serde_json::from_value(body).unwrap())
    }

    #[test]
    fn drone_refusals_keep_what_the_operator_does_next() {
        let detail = |code: &str| json!({ "detail": { "code": code } });
        assert_eq!(refused(404, detail("pairing_not_open")), PairError::NotOpen);
        assert_eq!(
            refused(
                401,
                json!({ "detail": { "code": "bad_proof", "attempts_left": 3 } })
            ),
            PairError::Refused(ClaimRefusal::WrongCode {
                attempts_left: Some(3)
            })
        );
        assert_eq!(
            refused(401, detail("wrong_device")),
            PairError::IdentityMismatch
        );
        assert_eq!(
            refused(410, detail("pairing_expired")),
            PairError::Refused(ClaimRefusal::Expired)
        );
        assert_eq!(
            refused(
                429,
                json!({ "detail": { "code": "pairing_locked", "retry_after": 30 } })
            ),
            PairError::Refused(ClaimRefusal::Locked {
                retry_after_s: Some(30)
            })
        );
        assert_eq!(
            refused(503, detail("encryption_key_unavailable")),
            PairError::Refused(ClaimRefusal::EncryptionKeyUnavailable)
        );
        assert_eq!(
            refused(500, json!({})),
            PairError::Refused(ClaimRefusal::Other { status: 500 })
        );
    }
}
