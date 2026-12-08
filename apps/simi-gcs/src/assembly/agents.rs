//! The registry and the drone agent joined: which device flies as which sysid for the agent's
//! routes, and the agent's pairing for enrollment and unpairing.

use std::net::SocketAddr;

use fleet_agent::identity_alert::Acknowledgement;
use fleet_agent::pairing::{ClaimRefusal, PairError};
use fleet_agent::{
    AgentError, FleetAgent, KeyChange, PairedAgent, PairedAgents, PairedDevice, RegistryUnavailable,
};
use fleet_registry::{
    AgentNotice, ClaimedDevice, Device, DevicePairing, DeviceUnpairing, Registry, RegistryError,
};
use ops_api::Sysid;
use sha2::{Digest as _, Sha256};
use simi_http::BoxFuture;
use simi_identity::pairing::PairingCode;

/// The registry as `fleet-agent` asks it.
pub struct RegistryAgents(pub Registry);

impl PairedAgents for RegistryAgents {
    fn paired_device(&self, sysid: Sysid) -> BoxFuture<'_, Option<PairedDevice>> {
        let found = self.0.paired_device(sysid).and_then(paired);
        Box::pin(async move { found })
    }

    fn acknowledge_key_change(
        &self,
        sysid: Sysid,
        by: String,
    ) -> BoxFuture<'_, Result<bool, RegistryUnavailable>> {
        Box::pin(async move {
            self.0
                .acknowledge_key_change(sysid, &by)
                .await
                .map_err(|_| RegistryUnavailable)
        })
    }
}

fn paired(device: Device) -> Option<PairedDevice> {
    let Some(agent) = PairedAgent::parse(&device.address, &device.public_key) else {
        tracing::error!(device_id = device.device_id, "stored device does not parse");
        return None;
    };
    let key_change = device.key_change.map(|change| KeyChange {
        epoch: change.epoch,
        at: change.at,
        acknowledged: change
            .acknowledged_by
            .zip(change.acknowledged_at)
            .map(|(by, at)| Acknowledgement { by, at }),
    });
    Some(PairedDevice { agent, key_change })
}

/// The drone agent as enrollment reaches it.
pub struct AgentPairing(pub FleetAgent);

impl DevicePairing for AgentPairing {
    fn code_digest(&self, code: &str) -> Option<[u8; 32]> {
        code_digest(code)
    }

    fn pair<'a>(
        &'a self,
        address: SocketAddr,
        device_id: &'a str,
        code: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>> {
        Box::pin(async move {
            let paired = self
                .0
                .pair(address, device_id, code)
                .await
                .map_err(registry_error)?;
            Ok(ClaimedDevice {
                public_key: paired.agent.device.public_key(),
                encryption_key: paired.encryption_key,
                encryption_key_epoch: paired.encryption_key_epoch,
                declared_sysid: paired.declared_sysid,
            })
        })
    }

    fn paired_with_us<'a>(
        &'a self,
        address: SocketAddr,
        device: &'a Device,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            match PairedAgent::parse(&address.to_string(), &device.public_key) {
                Some(agent) => self.0.paired_with_us(agent).await,
                None => false,
            }
        })
    }
}

impl DeviceUnpairing for AgentPairing {
    fn unpair<'a>(&'a self, device: &'a Device) -> BoxFuture<'a, AgentNotice> {
        Box::pin(async move {
            let Some(agent) = PairedAgent::parse(&device.address, &device.public_key) else {
                tracing::error!(device_id = device.device_id, "stored device does not parse");
                return AgentNotice::NotConfirmed;
            };
            match self.0.unpair(agent).await {
                Ok(_) => AgentNotice::Forgotten,
                Err(AgentError::Unreachable(error)) => {
                    tracing::warn!(device_id = device.device_id, %error, "unpaired here, the drone was not reached");
                    AgentNotice::Unreachable
                }
                Err(error) => {
                    tracing::warn!(device_id = device.device_id, %error, "unpaired here, the drone did not confirm");
                    AgentNotice::NotConfirmed
                }
            }
        })
    }
}

fn code_digest(code: &str) -> Option<[u8; 32]> {
    let code = PairingCode::parse(code).ok()?;
    Some(Sha256::digest(code.as_str().as_bytes()).into())
}

fn registry_error(error: PairError) -> RegistryError {
    match error {
        PairError::InvalidCode => RegistryError::PairingCodeInvalid,
        PairError::Unreachable => RegistryError::AgentUnreachable,
        PairError::NotAnAgent => RegistryError::NotAnAgent,
        PairError::OtherDevice { found } => RegistryError::DeviceChanged { found },
        PairError::ContractIncompatible { agent, gcs } => {
            RegistryError::ContractIncompatible { agent, gcs }
        }
        PairError::NotOpen => RegistryError::PairingNotOpen,
        PairError::IdentityMismatch => RegistryError::DeviceIdentityMismatch,
        PairError::AgentTooOld => RegistryError::AgentTooOld,
        PairError::Refused(refusal) => match refusal {
            ClaimRefusal::WrongCode { attempts_left } => {
                RegistryError::PairingCodeWrong { attempts_left }
            }
            ClaimRefusal::Expired => RegistryError::PairingExpired,
            ClaimRefusal::Locked { retry_after_s } => {
                RegistryError::PairingLocked { retry_after_s }
            }
            ClaimRefusal::EncryptionKeyUnavailable => RegistryError::EncryptionKeyUnavailable,
            ClaimRefusal::ClockSkew => RegistryError::ClockSkew,
            ClaimRefusal::Other { status } => RegistryError::PairingRefused { status },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::code_digest;

    #[test]
    fn a_code_matches_however_it_is_typed_and_garbage_is_no_code() {
        let code = code_digest("ABCDE-FGHJK").unwrap();
        assert_eq!(code_digest("abcde fghjk"), Some(code));
        assert_eq!(code_digest("ABCDE\u{2013}FGHJK"), Some(code));
        assert_ne!(code_digest("ABCDE-FGHJM"), Some(code));
        for garbage in ["garbage", "", "ABCDE-FGHJKX", "ABCDE-FGHJU"] {
            assert_eq!(code_digest(garbage), None, "{garbage:?}");
        }
    }
}
