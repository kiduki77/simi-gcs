//! The registry and the drone agent joined: which device flies as which sysid for the agent's
//! routes, the agent's pairing for enrollment and unpairing, and the paired companion a config
//! push or a provisioning run reaches.

use std::net::SocketAddr;

use fleet_agent::identity_alert::Acknowledgement;
use fleet_agent::pairing::{ClaimRefusal, PairError};
use fleet_agent::provisioning::{self, ProvisioningError, ProvisioningRequest};
use fleet_agent::{
    AgentError, FleetAgent, KeyChange, PairedAgent, PairedAgents, PairedDevice, RegistryUnavailable,
};
use fleet_config::{
    AgentAnswer, Companion, Companions, OutgoingJob, Provisioners, ProvisioningFailure,
    ProvisioningJobState, ProvisioningOrder, SendFailure, Unreachable,
};
use fleet_registry::{
    AgentNotice, ClaimedDevice, Device, DevicePairing, DeviceUnpairing, Registry, RegistryError,
};
use ops_api::Sysid;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use simi_http::BoxFuture;
use simi_identity::envelope::{self, EncryptionKey, EnvelopeContext};
use simi_identity::pairing::PairingCode;
use zeroize::Zeroizing;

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

/// The paired companion of each sysid, as a config push reaches it: over the agent's signed,
/// pinned client, with secrets sealed to the device's encryption key.
pub struct ConfigCompanions {
    pub registry: Registry,
    pub agent: FleetAgent,
    pub gcs_id: String,
}

impl ConfigCompanions {
    fn client(&self, sysid: Sysid) -> Option<(Device, fleet_agent::AgentClient)> {
        let device = self.registry.paired_device(sysid)?;
        let agent = PairedAgent::parse(&device.address, &device.public_key)?;
        Some((device, self.agent.client(agent)))
    }

    /// The push body. Secrets go only into the envelope, sealed for this request and document.
    fn body(&self, device: &Device, job: &OutgoingJob) -> Option<Vec<u8>> {
        let sealed = if job.secrets.is_empty() {
            None
        } else {
            let mut secrets = envelope::Secrets::new();
            for (reference, value, version) in &job.secrets {
                let value = Zeroizing::new(value.expose().to_owned());
                if let Err(refusal) = secrets.insert(reference.clone(), value, *version) {
                    tracing::error!(code = refusal.code(), reference, "secret not deliverable");
                    return None;
                }
            }
            let recipient = EncryptionKey::parse(&device.encryption_key).ok()?;
            let digest = job.digest.to_string();
            let context = EnvelopeContext {
                device_id: &device.device_id,
                gcs_id: &self.gcs_id,
                request_id: &job.request_id,
                document_digest: &digest,
            };
            Some(envelope::seal(&context, &recipient, &secrets).ok()?)
        };
        Some(
            json!({
                "request_id": job.request_id,
                "document": job.document,
                "envelope": sealed,
                "dry_run": job.dry_run,
                "restart": job.restart,
            })
            .to_string()
            .into_bytes(),
        )
    }
}

impl Companions for ConfigCompanions {
    fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>> {
        let found = self
            .registry
            .paired_device(sysid)
            .map(|device| companion(&device, self.registry.name_of(sysid)));
        Box::pin(async move { found })
    }

    fn registered(&self, sysid: Sysid) -> bool {
        self.registry.vehicles().contains_key(&sysid)
    }

    fn get(&self, sysid: Sysid, path: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>> {
        Box::pin(async move {
            let (_, client) = self.client(sysid).ok_or(Unreachable)?;
            let answer = client.get(&path).await.map_err(|error| {
                tracing::debug!(%error, sysid = sysid.get(), path, "agent did not answer");
                Unreachable
            })?;
            Ok(AgentAnswer {
                status: answer.status(),
                body: answer.into_bytes(),
            })
        })
    }

    fn create_job(
        &self,
        sysid: Sysid,
        job: OutgoingJob,
    ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>> {
        Box::pin(async move {
            let (device, client) = self.client(sysid).ok_or(SendFailure::NotSent)?;
            if !companion(&device, String::new()).same_device(&job.companion) {
                tracing::warn!(
                    sysid = sysid.get(),
                    "paired device changed since the preview"
                );
                return Err(SendFailure::NotSent);
            }
            let body = self.body(&device, &job).ok_or(SendFailure::NotSent)?;
            match client.post_json("/api/v1/config/jobs", body).await {
                Ok(answer) => Ok(AgentAnswer {
                    status: answer.status(),
                    body: answer.into_bytes(),
                }),
                Err(error) => {
                    tracing::warn!(%error, sysid = sysid.get(), "config push answer lost");
                    // A TLS failure may come after the request went out; only these two cannot.
                    Err(match error {
                        AgentError::TlsPinMismatch(_) | AgentError::Unsignable(_) => {
                            SendFailure::NotSent
                        }
                        _ => SendFailure::Lost,
                    })
                }
            }
        })
    }

    fn secret_digest(&self, reference: &str, value: &simi_secrets::Secret) -> String {
        envelope::secret_digest(reference, value.expose())
    }
}

fn companion(device: &Device, name: String) -> Companion {
    Companion {
        device_id: device.device_id.clone(),
        keys: format!(
            "{}/{}/{}",
            device.public_key, device.encryption_key, device.encryption_key_epoch
        ),
        name,
    }
}

/// Each paired companion's provisioning, as a provisioning run reaches it.
pub struct AgentProvisioners {
    pub registry: Registry,
    pub agent: FleetAgent,
}

impl AgentProvisioners {
    fn client(&self, sysid: Sysid) -> Result<fleet_agent::AgentClient, ProvisioningFailure> {
        let device = self
            .registry
            .paired_device(sysid)
            .ok_or(ProvisioningFailure::DeviceNotPaired)?;
        let agent = PairedAgent::parse(&device.address, &device.public_key)
            .ok_or(ProvisioningFailure::DeviceNotPaired)?;
        Ok(self.agent.client(agent))
    }
}

fn request(order: ProvisioningOrder) -> ProvisioningRequest {
    ProvisioningRequest {
        profile_refs: order.profile_refs,
        services: order.services,
    }
}

fn failure(error: ProvisioningError) -> ProvisioningFailure {
    match error {
        ProvisioningError::DeviceNotPaired { .. } => ProvisioningFailure::DeviceNotPaired,
        ProvisioningError::CompanionUnreachable => ProvisioningFailure::Unreachable,
        ProvisioningError::CompanionUnverified => ProvisioningFailure::Unverified,
        ProvisioningError::CompanionAnswerTooLarge => ProvisioningFailure::AnswerTooLarge,
        ProvisioningError::CompanionRefused { code, .. } => ProvisioningFailure::Refused { code },
        ProvisioningError::CapabilityMissing { capability } => {
            ProvisioningFailure::CapabilityMissing { capability }
        }
        ProvisioningError::NotDisarmed { reason } => ProvisioningFailure::Refused {
            code: format!("vehicle_{}", reason.as_str()),
        },
        ProvisioningError::CompanionUnreadable | ProvisioningError::InvalidCompanionJob => {
            ProvisioningFailure::Unreadable
        }
    }
}

impl Provisioners for AgentProvisioners {
    fn preview(
        &self,
        sysid: Sysid,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<Vec<String>, ProvisioningFailure>> {
        Box::pin(async move {
            let client = self.client(sysid)?;
            let preview = provisioning::preview(&client, sysid.get(), &request(order))
                .await
                .map_err(failure)?;
            if !preview.ready {
                let code = preview.errors.first().cloned();
                return Err(ProvisioningFailure::Refused {
                    code: code.unwrap_or_else(|| "companion_not_ready".to_owned()),
                });
            }
            Ok(preview
                .changes
                .into_iter()
                .map(|change| format!("{}:{}", change.capability, change.reference))
                .collect())
        })
    }

    fn start(
        &self,
        sysid: Sysid,
        request_id: String,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<String, ProvisioningFailure>> {
        Box::pin(async move {
            let client = self.client(sysid)?;
            let job = provisioning::start(&client, sysid.get(), &request_id, &request(order))
                .await
                .map_err(failure)?;
            Ok(job.job_id)
        })
    }

    fn job(
        &self,
        sysid: Sysid,
        job_id: String,
    ) -> BoxFuture<'_, Result<ProvisioningJobState, ProvisioningFailure>> {
        Box::pin(async move {
            let client = self.client(sysid)?;
            let job = provisioning::job(&client, &job_id).await.map_err(failure)?;
            Ok(match job.status.as_str() {
                "succeeded" => ProvisioningJobState::Succeeded,
                "failed" => ProvisioningJobState::Failed {
                    code: job.error.unwrap_or_else(|| "agent_failed".to_owned()),
                },
                _ => ProvisioningJobState::Running,
            })
        })
    }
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
